//! Document type declaration: syntax of the DOCTYPE and its internal subset.
//!
//! Implements the well-formedness side of W3C XML 1.0 (Fifth Edition)
//! §2.8 and §3.2–§4.7: every markup declaration in the internal subset is
//! tokenised and checked against its production. Nothing here validates a
//! document against its DTD (that is a validity concern, not
//! well-formedness). The declarations the parser needs (entities,
//! attribute defaults, parameter-entity references) are recorded in
//! `Lexer::dtd`, in document order, for the parser to collect with
//! `take_dtd`.

use super::Lexer;
use crate::entities::{expand_char_refs, Dtd, DtdDecl, EntityDef};
use crate::event::{ContentKind, ContentModel, ContentNode, Quantifier};
use crate::error::{ErrorKind, Position, Result, XmlError};
use crate::event::normalize_newlines;
use crate::token::Token;

impl<'a> Lexer<'a> {
    /// §2.8 [Production 28]:
    ///
    ///   doctypedecl ::= '<!DOCTYPE' S Name (S ExternalID)? S?
    ///                   ('[' intSubset ']' S?)? '>'
    ///
    /// Up to the `[` that opens the internal subset, whose items are then
    /// tokens of their own (`scan_subset_token`), or the closing `>`.
    pub(super) fn scan_doctype(&mut self) -> Result<Token<'a>> {
        debug_assert!(self.src[self.pos.byte_offset..].starts_with(b"<!DOCTYPE"));
        self.advance_ascii(b"<!DOCTYPE".len());
        self.require_whitespace("after '<!DOCTYPE'")?;
        let name = self.scan_name()?;
        let body_start = self.pos.byte_offset;
        self.dtd = Dtd::default();

