//! XML 1.0 tokeniser.
//!
//! Stream-style: borrows the input, returns successive `Token`s. No
//! allocation per token (attributes vector is the only allocation, and it
//! lives in the token).
//!
//! Implements the lexical rules of W3C XML 1.0 (Fifth Edition) §2 and §3.
//! Each non-trivial scan function carries a spec citation.

mod dtd;

use crate::entities::Dtd;
use crate::chars::{decode_char_ref, first_invalid_char, is_name_char, is_name_start_char, is_xml_char, Edition};
use crate::error::{ErrorKind, Position, Result, XmlError};
use crate::lines::LineMap;
use crate::token::{Attr, Token, XmlDecl};

/// Low-level tokeniser: turns a document into [`Token`]s, checking lexical
/// rules (names, references, the syntax of each construct, §2.2
/// characters) but not document structure. Most callers want
/// [`crate::Parser`], which builds on it.
pub struct Lexer<'a> {
    src: &'a [u8],
    /// The same input as `src`, as text: tokens are sliced from it.
    text: &'a str,
    pos: Position,
    /// First character in the input that is not a §2.2 Char. Found with one
    /// up-front scan; reported as soon as a token reaches past it.
    first_invalid: Option<(usize, char)>,
    /// Which edition's Name rules apply (§2.3 vs. 4th ed. Appendix B).
    edition: Edition,
    /// Byte offset where the document proper starts: 0, or 3 after a UTF-8
    /// byte order mark. The XML declaration is only recognised here.
    doc_start: usize,
    /// Declarations recorded while tokenising the DOCTYPE (see `dtd.rs`).
    dtd: Dtd,
    /// Inside the DOCTYPE's internal subset (errors there are DTD syntax
    /// errors, as libexpat classifies them).
    in_subset: bool,
    /// Accept any version number libexpat accepts (see
    /// `Parser::with_libexpat_leniency`).
    any_version: bool,
    /// A `<?xml` declaration at the start is a text declaration (§4.3.1):
    /// the version is optional. For external entities.
    text_decl: bool,
    /// Report CDATA sections in pieces (`CDataStart`, `CDataText`,
    /// `CDataEnd`) instead of as one `CData` token.
    cdata_pieces: bool,
    /// Inside a CDATA section reported in pieces.
    in_cdata: bool,
    /// The text before `src` ended with `\r`, so a `\n` at its start
    /// completes that line end (incremental parsing).
    starts_after_cr: bool,
    /// Line and column for the public API, made when first needed: the
    /// lexer itself tracks byte offsets only (see [`crate::lines`]).
    lines: Option<LineMap<'a>>,
    /// An empty attribute list to fill for the next start tag (see
    /// `token::recycle`).
    spare_attrs: Vec<Attr<'a>>,
    /// Text here is character data, in which `]]>` is not allowed (§2.4);
    /// false outside the root element, where text is not character data
    /// (and is reported as such by the parser).
    in_content: bool,
}

/// Line and column for attributes' positions.
fn resolve_attrs(attributes: &mut [Attr<'_>], lines: &LineMap<'_>) {
    for a in attributes {
        a.pos = lines.at(a.pos.byte_offset);
        a.value_pos = lines.at(a.value_pos.byte_offset);
    }
}

/// ASCII characters allowed in a name after the first (the same in both
/// editions; see `is_name_char`).
const ASCII_NAME_CHAR: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0;
    while b < 128 {
        table[b] = matches!(b as u8, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':' | b'-' | b'.');
        b += 1;
    }
    table
};

/// A lexer's place in its text: see [`Lexer::checkpoint`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Checkpoint {
    pos: Position,
    first_invalid: Option<(usize, char)>,
    doc_start: usize,
}

impl<'a> Lexer<'a> {
    /// A lexer over a whole document. A leading byte order mark is skipped.
    pub fn new(src: &'a str) -> Self {
        // §4.3.3 / Appendix F: a leading byte order mark is not part of the
        // document's character data.
        let doc_start = if src.starts_with('\u{FEFF}') { '\u{FEFF}'.len_utf8() } else { 0 };
        Self {
            src: src.as_bytes(),
            text: src,
            pos: Position { byte_offset: doc_start, ..Position::start() },
            first_invalid: first_invalid_char(src),
            edition: Edition::default(),
            doc_start,
            dtd: Dtd::default(),
            in_subset: false,
            any_version: false,
            text_decl: false,
            cdata_pieces: false,
            in_cdata: false,
            starts_after_cr: false,
            lines: None,
            spare_attrs: Vec::new(),
            in_content: true,
        }
    }

    /// A lexer over an internal entity's replacement text, which is known
    /// to hold only characters §2.2 allows (it comes from the document and
    /// checked character references), so it isn't scanned. A U+FEFF at its
    /// start is a character (from `&#xFEFF;`), not a byte order mark, as in
    /// libexpat.
    pub(crate) fn new_checked(src: &'a str) -> Self {
        debug_assert!(first_invalid_char(src).is_none());
        let mut lexer = Self::continuing("");
        lexer.src = src.as_bytes();
        lexer.text = src;
        lexer.doc_start = 0;
        lexer
    }

