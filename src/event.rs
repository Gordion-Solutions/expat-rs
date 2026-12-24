//! Parser events — the layer above tokens.
//!
//! Where `Token` is a lexical unit, `Event` is a semantic unit emitted by the
//! [`crate::parser::Parser`] after applying well-formedness rules. This is the
//! shape callers actually consume — equivalent to libexpat's
//! `XML_StartElementHandler` / `XML_EndElementHandler` callbacks.
//!
//! Text is borrowed from the input where it can be used as written, and
//! owned where the parser had to change it: line endings normalised
//! (§2.11), references replaced by what they stand for, attribute values
//! normalised (§3.3.3), or content brought in by an entity.

use std::borrow::Cow;
use std::sync::Arc;

use crate::error::Position;
use crate::external::EntityContext;
use crate::lines::LineMap;
use crate::token::XmlDecl;

/// Something the parser found in the document, in document order.
///
/// Strings are borrowed from the input where they can be used as written
/// and owned where the parser changed them; `'a` is the input's lifetime.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// `<?xml version="..." ...?>`. May appear at most once, as the first
    /// event in the stream. Per W3C XML 1.0 §2.8.
    XmlDecl(XmlDecl<'a>),

    /// `<!DOCTYPE name ...>`. May appear at most once, before the root
    /// element. Per §2.8 [Production 28].
    Doctype {
        /// The root element name the DOCTYPE declares.
        name: &'a str,
        /// The external ID as written, trimmed (empty if there is none). The
        /// internal subset's declarations follow as events of their own,
        /// then [`Event::EndDoctype`].
        body: &'a str,
        /// System identifier of the external subset, if any.
        system_id: Option<Cow<'a, str>>,
        /// Public identifier of the external subset, if any.
        public_id: Option<Cow<'a, str>>,
        /// Whether the DOCTYPE has an internal subset (`[...]`).
        has_internal_subset: bool,
    },

    /// Element start (or empty-element). Per §3.
    StartElement {
        /// The name as written (a QName when namespaces are on).
        name: Cow<'a, str>,
        /// Namespace name; set only when namespace processing is enabled
        /// and the element is in a namespace.
        namespace: Option<Cow<'a, str>>,
        /// Specified attributes, then defaults declared in the DTD.
        attributes: Vec<Attribute<'a>>,
    },

    /// Element end. For empty-element tags (`<x/>`), the parser emits both
    /// a `StartElement` and an `EndElement` so callers see a uniform stream.
    EndElement(Cow<'a, str>),

    /// Character data per §2.4, with line endings normalised and
    /// references replaced. May arrive in several consecutive pieces.
    Text(Cow<'a, str>),

    /// `<![CDATA[...]]>`. Surfaces separately from `Text` so callers that
    /// care about the original source representation can distinguish them.
    /// With [`crate::StreamParser::with_cdata_pieces`], one piece of a
    /// section's text, between [`Event::StartCData`] and
    /// [`Event::EndCData`].
    CData(Cow<'a, str>),

    /// The start of a CDATA section, with
    /// [`crate::StreamParser::with_cdata_pieces`]: its text follows as
    /// [`Event::CData`] pieces (none for an empty section), delivered as
    /// the input arrives, then [`Event::EndCData`].
    StartCData,

    /// The end of a CDATA section reported in pieces.
    EndCData,

    /// `<!-- ... -->`. Per §2.5.
    Comment(Cow<'a, str>),

    /// `<?target body?>`, excluding the XML declaration. Per §2.6.
    ProcessingInstruction {
        /// The PI target.
        target: Cow<'a, str>,
        /// Everything after the target and its following whitespace.
        body: Cow<'a, str>,
    },

    /// End of the DOCTYPE. Events for what the internal subset contained
    /// (processing instructions, comments, notation declarations) come
    /// between `Doctype` and this, in document order. Mirrors libexpat's
    /// end-doctype handler.
    EndDoctype,

    /// An element type declaration from the internal subset (§3.2), between
    /// `Doctype` and `EndDoctype`. Mirrors libexpat's element-declaration
    /// handler.
    ElementDecl {
        /// The element type declared.
        name: Cow<'a, str>,
        /// Its content model.
        model: ContentModel,
    },

    /// One attribute definition from an attribute-list declaration in the
    /// internal subset (§3.3), between `Doctype` and `EndDoctype`. Mirrors
    /// libexpat's attribute-list handler, which is called once per
    /// attribute.
    AttlistDecl {
        /// The element type the attribute belongs to.
        element: Cow<'a, str>,
        /// The attribute's name.
        attribute: Cow<'a, str>,
        /// The declared type as libexpat spells it: `CDATA`, `ID`, …,
        /// `NMTOKENS`, an enumeration `(a|b)` or `NOTATION(x|y)`.
        att_type: Cow<'a, str>,
        /// The default value (plain or #FIXED, normalised), if any.
        default: Option<Cow<'a, str>>,
        /// `true` for #REQUIRED and #FIXED.
        required: bool,
    },

    /// A general or parameter entity declaration from the internal subset
    /// (§4.2), between `Doctype` and `EndDoctype`. Mirrors libexpat's
    /// entity-declaration handler.
    EntityDecl {
        /// The entity's name.
        name: Cow<'a, str>,
        /// A parameter entity (`<!ENTITY % ...>`).
        parameter: bool,
        /// Replacement text of an internal entity; `None` for external.
        value: Option<Cow<'a, str>>,
        /// System identifier of an external entity.
        system_id: Option<Cow<'a, str>>,
        /// Public identifier of an external entity, if given.
        public_id: Option<Cow<'a, str>>,
        /// Notation name of an unparsed entity (`NDATA`).
        notation: Option<Cow<'a, str>>,
    },

    /// A notation declaration from the DTD (§4.7), between `Doctype` and
    /// `EndDoctype`. Mirrors libexpat's `XML_SetNotationDeclHandler`.
    NotationDecl {
        /// The notation's name.
        name: Cow<'a, str>,
        /// Public identifier, if given.
        public_id: Option<Cow<'a, str>>,
        /// System identifier, if given.
        system_id: Option<Cow<'a, str>>,
    },

    /// A namespace declaration coming into scope, just before the
    /// `StartElement` that carries it (namespace processing only).
    /// `prefix` is `None` for the default namespace; `uri` is `None` when
    /// `xmlns=""` undeclares it. Mirrors libexpat's
    /// `XML_SetStartNamespaceDeclHandler`.
    StartNamespace {
        /// The prefix declared, or `None` for the default namespace.
        prefix: Option<Cow<'a, str>>,
        /// The namespace name, or `None` when `xmlns=""` undeclares the
        /// default namespace.
        uri: Option<Cow<'a, str>>,
    },

    /// A namespace declaration going out of scope, just after the matching
    /// `EndElement` (namespace processing only).
    EndNamespace {
        /// The prefix going out of scope, or `None` for the default.
        prefix: Option<Cow<'a, str>>,
    },

    /// A parameter-entity reference between declarations in the internal
    /// subset (`%name;`), between `Doctype` and `EndDoctype`. Parameter
    /// entities are not read, so per §5.1 entity and attribute-list
    /// declarations after one are not processed. libexpat calls its
    /// not-standalone handler at such a reference.
    ParameterEntityRef(Cow<'a, str>),

    /// Whitespace outside the root element (before it or after it, outside
    /// markup, and between the internal subset's declarations), with line
    /// endings normalised (§2.11). Reported only with
    /// [`crate::StreamParser::with_outside_whitespace`]; libexpat passes it
    /// to its default handler.
    Whitespace(Cow<'a, str>),

    /// A markup declaration in the internal subset that no other event
    /// reports, as written: one not processed because it follows a
    /// parameter-entity reference that wasn't read (§5.1), or an
    /// attribute-list declaration that declares nothing. Reported only with
    /// [`crate::StreamParser::with_outside_whitespace`], so that the events'
    /// source text covers the whole document.
    OtherDecl(Cow<'a, str>),

    /// A reference in content to an external parsed entity, reported for
    /// the caller to read when
    /// [`crate::StreamParser::with_external_entity_refs`] is on (and no
    /// external loader is set). Parse the entity's content with
    /// `context.parser()`. Mirrors libexpat's external entity reference
    /// handler.
    ExternalEntityRef {
        /// The entity's name.
        name: Cow<'a, str>,
        /// Its system identifier.
        system_id: Cow<'a, str>,
        /// Its public identifier, if declared.
        public_id: Option<Cow<'a, str>>,
        /// What a parser for its content needs (see [`EntityContext`]).
        context: EntityContext,
    },

    /// A reference in content to an entity whose text was not read: an
    /// external entity with no loader installed, or an undeclared entity
    /// where that is only a validity error. Mirrors libexpat's
    /// `XML_SetSkippedEntityHandler`.
    SkippedEntity(Cow<'a, str>),
}

/// A content model from an element declaration (§3.2): a tree stored as a
/// flat list of nodes that refer to their children by index, like
/// libexpat's `XML_Content` array. Nothing about it is recursive, so a
/// hostile, deeply nested declaration can't exhaust the stack when the
/// model is built, cloned, compared, printed or dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentModel {
    /// All nodes of the tree.
    pub nodes: Vec<ContentNode>,
    /// Index of the root node in `nodes`.
    pub root: usize,
}

/// One node of a [`ContentModel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentNode {
    /// What this node is.
    pub kind: ContentKind,
    /// Its occurrence indicator.
    pub quant: Quantifier,
    /// The element name, for [`ContentKind::Name`] nodes.
    pub name: Option<String>,
    /// Indices (in [`ContentModel::nodes`]) of the children of a choice,
    /// sequence or mixed group, in order (names, for mixed).
    pub children: Vec<usize>,
}

impl ContentModel {
    /// The root node.
    pub fn root(&self) -> &ContentNode {
        &self.nodes[self.root]
    }

    /// The children of `node`, in order.
    pub fn children<'m>(&'m self, node: &'m ContentNode) -> impl Iterator<Item = &'m ContentNode> {
        node.children.iter().map(|&i| &self.nodes[i])
    }
}

/// The kind of a [`ContentModel`] node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    /// `EMPTY`.
    Empty,
    /// `ANY`.
    Any,
    /// `(#PCDATA)` or `(#PCDATA|a|b)*`.
    Mixed,
    /// An element name.
    Name,
    /// `(a|b)`.
    Choice,
    /// `(a,b)`, and a group of one, `(a)`.
    Seq,
}

/// An occurrence indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quantifier {
    /// Exactly once.
    None,
    /// `?`
    Opt,
    /// `*`
    Rep,
    /// `+`
    Plus,
}

/// Where an event came from in the (decoded) input, as byte offsets from
/// the start of the document: from `start` up to, not including, `end`.
/// Events produced by an entity reference carry the span of the reference;
/// events for internal-subset declarations, the span of their declaration.
/// For line and column, see [`Located::start_position`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Span {
    /// Byte offset of the event's first character.
    pub start: usize,
    /// Byte offset just after its last character.
    pub end: usize,
}

/// The positions of a token while it is handled, in the text being
/// tokenised; only their byte offsets are kept up to date (see
/// [`crate::lines`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TokenSpan {
    pub start: Position,
    pub end: Position,
}

impl TokenSpan {
    pub(crate) const START: TokenSpan = TokenSpan { start: Position::start(), end: Position::start() };
}

/// Finds line and column for byte offsets in the document while an event
/// is being handled: see [`Located::positions`].
#[derive(Clone, Copy)]
pub struct Positions<'a>(pub(crate) &'a LineMap<'a>);

impl Positions<'_> {
    /// Line and column at byte offset `offset` in the document: one in the
    /// text the parser holds while the event is handled (the event's span,
    /// or after it). Carries on from the last offset asked for, so asking in
    /// order costs one pass over the text in all.
    pub fn at(&self, offset: usize) -> Position {
        self.0.at_document(offset)
    }
}

impl std::fmt::Debug for Positions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Positions")
    }
}

