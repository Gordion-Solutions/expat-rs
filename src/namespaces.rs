//! Namespace processing: W3C Namespaces in XML 1.0 (Third Edition).
//!
//! A layer over the parser's event stream, enabled with
//! `Parser::with_namespaces`. It tracks `xmlns` declarations as elements
//! open and close, resolves element and attribute prefixes to namespace
//! names, and enforces the namespace constraints:
//!
//! - element and attribute names are QNames (§3); PI targets, entity names
//!   and notation names contain no colon (§7);
//! - every prefix used is declared (§5, Prefix Declared);
//! - `xml` is bound only to its namespace and that namespace to no other
//!   prefix; `xmlns` is never declared and its namespace never bound
//!   (§3, Reserved Prefixes and Namespace Names);
//! - `xmlns:p=""` is not allowed (§3; it is legal only in Namespaces 1.1);
//! - no element has two attributes with the same local name and namespace
//!   name (§6.3, Attributes Unique).
//!
//! Namespace declarations are reported as `StartNamespace` / `EndNamespace`
//! events rather than as attributes, as libexpat does.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::chars::{is_name_char, is_name_start_char, Edition};
use crate::error::{ErrorKind, Position, Result, XmlError};
use crate::event::{Attribute, EntityRaw, Event, TokenSpan};
use crate::parser::Out;

pub(crate) const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
pub(crate) const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

/// One element's declarations: (prefix, namespace name). `None` prefix is
/// the default namespace; `None` name undeclares it.
type Scope = Vec<(Option<String>, Option<String>)>;

pub(crate) struct Namespaces {
    /// Declarations made by each open element, innermost last.
    scopes: Vec<Scope>,
    /// Current binding stack for each prefix (innermost last), so a lookup
    /// doesn't have to walk every open scope. Keyed by prefix, with "" for
    /// the default namespace (a real prefix is never empty).
    bindings: HashMap<String, Vec<Option<String>>>,
    pub edition: Edition,
}

fn error(pos: Position, kind: ErrorKind, reason: String) -> XmlError {
    XmlError::NotWellFormed { pos, kind, reason }
}

impl Namespaces {
    pub fn new(edition: Edition) -> Self {
        Self { scopes: Vec::new(), bindings: HashMap::new(), edition }
    }

    /// The declarations in scope, as (prefix, namespace name) sorted by
    /// prefix (`None`: the default namespace; a `None` name undeclares it).
    pub fn in_scope(&self) -> Vec<(Option<String>, Option<String>)> {
        let mut bindings: Vec<_> = self
            .bindings
            .iter()
            .filter_map(|(prefix, stack)| {
                let uri = stack.last()?.clone();
                Some(((!prefix.is_empty()).then(|| prefix.clone()), uri))
            })
            .collect();
        bindings.sort();
        bindings
    }

    /// Start with these declarations in scope, outside any element: the
    /// declarations around a reference to the external entity being parsed.
    pub fn preset(&mut self, bindings: &[(Option<String>, Option<String>)]) {
        for (prefix, uri) in bindings {
            self.bindings.entry(prefix.clone().unwrap_or_default()).or_default().push(uri.clone());
        }
    }

    /// Namespace name bound to `prefix` (`None`: the default namespace).
    fn lookup(&self, prefix: Option<&str>) -> Option<&str> {
        if prefix == Some("xml") {
            return Some(XML_NS);
        }
        self.bindings
            .get(prefix.unwrap_or(""))
            .and_then(|stack| stack.last())
            .and_then(|uri| uri.as_deref())
    }