    /// Where this lexer has got to, to carry on later with [`Lexer::resume`]
    /// over the same text.
    pub(crate) fn checkpoint(&self) -> Checkpoint {
        Checkpoint { pos: self.pos, first_invalid: self.first_invalid, doc_start: self.doc_start }
    }

    /// A lexer over `src` carrying on from `at`, taken from a lexer over
    /// the same text with the same options, other than `edition`, at their
    /// defaults. The text isn't scanned again.
    pub(crate) fn resume(src: &'a str, at: Checkpoint, edition: Edition) -> Self {
        let mut lexer = Self::continuing("");
        lexer.src = src.as_bytes();
        lexer.text = src;
        lexer.pos = at.pos;
        lexer.first_invalid = at.first_invalid;
        lexer.doc_start = at.doc_start;
        lexer.edition = edition;
        lexer
    }

    /// A lexer over text that continues a document already partly
    /// tokenised (incremental parsing): no byte order mark is skipped and
    /// no XML declaration is recognised. Positions are relative to `src`.
    pub(crate) fn continuing(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            text: src,
            pos: Position::start(),
            first_invalid: first_invalid_char(src),
            edition: Edition::default(),
            doc_start: usize::MAX,
            dtd: Dtd::default(),
            in_subset: false,
            any_version: false,
            text_decl: false,
            cdata_pieces: false,
            in_cdata: false,
            starts_after_cr: false,
            lines: None,
            spare_attrs: Vec::new(),
            in_content: true,
        }
    }

    /// A malformed-markup error at the current position, or, when the input
    /// has run out, an unclosed-token error: what's malformed may just be
    /// cut off.
    fn syntax_error(&self, reason: &str) -> XmlError {
        if self.is_eof() {
            XmlError::UnexpectedEof { pos: self.pos, context: "markup" }
        } else {
            XmlError::NotWellFormed { kind: ErrorKind::InvalidToken, pos: self.pos, reason: reason.into() }
        }
    }

    /// The position `n` bytes ahead, which must be ASCII and not line
    /// ends: for errors at the character that makes a construct invalid.
    fn ahead(&self, n: usize) -> Position {
        Position { byte_offset: self.pos.byte_offset + n, ..self.pos }
    }

    /// Current position: where the next token starts. Line and column are
    /// worked out from the byte offset, carrying on from the last position
    /// found.
    pub fn position(&mut self) -> Position {
        let at = self.pos.byte_offset;
        self.line_map().at(at)
    }

    /// Where the next token starts, as the lexer tracks it: only the byte
    /// offset is kept up to date.
    pub(crate) fn here(&self) -> Position {
        self.pos
    }

    /// `e`, raised by this lexer, with its line and column worked out.
    pub(crate) fn resolve(&mut self, e: XmlError) -> XmlError {
        e.resolve(self.line_map())
    }

    /// The line map for this lexer's text, made on first use.
    fn line_map(&mut self) -> &LineMap<'a> {
        let skip = if self.doc_start == usize::MAX { 0 } else { self.doc_start };
        let (text, after_cr) = (self.text, self.starts_after_cr);
        self.lines.get_or_insert_with(|| LineMap::new(text, Position::start(), after_cr, skip))
    }

    /// Continue after text that ended with `\r` (incremental parsing).
    pub(crate) fn after_cr_at_start(mut self, on: bool) -> Self {
        self.starts_after_cr = on;
        self
    }

    /// Continue inside a DOCTYPE's internal subset (incremental parsing).
    pub(crate) fn in_subset(mut self, on: bool) -> Self {
        self.in_subset = on;
        self
    }

    /// Take the declarations recorded by the most recent DOCTYPE token.
    pub(crate) fn take_dtd(&mut self) -> Dtd {
        std::mem::take(&mut self.dtd)
    }

    /// Skip a text declaration at the very start of an external parsed
    /// entity, if there is one. §4.3.1 [Production 77]:
    ///
    ///   TextDecl ::= '<?xml' VersionInfo? EncodingDecl S? '?>'
    ///
    /// Unlike the XML declaration, `version` is optional, `encoding` is
    /// required and `standalone` is not allowed.
    pub(crate) fn skip_text_decl(&mut self) -> Result<()> {
        let rest = &self.src[self.pos.byte_offset..];
        let is_decl = rest.starts_with(b"<?xml")
            && matches!(rest.get(5), Some(b' ' | b'\t' | b'\r' | b'\n'));
        if !is_decl {
            return Ok(());
        }
        let not_wf = |pos, reason: &str| XmlError::NotWellFormed { kind: ErrorKind::TextDecl, pos, reason: reason.into() };
        self.pos.byte_offset += 5;
        self.skip_whitespace();
        if self.try_keyword(b"version") {
            self.scan_eq()?;
            let pos = self.pos;
            let v = self.scan_attr_value()?;
            if !self.is_valid_version(v) {
                return Err(not_wf(pos, &format!("invalid XML version number {v:?}")));
            }
            if !self.skip_whitespace() {
                return Err(not_wf(self.pos, "whitespace required before encoding in text declaration"));
            }
        }
        if !self.try_keyword(b"encoding") {
            return Err(not_wf(self.pos, "text declaration requires an encoding declaration"));
        }
        self.scan_eq()?;
        let pos = self.pos;
        let name = self.scan_attr_value()?;
        if !is_valid_enc_name(name) {
            return Err(not_wf(pos, &format!("invalid encoding name {name:?}")));
        }
        self.skip_whitespace();
        if self.current() == Some(b'?') && self.peek(1) == Some(b'>') {
            self.bump(); self.bump();
            Ok(())
        } else {
            Err(not_wf(self.pos, "expected '?>' to close text declaration (standalone is not allowed here)"))
        }
    }

    /// Treat a `<?xml` declaration at the start as a text declaration
    /// (version optional), for external entities.
    pub(crate) fn with_text_decl(mut self, on: bool) -> Self {
        self.text_decl = on;
        self
    }

    /// Report CDATA sections in pieces, so the text of one cut off by the
    /// end of the input can be handled as far as it goes; `inside`: the
    /// input starts inside such a section (continuing a document).
    pub(crate) fn with_cdata_pieces(mut self, on: bool, inside: bool) -> Self {
        self.cdata_pieces = on;
        self.in_cdata = on && inside;
        self
    }

    /// Accept any version number made of `[A-Za-z0-9._-]` (even an empty
    /// one), as libexpat does, instead of the edition's rule.
    pub fn with_libexpat_leniency(mut self, on: bool) -> Self {
        self.any_version = on;
        self
    }

    /// Select the XML 1.0 edition whose Name rules apply. Default: Fifth.
    pub fn with_edition(mut self, edition: Edition) -> Self {
        self.edition = edition;
        self
    }

    /// Advance past one byte.
    fn bump(&mut self) {
        self.pos.byte_offset += 1;
    }

    /// Move to `end` (≥ the current offset, on a character boundary).
    fn advance_to(&mut self, end: usize) {
        self.pos.byte_offset = end;
    }

    /// Advance to the next byte before `limit` for which `stop` holds and
    /// return it, or advance to `limit` and return `None`, a byte at a time
    /// (for runs too short to gain from `skip_to_any3`). Only for ASCII stop
    /// bytes, so the new position is a character boundary.
    fn skip_until(&mut self, limit: usize, stop: impl Fn(u8) -> bool) -> Option<u8> {
        let from = self.pos.byte_offset;
        let limit = limit.min(self.src.len());
        match self.src[from..limit].iter().position(|&b| stop(b)) {
            Some(i) => {
                self.advance_to(from + i);
                Some(self.src[from + i])
            }
            None => {
                self.advance_to(limit);
                None
            }
        }
    }

    /// Advance to the next byte before `limit` that is one of `stops` and
    /// return it, or advance to `limit` and return `None`, eight bytes at a
    /// time. Only for ASCII stop bytes, so the new position is a character
    /// boundary.
    fn skip_to_any3(&mut self, limit: usize, stops: [u8; 3]) -> Option<u8> {
        let from = self.pos.byte_offset;
        let limit = limit.min(self.src.len());
        match crate::swar::find_any3(&self.src[from..limit], stops) {
            Some(i) => {
                self.advance_to(from + i);
                Some(self.src[from + i])
            }
            None => {
                self.advance_to(limit);
                None
            }
        }
    }

    /// Whether text from here on is character data (see `in_content`).
    pub(crate) fn set_in_content(&mut self, in_content: bool) {
        self.in_content = in_content;
    }

    /// Take back an attribute list for the next start tag to fill.
    pub(crate) fn give_attrs(&mut self, list: Vec<Attr<'_>>) {
        if list.capacity() > self.spare_attrs.capacity() {
            self.spare_attrs = crate::token::recycle(list);
        }
    }

    fn peek(&self, n: usize) -> Option<u8> {
        self.src.get(self.pos.byte_offset + n).copied()
    }

    fn is_eof(&self) -> bool {
        self.pos.byte_offset >= self.src.len()
    }

    fn current(&self) -> Option<u8> {
        self.peek(0)
    }

    /// Skip XML whitespace per §2.3 [Production 3]: S ::= (#x20 | #x9 | #xD | #xA)+
    /// Returns whether any was skipped, for productions where S is required.
    fn skip_whitespace(&mut self) -> bool {
        let start = self.pos.byte_offset;
        while let Some(c) = self.current() {
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                self.bump();
            } else {
                break;
            }
        }
        self.pos.byte_offset != start
    }

    /// Return the text from `start` to the current byte offset. Token
    /// boundaries are always character boundaries (the lexer stops only on
    /// ASCII delimiters or after whole characters); `str::get` checks that
    /// in constant time and can't panic.
    fn slice(&self, start: usize) -> &'a str {
        self.text.get(start..self.pos.byte_offset).unwrap_or("")
    }

    /// Decode the char at the current byte position. UTF-8 codepoints are
    /// 1–4 bytes; the lead byte gives the length. (Decoding a fixed 4-byte
    /// window instead fails whenever the window ends mid-codepoint, e.g.
    /// the `x>€` in `<x>€</x>`.)
    fn current_char(&self) -> Option<(char, usize)> {
        self.char_at(self.pos.byte_offset)
    }

    /// Decode the char starting at `offset` (see `current_char`).
    fn char_at(&self, offset: usize) -> Option<(char, usize)> {
        let b = *self.src.get(offset)?;
        if b.is_ascii() {
            return Some((b as char, 1));
        }
        let c = self.text.get(offset..)?.chars().next()?;
        Some((c, c.len_utf8()))
    }

    /// Advance past one Unicode codepoint by its UTF-8 byte length.
    fn bump_char(&mut self, byte_len: usize) {
        if byte_len == 1 {
            return self.bump();
        }
        self.pos.byte_offset += byte_len;
    }

    /// Scan a Name per §2.3 [Production 5]. Honours full Unicode
    /// NameStartChar / NameChar ranges.
    fn scan_name(&mut self) -> Result<&'a str> {
        let start = self.pos.byte_offset;
        match self.current_char() {
            Some((c, len)) if is_name_start_char(c, self.edition) => self.bump_char(len),
            Some((c, _))   => return Err(XmlError::NotWellFormed {
                kind: ErrorKind::InvalidToken,
                pos: self.pos,
                reason: format!("expected a name, found {c:?}"),
            }),
            None           => return Err(XmlError::UnexpectedEof { pos: self.pos, context: "Name" }),
        }
        // The rest in one pass: ASCII by table, anything else decoded.
        let mut end = self.pos.byte_offset;
        loop {
            match self.src.get(end) {
                Some(&b) if b.is_ascii() => {
                    if !ASCII_NAME_CHAR[usize::from(b)] {
                        break;
                    }
                    end += 1;
                }
                Some(_) => match self.char_at(end) {
                    Some((c, len)) if is_name_char(c, self.edition) => end += len,
                    _ => break,
                },
                None => break,
            }
        }
        self.pos.byte_offset = end;
        Ok(self.slice(start))
    }

    /// Scan an attribute value per §3.1 [Production 10]: AttValue ::= '"' ([^<&"] | Reference)* '"'
    /// (or single-quoted variant). References are syntax-checked (and
    /// character references validated) but not expanded; the *literal*
    /// slice between the quotes is returned.
    fn scan_attr_value(&mut self) -> Result<&'a str> {
        let quote = match self.current() {
            Some(q @ (b'"' | b'\'')) => q,
            Some(c) => return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                pos: self.pos,
                reason: format!("expected quote to start attribute value, got {:?}", c as char),
            }),
            None => return Err(XmlError::UnexpectedEof { pos: self.pos, context: "AttValue" }),
        };
        self.bump(); // consume opening quote
        let start = self.pos.byte_offset;
        loop {
            match self.skip_until(usize::MAX, |b| b == quote || b == b'<' || b == b'&') {
                Some(b'<') => return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                    pos: self.pos, reason: "'<' not allowed in attribute value".into(),
                }),
                // A literal '&' must begin a well-formed Reference.
                Some(b'&') => { self.scan_reference()?; }
                Some(_) => {
                    let s = self.slice(start);
                    self.bump(); // consume closing quote
                    return Ok(s);
                }
                None => return Err(XmlError::UnexpectedEof {
                    pos: self.pos, context: "AttValue",
                }),
            }
        }
    }

    /// Scan a `<!-- ... -->` comment per §2.5 [Production 15]. The leading
    /// `<!--` has been consumed by the caller. Returns the body (without the
    /// surrounding markers) and consumes the `-->`.
    fn scan_comment_body(&mut self) -> Result<&'a str> {
        let start = self.pos.byte_offset;
        loop {
            if self.skip_to_any3(usize::MAX, [b'-'; 3]).is_none() {
                return Err(XmlError::UnexpectedEof { pos: self.pos, context: "Comment" });
            }
            if self.peek(1) == Some(b'-') {
                let body = self.slice(start);
                // Per §2.5: "for compatibility, the string '--' MUST NOT occur
                // within comments." If we see -- followed by anything other
                // than > we error.
                if self.peek(2) != Some(b'>') {
                    // Reported at the character after `--`, as libexpat does.
                    return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                        pos: self.ahead(2),
                        reason: "'--' not allowed within a comment".into(),
                    });
                }
                self.bump(); self.bump(); self.bump(); // consume -->
                return Ok(body);
            }
            self.bump();
        }
    }

    /// Scan a `<![CDATA[...]]>` section per §2.7 [Production 18]. The leading
    /// `<![CDATA[` has been consumed.
    fn scan_cdata_body(&mut self) -> Result<&'a str> {
        let start = self.pos.byte_offset;
        loop {
            if self.skip_to_any3(usize::MAX, [b']'; 3]).is_none() {
                return Err(XmlError::UnexpectedEof { pos: self.pos, context: "CDATA" });
            }
            if self.peek(1) == Some(b']') && self.peek(2) == Some(b'>') {
                let body = self.slice(start);
                self.bump(); self.bump(); self.bump();
                return Ok(body);
            }
            self.bump();
        }
    }


    /// Inside a CDATA section reported in pieces: `]]>` closes it;
    /// otherwise its text up to the next `]]>`, an invalid character (so
    /// the text before it is handled first, as libexpat does), or the end
    /// of the input, which the caller may deliver in part.
    fn scan_cdata_piece(&mut self) -> Result<Option<Token<'a>>> {
        let rest = &self.src[self.pos.byte_offset..];
        if rest.starts_with(b"]]>") {
            self.bump(); self.bump(); self.bump();
            self.in_cdata = false;
            return Ok(Some(Token::CDataEnd));
        }
        if rest.is_empty() {
            return Err(XmlError::UnexpectedEof { pos: self.pos, context: "CDATA" });
        }
        let start = self.pos.byte_offset;
        let stop = match self.first_invalid {
            Some((offset, _)) if offset >= start => offset,
            _ => usize::MAX,
        };
        while self.skip_to_any3(stop, [b']'; 3]) == Some(b']') {
            if self.peek(1) == Some(b']') && self.peek(2) == Some(b'>') {
                break;
            }
            self.bump();
        }
        Ok(Some(Token::CDataText(self.slice(start))))
    }

    /// Scan a processing instruction body per §2.6 [Production 16]:
    /// `<?target ...?>`. The leading `<?` has been consumed; the target is
    /// scanned by the caller.
    fn scan_pi_body(&mut self) -> Result<&'a str> {
        // PI ::= '<?' PITarget (S (Char* - (Char* '?>' Char*)))? '?>'
        // so the target is followed by either '?>' or whitespace.
        let at_close = self.current() == Some(b'?') && self.peek(1) == Some(b'>');
        if !at_close && !self.skip_whitespace() {
            return Err(self.syntax_error("expected whitespace or '?>' after processing instruction target"));
        }
        let start = self.pos.byte_offset;
        loop {
            if self.skip_to_any3(usize::MAX, [b'?'; 3]).is_none() {
                return Err(XmlError::UnexpectedEof { pos: self.pos, context: "PI" });
            }
            if self.peek(1) == Some(b'>') {
                let body = self.slice(start);
                self.bump(); self.bump();
                return Ok(body);
            }
            self.bump();
        }
    }

    /// Top-level: produce the next token, or `Ok(None)` at end of input.
    /// The next token, or `None` at the end of the input. Positions in it
    /// and in errors have their line and column worked out (see
    /// [`position`](Self::position)).
    pub fn next_token(&mut self) -> Result<Option<Token<'a>>> {
        let tok = self.next_raw();
        let lines = self.line_map();
        match tok {
            Err(e) => Err(e.resolve(lines)),
            Ok(Some(Token::StartTag { name, mut attributes })) => {
                resolve_attrs(&mut attributes, lines);
                Ok(Some(Token::StartTag { name, attributes }))
            }
            Ok(Some(Token::EmptyTag { name, mut attributes })) => {
                resolve_attrs(&mut attributes, lines);
                Ok(Some(Token::EmptyTag { name, attributes }))
            }
            other => other,
        }
    }

    /// [`next_token`](Self::next_token) with positions as the lexer tracks
    /// them: byte offsets only.
    pub(crate) fn next_raw(&mut self) -> Result<Option<Token<'a>>> {
        // Per §2.2: every character in the document must match Char. A
        // text token stops just before an invalid character, so the text
        // before it is handled (and any earlier error reported) first.
        let invalid = |lexer: &Self, (offset, c): (usize, char)| {
            XmlError::InvalidChar { pos: Position { byte_offset: offset, ..lexer.pos }, char: c }
        };
        if let Some(bad @ (offset, _)) = self.first_invalid {
            if offset == self.pos.byte_offset {
                return Err(invalid(self, bad));
            }
        }
        let start = self.pos;
        let in_dtd = self.in_subset || self.src[start.byte_offset..].starts_with(b"<!DOCTYPE");
        let tok = self.scan_token().map_err(|e| match e {
            // Input ran out inside a construct: reported where the
            // construct starts, as libexpat does; in the DOCTYPE, where
            // libexpat's token there starts (see `dtd_token_boundary`).
            XmlError::UnexpectedEof { context, .. } if e.kind() == ErrorKind::UnclosedToken => {
                let pos = if in_dtd {
                    let rest = self.text.get(start.byte_offset..).unwrap_or("");
                    start.advance(&rest[..dtd_token_boundary(rest)])
                } else {
                    start
                };
                XmlError::UnexpectedEof { pos, context }
            }
            e => e,
        })?;
        if let Some(bad @ (offset, _)) = self.first_invalid {
            if offset < self.pos.byte_offset {
                return Err(invalid(self, bad));
            }
        }
        Ok(tok)
    }

    fn scan_token(&mut self) -> Result<Option<Token<'a>>> {
        if self.in_cdata {
            return self.scan_cdata_piece();
        }
        if self.is_eof() {
            return Ok(None);
        }
        if self.in_subset {
            return self.scan_subset_token().map(Some);
        }
        // After the prolog, characters between tags are Text. Inside the
        // prolog (before the root element), only whitespace is allowed.
        match self.current().unwrap() {
            b'<' => self.scan_open_construct().map(Some),
            b'&' => self.scan_reference().map(Some),
            _    => self.scan_text().map(Some),
        }
    }

    /// Dispatch on whatever follows a `<`.
    fn scan_open_construct(&mut self) -> Result<Token<'a>> {
        debug_assert_eq!(self.current(), Some(b'<'));
        let start = self.pos.byte_offset;
        match self.peek(1) {
            Some(b'/') => {
                self.bump(); self.bump(); // </
                let name = self.scan_name()?;
                self.skip_whitespace();
                if self.current() != Some(b'>') {
                    return Err(self.syntax_error("expected '>' to close end tag"));
                }
                self.bump();
                Ok(Token::EndTag(name))
            }
            Some(b'!') => {
                // Could be <!--, <![CDATA[, <!DOCTYPE
                if self.src[self.pos.byte_offset..].starts_with(b"<!--") {
                    self.pos.byte_offset += 4; // shortcut bump
                    Ok(Token::Comment(self.scan_comment_body()?))
                } else if self.src[self.pos.byte_offset..].starts_with(b"<![CDATA[") {
                    self.pos.byte_offset += 9;
                    if self.cdata_pieces {
                        self.in_cdata = true;
                        return Ok(Token::CDataStart);
                    }
                    Ok(Token::CData(self.scan_cdata_body()?))
                } else if self.src[self.pos.byte_offset..].starts_with(b"<!DOCTYPE") {
                    self.scan_doctype()
                } else {
                    // Reported where the input stops matching any of them.
                    let rest = &self.src[self.pos.byte_offset..];
                    let matched = [&b"<!--"[..], b"<![CDATA[", b"<!DOCTYPE"]
                        .iter()
                        .map(|k| k.iter().zip(rest).take_while(|(a, b)| a == b).count())
                        .max()
                        .unwrap_or(0);
                    Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                        pos: self.ahead(matched), reason: "unrecognised <! construct".into(),
                    })
                }
            }
            Some(b'?') => {
                self.bump(); self.bump(); // <?
                let target = self.scan_name()?;
                // §2.8: `<?xml` is the XML declaration, and only at the very
                // start of the document. §2.6: any other target matching
                // [Xx][Mm][Ll] is reserved.
                if target == "xml" && start == self.doc_start {
                    self.scan_xmldecl_after_target()
                } else if target.eq_ignore_ascii_case("xml") {
                    Err(XmlError::NotWellFormed {
                        kind: if target == "xml" { ErrorKind::MisplacedXmlPi } else { ErrorKind::InvalidToken },
                        // A misplaced declaration at its start, a reserved
                        // target after it (as libexpat reports them).
                        pos: if target == "xml" { Position { byte_offset: start, ..self.pos } } else { self.pos },
                        reason: if target == "xml" {
                            "XML declaration allowed only at the start of the document".into()
                        } else {
                            format!("processing instruction target {target:?} is reserved")
                        },
                    })
                } else {
                    let body = self.scan_pi_body()?;
                    Ok(Token::ProcessingInstruction { target, body })
                }
            }
            Some(_) => self.scan_start_or_empty(),
            None    => Err(XmlError::UnexpectedEof { pos: self.pos, context: "tag" }),
        }
    }

    fn scan_start_or_empty(&mut self) -> Result<Token<'a>> {
        debug_assert_eq!(self.current(), Some(b'<'));
        self.bump(); // <
        let name = self.scan_name()?;
        let mut attributes = std::mem::take(&mut self.spare_attrs);
        loop {
            // §3.1 [Production 40]: STag ::= '<' Name (S Attribute)* S? '>'
            let had_space = self.skip_whitespace();
            match self.current() {
                Some(b'>') => {
                    self.bump();
                    return Ok(Token::StartTag { name, attributes });
                }
                Some(b'/') => {
                    self.bump();
                    if self.current() != Some(b'>') {
                        return Err(self.syntax_error("expected '>' after '/'"));
                    }
                    self.bump();
                    return Ok(Token::EmptyTag { name, attributes });
                }
                Some(_) if self.current_char().is_some_and(|(c, _)| is_name_start_char(c, self.edition)) => {
                    if !had_space {
                        return Err(self.syntax_error("whitespace required before attribute"));
                    }
                    let attr_pos = self.pos;
                    let aname = self.scan_name()?;
                    self.skip_whitespace();
                    if self.current() != Some(b'=') {
                        return Err(self.syntax_error("expected '=' after attribute name"));
                    }
                    self.bump();
                    self.skip_whitespace();
                    let value_pos = self.ahead(1); // inside the quote
                    let value = self.scan_attr_value()?;
                    attributes.push(Attr { name: aname, value, pos: attr_pos, value_pos });
                }
                Some(c) => return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                    pos: self.pos,
                    reason: format!("unexpected {:?} in start tag", c as char),
                }),
                None => return Err(XmlError::UnexpectedEof {
                    pos: self.pos, context: "start tag",
                }),
            }
        }
    }

    /// XML declaration per §2.8 [Productions 23–26, 32, 80, 81]; the
    /// leading `<?xml` has been consumed.
    ///
    ///   XMLDecl      ::= '<?xml' VersionInfo EncodingDecl? SDDecl? S? '?>'
    ///   VersionInfo  ::= S 'version' Eq ("'" VersionNum "'" | '"' VersionNum '"')
    ///   EncodingDecl ::= S 'encoding' Eq ('"' EncName '"' | "'" EncName "'")
    ///   SDDecl       ::= S 'standalone' Eq (("'" ('yes' | 'no') "'") | ('"' ('yes' | 'no') '"'))
    ///
    /// The three pseudo-attributes are each preceded by required S and must
    /// appear in this order.
    /// The XML declaration after `<?xml`. Errors are classified as libexpat
    /// does: no `?>` ahead is an unclosed token, a character XML doesn't
    /// allow an invalid token, anything else wrong inside it a malformed
    /// declaration.
    fn scan_xmldecl_after_target(&mut self) -> Result<Token<'a>> {
        if !self.src[self.pos.byte_offset..].windows(2).any(|w| w == b"?>") {
            return Err(XmlError::UnexpectedEof { pos: self.pos, context: "XML declaration" });
        }
        self.scan_xmldecl_body().map_err(|e| match e {
            XmlError::NotWellFormed { pos, kind, reason } => {
                match self.char_at(pos.byte_offset) {
                    Some((c, _)) if !is_xml_char(c) => XmlError::InvalidChar { pos, char: c },
                    _ if self.text_decl && matches!(kind, ErrorKind::InvalidToken | ErrorKind::XmlDecl) => {
                        XmlError::NotWellFormed { pos, kind: ErrorKind::TextDecl, reason }
                    }
                    _ if kind == ErrorKind::InvalidToken => XmlError::NotWellFormed { pos, kind: ErrorKind::XmlDecl, reason },
                    _ => XmlError::NotWellFormed { pos, kind, reason },
                }
            }
            e => e,
        })
    }

    fn scan_xmldecl_body(&mut self) -> Result<Token<'a>> {
        let not_wf = |pos, reason: &str| XmlError::NotWellFormed { kind: ErrorKind::XmlDecl, pos, reason: reason.into() };

        let space = self.skip_whitespace();
        if !(space && self.try_keyword(b"version")) {
            if self.text_decl && space {
                // A text declaration may leave the version out.
                return self.scan_xmldecl_rest("", true);
            }
            return Err(not_wf(self.pos, "XML declaration must start with version"));
        }
        self.scan_eq()?;
        let version_pos = self.ahead(1); // inside the quote
        let version = self.scan_attr_value()?;
        if self.any_version {
            // libexpat's rule, reported at the first character outside it.
            if let Some(i) = version.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))) {
                return Err(not_wf(version_pos.advance(&version[..i]), &format!("invalid XML version number {version:?}")));
            }
        } else if !self.is_valid_version(version) {
            return Err(not_wf(version_pos, &format!("invalid XML version number {version:?}")));
        }
        let had_space = self.skip_whitespace();
        self.scan_xmldecl_rest(version, had_space)
    }

    /// The XML declaration after the version (`had_space`: whitespace
    /// precedes the current position).
    fn scan_xmldecl_rest(&mut self, version: &'a str, had_space: bool) -> Result<Token<'a>> {
        let not_wf = |pos, reason: &str| XmlError::NotWellFormed { kind: ErrorKind::XmlDecl, pos, reason: reason.into() };
        let mut had_space = had_space;
        let mut encoding = None;
        if had_space && self.try_keyword(b"encoding") {
            self.scan_eq()?;
            let enc_pos = self.ahead(1);
            let name = self.scan_attr_value()?;
            if !is_valid_enc_name(name) {
                return Err(not_wf(enc_pos, &format!("invalid encoding name {name:?}")));
            }
            encoding = Some(name);
            had_space = self.skip_whitespace();
        }

        let mut standalone = None;
        if had_space && self.try_keyword(b"standalone") {
            self.scan_eq()?;
            let sd_pos = self.ahead(1);
            standalone = Some(match self.scan_attr_value()? {
                "yes" => true,
                "no"  => false,
                other => return Err(not_wf(sd_pos, &format!("standalone must be 'yes' or 'no', got {other:?}"))),
            });
            self.skip_whitespace();
        }

        if self.current() == Some(b'?') && self.peek(1) == Some(b'>') {
            self.bump(); self.bump();
            return Ok(Token::XmlDecl(XmlDecl { version, encoding, standalone }));
        }
        if self.is_eof() {
            return Err(XmlError::UnexpectedEof { pos: self.pos, context: "XML declaration" });
        }
        Err(not_wf(self.pos, "unexpected content in XML declaration \
                              (expected version, encoding, standalone in that order, then '?>')"))
    }

    /// §2.3 [Production 25]: Eq ::= S? '=' S?
    fn scan_eq(&mut self) -> Result<()> {
        self.skip_whitespace();
        if self.current() != Some(b'=') {
            return Err(self.syntax_error("expected '='"));
        }
        self.bump();
        self.skip_whitespace();
        Ok(())
    }

    /// §2.8 [Production 26]: VersionNum. Fifth Edition: '1.' [0-9]+;
    /// Fourth Edition: exactly '1.0'.
    fn is_valid_version(&self, v: &str) -> bool {
        match self.edition {
            Edition::Fourth => v == "1.0",
            Edition::Fifth  => v.strip_prefix("1.")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
        }
    }

    fn try_keyword(&mut self, kw: &[u8]) -> bool {
        if self.src[self.pos.byte_offset..].starts_with(kw) {
            // Make sure it's not a prefix of a longer name
            let after = self.pos.byte_offset + kw.len();
            if !self.char_at(after).is_some_and(|(c, _)| is_name_char(c, self.edition)) {
                self.pos.byte_offset += kw.len();
                return true;
            }
        }
        false
    }

    /// Scan character data per §2.4 [Production 14] until the next `<` or `&`.
    fn scan_text(&mut self) -> Result<Token<'a>> {
        let start = self.pos.byte_offset;
        // Stop before an invalid character, so the text before it is
        // handled (and any earlier error reported) first.
        let stop = match self.first_invalid {
            Some((offset, _)) if offset >= start => offset,
            _ => usize::MAX,
        };
        if !self.in_content {
            self.skip_to_any3(stop, *b"<&&");
            return Ok(Token::Text(self.slice(start)));
        }
        while self.skip_to_any3(stop, *b"<&]") == Some(b']') {
            // Per §2.4: `]]>` MUST NOT occur in character data. Text before
            // it is returned first, so any earlier error is reported first.
            if self.peek(1) == Some(b']') && self.peek(2) == Some(b'>') {
                if self.pos.byte_offset > start {
                    break;
                }
                // Reported at the '>', as libexpat does.
                return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                    pos: self.ahead(2),
                    reason: "']]>' not allowed in character data".into(),
                });
            }
            self.bump();
        }
        Ok(Token::Text(self.slice(start)))
    }


    /// Reference per §4.1 [Productions 66–68]: `&name;` or `&#nnn;` / `&#xhh;`.
    fn scan_reference(&mut self) -> Result<Token<'a>> {
        debug_assert_eq!(self.current(), Some(b'&'));
        let ref_pos = self.pos;
        self.bump();
        if self.current() == Some(b'#') {
            self.bump();
            let body_start = self.pos.byte_offset;
            let hex = self.current() == Some(b'x');
            if hex {
                self.bump();
            }
            let digits_start = self.pos.byte_offset;
            // A malformed reference is reported at its first wrong
            // character, as libexpat does.
            loop {
                match self.current() {
                    Some(b';') if self.pos.byte_offset > digits_start => break,
                    Some(c) if (hex && c.is_ascii_hexdigit()) || (!hex && c.is_ascii_digit()) => self.bump(),
                    Some(c) => {
                        return Err(XmlError::NotWellFormed { kind: ErrorKind::InvalidToken,
                            pos: self.pos,
                            reason: format!("invalid character {:?} in numeric character reference", c as char),
                        });
                    }
                    None => return Err(self.syntax_error("expected ';' to close character reference")),
                }
            }
            let body = self.slice(body_start);
            // A reference to a character that isn't allowed is reported at
            // the reference.
            let c = decode_char_ref(body).map_err(|(kind, reason)| XmlError::NotWellFormed { kind, pos: ref_pos, reason })?;
            self.bump();
            Ok(Token::CharRef(c))
        } else {
            let name = self.scan_name()?;
            if self.current() != Some(b';') {
                return Err(self.syntax_error("expected ';' to close entity reference"));
            }
            self.bump();
            Ok(Token::EntityRef(name))
        }
    }
}

