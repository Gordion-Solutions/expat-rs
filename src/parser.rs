//! Well-formedness checker — the parser layer.
//!
//! Consumes [`Token`]s from [`crate::lexer::Lexer`] and emits [`Event`]s after
//! enforcing the well-formedness constraints of W3C XML 1.0 §2.1:
//!
//! - exactly one root element (§2.1 #1)
//! - all start-tags have matching end-tags, properly nested (§2.1 #2, §3.1)
//! - the XML declaration, if present, is the very first thing (§2.8)
//! - the document type declaration appears at most once and only in the prolog
//! - attribute names are unique per element (§3.1)
//! - no character data appears outside the root element (§2.1)
//! - entity references expand to well-formed content (see `crate::expand`)
//!
//! Everything that must survive from one token to the next lives in
//! `State`, which borrows nothing from the input. That lets the same
//! state drive both [`Parser`] (one `&str`) and
//! [`crate::stream::StreamParser`] (input arriving in chunks).

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::chars::{is_name_char, is_name_start_char, Edition};
use crate::external::{ContextSource, EntityContext};
use crate::entities::{AmplificationLimits, AttDecl, AttlistTable, Dtd, DtdDecl, EntityDef, EntityTable, ExpansionLimits};
use crate::error::{ErrorKind, Position, Result, XmlError};
use crate::event::{normalize_newlines, Attribute, EntityRaw, Event, Located, Positions, Span, TokenSpan};
use crate::lines::LineMap;

/// Where events go as they are produced, each with its span and the
/// replacement text it came from (see [`Located`]): to the caller at once
/// when streaming, as libexpat calls its handlers, or into a queue for
/// [`Parser`] to return one at a time.
pub(crate) trait Sink<'t> {
    fn event(&mut self, event: Event<'t>, span: TokenSpan, entity_raw: EntityRaw);
    /// How many events have been delivered so far.
    fn delivered(&self) -> usize;
}

/// Events queued for [`Parser`].
pub(crate) type Queue<'t> = VecDeque<(Event<'t>, TokenSpan, EntityRaw)>;

impl<'t> Sink<'t> for Queue<'t> {
    fn event(&mut self, event: Event<'t>, span: TokenSpan, entity_raw: EntityRaw) {
        self.push_back((event, span, entity_raw));
    }
    fn delivered(&self) -> usize {
        self.len()
    }
}

/// The sink handling a token delivers to.
pub(crate) type Out<'s, 't> = dyn Sink<'t> + 's;
use crate::expand::{ExpandSettings, Expander, ExternalLoader, Frame};
use crate::lexer::Lexer;
use crate::namespaces::Namespaces;
use crate::token::Token;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// Before any element — XmlDecl, Doctype, comments, PIs allowed.
    Prolog,
    /// Inside or after the root element.
    Body,
    /// After the root element has closed — only comments/PIs/whitespace
    /// allowed (epilog, per §2.1).
    Epilog,
}

/// Names of the open elements, innermost last, stored in one buffer.
#[derive(Default)]
struct NameStack {
    names: String,
    ends: Vec<usize>,
}

impl NameStack {
    fn push(&mut self, name: &str) {
        self.names.push_str(name);
        self.ends.push(self.names.len());
    }

    fn top(&self) -> Option<&str> {
        let end = *self.ends.last()?;
        let start = self.ends.len().checked_sub(2).map_or(0, |i| self.ends[i]);
        Some(&self.names[start..end])
    }

    fn pop(&mut self) {
        self.ends.pop();
        self.names.truncate(self.ends.last().copied().unwrap_or(0));
    }

    fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
}