    /// §3: a QName is `NCName` or `NCName ':' NCName`. Returns the prefix.
    fn check_qname<'n>(&self, name: &'n str, what: &str, pos: Position) -> Result<Option<&'n str>> {
        let ncname = |s: &str| {
            let mut chars = s.chars();
            chars.next().is_some_and(|c| c != ':' && is_name_start_char(c, self.edition))
                && chars.all(|c| c != ':' && is_name_char(c, self.edition))
        };
        match name.split_once(':') {
            None if ncname(name) => Ok(None),
            Some((prefix, local)) if ncname(prefix) && ncname(local) => Ok(Some(prefix)),
            _ => Err(error(pos, ErrorKind::InvalidToken, format!("{what} name {name:?} is not a valid QName"))),
        }
    }

    /// Process one event: resolve names on element starts, pop scopes on
    /// element ends, and check the other names that may not contain a
    /// colon. Pushes the resulting event(s) onto `out`.
    pub fn process<'a>(
        &mut self,
        event: Event<'a>,
        span: TokenSpan,
        entity_raw: EntityRaw,
        pos: Position,
        out: &mut Out<'_, 'a>,
    ) -> Result<()> {
        match event {
            Event::StartElement { name, attributes, .. } => self.start(name, attributes, span, entity_raw, pos, out),
            Event::EndElement(name) => {
                let scope = self.scopes.pop().unwrap_or_default();
                out.event(Event::EndElement(name), span, entity_raw.clone());
                for (prefix, _) in scope.into_iter().rev() {
                    if let Some(stack) = self.bindings.get_mut(prefix.as_deref().unwrap_or("")) {
                        stack.pop();
                    }
                    out.event(Event::EndNamespace { prefix: prefix.map(Cow::Owned) }, span, entity_raw.clone());
                }
                Ok(())
            }
            Event::ProcessingInstruction { ref target, .. } if target.contains(':') => {
                // Reported at the colon, as libexpat does.
                let colon = pos.advance("<?").advance(&target[..target.find(':').unwrap_or(0)]);
                Err(error(colon, ErrorKind::InvalidToken, format!("processing instruction target {target:?} contains a colon")))
            }
            Event::NotationDecl { ref name, .. } if name.contains(':') => {
                Err(error(pos, ErrorKind::InvalidToken, format!("notation name {name:?} contains a colon")))
            }
            // A parser for the entity's content resolves prefixes as here.
            Event::ExternalEntityRef { name, system_id, public_id, mut context } => {
                context.0.namespaces = Some(self.in_scope());
                out.event(Event::ExternalEntityRef { name, system_id, public_id, context }, span, entity_raw);
                Ok(())
            }
            Event::SkippedEntity(ref name) if name.contains(':') => {
                Err(error(pos, ErrorKind::InvalidToken, format!("entity name {name:?} contains a colon")))
            }
            other => {
                out.event(other, span, entity_raw);
                Ok(())
            }
        }
    }

    fn start<'a>(
        &mut self,
        name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        span: TokenSpan,
        entity_raw: EntityRaw,
        pos: Position,
        out: &mut Out<'_, 'a>,
    ) -> Result<()> {
        let result = self.start_element(name, attributes, span, entity_raw.clone(), pos, out);
        if result.is_err() {
            // The declarations reported for an element in error are ended
            // again, innermost first, as libexpat ends them.
            for (prefix, _) in self.scopes.pop().unwrap_or_default().into_iter().rev() {
                if let Some(stack) = self.bindings.get_mut(prefix.as_deref().unwrap_or("")) {
                    stack.pop();
                }
                out.event(Event::EndNamespace { prefix: prefix.map(Cow::Owned) }, span, entity_raw.clone());
            }
        }
        result
    }

    /// `start`, leaving the element's scope (with the declarations
    /// reported so far) on top of `scopes` whether it succeeds or not.
    fn start_element<'a>(
        &mut self,
        name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        span: TokenSpan,
        entity_raw: EntityRaw,
        pos: Position,
        out: &mut Out<'_, 'a>,
    ) -> Result<()> {
        // Declarations first: they apply to the element's own name and
        // attributes (including declarations defaulted from the DTD).
        self.scopes.push(Vec::new());
        let is_decl = |a: &Attribute<'_>| a.name == "xmlns" || a.name.starts_with("xmlns:");
        let mut attributes = attributes;
        for a in attributes.iter().filter(|a| is_decl(a)) {
            let prefix = if a.name == "xmlns" {
                None
            } else {
                self.check_qname(&a.name, "attribute", pos)?;
                a.name.strip_prefix("xmlns:").map(str::to_string)
            };
            let uri = a.value.as_ref();
            match prefix.as_deref() {
                Some("xmlns") => return Err(error(pos, ErrorKind::ReservedPrefixXmlns, "the prefix 'xmlns' must not be declared".into())),
                Some("xml") if uri != XML_NS => {
                    return Err(error(pos, ErrorKind::ReservedPrefixXml, format!("the prefix 'xml' can only be bound to {XML_NS}")));
                }
                Some(p) if uri.is_empty() => {
                    return Err(error(pos, ErrorKind::UndeclaringPrefix, format!(
                        "prefix {p:?} cannot be undeclared in Namespaces 1.0 (xmlns:{p}=\"\")")));
                }
                p if uri == XML_NS && p != Some("xml") => {
                    return Err(error(pos, ErrorKind::ReservedNamespaceUri, format!("{XML_NS} can only be bound to the prefix 'xml'")));
                }
                _ if uri == XMLNS_NS => {
                    return Err(error(pos, ErrorKind::ReservedNamespaceUri, format!("{XMLNS_NS} must not be declared")));
                }
                _ => {}
            }
            let uri = (!uri.is_empty()).then(|| uri.to_string());
            out.event(Event::StartNamespace {
                prefix: prefix.clone().map(Cow::Owned),
                uri: uri.clone().map(Cow::Owned),
            }, span, entity_raw.clone());
            self.bindings.entry(prefix.clone().unwrap_or_default()).or_default().push(uri.clone());
            self.scopes.last_mut().expect("pushed above").push((prefix, uri));
        }
        if self.scopes.last().is_some_and(|scope| !scope.is_empty()) {
            attributes.retain(|a| !is_decl(a));
        }

        // The element: prefixed names need a declared prefix; unprefixed
        // ones take the default namespace.
        let prefix = self.check_qname(&name, "element", pos)?;
        let namespace = match prefix {
            Some(p) => Some(self.lookup(Some(p))
                .ok_or_else(|| error(pos, ErrorKind::UnboundPrefix, format!("element prefix {p:?} is not declared")))?),
            None => self.lookup(None),
        }
        .map(|uri| Cow::Owned(uri.to_string()));

        // Attributes: unprefixed ones are in no namespace.
        let mut expanded_names: HashSet<(String, String)> = HashSet::new();
        for a in attributes.iter_mut() {
            if let Some(p) = self.check_qname(&a.name, "attribute", pos)? {
                let uri = self.lookup(Some(p))
                    .ok_or_else(|| error(pos, ErrorKind::UnboundPrefix, format!("attribute prefix {p:?} is not declared")))?;
                a.namespace = Some(Cow::Owned(uri.to_string()));
            }
            // §6.3 Attributes Unique: same local name and namespace name.
            // (Unprefixed attributes are in no namespace and were already
            // checked for duplicate names.)
            if let Some(ns) = &a.namespace {
                if !expanded_names.insert((ns.to_string(), a.local_name().to_string())) {
                    return Err(error(pos, ErrorKind::DuplicateAttribute, format!(
                        "attribute {:?} duplicates another attribute's local name and namespace", a.name)));
                }
            }
        }
        out.event(Event::StartElement { name, namespace, attributes }, span, entity_raw);
        Ok(())
    }
}