/// Only a way to look positions up: events are equal whatever it is.
impl PartialEq for Positions<'_> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Positions<'_> {}

/// An event with its [`Span`] and the source text the span covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located<'a> {
    /// The event.
    pub event: Event<'a>,
    /// Where it came from.
    pub span: Span,
    /// The source text of `span`, exactly as written (after decoding to
    /// UTF-8; line endings not normalised).
    pub raw: &'a str,
    /// Where the span starts in the input as given to the parser, in bytes
    /// before decoding: the same as `span.start` for UTF-8 input, different
    /// for input in other encodings (libexpat's `XML_GetCurrentByteIndex`
    /// counts these bytes).
    pub input_start: usize,
    /// For an event from an internal entity's replacement text (or a loaded
    /// external entity's): the text in it the event came from, as `raw` is
    /// for the document; `span` and `raw` are then the reference's. `None`
    /// for events from the document itself.
    pub entity_raw: Option<Arc<str>>,
    pub(crate) lines: Positions<'a>,
}

impl<'a> Located<'a> {
    /// Line and column of the span's start. Worked out when asked, carrying
    /// on from the last position asked for: asking for every event's in
    /// order costs one pass over the document in all.
    pub fn start_position(&self) -> Position {
        self.lines.at(self.span.start)
    }