        let had_space = self.skip_whitespace();
        let (mut public_id, mut system_id) = (None, None);
        if self.at_keyword(b"SYSTEM") || self.at_keyword(b"PUBLIC") {
            if !had_space {
                return Err(self.not_wf("whitespace required before external ID"));
            }
            (public_id, system_id) = self.scan_external_id(false)?;
            self.dtd.external_subset = true;
            self.skip_whitespace();
        }
        let body = self.slice(body_start).trim();
        let has_internal_subset = self.current() == Some(b'[');
        if has_internal_subset {
            self.bump();
            self.in_subset = true;
        } else if self.current() == Some(b'>') {
            self.bump();
        } else {
            return Err(self.eof_or_not_wf("DOCTYPE", "expected '[' or '>' after the DOCTYPE's name or external ID"));
        }
        Ok(Token::Doctype { name, body, system_id, public_id, has_internal_subset })
    }

    /// The next token of the internal subset, §2.8 [Productions 28a, 28b]:
    ///
    ///   intSubset ::= (markupdecl | DeclSep)*
    ///   DeclSep   ::= PEReference | S
    ///   markupdecl ::= elementdecl | AttlistDecl | EntityDecl
    ///                | NotationDecl | PI | Comment
    ///
    /// then `]` S? `>`, which closes the DOCTYPE.
    pub(super) fn scan_subset_token(&mut self) -> Result<Token<'a>> {
        let start = self.pos;
        if self.skip_whitespace() {
            return Ok(Token::SubsetWhitespace(self.slice(start.byte_offset)));
        }
        if self.current() == Some(b']') {
            self.bump();
            self.skip_whitespace();
            if self.current() != Some(b'>') {
                return Err(self.eof_or_not_wf("DOCTYPE", "expected '>' to close DOCTYPE"));
            }
            self.bump();
            self.in_subset = false;
            return Ok(Token::DoctypeEnd);
        }
        self.dtd = Dtd::default();
        self.scan_subset_item()?;
        // Every declaration recorded gets the span of the item.
        while self.dtd.spans.len() < self.dtd.decls.len() {
            self.dtd.spans.push((start, self.pos));
        }
        Ok(Token::SubsetDecl(self.slice(start.byte_offset)))
    }

    /// One item of the internal subset (or nothing, at the closing ']').
    fn scan_subset_item(&mut self) -> Result<()> {
        {
            let rest = &self.src[self.pos.byte_offset..];
            if rest.is_empty() {
                return Err(XmlError::UnexpectedEof { pos: self.pos, context: "DOCTYPE internal subset" });
            } else if rest[0] == b']' {
                return Ok(());
            } else if rest[0] == b'%' {
                self.scan_pe_reference()?;
            } else if rest.starts_with(b"<?") {
                self.advance_ascii(2);
                let target = self.scan_name()?;
                // §2.6: targets matching [Xx][Mm][Ll] are reserved.
                if target.eq_ignore_ascii_case("xml") {
                    return Err(self.not_wf_as(ErrorKind::InvalidToken, "processing instruction target 'xml' is reserved"));
                }
                let body = self.scan_pi_body()?;
                self.dtd.decls.push(DtdDecl::Pi { target: target.to_string(), body: body.to_string() });
            } else if rest.starts_with(b"<!--") {
                self.advance_ascii(4);
                let body = self.scan_comment_body()?;
                self.dtd.decls.push(DtdDecl::Comment(body.to_string()));
            } else if rest.starts_with(b"<!ELEMENT") {
                self.advance_ascii(b"<!ELEMENT".len());
                self.scan_element_decl()?;
            } else if rest.starts_with(b"<!ATTLIST") {
                self.advance_ascii(b"<!ATTLIST".len());
                self.scan_attlist_decl()?;
            } else if rest.starts_with(b"<!ENTITY") {
                self.advance_ascii(b"<!ENTITY".len());
                self.scan_entity_decl()?;
            } else if rest.starts_with(b"<!NOTATION") {
                self.advance_ascii(b"<!NOTATION".len());
                self.scan_notation_decl()?;
            } else if rest.starts_with(b"<![") {
                // §3.4: conditional sections occur only in the external subset.
                return Err(self.not_wf("conditional section not allowed in the internal subset"));
            } else {
                return Err(self.not_wf("expected markup declaration, PI, comment, \
                                        parameter-entity reference or ']' in internal subset"));
            }
        }
        Ok(())
    }

    /// §4.1 [Production 69]: PEReference ::= '%' Name ';'
    fn scan_pe_reference(&mut self) -> Result<()> {
        self.bump(); // %
        let name = self.scan_name()?.to_string();
        self.expect_byte(b';', "expected ';' to close parameter-entity reference")?;
        self.dtd.decls.push(DtdDecl::PeRef(name));
        Ok(())
    }

    /// §3.2 [Production 45]:
    ///
    ///   elementdecl ::= '<!ELEMENT' S Name S contentspec S? '>'
    ///   contentspec ::= 'EMPTY' | 'ANY' | Mixed | children
    fn scan_element_decl(&mut self) -> Result<()> {
        self.require_whitespace("after '<!ELEMENT'")?;
        let name = self.scan_name()?;
        self.require_whitespace("after element name")?;
        let leaf = |kind| ContentModel {
            nodes: vec![ContentNode { kind, quant: Quantifier::None, name: None, children: Vec::new() }],
            root: 0,
        };
        let model = if self.try_keyword(b"EMPTY") {
            leaf(ContentKind::Empty)
        } else if self.try_keyword(b"ANY") {
            leaf(ContentKind::Any)
        } else {
            self.expect_byte(b'(', "expected EMPTY, ANY or '(' in element declaration")?;
            self.skip_whitespace();
            if self.try_literal(b"#PCDATA") {
                self.scan_mixed()?
            } else {
                self.scan_group_body()?
            }
        };
        self.skip_whitespace();
        self.expect_byte(b'>', "expected '>' to close element declaration")?;
        self.dtd.decls.push(DtdDecl::Element { name: name.to_string(), model });
        Ok(())
    }

    fn name_node(name: &str, quant: Quantifier) -> ContentNode {
        ContentNode { kind: ContentKind::Name, quant, name: Some(name.to_string()), children: Vec::new() }
    }

    /// Consume an occurrence indicator, if any.
    fn scan_occurrence(&mut self) -> Quantifier {
        let q = match self.current() {
            Some(b'?') => Quantifier::Opt,
            Some(b'*') => Quantifier::Rep,
            Some(b'+') => Quantifier::Plus,
            _ => return Quantifier::None,
        };
        self.bump();
        q
    }

    /// §3.2.2 [Production 51], after `'(' S? '#PCDATA'`:
    ///
    ///   Mixed ::= '(' S? '#PCDATA' (S? '|' S? Name)* S? ')*'
    ///           | '(' S? '#PCDATA' S? ')'
    fn scan_mixed(&mut self) -> Result<ContentModel> {
        let mut nodes = Vec::new();
        loop {
            self.skip_whitespace();
            match self.current() {
                Some(b')') => {
                    self.bump();
                    let quant = if self.current() == Some(b'*') {
                        self.bump();
                        Quantifier::Rep
                    } else if !nodes.is_empty() {
                        return Err(self.not_wf("mixed content with element names must end in ')*'"));
                    } else {
                        Quantifier::None
                    };
                    let children = (0..nodes.len()).collect();
                    nodes.push(ContentNode { kind: ContentKind::Mixed, quant, name: None, children });
                    return Ok(ContentModel { root: nodes.len() - 1, nodes });
                }
                Some(b'|') => {
                    self.bump();
                    self.skip_whitespace();
                    let name = self.scan_name()?;
                    nodes.push(Self::name_node(name, Quantifier::None));
                }
                _ => return Err(self.eof_or_not_wf("element declaration",
                                                   "expected '|' or ')' in mixed content")),
            }
        }
    }

    /// §3.2.1 [Productions 47–50], after the opening '(':
    ///
    ///   cp     ::= (Name | choice | seq) ('?' | '*' | '+')?
    ///   choice ::= '(' S? cp ( S? '|' S? cp )+ S? ')'
    ///   seq    ::= '(' S? cp ( S? ',' S? cp )* S? ')'
    ///
    /// Also consumes the outermost group's occurrence indicator. Nested
    /// groups are tracked on an explicit stack rather than by recursion, so
    /// arbitrarily deep nesting can't overflow the call stack.
    fn scan_group_body(&mut self) -> Result<ContentModel> {
        // All nodes so far, and one entry per open group: the separator it
        // uses, once seen, and the indices of the particles read so far.
        let mut nodes: Vec<ContentNode> = Vec::new();
        let mut groups: Vec<(Option<u8>, Vec<usize>)> = vec![(None, Vec::new())];
        loop {
            // A content particle: a nested group or a name.
            self.skip_whitespace();
            if self.current() == Some(b'(') {
                self.bump();
                groups.push((None, Vec::new()));
                continue;
            }
            let name = self.scan_name()?;
            let quant = self.scan_occurrence();
            nodes.push(Self::name_node(name, quant));
            groups.last_mut().expect("a group is open").1.push(nodes.len() - 1);
            // Then close groups, or a separator before the next particle.
            loop {
                self.skip_whitespace();
                match self.current() {
                    Some(b')') => {
                        self.bump();
                        let quant = self.scan_occurrence();
                        let (sep, children) = groups.pop().expect("a group is open");
                        let kind = if sep == Some(b'|') { ContentKind::Choice } else { ContentKind::Seq };
                        nodes.push(ContentNode { kind, quant, name: None, children });
                        let index = nodes.len() - 1;
                        match groups.last_mut() {
                            Some((_, parent)) => parent.push(index),
                            None => return Ok(ContentModel { nodes, root: index }),
                        }
                    }
                    Some(c @ (b'|' | b',')) => {
                        let sep = &mut groups.last_mut().expect("a group is open").0;
                        if sep.is_some_and(|s| s != c) {
                            return Err(self.not_wf("cannot mix '|' and ',' in one content-model group"));
                        }
                        *sep = Some(c);
                        self.bump();
                        break;
                    }
                    _ => return Err(self.eof_or_not_wf("element declaration",
                                                       "expected '|', ',' or ')' in content model")),
                }
            }
        }
    }

    /// §3.3 [Productions 52, 53]:
    ///
    ///   AttlistDecl ::= '<!ATTLIST' S Name AttDef* S? '>'
    ///   AttDef      ::= S Name S AttType S DefaultDecl
    fn scan_attlist_decl(&mut self) -> Result<()> {
        self.require_whitespace("after '<!ATTLIST'")?;
        let element = self.scan_name()?;
        loop {
            let had_space = self.skip_whitespace();
            if self.current() == Some(b'>') {
                self.bump();
                return Ok(());
            }
            if !had_space {
                return Err(self.eof_or_not_wf("attribute-list declaration",
                                              "whitespace required before attribute definition"));
            }
            let name = self.scan_name()?;
            self.require_whitespace("after attribute name")?;
            let type_start = self.pos.byte_offset;
            let cdata = self.scan_att_type()?;
            let att_type = libexpat_att_type(self.slice(type_start));
            self.require_whitespace("after attribute type")?;
            let required = self.at_literal(b"#REQUIRED") || self.at_literal(b"#FIXED");
            // Errors in the default are reported at its literal, as
            // libexpat reports them.
            let (default, pos) = match self.scan_default_decl()? {
                Some((value, at)) => (Some(value.to_string()), at),
                None => (None, self.pos),
            };
            self.dtd.decls.push(DtdDecl::AttDef {
                element: element.to_string(), name: name.to_string(), att_type, required, cdata, default, pos,
            });
        }
    }

    /// §3.3.1 [Productions 54–59]:
    ///
    ///   AttType        ::= StringType | TokenizedType | EnumeratedType
    ///   StringType     ::= 'CDATA'
    ///   TokenizedType  ::= 'ID' | 'IDREF' | 'IDREFS' | 'ENTITY' | 'ENTITIES'
    ///                    | 'NMTOKEN' | 'NMTOKENS'
    ///   NotationType   ::= 'NOTATION' S '(' S? Name (S? '|' S? Name)* S? ')'
    ///   Enumeration    ::= '(' S? Nmtoken (S? '|' S? Nmtoken)* S? ')'
    ///
    /// Returns whether the type is CDATA.
    fn scan_att_type(&mut self) -> Result<bool> {
        const TOKENIZED: [&[u8]; 7] = [
            b"ID", b"IDREF", b"IDREFS", b"ENTITY", b"ENTITIES", b"NMTOKEN", b"NMTOKENS",
        ];
        if self.try_keyword(b"CDATA") {
            return Ok(true);
        }
        if TOKENIZED.iter().any(|t| self.try_keyword(t)) {
            return Ok(false);
        }
        let notation = self.try_keyword(b"NOTATION");
        if notation {
            self.require_whitespace("after NOTATION")?;
        }
        self.expect_byte(b'(', "expected attribute type")?;
        loop {
            self.skip_whitespace();
            if notation { self.scan_name()?; } else { self.scan_nmtoken()?; }
            self.skip_whitespace();
            match self.current() {
                Some(b'|') => self.bump(),
                Some(b')') => { self.bump(); return Ok(false); }
                _ => return Err(self.eof_or_not_wf("attribute-list declaration",
                                                   "expected '|' or ')' in enumerated type")),
            }
        }
    }

    /// §2.3 [Production 7]: Nmtoken ::= (NameChar)+
    fn scan_nmtoken(&mut self) -> Result<()> {
        let start = self.pos.byte_offset;
        while let Some((c, len)) = self.current_char() {
            if crate::chars::is_name_char(c, self.edition) { self.bump_char(len); } else { break; }
        }
        if self.pos.byte_offset == start {
            return Err(self.eof_or_not_wf("attribute-list declaration", "expected name token"));
        }
        Ok(())
    }

    /// §3.3.2 [Production 60]:
    ///
    ///   DefaultDecl ::= '#REQUIRED' | '#IMPLIED' | (('#FIXED' S)? AttValue)
    ///
    /// Returns the default value as written, or `None` for #REQUIRED and
    /// #IMPLIED.
    /// The default value, as written, and where its literal starts.
    fn scan_default_decl(&mut self) -> Result<Option<(&'a str, Position)>> {
        if self.try_literal(b"#REQUIRED") || self.try_literal(b"#IMPLIED") {
            return Ok(None);
        }
        if self.try_literal(b"#FIXED") {
            self.require_whitespace("after #FIXED")?;
        }
        let at = self.pos;
        self.scan_attr_value().map(|value| Some((value, at)))
    }

    /// §4.2 [Productions 70–74, 76]:
    ///
    ///   GEDecl    ::= '<!ENTITY' S Name S EntityDef S? '>'
    ///   PEDecl    ::= '<!ENTITY' S '%' S Name S PEDef S? '>'
    ///   EntityDef ::= EntityValue | (ExternalID NDataDecl?)
    ///   PEDef     ::= EntityValue | ExternalID
    ///   NDataDecl ::= S 'NDATA' S Name
    fn scan_entity_decl(&mut self) -> Result<()> {
        self.require_whitespace("after '<!ENTITY'")?;
        let parameter = self.current() == Some(b'%');
        if parameter {
            self.bump();
            self.require_whitespace("after '%' in parameter-entity declaration")?;
        }
        let name = self.scan_name()?;
        self.require_whitespace("after entity name")?;
        let def = if matches!(self.current(), Some(b'"' | b'\'')) {
            // §2.11 line-end normalisation happens before character
            // references are expanded, so a CR from &#13; survives.
            EntityDef::Internal(expand_char_refs(&normalize_newlines(self.scan_entity_value()?)).into())
        } else {
            let (public_id, system_id) = self.scan_external_id(false)?;
            let mut unparsed = false;
            let mut notation = None;
            let had_space = self.skip_whitespace();
            if self.at_keyword(b"NDATA") {
                if parameter {
                    return Err(self.not_wf("NDATA not allowed on a parameter entity"));
                }
                if !had_space {
                    return Err(self.not_wf("whitespace required before NDATA"));
                }
                self.advance_ascii(b"NDATA".len());
                self.require_whitespace("after NDATA")?;
                notation = Some(self.scan_name()?.to_string());
                unparsed = true;
            }
            EntityDef::External {
                system_id: system_id.unwrap_or_default().to_string(),
                public_id: public_id.map(str::to_string),
                unparsed,
                notation,
            }
        };
        self.skip_whitespace();
        self.expect_byte(b'>', "expected '>' to close entity declaration")?;
        self.dtd.decls.push(DtdDecl::Entity { name: name.to_string(), parameter, def });
        Ok(())
    }

    /// §2.3 [Production 9]:
    ///
    ///   EntityValue ::= '"' ([^%&"] | PEReference | Reference)* '"'
    ///                |  "'" ([^%&'] | PEReference | Reference)* "'"
    ///
    /// In the internal subset, §2.8 WFC "PEs in Internal Subset" forbids
    /// parameter-entity references inside markup declarations, so '%' is
    /// always an error here. Returns the literal value between the quotes.
    fn scan_entity_value(&mut self) -> Result<&'a str> {
        let quote = self.current().unwrap();
        self.bump();
        let start = self.pos.byte_offset;
        loop {
            match self.current() {
                None => return Err(XmlError::UnexpectedEof { pos: self.pos, context: "entity value" }),
                Some(c) if c == quote => {
                    let value = self.slice(start);
                    self.bump();
                    return Ok(value);
                }
                Some(b'%') => return Err(self.not_wf_as(ErrorKind::ParamEntityRef,
                    "parameter-entity reference not allowed within a declaration in the internal subset")),
                Some(b'&') => self.check_reference_syntax()?,
                Some(_) => self.bump(),
            }
        }
    }

    /// §4.1 [Productions 66–68]: `&Name;` or a valid character reference.
    /// Consumes the reference; expansion is not this function's job.
    fn check_reference_syntax(&mut self) -> Result<()> {
        self.scan_reference().map(|_| ())
    }

    /// §4.7 [Production 82]:
    ///
    ///   NotationDecl ::= '<!NOTATION' S Name S (ExternalID | PublicID) S? '>'
    fn scan_notation_decl(&mut self) -> Result<()> {
        self.require_whitespace("after '<!NOTATION'")?;
        let name = self.scan_name()?;
        self.require_whitespace("after notation name")?;
        let (public_id, system_id) = self.scan_external_id(true)?;
        self.skip_whitespace();
        self.expect_byte(b'>', "expected '>' to close notation declaration")?;
        self.dtd.decls.push(DtdDecl::Notation {
            name: name.to_string(),
            public_id: public_id.map(str::to_string),
            system_id: system_id.map(str::to_string),
        });
        Ok(())
    }

    /// §4.2.2 [Productions 75, 83]:
    ///
    ///   ExternalID ::= 'SYSTEM' S SystemLiteral
    ///                | 'PUBLIC' S PubidLiteral S SystemLiteral
    ///   PublicID   ::= 'PUBLIC' S PubidLiteral
    ///
    /// With `public_id_ok` (notation declarations), the system literal after
    /// a public ID is optional. Returns `(public ID, system ID)`.
    fn scan_external_id(&mut self, public_id_ok: bool) -> Result<(Option<&'a str>, Option<&'a str>)> {
        if self.try_keyword(b"SYSTEM") {
            self.require_whitespace("after SYSTEM")?;
            return Ok((None, Some(self.scan_system_literal()?)));
        }
        if !self.try_keyword(b"PUBLIC") {
            return Err(self.eof_or_not_wf("declaration", "expected SYSTEM or PUBLIC"));
        }
        self.require_whitespace("after PUBLIC")?;
        let public_id = self.scan_pubid_literal()?;
        let had_space = self.skip_whitespace();
        if matches!(self.current(), Some(b'"' | b'\'')) {
            if !had_space {
                return Err(self.not_wf("whitespace required between public and system literals"));
            }
            Ok((Some(public_id), Some(self.scan_system_literal()?)))
        } else if public_id_ok {
            Ok((Some(public_id), None))
        } else {
            Err(self.eof_or_not_wf("declaration", "expected system literal after public ID"))
        }
    }

    /// §2.3 [Production 11]: SystemLiteral ::= ('"' [^"]* '"') | ("'" [^']* "'")
    fn scan_system_literal(&mut self) -> Result<&'a str> {
        self.scan_quoted(|_| true, "system literal")
    }

    /// §2.3 [Productions 12, 13]:
    ///
    ///   PubidLiteral ::= '"' PubidChar* '"' | "'" (PubidChar - "'")* "'"
    ///   PubidChar    ::= #x20 | #xD | #xA | [a-zA-Z0-9] | [-'()+,./:=?;!*#@$_%]
    fn scan_pubid_literal(&mut self) -> Result<&'a str> {
        self.scan_quoted(|b| b.is_ascii_alphanumeric() || b" \r\n-'()+,./:=?;!*#@$_%".contains(&b),
                         "public ID literal")
    }

    /// Scan a quoted literal whose bytes satisfy `allowed`; returns the text
    /// between the quotes.
    fn scan_quoted(&mut self, allowed: impl Fn(u8) -> bool, context: &'static str) -> Result<&'a str> {
        let quote = match self.current() {
            Some(q @ (b'"' | b'\'')) => q,
            _ => return Err(self.eof_or_not_wf(context, "expected quoted literal")),
        };
        self.bump();
        let start = self.pos.byte_offset;
        loop {
            match self.current() {
                None => return Err(XmlError::UnexpectedEof { pos: self.pos, context }),
                Some(c) if c == quote => {
                    let value = self.slice(start);
                    self.bump();
                    return Ok(value);
                }
                Some(c) if !allowed(c) => return Err(self.not_wf_as(
                    if context == "public ID literal" { ErrorKind::PublicId } else { ErrorKind::InvalidToken },
                    &format!("character {:?} not allowed in {context}", c as char))),
                Some(_) => self.bump(),
            }
        }
    }

    // ─── small helpers ───────────────────────────────────────────────────

    /// Malformed DOCTYPE: a syntax error inside the internal subset, an
    /// invalid token in the DOCTYPE header (as libexpat classifies them).
    fn not_wf(&self, reason: &str) -> XmlError {
        let kind = if self.in_subset { ErrorKind::Syntax } else { ErrorKind::InvalidToken };
        self.not_wf_as(kind, reason)
    }

    fn not_wf_as(&self, kind: ErrorKind, reason: &str) -> XmlError {
        XmlError::NotWellFormed { pos: self.pos, kind, reason: reason.into() }
    }

    /// `UnexpectedEof` at end of input, otherwise `NotWellFormed`. Running
    /// out of input inside the internal subset leaves it unclosed.
    fn eof_or_not_wf(&self, context: &'static str, reason: &str) -> XmlError {
        if self.is_eof() {
            let context = if self.in_subset { "DOCTYPE internal subset" } else { context };
            XmlError::UnexpectedEof { pos: self.pos, context }
        } else {
            self.not_wf(reason)
        }
    }

    fn require_whitespace(&mut self, context: &str) -> Result<()> {
        if self.skip_whitespace() {
            Ok(())
        } else {
            Err(self.eof_or_not_wf("DOCTYPE", &format!("whitespace required {context}")))
        }
    }

    fn expect_byte(&mut self, b: u8, reason: &str) -> Result<()> {
        if self.current() == Some(b) {
            self.bump();
            Ok(())
        } else {
            Err(self.eof_or_not_wf("DOCTYPE", reason))
        }
    }

    /// Advance past `n` ASCII bytes already matched by the caller.
    fn advance_ascii(&mut self, n: usize) {
        self.pos.byte_offset += n;
    }

    /// Whether a keyword (not a prefix of a longer name) starts here.
    fn at_keyword(&self, kw: &[u8]) -> bool {
        self.src[self.pos.byte_offset..].starts_with(kw)
            && !self.char_at(self.pos.byte_offset + kw.len())
                .is_some_and(|(c, _)| crate::chars::is_name_char(c, self.edition))
    }

    /// Whether an exact literal such as `#FIXED` starts here.
    fn at_literal(&self, lit: &[u8]) -> bool {
        self.src[self.pos.byte_offset..].starts_with(lit)
    }

    /// Consume an exact literal such as `#PCDATA` if it starts here.
    fn try_literal(&mut self, lit: &[u8]) -> bool {
        if self.src[self.pos.byte_offset..].starts_with(lit) {
            self.advance_ascii(lit.len());
            true
        } else {
            false
        }
    }
}

/// An attribute type as libexpat reports it: keywords as written,
/// enumerations without whitespace, e.g. `(a|b)` and `NOTATION(x|y)`.
fn libexpat_att_type(written: &str) -> String {
    written.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect()
}