/// Parser state that outlives any one token or piece of input.
pub(crate) struct State<'l> {
    /// The last start tag's attribute list, emptied, for the lexer to
    /// reuse (see `Lexer::give_attrs`).
    pub(crate) spare_attrs: Vec<crate::token::Attr<'static>>,
    stack: NameStack,
    phase: Phase,
    saw_xmldecl: bool,
    saw_doctype: bool,
    /// Where the token being handled starts, for error reports.
    pub last_pos: Position,
    /// The character before that token is `\r` (in an earlier chunk), so a
    /// `\n` starting the token ends no line.
    pub(crate) cr_before_token: bool,
    /// Span attached to the events being emitted: the token being handled,
    /// or the internal-subset declaration being processed.
    pub span: TokenSpan,
    /// Entities declared by `<!ENTITY ...>` in the DOCTYPE internal subset.
    pub(crate) entities: Arc<EntityTable>,
    /// Attribute types and defaults from `<!ATTLIST>` declarations.
    pub(crate) attlists: Arc<AttlistTable>,
    pub edition: Edition,
    /// See `Parser::with_libexpat_leniency`.
    pub(crate) libexpat_leniency: bool,
    /// Parsing an external parsed entity's content (§4.3.2) rather than a
    /// document: see `crate::external`.
    pub(crate) entity_mode: bool,
    /// Report external entity references for the caller to read
    /// (`StreamParser::with_external_entity_refs`).
    pub(crate) external_refs: bool,
    /// Entities being read around this parser's input (entity mode).
    pub(crate) open_entities: Vec<String>,
    /// Report whitespace outside the root element
    /// (`StreamParser::with_outside_whitespace`).
    pub(crate) outside_whitespace: bool,
    /// Report CDATA sections in pieces (`StreamParser::with_cdata_pieces`).
    pub(crate) cdata_pieces: bool,
    /// Stray text before the root whose last run of name characters
    /// reached the end of its text token, by where the run starts. What
    /// follows decides the error (see `stray_text`).
    pending_stray: Option<Position>,
    /// `standalone` from the XML declaration, if given.
    standalone: Option<bool>,
    /// Whether §4.1 WFC Entity Declared applies: no DTD, or only an
    /// internal subset without parameter-entity references, or
    /// standalone="yes". Otherwise an undeclared entity is a validity
    /// error, not a well-formedness one.
    entity_declared_wfc: bool,
    /// Inside the internal subset (where the DOCTYPE starts).
    in_subset: Option<Position>,
    /// The DOCTYPE names an external subset.
    dtd_external: bool,
    /// The internal subset has referred to a parameter entity so far.
    dtd_pe_refs: bool,
    /// After a parameter entity reference that wasn't read (§5.1).
    after_unread_pe: bool,
    /// Caller-supplied loader for external parsed entities. `None` (the
    /// default) never reads anything outside the document.
    pub loader: Option<Box<ExternalLoader<'l>>>,
    /// Namespace processing, if enabled.
    pub namespaces: Option<Namespaces>,
    pub expansion_limits: ExpansionLimits,
    pub amplification: AmplificationLimits,
    /// Bytes of the document read so far (libexpat's "direct" bytes), for
    /// the amplification check.
    pub direct_bytes: u64,
    /// Bytes of entity content expanded so far in this document, for the
    /// amplification check (libexpat's "indirect" bytes). That check is
    /// what catches the quadratic-blowup pattern (many references to one
    /// benign-looking entity).
    expanded_bytes_total: usize,
    /// Entities open in content, being expanded a token at a time (see
    /// `step_entity`), for the reference at `frame_pos`, whose span is
    /// `frame_span`; `frame_bytes` is how much it has brought in so far.
    frames: Vec<Frame>,
    frame_span: TokenSpan,
    frame_pos: Position,
    frame_bytes: usize,
    /// The expander's event buffer, kept between steps for its capacity.
    entity_events: Vec<(Event<'static>, EntityRaw)>,
}

impl<'l> State<'l> {
    pub fn new() -> Self {
        Self {
            spare_attrs: Vec::new(),
            stack: NameStack::default(),
            phase: Phase::Prolog,
            saw_xmldecl: false,
            saw_doctype: false,
            last_pos: Position::start(),
            cr_before_token: false,
            span: TokenSpan::START,
            entities: Arc::new(EntityTable::new()),
            attlists: Arc::new(AttlistTable::default()),
            edition: Edition::default(),
            libexpat_leniency: false,
            entity_mode: false,
            external_refs: false,
            open_entities: Vec::new(),
            outside_whitespace: false,
            cdata_pieces: false,
            pending_stray: None,
            standalone: None,
            entity_declared_wfc: true,
            in_subset: None,
            dtd_external: false,
            dtd_pe_refs: false,
            after_unread_pe: false,
            loader: None,
            namespaces: None,
            expansion_limits: ExpansionLimits::default(),
            amplification: AmplificationLimits::default(),
            direct_bytes: 0,
            expanded_bytes_total: 0,
            frames: Vec::new(),
            frame_span: TokenSpan::START,
            frame_pos: Position::start(),
            frame_bytes: 0,
            entity_events: Vec::new(),
        }
    }

    pub fn set_edition(&mut self, edition: Edition) {
        self.edition = edition;
        if let Some(ns) = &mut self.namespaces {
            ns.edition = edition;
        }
    }

    pub fn enable_namespaces(&mut self) {
        self.namespaces = Some(Namespaces::new(self.edition));
    }

    fn not_wf(&self, kind: ErrorKind, reason: impl Into<String>) -> XmlError {
        XmlError::NotWellFormed { pos: self.last_pos, kind, reason: reason.into() }
    }