/// §4.3.3 [Production 81]: EncName ::= [A-Za-z] ([A-Za-z0-9._] | '-')*
fn is_valid_enc_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Where the last complete token of libexpat's DOCTYPE tokenisation ends in
/// `s`, which starts at a declaration (or the DOCTYPE) and is cut off by
/// the end of the input. Its tokens: a `<!` keyword, a name (or `#` and a
/// name), a quoted literal, `%name;`, a run of whitespace, a comment or
/// processing instruction, or a single character of punctuation; a token
/// that may continue past the end of `s` isn't complete, nor is a literal
/// until the character after it is seen.
pub(crate) fn dtd_token_boundary(s: &str) -> usize {
    let is_name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':') || !c.is_ascii();
    let mut boundary = 0;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let len = if rest.starts_with("<!--") {
            rest.find("-->").map(|i| i + 3)
        } else if rest.starts_with("<?") {
            rest.find("?>").map(|i| i + 2)
        } else if let Some(word) = rest.strip_prefix("<!") {
            word.find(|c: char| !c.is_ascii_alphabetic()).filter(|&i| i > 0).map(|i| 2 + i)
        } else if matches!(c, ' ' | '\t' | '\r' | '\n') {
            Some(rest.find(|c: char| !matches!(c, ' ' | '\t' | '\r' | '\n')).unwrap_or(rest.len()))
        } else if c == '"' || c == '\'' {
            // Complete once the character after it is seen.
            rest[1..].find(c).map(|i| i + 2).filter(|&len| len < rest.len())
        } else if c == '%' && rest[1..].starts_with(is_name) {
            rest.find(';').map(|i| i + 1)
        } else if c == '#' || is_name(c) {
            let first = c.len_utf8();
            rest[first..].find(|c: char| !is_name(c)).map(|i| i + first)
        } else if c == ')' {
            // May take a quantifier.
            rest[1..].chars().next().map(|q| if matches!(q, '?' | '*' | '+') { 2 } else { 1 })
        } else {
            Some(c.len_utf8())
        };
        let Some(len) = len else { break };
        boundary += len;
        rest = &rest[len..];
    }
    boundary
}

#[cfg(test)]
mod name_table_tests {
    #[test]
    fn ascii_name_table_matches_is_name_char() {
        for b in 0..128u8 {
            for edition in [crate::chars::Edition::Fourth, crate::chars::Edition::Fifth] {
                assert_eq!(super::ASCII_NAME_CHAR[usize::from(b)], crate::chars::is_name_char(b as char, edition), "{b}");
            }
        }
    }
}
