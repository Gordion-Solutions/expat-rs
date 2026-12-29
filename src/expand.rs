//! Entity expansion checks: what an entity reference brings in must itself
//! be well-formed where it lands.
//!
//! Per W3C XML 1.0 (Fifth Edition) §4.1, §4.3.2 and §4.4:
//!
//! - In content, an entity's replacement text must match `content`: its
//!   tags balance within the entity, and it contains no XML or text
//!   declaration (internal entities). Unparsed entities may not be
//!   referenced (WFC Parsed Entity). External parsed entities are read only
//!   if the caller supplied a loader; otherwise they are "not read", which
//!   §4.4.3 permits a non-validating processor.
//! - In attribute values, replacement text may not contain `<` (WFC No < in
//!   Attribute Values), and may not come from an external entity (WFC No
//!   External Entity References).
//! - Everywhere: no entity may refer to itself, directly or indirectly (WFC
//!   No Recursion), and an undeclared entity is an error when the Entity
//!   Declared WFC applies.
//!
//! An entity in content is expanded a token at a time ([`Expander::step`]),
//! as libexpat does, so what it expands to is never held in memory at once.
//! Expansion is bounded against billion-laughs and quadratic-blowup
//! payloads as libexpat bounds it: by the document's amplification factor
//! ([`AmplificationLimits`]), checked as each entity is entered, and by
//! nesting depth ([`ExpansionLimits`], which can also cap the bytes one
//! reference brings in).

use std::borrow::Cow;
use std::sync::Arc;

use crate::chars::{decode_char_ref, is_name_char, is_name_start_char, Edition};
use crate::entities::{builtin_entity, AmplificationLimits, AttlistTable, EntityDef, EntityTable, ExpansionLimits};
use crate::error::{ErrorKind, Position, Result, XmlError};
use crate::lexer::{Checkpoint, Lexer};
use crate::event::{normalize_newlines, Attribute, EntityRaw, Event};
use crate::external::ContextSource;
use crate::token::{Attr, Token};

fn owned(s: &str) -> Cow<'static, str> {
    Cow::Owned(s.to_string())
}

/// Loads the text of an external parsed entity from its system and public
/// identifiers: `Ok(Some(text))`, `Ok(None)` to leave it unread, or
/// `Err(reason)` if it should be read but can't be.
pub type ExternalLoader<'l> =
    dyn FnMut(&str, Option<&str>) -> std::result::Result<Option<String>, String> + 'l;

/// The document's settings an `Expander` works to.
#[derive(Clone, Copy)]
pub(crate) struct ExpandSettings {
    pub limits: ExpansionLimits,
    pub edition: Edition,
    /// Whether §4.1 WFC Entity Declared applies to this document.
    pub entity_declared_wfc: bool,
    /// CDATA sections are reported in pieces (`Event::StartCData`, ...).
    pub cdata_pieces: bool,
    /// libexpat's billion-laughs protection, applied as each entity is
    /// entered, so a payload is stopped before it is expanded.
    pub amplification: AmplificationLimits,
    /// The document's bytes so far, and the bytes expanded from entities
    /// before the reference being expanded: where the amplification check
    /// starts from.
    pub direct_bytes: u64,
    pub expanded_before: usize,
    /// Bytes the reference being expanded has brought in so far (it is
    /// expanded over several steps).
    pub expanded: usize,
}

/// An entity being expanded in content: its replacement text, how far it
/// has been read, and the tags opened in it and not yet closed (they must
/// close in the same entity, §4.3.2).
pub(crate) struct Frame {
    name: String,
    text: Arc<str>,
    at: Checkpoint,
    open: Vec<String>,
}

