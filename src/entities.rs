//! DTD entity declarations + safe expansion.
//!
//! The XML 1.0 spec [§4.2] permits internal general entity declarations of
//! the form:
//!
//!   <!ENTITY name "value">       — double-quoted
//!   <!ENTITY name 'value'>       — single-quoted
//!
//! and external ones (`<!ENTITY name SYSTEM "uri">`, optionally unparsed
//! with `NDATA`). Entity values may themselves reference other entities.
//! Naïve recursive expansion is the **billion laughs** vulnerability class:
//!
//!   <!ENTITY a "AAA">
//!   <!ENTITY b "&a;&a;&a;&a;&a;">     <!-- 5× a -->
//!   <!ENTITY c "&b;&b;&b;&b;&b;">     <!-- 5×b = 25×a -->
//!   ...                                <!-- exponential -->
//!
//! Mitigation is libexpat's: a recursion-depth cap (in `crate::expand`) and
//! a cap on the document's amplification factor ([`AmplificationLimits`]),
//! which bounds the bytes expanded across the whole document by the size of
//! the document. A per-reference byte cap is available but off by default.

use std::collections::HashMap;
use std::sync::Arc;
use crate::chars::decode_char_ref;
use crate::error::Position;

/// Limits on a single entity expansion: nesting depth, and optionally its
/// size. The document as a whole is bounded by [`AmplificationLimits`].
#[derive(Clone, Copy, Debug)]
pub struct ExpansionLimits {
    /// Maximum depth of nested entity references during a single expansion.
    pub max_depth: usize,
    /// Maximum number of bytes a single expansion may produce, summed
    /// across the references nested in it: one entity reference in content,
    /// or all those in one start tag's attributes. `usize::MAX` (the
    /// default) means no cap, as in libexpat; set one to bound the memory a
    /// single attribute value can take in a large document.
    pub max_expanded_bytes: usize,
}

impl Default for ExpansionLimits {
    fn default() -> Self {
        Self {
            max_depth: 20,
            max_expanded_bytes: usize::MAX,
        }
    }
}

/// libexpat's billion-laughs protection: once the document's own bytes plus
/// the bytes expanded from entities reach `activation_threshold`, the
/// ratio (document + expanded) / document may not exceed `maximum_factor`.
/// Applies alongside [`ExpansionLimits`]; defaults are libexpat's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AmplificationLimits {
    /// Total bytes (document + expanded) before the factor is checked.
    pub activation_threshold: u64,
    /// Maximum (document + expanded) / document. Values below 1.0 always
    /// trigger once active; NaN never does.
    pub maximum_factor: f32,
}

impl AmplificationLimits {
    /// The amplification factor, if `direct` bytes of document and
    /// `expanded` bytes from entities breach these limits.
    pub(crate) fn breached(&self, direct: u64, expanded: usize) -> Option<f64> {
        let direct = direct.max(1);
        let total = direct.saturating_add(expanded as u64);
        let factor = total as f64 / direct as f64;
        (total >= self.activation_threshold && factor > self.maximum_factor as f64).then_some(factor)
    }

    pub(crate) fn message(&self, factor: f64) -> String {
        format!("input amplification factor {factor:.2} exceeds the maximum of {} \
                 (from DTD and entities)", self.maximum_factor)
    }
}

impl Default for AmplificationLimits {
    fn default() -> Self {
        Self { activation_threshold: 8 * 1024 * 1024, maximum_factor: 100.0 }
    }
}

/// What a general entity was declared as (§4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntityDef {
    /// Internal entity. Holds the *replacement text*: the literal value with
    /// character references already expanded (§4.5) and general entity
    /// references left in place, to be expanded where the entity is used.
    Internal(Arc<str>),
    /// External entity (§4.2.2). Unparsed if declared with `NDATA`.
    External { system_id: String, public_id: Option<String>, unparsed: bool, notation: Option<String> },
}

/// One declaration from the internal subset that the parser acts on, in
/// document order. Order matters: §4.1 WFC Entity Declared requires an
/// entity to be declared before it is referenced in an attribute default.
#[derive(Clone, Debug)]
pub(crate) enum DtdDecl {
    Entity { name: String, parameter: bool, def: EntityDef },
    /// An element type declaration (§3.2).
    Element { name: String, model: crate::event::ContentModel },
    /// One attribute definition from an attribute-list declaration (§3.3).
    AttDef {
        element: String,
        name: String,
        /// The type as libexpat spells it (`CDATA`, `(a|b)`, ...).
        att_type: String,
        /// #REQUIRED or #FIXED.
        required: bool,
        /// Declared type is CDATA. Other types get extra whitespace
        /// normalisation (§3.3.3).
        cdata: bool,
        /// Default value as written between the quotes (plain or #FIXED);
        /// `None` for #REQUIRED and #IMPLIED.
        default: Option<String>,
        /// Where the default's literal starts, for errors in it.
        pos: Position,
    },
    /// A processing instruction in the internal subset (§2.6).
    Pi { target: String, body: String },
    /// A comment in the internal subset (§2.5).
    Comment(String),
    /// A notation declaration (§4.7).
    Notation { name: String, public_id: Option<String>, system_id: Option<String> },
    /// A parameter-entity reference between declarations (§2.8 DeclSep),
    /// by entity name. Parameter entities are not expanded yet, so per §5.1
    /// declarations after one are not processed.
    PeRef(String),
}