    /// Content where only whitespace, comments and PIs may appear: junk
    /// after the root element, an invalid token before it (as libexpat
    /// classifies them).
    /// Text other than whitespace before the root, starting at `s[i..]`.
    /// libexpat reads it as declaration tokens: punctuation that is one is
    /// a syntax error, and a run of name characters is a name: one ended
    /// by whitespace, the end of input or one of `>?[%)|,*+` is a syntax
    /// error at its start, one ended by anything else an invalid token at
    /// that character (as is text that doesn't start with a name
    /// character). A run reaching the end of this text token is decided by
    /// what follows, so it is left pending.
    fn stray_text(&mut self, s: &str, i: usize) -> Result<()> {
        let run = self.last_pos.advance_bytes(self.cr_before_token, &s.as_bytes()[..i]);
        let len = s[i..].find(|c: char| !is_name_char(c, self.edition)).unwrap_or(s.len() - i);
        let end = run.advance(&s[i..i + len]);
        let error = |pos, kind| Err(XmlError::NotWellFormed { pos, kind,
            reason: "non-whitespace text outside the root element".into() });
        let rest = &s[i + len..];
        match rest.chars().next() {
            // Punctuation libexpat reads as a token of a declaration: a
            // syntax error here. A `)` is one only with an occurrence mark.
            Some(']' | '[' | '(' | '|' | ',' | '>') if len == 0 => error(run, ErrorKind::Syntax),
            Some(')') if len == 0 => match rest[1..].chars().next() {
                Some('*' | '+' | '?') => error(run, ErrorKind::Syntax),
                _ => error(run.advance(")"), ErrorKind::InvalidToken),
            },
            _ if len == 0 => error(run, ErrorKind::InvalidToken),
            None => {
                self.pending_stray = Some(run);
                Ok(())
            }
            Some(c) if matches!(c, ' ' | '\t' | '\r' | '\n') || ">?[%)|,*+".contains(c) => error(run, ErrorKind::Syntax),
            Some(_) => error(end, ErrorKind::InvalidToken),
        }
    }

    /// With namespace processing, the tag's names must be QNames (§3 of
    /// Namespaces in XML). As libexpat checks them, as the tag is read:
    /// before anything about the tag is reported, and at the character
    /// that breaks the rule.
    fn check_qnames(&self, element: &str, attrs: &[crate::token::Attr<'_>]) -> Result<()> {
        if self.namespaces.is_none() {
            return Ok(());
        }
        let bad = |what: &str, name: &str, at: usize| match qname_error_at(name, self.edition) {
            Some(i) => Err(XmlError::NotWellFormed {
                pos: Position { byte_offset: at + i, ..self.last_pos },
                kind: ErrorKind::InvalidToken,
                reason: format!("{what} name {name:?} is not a valid QName"),
            }),
            None => Ok(()),
        };
        bad("element", element, self.last_pos.byte_offset + 1)?;
        for a in attrs {
            bad("attribute", a.name, a.pos.byte_offset)?;
        }
        Ok(())
    }

    /// Whether parsing is still before the root element.
    pub(crate) fn before_root(&self) -> bool {
        self.phase == Phase::Prolog
    }

    fn outside_root(&self, reason: &str) -> XmlError {
        let kind = if self.phase == Phase::Epilog { ErrorKind::JunkAfterDocElement } else { ErrorKind::InvalidToken };
        self.not_wf(kind, reason)
    }

    fn expander(&mut self) -> Expander<'_, 'l> {
        // What a context for an external entity reported from here is made
        // of (see `crate::external`); built only if one is.
        let external = self.external_refs.then_some(ContextSource {
            entities: &self.entities,
            attlists: &self.attlists,
            edition: self.edition,
            libexpat_leniency: self.libexpat_leniency,
            entity_declared_wfc: self.entity_declared_wfc,
            expansion_limits: self.expansion_limits,
            amplification: self.amplification,
            open: &self.open_entities,
        });
        let settings = ExpandSettings {
            limits: self.expansion_limits,
            edition: self.edition,
            entity_declared_wfc: self.entity_declared_wfc,
            cdata_pieces: self.cdata_pieces,
            amplification: self.amplification,
            direct_bytes: self.direct_bytes,
            expanded_before: self.expanded_bytes_total - self.frame_bytes,
            expanded: self.frame_bytes,
        };
        Expander::new(
            &self.entities,
            &self.attlists,
            settings,
            self.loader.as_deref_mut(),
            self.last_pos,
            external,
        )
    }

    /// Set up to parse the content of the external entity `context` is for.
    pub(crate) fn enter_entity(&mut self, context: &EntityContext) {
        let context = &*context.0;
        self.entities = Arc::clone(&context.entities);
        self.attlists = Arc::clone(&context.attlists);
        self.set_edition(context.edition);
        self.libexpat_leniency = context.libexpat_leniency;
        self.entity_declared_wfc = context.entity_declared_wfc;
        self.expansion_limits = context.expansion_limits;
        self.amplification = context.amplification;
        if let Some(bindings) = &context.namespaces {
            self.enable_namespaces();
            if let Some(ns) = &mut self.namespaces {
                ns.preset(bindings);
            }
        }
        self.open_entities = context.open.clone();
        self.entity_mode = true;
        self.external_refs = true;
        self.phase = Phase::Body;
    }

    /// Character data, references and CDATA are content here: inside an
    /// element, or anywhere in an external entity's content.
    pub(crate) fn in_content(&self) -> bool {
        !self.stack.is_empty() || self.entity_mode
    }

    /// Deliver an event, through namespace processing if it is enabled.
    fn emit<'t>(&mut self, event: Event<'t>, out: &mut Out<'_, 't>) -> Result<()> {
        self.emit_from(event, None, out)
    }