pub(crate) struct Expander<'e, 'l> {
    pub table: &'e EntityTable,
    pub attlists: &'e AttlistTable,
    pub limits: ExpansionLimits,
    pub edition: Edition,
    /// Whether §4.1 WFC Entity Declared applies to this document.
    pub entity_declared_wfc: bool,
    /// CDATA sections are reported in pieces (`Event::StartCData`, ...).
    pub cdata_pieces: bool,
    pub loader: Option<&'e mut ExternalLoader<'l>>,
    amplification: AmplificationLimits,
    direct_bytes: u64,
    expanded_before: usize,
    /// Position of the reference being checked, for error reports.
    pub pos: Position,
    /// Bytes of replacement text the reference has brought in so far.
    pub expanded: usize,
    /// Entities open in content, outermost first: see [`Expander::step`].
    pub frames: Vec<Frame>,
    /// Entities being expanded in an attribute value, inside those.
    stack: Vec<&'e str>,
    /// Events produced by expanding content entities, in document order,
    /// each with the replacement text it came from (`None` for the
    /// reference being checked itself: an entity not read).
    pub events: Vec<(Event<'static>, EntityRaw)>,
    /// When external entity references are reported for the caller to read
    /// (see `crate::external`): the document's part of their context.
    external: Option<ContextSource<'e>>,
    /// While normalising an attribute value: which of its references
    /// (0 = the first `&`) is being processed, and whether it is a
    /// character reference, so an error can be placed.
    failed_ref: Option<(usize, bool)>,
}

impl<'e, 'l> Expander<'e, 'l> {
    pub fn new(
        table: &'e EntityTable,
        attlists: &'e AttlistTable,
        settings: ExpandSettings,
        loader: Option<&'e mut ExternalLoader<'l>>,
        pos: Position,
        external: Option<ContextSource<'e>>,
    ) -> Self {
        let ExpandSettings {
            limits, edition, entity_declared_wfc, cdata_pieces, amplification, direct_bytes, expanded_before, expanded,
        } = settings;
        Self {
            table, attlists, limits, edition, entity_declared_wfc, cdata_pieces, loader, pos, external,
            amplification, direct_bytes, expanded_before, expanded,
            frames: Vec::new(), stack: Vec::new(), events: Vec::new(), failed_ref: None,
        }
    }

    fn error(&self, kind: ErrorKind, reason: String) -> XmlError {
        XmlError::NotWellFormed { pos: self.pos, kind, reason }
    }

    /// An error in the replacement text of entity `name`, reported at the
    /// reference.
    fn in_entity(&self, name: &str, e: XmlError) -> XmlError {
        self.error(e.kind(), format!("in replacement text of entity {name:?}: {e}"))
    }

    /// The names of the entities being expanded, outermost first.
    fn open_names(&self) -> impl Iterator<Item = &str> {
        self.frames.iter().map(|f| f.name.as_str()).chain(self.stack.iter().copied())
    }