    /// Line and column just after the span's end (see
    /// [`start_position`](Self::start_position)).
    pub fn end_position(&self) -> Position {
        self.lines.at(self.span.end)
    }

    /// Line and column for other offsets within or after the span.
    pub fn positions(&self) -> Positions<'a> {
        self.lines
    }
}

/// [`Located::entity_raw`].
pub(crate) type EntityRaw = Option<Arc<str>>;

/// An attribute on a start tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute<'a> {
    /// The name as written (a QName when namespaces are on).
    pub name: Cow<'a, str>,
    /// Namespace name, when namespace processing is enabled and the
    /// attribute is prefixed. Unprefixed attributes are in no namespace.
    pub namespace: Option<Cow<'a, str>>,
    /// The normalised value (§3.3.3).
    pub value: Cow<'a, str>,
    /// `false` for a value supplied by an attribute-list default in the DTD.
    pub specified: bool,
}

impl Attribute<'_> {
    /// The part of the name after the prefix, if any.
    pub fn local_name(&self) -> &str {
        local_name(&self.name)
    }
}

/// The local part of a QName: everything after the first colon, or the
/// whole name if it has none.
pub fn local_name(qname: &str) -> &str {
    qname.split_once(':').map_or(qname, |(_, local)| local)
}

/// Normalise line endings per §2.11: `\r\n` and a lone `\r` become `\n`.
pub(crate) fn normalize_newlines(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
}