    /// Deliver an event from an entity's replacement text (`entity_raw`, see
    /// [`Located::entity_raw`]), or from the document if `None`.
    fn emit_from<'t>(&mut self, event: Event<'t>, entity_raw: EntityRaw, out: &mut Out<'_, 't>) -> Result<()> {
        match &mut self.namespaces {
            Some(ns) => ns.process(event, self.span, entity_raw, self.last_pos, out)?,
            None => out.event(event, self.span, entity_raw),
        }
        Ok(())
    }

    /// Add the bytes one reference expanded to the document-wide total (the
    /// expander has checked the amplification limit as it went).
    fn charge(&mut self, bytes: usize) {
        self.expanded_bytes_total = self.expanded_bytes_total.saturating_add(bytes);
    }

    /// Run `f` on an expander holding the open entities, then deliver the
    /// events it produced and account for what it brought in.
    fn expand<'t>(&mut self, f: impl FnOnce(&mut Expander<'_, 'l>) -> Result<()>, out: &mut Out<'_, 't>) -> Result<()> {
        let frames = std::mem::take(&mut self.frames);
        let events = std::mem::take(&mut self.entity_events);
        let mut x = self.expander();
        x.frames = frames;
        x.events = events;
        f(&mut x)?;
        let (used, mut events, frames) = (x.expanded, std::mem::take(&mut x.events), std::mem::take(&mut x.frames));
        self.frames = frames;
        self.charge(used - self.frame_bytes);
        self.frame_bytes = if self.frames.is_empty() { 0 } else { used };
        for (e, raw) in events.drain(..) {
            self.emit_from(e, raw, out)?;
        }
        self.entity_events = events;
        Ok(())
    }

    /// Expand the open entities by one token, if any are open: drivers call
    /// this until it returns `false` before reading more of the document.
    pub(crate) fn step_entity<'t>(&mut self, out: &mut Out<'_, 't>) -> Result<bool> {
        if self.frames.is_empty() {
            return Ok(false);
        }
        self.span = self.frame_span;
        self.last_pos = self.frame_pos;
        self.expand(|x| x.step().map(drop), out)?;
        Ok(true)
    }

    /// Event attributes for a start tag: normalised values (§3.3.3), entity
    /// references checked and budgeted, declared defaults added.
    fn attributes<'t>(&mut self, element: &str, attrs: &[crate::token::Attr<'t>]) -> Result<Vec<Attribute<'t>>> {
        let mut x = self.expander();
        let out = x.attributes(element, attrs, false)?;
        let used = x.expanded;
        self.charge(used);
        Ok(out)
    }

    /// Namespaces §7: a declared name with a colon, reported as libexpat
    /// does, as a syntax error at the name in the declaration `raw`.
    fn colon_in_decl_name(&self, raw: &str, keyword: &str, name: &str, what: &str) -> XmlError {
        let at = raw.get(keyword.len()..).and_then(|r| r.find(name)).map_or(0, |i| i + keyword.len());
        XmlError::NotWellFormed {
            pos: self.span.start.advance(&raw[..at]),
            kind: ErrorKind::Syntax,
            reason: format!("{what} name {name:?} contains a colon (Namespaces §7)"),
        }
    }

    /// Whether §4.1 WFC Entity Declared applies, from what the DOCTYPE has
    /// shown so far.
    fn update_entity_declared_wfc(&mut self) {
        self.entity_declared_wfc = self.standalone == Some(true) || (!self.dtd_external && !self.dtd_pe_refs);
    }

    /// Act on one item of the internal subset (§5.1), delivering the events
    /// for what it contains.
    fn process_dtd<'t>(&mut self, dtd: Dtd, raw: &str, out: &mut Out<'_, 't>) -> Result<()> {
        // Parameter entities are not read yet, so per §5.1 entity and
        // attribute-list declarations after an unread one are not
        // processed, unless the document is standalone="yes", when they
        // MUST be. Other declarations always are.
        let standalone = self.standalone == Some(true);
        let item_span = self.span;
        for (decl, (start, end)) in dtd.decls.into_iter().zip(dtd.spans) {
            self.span = TokenSpan { start, end };
            match decl {
                DtdDecl::PeRef(name) => {
                    self.dtd_pe_refs = true;
                    self.update_entity_declared_wfc();
                    self.after_unread_pe = !standalone;
                    self.emit(Event::ParameterEntityRef(Cow::Owned(name)), out)?;
                }
                DtdDecl::Pi { target, body } => {
                    let body = normalize_newlines(&body).into_owned();
                    self.emit(Event::ProcessingInstruction { target: Cow::Owned(target), body: Cow::Owned(body) }, out)?;
                }
                DtdDecl::Comment(body) => {
                    self.emit(Event::Comment(Cow::Owned(normalize_newlines(&body).into_owned())), out)?;
                }
                DtdDecl::Notation { ref name, .. } if self.namespaces.is_some() && name.contains(':') => {
                    // A syntax error at the name, as libexpat reports it.
                    return Err(self.colon_in_decl_name(raw, "<!NOTATION", name, "notation"));
                }
                DtdDecl::Notation { name, public_id, system_id } => {
                    self.emit(Event::NotationDecl {
                        name: Cow::Owned(name),
                        public_id: public_id.map(Cow::Owned),
                        system_id: system_id.map(Cow::Owned),
                    }, out)?;
                }
                DtdDecl::Element { name, model } => {
                    self.emit(Event::ElementDecl { name: Cow::Owned(name), model }, out)?;
                }
                _ if self.after_unread_pe => {}
                DtdDecl::Entity { ref name, .. } if self.namespaces.is_some() && name.contains(':') => {
                    // A syntax error at the name, as libexpat reports it.
                    return Err(self.colon_in_decl_name(raw, "<!ENTITY", name, "entity"));
                }
                DtdDecl::Entity { name, parameter, def } => {
                    let event = match &def {
                        EntityDef::Internal(text) => Event::EntityDecl {
                            name: Cow::Owned(name.clone()), parameter, value: Some(Cow::Owned(text.to_string())),
                            system_id: None, public_id: None, notation: None,
                        },
                        EntityDef::External { system_id, public_id, notation, .. } => Event::EntityDecl {
                            name: Cow::Owned(name.clone()), parameter, value: None,
                            system_id: Some(Cow::Owned(system_id.clone())),
                            public_id: public_id.clone().map(Cow::Owned),
                            notation: notation.clone().map(Cow::Owned),
                        },
                    };
                    if !parameter {
                        Arc::make_mut(&mut self.entities).declare_def(name, def);
                    }
                    self.emit(event, out)?;
                }
                DtdDecl::AttDef { element, name, att_type, required, cdata, default, pos } => {
                    // Defaults are normalised, and their references checked,
                    // at the point of declaration (Entity Declared requires
                    // declaration before use here).
                    let default = match default {
                        Some(raw) => {
                            let mut x = self.expander();
                            x.pos = pos;
                            let inside = Position { byte_offset: pos.byte_offset + 1, ..pos };
                            Some(x.attr_value_at(&raw, cdata, inside)?.into_owned())
                        }
                        None => None,
                    };
                    self.emit(Event::AttlistDecl {
                        element: Cow::Owned(element.clone()),
                        attribute: Cow::Owned(name.clone()),
                        att_type: Cow::Owned(att_type),
                        default: default.clone().map(Cow::Owned),
                        required,
                    }, out)?;
                    Arc::make_mut(&mut self.attlists).declare(element, AttDecl { name, cdata, default });
                }
            }
        }
        self.span = item_span;
        Ok(())
    }

    /// End of input: everything opened must have closed.
    pub fn finish(&self) -> Result<()> {
        if self.entity_mode {
            // An entity's content closes what it opens (§4.3.2); libexpat
            // calls this an asynchronous entity.
            return match self.stack.top() {
                Some(open) => Err(self.not_wf(ErrorKind::AsyncEntity, format!("entity ends inside element {open:?}"))),
                None => Ok(()),
            };
        }
        if self.in_subset.is_some() {
            // Reported where the input ends, as libexpat does.
            return Err(XmlError::UnexpectedEof { pos: self.last_pos, context: "DOCTYPE internal subset" });
        }
        if let Some(run) = self.pending_stray {
            // The run of name characters ended the input.
            return Err(XmlError::NotWellFormed { pos: run, kind: ErrorKind::Syntax,
                reason: "non-whitespace text outside the root element".into() });
        }
        if let Some(open) = self.stack.top() {
            return Err(self.not_wf(ErrorKind::NoElements, format!("unclosed element {open:?}")));
        }
        if self.phase == Phase::Prolog {
            return Err(self.not_wf(ErrorKind::NoElements, "no root element"));
        }
        Ok(())
    }

    fn start_element_allowed(&self) -> Result<()> {
        if self.phase == Phase::Epilog {
            return Err(self.not_wf(ErrorKind::JunkAfterDocElement, "second root element not allowed"));
        }
        Ok(())
    }

    fn close_element(&mut self) {
        self.stack.pop();
        if self.stack.is_empty() && !self.entity_mode {
            self.phase = Phase::Epilog;
        }
    }

    /// Handle one token, delivering its events to `out`. `dtd` holds the
    /// declarations the lexer recorded while tokenising a DOCTYPE token.
    pub fn handle<'t>(&mut self, tok: Token<'t>, dtd: Dtd, out: &mut Out<'_, 't>) -> Result<()> {
        if self.pending_stray.is_some() {
            // The run of name characters was followed by markup ('<' or
            // '&'), reported where that starts: where this token starts.
            return Err(XmlError::NotWellFormed { pos: self.last_pos, kind: ErrorKind::InvalidToken,
                reason: "non-whitespace text outside the root element".into() });
        }
        match tok {
            Token::XmlDecl(d) if self.entity_mode => {
                // A text declaration (§4.3.1): the encoding is required,
                // standalone isn't allowed.
                if d.encoding.is_none() || d.standalone.is_some() {
                    return Err(self.not_wf(ErrorKind::TextDecl,
                        "a text declaration needs an encoding and may not have standalone"));
                }
                self.emit(Event::XmlDecl(d), out)
            }
            Token::Doctype { .. } if self.entity_mode => {
                Err(self.not_wf(ErrorKind::InvalidToken, "DOCTYPE not allowed in an external entity"))
            }
            Token::XmlDecl(d) => {
                if self.saw_xmldecl {
                    return Err(self.not_wf(ErrorKind::MisplacedXmlPi, "duplicate XML declaration"));
                }
                if self.phase != Phase::Prolog || self.saw_doctype || !self.stack.is_empty() {
                    return Err(self.not_wf(ErrorKind::MisplacedXmlPi, "XML declaration must be the first thing in the document"));
                }
                self.saw_xmldecl = true;
                self.standalone = d.standalone;
                self.emit(Event::XmlDecl(d), out)
            }
            Token::Doctype { name, body, system_id, public_id, has_internal_subset } => {
                if self.saw_doctype {
                    return Err(self.not_wf(ErrorKind::Syntax, "duplicate DOCTYPE declaration"));
                }
                if self.phase != Phase::Prolog {
                    return Err(self.not_wf(ErrorKind::JunkAfterDocElement, "DOCTYPE must appear before the root element"));
                }
                self.saw_doctype = true;
                self.dtd_external = dtd.external_subset;
                self.dtd_pe_refs = false;
                self.after_unread_pe = false;
                self.update_entity_declared_wfc();
                self.emit(Event::Doctype {
                    name,
                    body,
                    system_id: system_id.map(Cow::Borrowed),
                    public_id: public_id.map(Cow::Borrowed),
                    has_internal_subset,
                }, out)?;
                if has_internal_subset {
                    self.in_subset = Some(self.last_pos);
                    return Ok(());
                }
                // Without an internal subset, the DOCTYPE ends at its '>'.
                let end = self.span.end;
                self.span.start = Position { column: end.column - 1, byte_offset: end.byte_offset - 1, ..end };
                self.emit(Event::EndDoctype, out)
            }
            Token::SubsetDecl(raw) => {
                let before = out.delivered();
                self.process_dtd(dtd, raw, out)?;
                // A declaration nothing else reports, so the events' source
                // text still covers the document (see outside_whitespace).
                if out.delivered() == before && self.outside_whitespace {
                    self.emit(Event::OtherDecl(Cow::Borrowed(raw)), out)?;
                }
                Ok(())
            }
            Token::SubsetWhitespace(s) => {
                if self.outside_whitespace {
                    return self.emit(Event::Whitespace(normalize_newlines(s)), out);
                }
                Ok(())
            }
            Token::DoctypeEnd => {
                self.in_subset = None;
                self.emit(Event::EndDoctype, out)
            }
            Token::StartTag { name, attributes: attrs } => {
                self.start_element_allowed()?;
                self.check_qnames(name, &attrs)?;
                let attributes = self.attributes(name, &attrs)?;
                self.spare_attrs = crate::token::recycle(attrs);
                self.phase = Phase::Body;
                self.stack.push(name);
                self.emit(Event::StartElement { name: Cow::Borrowed(name), namespace: None, attributes }, out)
            }
            Token::EmptyTag { name, attributes: attrs } => {
                self.start_element_allowed()?;
                self.check_qnames(name, &attrs)?;
                let attributes = self.attributes(name, &attrs)?;
                self.spare_attrs = crate::token::recycle(attrs);
                self.phase = Phase::Body;
                self.stack.push(name);
                self.emit(Event::StartElement { name: Cow::Borrowed(name), namespace: None, attributes }, out)?;
                self.close_element();
                self.emit(Event::EndElement(Cow::Borrowed(name)), out)
            }
            Token::EndTag(name) => {
                // Positions as libexpat reports them: a stray end tag at the
                // '/', a mismatched one at its name.
                let after = |n: usize| Position { column: self.last_pos.column + n as u32, byte_offset: self.last_pos.byte_offset + n, ..self.last_pos };
                match self.stack.top() {
                    None => {
                        return Err(XmlError::NotWellFormed { pos: after(1), kind: ErrorKind::InvalidToken,
                            reason: format!("unexpected end tag </{name}> with no matching start") });
                    }
                    Some(top) if top != name => {
                        return Err(XmlError::NotWellFormed { pos: after(2), kind: ErrorKind::TagMismatch,
                            reason: format!("end tag </{name}> does not match start tag <{top}>") });
                    }
                    Some(_) => {}
                }
                self.close_element();
                self.emit(Event::EndElement(Cow::Borrowed(name)), out)
            }
            Token::Text(s) => {
                // Per §2.1: character data only inside the root element.
                if !self.in_content() {
                    if let Some(i) = s.find(|c: char| !matches!(c, ' ' | '\t' | '\r' | '\n')) {
                        if self.phase == Phase::Epilog {
                            // Report the first character that isn't whitespace.
                            self.last_pos = self.last_pos.advance_bytes(self.cr_before_token, &s.as_bytes()[..i]);
                            return Err(self.outside_root("non-whitespace text outside the root element"));
                        }
                        return self.stray_text(s, i);
                    }
                    // Whitespace in the prolog/epilog is absorbed, unless asked
                    // for.
                    if self.outside_whitespace && !s.is_empty() {
                        return self.emit(Event::Whitespace(normalize_newlines(s)), out);
                    }
                    return Ok(());
                }
                self.emit(Event::Text(normalize_newlines(s)), out)
            }
            Token::CData(s) => {
                if !self.in_content() {
                    return Err(self.outside_root("CDATA section outside the root element"));
                }
                self.emit(Event::CData(normalize_newlines(s)), out)
            }
            Token::CDataStart => {
                if !self.in_content() {
                    return Err(self.outside_root("CDATA section outside the root element"));
                }
                self.emit(Event::StartCData, out)
            }
            Token::CDataText(s) => self.emit(Event::CData(normalize_newlines(s)), out),
            Token::CDataEnd => self.emit(Event::EndCData, out),
            Token::Comment(s) => self.emit(Event::Comment(normalize_newlines(s)), out),
            Token::ProcessingInstruction { target, body } => {
                self.emit(Event::ProcessingInstruction { target: Cow::Borrowed(target), body: normalize_newlines(body) }, out)
            }
            // Entity references: built-in (always available) or DTD-declared.
            // An entity with replacement text is opened, then read a token
            // at a time by `step_entity`, checked as it goes.
            Token::EntityRef(name) => {
                if !self.in_content() {
                    return Err(self.not_wf(ErrorKind::InvalidToken, "entity reference outside the root element"));
                }
                if let Some(text) = crate::entities::builtin_entity(name) {
                    return self.emit(Event::Text(Cow::Borrowed(text)), out);
                }
                (self.frame_span, self.frame_pos, self.frame_bytes) = (self.span, self.last_pos, 0);
                self.expand(|x| x.check_content_entity(name, None), out)
            }
            Token::CharRef(c) => {
                if !self.in_content() {
                    return Err(self.not_wf(ErrorKind::InvalidToken, "character reference outside the root element"));
                }
                self.emit(Event::Text(Cow::Owned(c.to_string())), out)
            }
        }
    }
}