/// The parts of a DOCTYPE the parser needs after tokenising.
#[derive(Clone, Debug, Default)]
pub(crate) struct Dtd {
    pub decls: Vec<DtdDecl>,
    /// Start and end of the declaration each entry of `decls` came from.
    pub spans: Vec<(Position, Position)>,
    /// Whether the DOCTYPE names an external subset (SYSTEM / PUBLIC).
    pub external_subset: bool,
}

/// Declared general entities, by name.
#[derive(Clone, Default, Debug)]
pub(crate) struct EntityTable {
    entities: HashMap<String, EntityDef>,
}

impl EntityTable {
    pub(crate) fn new() -> Self { Self::default() }

    /// Declare an internal entity whose literal value is `value`.
    #[allow(dead_code)]
    pub(crate) fn declare(&mut self, name: String, value: String) {
        let text = expand_char_refs(&value);
        self.declare_def(name, EntityDef::Internal(text.into()));
    }

    /// Per §4.2, the first declaration of an entity is binding; later ones
    /// are ignored.
    pub(crate) fn declare_def(&mut self, name: String, def: EntityDef) {
        self.entities.entry(name).or_insert(def);
    }

    #[allow(dead_code)]
    pub(crate) fn is_declared(&self, name: &str) -> bool {
        self.entities.contains_key(name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&EntityDef> {
        self.entities.get(name)
    }

    /// The entity's name as stored, and its definition.
    pub(crate) fn get_named(&self, name: &str) -> Option<(&str, &EntityDef)> {
        self.entities.get_key_value(name).map(|(k, d)| (k.as_str(), d))
    }
}

/// A declared attribute, from `<!ATTLIST>` (§3.3).
#[derive(Clone, Debug)]
pub(crate) struct AttDecl {
    pub name: String,
    /// Declared type is CDATA (no extra whitespace normalisation).
    pub cdata: bool,
    /// Normalised default value (plain or #FIXED), or `None` for
    /// #REQUIRED / #IMPLIED.
    pub default: Option<String>,
}

/// Attribute declarations by element name.
#[derive(Clone, Default, Debug)]
pub(crate) struct AttlistTable {
    by_element: HashMap<String, ElementAtts>,
}

/// One element's declared attributes, in declaration order, with an index
/// by name so lookups stay constant-time however many are declared.
#[derive(Clone, Default, Debug)]
pub(crate) struct ElementAtts {
    pub decls: Vec<AttDecl>,
    index: HashMap<String, usize>,
}

impl ElementAtts {
    pub fn get(&self, name: &str) -> Option<&AttDecl> {
        // A few declarations are found faster by comparing names than by
        // hashing; many by the index, so a lookup is never linear in them.
        if self.decls.len() <= 8 {
            return self.decls.iter().find(|d| d.name == name);
        }
        self.index.get(name).map(|&i| &self.decls[i])
    }
}

impl AttlistTable {
    /// Per §3.3, the first definition of an attribute for an element is
    /// binding; later ones are ignored.
    pub fn declare(&mut self, element: String, decl: AttDecl) {
        let atts = self.by_element.entry(element).or_default();
        if !atts.index.contains_key(&decl.name) {
            atts.index.insert(decl.name.clone(), atts.decls.len());
            atts.decls.push(decl);
        }
    }

    pub fn get(&self, element: &str) -> Option<&ElementAtts> {
        self.by_element.get(element)
    }
}

/// Built-in entities defined by the XML spec (always available, no DTD needed).
/// Per §4.6 [Production 67].
pub fn builtin_entity(name: &str) -> Option<&'static str> {
    match name {
        "lt"   => Some("<"),
        "gt"   => Some(">"),
        "amp"  => Some("&"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        _      => None,
    }
}

/// Replacement text of an internal entity from its literal value (§4.5):
/// character references are replaced by the characters they name; general
/// entity references are kept as written. The lexer has already checked
/// every reference in `literal`, so malformed ones are copied through.
pub(crate) fn expand_char_refs(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    let mut rest = literal;
    while let Some(i) = rest.find("&#") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find(';').map(|end| (end, decode_char_ref(&after[..end]))) {
            Some((end, Ok(c))) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str("&#");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}
