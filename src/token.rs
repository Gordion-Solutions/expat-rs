//! XML token model.
//!
//! Per the W3C XML 1.0 Recommendation §2 (Documents), the lexical structure
//! of an XML document consists of element start/end tags, character data,
//! comments, processing instructions, CDATA sections, the XML and doctype
//! declarations, and references (entity, character).
//!
//! Each `Token` variant corresponds to one production rule from the spec.
//! Spec section is cited on each variant.

use crate::error::Position;

/// A token recognised by the lexer. Each variant carries a borrowed slice
/// of the input — no string allocation on the hot path.
///
/// Lifetime `'a` is the lifetime of the input buffer.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token<'a> {
    /// XML declaration: `<?xml version="1.0" ...?>`. Per §2.8 [Production 23].
    XmlDecl(XmlDecl<'a>),

    /// `<!DOCTYPE name ...` up to its `[` (or, without an internal subset,
    /// its `>`). Per §2.8 [Production 28]. An internal subset follows as
    /// [`Token::SubsetDecl`] and [`Token::SubsetWhitespace`] tokens and
    /// ends with [`Token::DoctypeEnd`].
    Doctype {
        /// The root element name the DOCTYPE declares.
        name: &'a str,
        /// The external ID as written, trimmed (empty if there is none).
        body: &'a str,
        /// System identifier of the external subset, if any.
        system_id: Option<&'a str>,
        /// Public identifier of the external subset, if any.
        public_id: Option<&'a str>,
        /// Whether there is an internal subset (`[...]`).
        has_internal_subset: bool,
    },

    /// One item of the internal subset (§2.8 [Production 28b]): a markup
    /// declaration, processing instruction, comment or parameter-entity
    /// reference, as written. What it declares is recorded for the parser.
    SubsetDecl(&'a str),

    /// Whitespace between items of the internal subset (§2.8, DeclSep).
    SubsetWhitespace(&'a str),

    /// `]` S? `>`: the end of the internal subset, and of the DOCTYPE.
    DoctypeEnd,

    /// Element start tag: `<name attr="value" ...>`. Per §3.1 [Production 40].
    StartTag {
        /// Element name as written.
        name: &'a str,
        /// Attributes as written (values not yet normalised).
        attributes: Vec<Attr<'a>>,
    },

    /// Empty-element tag: `<name attr="value" .../>`. Per §3.1 [Production 44].
    EmptyTag {
        /// Element name as written.
        name: &'a str,
        /// Attributes as written (values not yet normalised).
        attributes: Vec<Attr<'a>>,
    },

    /// Element end tag: `</name>`. Per §3.1 [Production 42].
    EndTag(&'a str),

    /// Character data between tags. Per §2.4 [Production 14]. Whitespace-only
    /// text is preserved (the parser layer decides whether to surface it as
    /// significant whitespace).
    Text(&'a str),

    /// `<![CDATA[ ... ]]>`. Per §2.7 [Production 18].
    CData(&'a str),

    /// With CDATA in pieces (`Lexer::with_cdata_pieces`): the `<![CDATA[`
    /// that opens a section, ...
    CDataStart,
    /// ... text of the section (up to its `]]>`, an invalid character or
    /// the end of the input), ...
    CDataText(&'a str),
    /// ... and the `]]>` that closes it.
    CDataEnd,

    /// `<!-- ... -->`. Per §2.5 [Production 15].
    Comment(&'a str),

    /// `<?target body?>`. Per §2.6 [Production 16].
    ProcessingInstruction {
        /// The PI target.
        target: &'a str,
        /// Everything after the target and its following whitespace.
        body: &'a str,
    },

    /// `&name;` entity reference. Per §4.1 [Production 68].
    EntityRef(&'a str),

    /// `&#nnn;` or `&#xhhh;` character reference. Per §4.1 [Production 66].
    /// Returns the resolved Unicode scalar.
    CharRef(char),
}

/// A single attribute on an element. Per §3.1 [Production 41].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr<'a> {
    /// Attribute name as written.
    pub name: &'a str,
    /// Value between the quotes, as written: references are checked but
    /// not expanded, and whitespace is not normalised.
    pub value: &'a str,
    /// The opening position of the attribute name, for error reporting.
    pub pos: Position,
    /// The position of the value's first character (just inside the
    /// opening quote), for errors in the value.
    pub value_pos: Position,
}

/// XML declaration components per §2.8 [Production 23–25].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XmlDecl<'a> {
    /// The `version` value, e.g. `"1.0"`.
    pub version: &'a str,
    /// The `encoding` value, if given.
    pub encoding: Option<&'a str>,
    /// `standalone="yes"` (`Some(true)`) or `"no"` (`Some(false)`), if given.
    pub standalone: Option<bool>,
}

/// An attribute list emptied for reuse, for tokens of any lifetime: the
/// allocation is kept (an empty list holds nothing that borrows), so a
/// start tag's attributes need not allocate when the last tag's did.
pub(crate) fn recycle<'x, 'y>(mut list: Vec<Attr<'x>>) -> Vec<Attr<'y>> {
    list.clear();
    // Collected in place: the element types have the same layout.
    list.into_iter().map(|_| unreachable!("the list is empty")).collect()
}


#[cfg(test)]
mod tests {
    #[test]
    fn a_recycled_list_keeps_its_allocation() {
        const P: crate::Position = crate::Position { line: 1, column: 1, byte_offset: 0 };
        let text = String::from("a");
        let mut list: Vec<super::Attr<'_>> = Vec::with_capacity(16);
        list.push(super::Attr {
            name: &text, value: &text, pos: P, value_pos: P,
        });
        let at = list.as_ptr() as usize;
        let back: Vec<super::Attr<'static>> = super::recycle(list);
        assert_eq!((back.len(), back.capacity(), back.as_ptr() as usize), (0, 16, at));
    }
}