/// Pull parser over a whole document held in one `&str`: call
/// [`next_event`](Self::next_event) until it returns `Ok(None)`.
///
/// Options are set with the `with_*` methods before parsing. For input in
/// chunks, use [`crate::StreamParser`]; for bytes, [`crate::decode`] first.
pub struct Parser<'a> {
    src: &'a str,
    lexer: Lexer<'a>,
    state: State<'a>,
    /// Events produced but not yet returned by `next_event`.
    out: Queue<'a>,
    /// An error found after the events still in `out`, returned after them.
    failed: Option<XmlError>,
    done: bool,
    /// Line and column for events' and errors' offsets, when asked.
    lines: LineMap<'a>,
}

impl<'a> Parser<'a> {
    /// A parser over `src`, with default options: XML 1.0 Fifth Edition,
    /// no namespace processing, no external entities, default
    /// [`ExpansionLimits`].
    pub fn new(src: &'a str) -> Self {
        // A byte order mark takes no column (as `Lexer::new` skips it).
        let bom = if src.starts_with('\u{FEFF}') { '\u{FEFF}'.len_utf8() } else { 0 };
        let lines = LineMap::new(src, Position::start(), false, bom);
        Self { src, lexer: Lexer::new(src), state: State::new(), out: VecDeque::new(), failed: None, done: false, lines }
    }