    /// Event attributes for a start tag of `element`: values normalised
    /// (§3.3.3) with their entity references checked, then any declared
    /// defaults the tag doesn't specify.
    ///
    /// `in_entity`: the tag comes from an entity's replacement text, whose
    /// attribute positions aren't document positions, so a duplicate is
    /// reported at the entity reference instead of at the attribute.
    pub fn attributes<'x>(&mut self, element: &str, attrs: &[Attr<'x>], in_entity: bool) -> Result<Vec<Attribute<'x>>> {
        crate::parser::check_unique_attrs(attrs, in_entity.then_some(self.pos))?;
        let declared = self.attlists.get(element);
        let mut out = Vec::with_capacity(attrs.len() + declared.map_or(0, |d| d.decls.len()));
        for a in attrs {
            let cdata = declared.and_then(|d| d.get(a.name)).is_none_or(|d| d.cdata);
            // (A tag in an entity has no document positions for its values.)
            let value = if in_entity { self.attr_value(a.value, cdata)? } else { self.attr_value_at(a.value, cdata, a.value_pos)? };
            out.push(Attribute { name: Cow::Borrowed(a.name), namespace: None, value, specified: true });
        }
        if let Some(declared) = declared {
            // Hashed only for tags with many attributes, so a tag costs
            // linear time either way.
            let specified: Option<std::collections::HashSet<&str>> =
                (attrs.len() > 8).then(|| attrs.iter().map(|a| a.name).collect());
            let is_specified = |name: &str| match &specified {
                Some(set) => set.contains(name),
                None => attrs.iter().any(|a| a.name == name),
            };
            for d in &declared.decls {
                if let Some(default) = &d.default {
                    if !is_specified(d.name.as_str()) {
                        out.push(Attribute {
                            name: Cow::Owned(d.name.clone()),
                            namespace: None,
                            value: Cow::Owned(default.clone()),
                            specified: false,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// `attr_value` for a value written in the document at `value_pos`
    /// (just inside its quote). As libexpat does, a bad character
    /// reference in it, or a reference to an external or unparsed entity,
    /// is reported at the reference; other errors where `self.pos` is.
    pub fn attr_value_at<'x>(&mut self, raw: &'x str, cdata: bool, value_pos: Position) -> Result<Cow<'x, str>> {
        self.failed_ref = None;
        self.attr_value(raw, cdata).map_err(|e| match (e, self.failed_ref) {
            (XmlError::NotWellFormed { kind, reason, .. }, Some((nth, char_ref)))
                if matches!(kind, ErrorKind::AttributeExternalEntityRef | ErrorKind::BinaryEntityRef)
                    || (char_ref && kind == ErrorKind::BadCharRef) =>
            {
                let at = raw.match_indices('&').nth(nth).map_or(0, |(i, _)| i);
                XmlError::NotWellFormed { pos: value_pos.advance(&raw[..at]), kind, reason }
            }
            (e, _) => e,
        })
    }

    /// Normalise an attribute value as written (§3.3.3), checking the
    /// entities it references. `cdata` is false for declared types other
    /// than CDATA, which also trim and collapse spaces.
    pub fn attr_value<'x>(&mut self, raw: &'x str, cdata: bool) -> Result<Cow<'x, str>> {
        let unchanged = !raw.contains(['&', '\t', '\n', '\r'])
            && (cdata || (!raw.starts_with(' ') && !raw.ends_with(' ') && !raw.contains("  ")));
        if unchanged {
            return Ok(Cow::Borrowed(raw));
        }
        let mut out = String::with_capacity(raw.len());
        self.normalize_into(&normalize_newlines(raw), &mut out, None)?;
        if !cdata {
            out = out.split(' ').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        }
        Ok(Cow::Owned(out))
    }

    /// §3.3.3 step 2 over `text`: character references append their
    /// character, entity references are processed recursively, and each
    /// whitespace character becomes a space. `entity` names the entity
    /// whose replacement text this is, for error messages.
    fn normalize_into(&mut self, text: &str, out: &mut String, entity: Option<&str>) -> Result<()> {
        let push_text = |out: &mut String, s: &str| {
            if s.contains(['\t', '\n', '\r']) {
                out.extend(s.chars().map(|c| if matches!(c, '\t' | '\n' | '\r') { ' ' } else { c }));
            } else {
                out.push_str(s);
            }
        };
        let mut rest = text;
        let mut nth = 0;
        while let Some(i) = rest.find('&') {
            if entity.is_none() {
                self.failed_ref = Some((nth, rest[i + 1..].starts_with('#')));
                nth += 1;
            }
            push_text(out, &rest[..i]);
            let after = &rest[i + 1..];
            let in_entity = |reason: String| match entity {
                Some(name) => format!("in entity {name:?}: {reason}"),
                None => reason,
            };
            let Some(end) = after.find(';') else {
                return Err(self.error(ErrorKind::InvalidToken, in_entity("'&' does not start a reference".into())));
            };
            let body = &after[..end];
            if let Some(num) = body.strip_prefix('#') {
                out.push(decode_char_ref(num).map_err(|(kind, r)| self.error(kind, in_entity(r)))?);
            } else if is_name(body, self.edition) {
                self.attr_entity_into(body, out)?;
            } else {
                return Err(self.error(ErrorKind::InvalidToken, in_entity(format!("'&{body};' is not a well-formed reference"))));
            }
            rest = &after[end + 1..];
        }
        push_text(out, rest);
        Ok(())
    }

    fn attr_entity_into(&mut self, name: &str, out: &mut String) -> Result<()> {
        if let Some(text) = builtin_entity(name) {
            out.push_str(text);
            return Ok(());
        }
        let table = self.table;
        let (stored, text) = match table.get_named(name) {
            None => return self.undeclared(name),
            Some((_, EntityDef::External { unparsed: true, .. })) => {
                return Err(self.error(ErrorKind::BinaryEntityRef, format!("reference to unparsed entity {name:?} in attribute value")));
            }
            Some((_, EntityDef::External { .. })) => {
                return Err(self.error(ErrorKind::AttributeExternalEntityRef, format!(
                    "reference to external entity {name:?} in attribute value (No External Entity References)")));
            }
            Some((stored, EntityDef::Internal(text))) => (stored, text),
        };
        self.enter(name, text.len())?;
        self.stack.push(stored);
        if text.contains('<') {
            return Err(self.error(ErrorKind::InvalidToken, format!("entity {name:?} puts '<' in an attribute value")));
        }
        // Replacement text is parsed again (§4.4.5).
        self.normalize_into(text, out, Some(name))?;
        self.leave();
        Ok(())
    }

    /// Check an entity reference that appears in content. What it stands
    /// for directly goes into `self.events`; an entity with replacement
    /// text is opened, to be read by [`Expander::step`]. `raw` is the
    /// reference as written in the replacement text it is in, or `None` for
    /// a reference in the document.
    pub fn check_content_entity(&mut self, name: &str, raw: Option<&str>) -> Result<()> {
        // The reference as written, for the events that are the reference
        // itself (not those from an internal entity's text, which carry
        // that text): copied only for them.
        let raw = || -> EntityRaw { raw.map(Arc::from) };
        if let Some(text) = builtin_entity(name) {
            self.events.push((Event::Text(Cow::Borrowed(text)), raw()));
            return Ok(());
        }
        match self.table.get(name) {
            None => {
                self.undeclared(name)?;
                self.events.push((Event::SkippedEntity(Cow::Owned(name.to_string())), raw()));
                Ok(())
            }
            Some(EntityDef::External { unparsed: true, .. }) => {
                Err(self.error(ErrorKind::BinaryEntityRef, format!("reference to unparsed entity {name:?} in content (Parsed Entity)")))
            }
            Some(EntityDef::External { system_id, public_id, .. }) => {
                let loaded = match self.loader.as_mut() {
                    Some(load) => load(system_id, public_id.as_deref()).map_err(|reason| {
                        XmlError::ExternalEntity { pos: self.pos, reason: format!("{name:?} ({system_id}): {reason}") }
                    })?,
                    None => None,
                };
                match loaded {
                    Some(text) => {
                        // §2.11 applies to the entity's input text.
                        let text: Arc<str> = Arc::from(normalize_newlines(&text).as_ref());
                        self.enter(name, text.len())?;
                        self.open(name, text, true)
                    }
                    None => match &self.external {
                        Some(document) => {
                            // Reported for the caller to read, unless that
                            // would read an entity from inside itself.
                            if document.open.iter().map(String::as_str).chain(self.open_names()).any(|open| open == name) {
                                return Err(self.error(ErrorKind::RecursiveEntityRef, format!(
                                    "entity {name:?} refers to itself (No Recursion)")));
                            }
                            let mut open = document.open.to_vec();
                            open.extend(self.open_names().map(str::to_string));
                            open.push(name.to_string());
                            let context = document.context(name.to_string(), open);
                            self.events.push((Event::ExternalEntityRef {
                                name: Cow::Owned(name.to_string()),
                                system_id: Cow::Owned(system_id.clone()),
                                public_id: public_id.clone().map(Cow::Owned),
                                context,
                            }, raw()));
                            Ok(())
                        }
                        None => {
                            // Not read (§4.4.3).
                            self.events.push((Event::SkippedEntity(Cow::Owned(name.to_string())), raw()));
                            Ok(())
                        }
                    },
                }
            }
            Some(EntityDef::Internal(text)) => {
                self.enter(name, text.len())?;
                if is_plain_text(text) {
                    // Nothing in it to tokenise: it is one piece of text.
                    if !text.is_empty() {
                        self.events.push((Event::Text(owned(text)), Some(Arc::clone(text))));
                    }
                    return Ok(());
                }
                self.open(name, Arc::clone(text), false)
            }
        }
    }

    /// Open entity `name`, whose replacement text (or, if `external`, input
    /// text after line-end normalisation) is `text`.
    fn open(&mut self, name: &str, text: Arc<str>, external: bool) -> Result<()> {
        let lexer = if external { Lexer::new(&text) } else { Lexer::new_checked(&text) };
        let mut lexer = lexer.with_edition(self.edition);
        if external {
            if let Err(e) = lexer.skip_text_decl() {
                return Err(self.in_entity(name, lexer.resolve(e)));
            }
        }
        let at = lexer.checkpoint();
        self.frames.push(Frame { name: name.to_string(), text, at, open: Vec::new() });
        Ok(())
    }

    /// Read one token of the innermost open entity, adding the events it
    /// produces to `self.events`; `false` if no entity is open. Replacement
    /// text must match `content` (§4.3.2): it is tokenised on its own, with
    /// its own tags, and references in it are opened in turn. Line endings
    /// in it are already normalised, and any CR left came from a character
    /// reference, so token text is used as is.
    pub fn step(&mut self) -> Result<bool> {
        let Some(mut frame) = self.frames.pop() else { return Ok(false) };
        let text = Arc::clone(&frame.text);
        let mut lexer = Lexer::resume(&text, frame.at, self.edition);
        let start = lexer.here().byte_offset;
        let tok = match lexer.next_raw() {
            Ok(tok) => tok,
            Err(e) => return Err(self.in_entity(&frame.name, lexer.resolve(e))),
        };
        frame.at = lexer.checkpoint();
        let Some(tok) = tok else {
            // The entity is done; it closes what it opened.
            return match frame.open.last() {
                Some(tag) => Err(self.error(ErrorKind::AsyncEntity, format!(
                    "element <{tag}> is not closed within entity {:?}", frame.name))),
                None => Ok(true),
            };
        };
        let raw = &text[start..lexer.here().byte_offset];
        // Often one token is the whole text (a short entity): share it.
        let from: EntityRaw = Some(if raw.len() == text.len() { Arc::clone(&text) } else { Arc::from(raw) });
        match tok {
            Token::StartTag { name: tag, attributes } => {
                let attributes = self.tag_attributes(tag, &attributes)?;
                self.events.push((Event::StartElement { name: owned(tag), namespace: None, attributes }, from));
                frame.open.push(tag.to_string());
            }
            Token::EmptyTag { name: tag, attributes } => {
                let attributes = self.tag_attributes(tag, &attributes)?;
                self.events.push((Event::StartElement { name: owned(tag), namespace: None, attributes }, from.clone()));
                self.events.push((Event::EndElement(owned(tag)), from));
            }
            Token::EndTag(tag) => match frame.open.pop() {
                Some(start) if start == tag => self.events.push((Event::EndElement(owned(tag)), from)),
                _ => return Err(self.error(ErrorKind::AsyncEntity, format!(
                    "end tag </{tag}> in entity {:?} has no matching start tag in the same entity", frame.name))),
            },
            // Opened inside this one, so read before the rest of it.
            Token::EntityRef(inner) => {
                self.frames.push(frame);
                self.check_content_entity(inner, Some(raw))?;
                return Ok(true);
            }
            Token::CharRef(c) => self.events.push((Event::Text(Cow::Owned(c.to_string())), from)),
            Token::Text(t) => self.events.push((Event::Text(owned(t)), from)),
            // A section in replacement text is whole: as one piece,
            // when they are asked for.
            Token::CData(t) if self.cdata_pieces => {
                self.events.push((Event::StartCData, Some(Arc::from("<![CDATA["))));
                if !t.is_empty() {
                    self.events.push((Event::CData(owned(t)), Some(Arc::from(t))));
                }
                self.events.push((Event::EndCData, Some(Arc::from("]]>"))));
            }
            Token::CData(t) => self.events.push((Event::CData(owned(t)), from)),
            Token::CDataStart | Token::CDataText(_) | Token::CDataEnd => {
                unreachable!("replacement text is tokenised with whole CDATA sections")
            }
            Token::Comment(t) => self.events.push((Event::Comment(owned(t)), from)),
            Token::ProcessingInstruction { target, body } => {
                self.events.push((Event::ProcessingInstruction { target: owned(target), body: owned(body) }, from));
            }
            Token::XmlDecl(_) => return Err(self.error(ErrorKind::MisplacedXmlPi, format!(
                "XML or text declaration not allowed in the replacement text of entity {:?}", frame.name))),
            Token::Doctype { .. } => return Err(self.error(ErrorKind::InvalidToken, format!(
                "DOCTYPE not allowed in the replacement text of entity {:?}", frame.name))),
            Token::SubsetDecl(_) | Token::SubsetWhitespace(_) | Token::DoctypeEnd => {
                unreachable!("a DOCTYPE in replacement text is an error at its start")
            }
        }
        self.frames.push(frame);
        Ok(true)
    }

    /// Event attributes for a start tag inside an entity, owned.
    fn tag_attributes(&mut self, element: &str, attributes: &[Attr<'_>]) -> Result<Vec<Attribute<'static>>> {
        Ok(self.attributes(element, attributes, true)?
            .into_iter()
            .map(|a| Attribute { name: owned(&a.name), namespace: None, value: owned(&a.value), specified: a.specified })
            .collect())
    }

    fn undeclared(&self, name: &str) -> Result<()> {
        if self.entity_declared_wfc {
            Err(self.error(ErrorKind::UndefinedEntity, format!("undeclared entity {name:?}")))
        } else {
            Ok(()) // a validity error only (VC Entity Declared)
        }
    }

    /// Account for entering entity `name`, of `len` bytes, enforcing No
    /// Recursion, the depth and byte limits, and the document's
    /// amplification limit.
    fn enter(&mut self, name: &str, len: usize) -> Result<()> {
        if self.open_names().any(|n| n == name) {
            return Err(self.error(ErrorKind::RecursiveEntityRef, format!("entity {name:?} refers to itself (No Recursion)")));
        }
        if self.frames.len() + self.stack.len() >= self.limits.max_depth {
            return Err(self.error(ErrorKind::AmplificationLimitBreach, format!(
                "entity expansion of {name:?} exceeded the maximum nesting depth — \
                 possible billion-laughs / quadratic-blowup payload")));
        }
        self.expanded = self.expanded.saturating_add(len);
        if self.expanded > self.limits.max_expanded_bytes {
            return Err(self.error(ErrorKind::AmplificationLimitBreach, format!(
                "entity expansion exceeded {} bytes (ExpansionLimits::max_expanded_bytes)",
                self.limits.max_expanded_bytes)));
        }
        let expanded = self.expanded_before.saturating_add(self.expanded);
        if let Some(factor) = self.amplification.breached(self.direct_bytes, expanded) {
            return Err(self.error(ErrorKind::AmplificationLimitBreach, self.amplification.message(factor)));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.stack.pop();
    }
}

/// Replacement text with no markup, references or `]]>` in it: in content
/// it is all one text token, so it needn't be tokenised.
fn is_plain_text(text: &str) -> bool {
    let plain = !text.contains(['<', '&']) && !text.contains("]]>");
    #[cfg(debug_assertions)]
    if plain && !text.is_empty() {
        let mut lexer = Lexer::new_checked(text);
        let tokens = (lexer.next_raw(), lexer.next_raw());
        assert!(matches!(tokens, (Ok(Some(Token::Text(t))), Ok(None)) if t.len() == text.len()),
            "plain replacement text {text:?} is not one text token: {tokens:?}");
    }
    plain
}

/// §2.3 [Production 5]: Name, under `edition`. Replacement text can contain
/// references the lexer never saw (e.g. `&#38;name;` becomes `&name;`), so
/// names are checked again here.
fn is_name(s: &str, edition: Edition) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| is_name_start_char(c, edition))
        && chars.all(|c| is_name_char(c, edition))
}