    /// Select the XML 1.0 edition whose Name rules apply. Default:
    /// [`Edition::Fifth`]; use [`Edition::Fourth`] for the stricter
    /// Appendix B character classes.
    pub fn with_edition(mut self, edition: Edition) -> Self {
        self.lexer = self.lexer.with_edition(edition);
        self.state.set_edition(edition);
        self
    }

    /// Accept what libexpat accepts where XML 1.0 is stricter, for drop-in
    /// compatibility with it; off by default:
    ///
    /// - any `version` in the XML declaration made of `[A-Za-z0-9._-]`,
    ///   even an empty one, rather than only what the edition allows (`1.0`,
    ///   or `1.` and digits);
    /// - with [`crate::StreamParser`], after a UTF-8 byte order mark, an
    ///   encoding declaration naming a non-UTF-16 encoding other than UTF-8
    ///   is followed (XML 1.0 §4.3.3 makes it a fatal error).
    pub fn with_libexpat_leniency(mut self) -> Self {
        self.lexer = self.lexer.with_libexpat_leniency(true);
        self.state.libexpat_leniency = true;
        self
    }

    /// Enable namespace processing (W3C Namespaces in XML 1.0): element
    /// and attribute names are resolved to namespace names, `xmlns`
    /// declarations are reported as `StartNamespace` / `EndNamespace`
    /// events instead of attributes, and the namespace constraints are
    /// enforced. Off by default, as in libexpat.
    pub fn with_namespaces(mut self) -> Self {
        self.state.enable_namespaces();
        self
    }

    /// Read external parsed entities with `load(system_id, public_id)`,
    /// which returns `Ok(Some(text))`, `Ok(None)` to leave the entity
    /// unread, or `Err(reason)` (reported as [`XmlError::ExternalEntity`]).
    ///
    /// Off by default: without a loader the parser never touches anything
    /// outside the input, which rules out XXE-style file disclosure. Only
    /// install a loader for trusted input, and resolve identifiers
    /// defensively.
    pub fn with_external_loader(
        mut self,
        load: impl FnMut(&str, Option<&str>) -> std::result::Result<Option<String>, String> + 'a,
    ) -> Self {
        self.state.loader = Some(Box::new(load));
        self
    }

    /// Configure entity-expansion limits: nesting depth (20 by default) and
    /// an optional cap on the bytes one reference brings in (none by
    /// default, as in libexpat; the document as a whole is bounded by
    /// [`AmplificationLimits`]).
    pub fn with_expansion_limits(mut self, limits: ExpansionLimits) -> Self {
        self.state.expansion_limits = limits;
        self
    }

    /// Configure libexpat-style amplification limits (on by default, with
    /// libexpat's defaults); they apply alongside the expansion limits.
    pub fn with_amplification_limits(mut self, limits: AmplificationLimits) -> Self {
        self.state.amplification = limits;
        self
    }

    /// Produce the next event, or `Ok(None)` at end of well-formed input.
    pub fn next_event(&mut self) -> Result<Option<Event<'a>>> {
        self.fill().map_err(|e| e.resolve(&self.lines))?;
        Ok(self.out.pop_front().map(|(event, _, _)| event))
    }

    /// Like [`next_event`](Self::next_event), with the event's [`Span`]
    /// and the source text it came from. The event borrows the parser, for
    /// [`Located::start_position`]; its event and text borrow only the
    /// document.
    pub fn next_located(&mut self) -> Result<Option<Located<'_>>> {
        self.fill().map_err(|e| e.resolve(&self.lines))?;
        Ok(self.out.pop_front().map(|(event, span, entity_raw)| {
            let span = Span { start: span.start.byte_offset, end: span.end.byte_offset };
            let raw = self.src.get(span.start..span.end).unwrap_or("");
            // The input is the text itself.
            Located { event, span, raw, input_start: span.start, entity_raw, lines: Positions(&self.lines) }
        }))
    }

    /// Parse until an event is ready in `out`, or the input is done.
    fn fill(&mut self) -> Result<()> {
        if !self.out.is_empty() {
            return Ok(());
        }
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        match self.parse_some() {
            // Events delivered before the error come first, as when
            // streaming.
            Err(e) if !self.out.is_empty() => {
                self.failed = Some(e);
                Ok(())
            }
            r => r,
        }
    }

    /// Parse until an event is ready in `out`, or the input is done.
    fn parse_some(&mut self) -> Result<()> {
        loop {
            if !self.out.is_empty() || self.done {
                return Ok(());
            }
            if self.state.step_entity(&mut self.out)? {
                continue;
            }
            let start = self.lexer.here();
            self.state.last_pos = start;
            self.lexer.set_in_content(self.state.in_content());
            match self.lexer.next_raw()? {
                Some(tok) => {
                    self.state.span = TokenSpan { start, end: self.lexer.here() };
                    self.state.direct_bytes = self.lexer.here().byte_offset as u64;
                    let dtd = self.lexer.take_dtd();
                    self.state.handle(tok, dtd, &mut self.out)?;
                    if self.state.spare_attrs.capacity() != 0 {
                        self.lexer.give_attrs(std::mem::take(&mut self.state.spare_attrs));
                    }
                }
                None => {
                    self.state.finish()?;
                    self.done = true;
                }
            }
        }
    }

}

/// Per §3.1 (Unique Att Spec): no element may have two attributes with the
/// same name. Hash-based above a handful of attributes, so an element with
/// very many attributes costs linear, not quadratic, time. A duplicate is
/// reported at the second attribute's name (as libexpat does), or at
/// `fixed_pos` when given.
pub(crate) fn check_unique_attrs(attrs: &[crate::token::Attr<'_>], fixed_pos: Option<Position>) -> Result<()> {
    let duplicate = |a: &crate::token::Attr<'_>| XmlError::NotWellFormed {
        pos: fixed_pos.unwrap_or(a.pos),
        kind: ErrorKind::DuplicateAttribute,
        reason: format!("duplicate attribute {:?}", a.name),
    };
    if attrs.len() <= 8 {
        for (i, a) in attrs.iter().enumerate() {
            if attrs[..i].iter().any(|b| b.name == a.name) {
                return Err(duplicate(a));
            }
        }
    } else {
        let mut seen = std::collections::HashSet::with_capacity(attrs.len());
        for a in attrs {
            if !seen.insert(a.name) {
                return Err(duplicate(a));
            }
        }
    }
    Ok(())
}

/// Where `name` (a Name) stops being a QName: at a leading colon, at the
/// character after a colon if that can't start a name (the end of the
/// name if none follows), or at a second colon; `None` if it is one.
fn qname_error_at(name: &str, edition: Edition) -> Option<usize> {
    let colon = name.find(':')?;
    if colon == 0 {
        return Some(0);
    }
    let local = &name[colon + 1..];
    match local.chars().next() {
        Some(c) if c != ':' && is_name_start_char(c, edition) => local.find(':').map(|j| colon + 1 + j),
        _ => Some(colon + 1),
    }
}

