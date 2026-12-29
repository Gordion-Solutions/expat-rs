//! Character encoding detection and decoding (W3C XML 1.0 §4.3.3 and
//! Appendix F).
//!
//! The parser works on `&str`; [`decode`] turns the raw bytes of a document
//! or external entity into one. Supported: UTF-8 (with or without a byte
//! order mark), UTF-16 (little- or big-endian, with a byte order mark, or
//! detected from a leading `<?`), US-ASCII and ISO-8859-1. Any other
//! declared encoding is an [`XmlError::Encoding`] error.

use std::borrow::Cow;
use std::fmt;

use crate::error::{ErrorKind, Position, Result, XmlError};

fn error(kind: ErrorKind, reason: String) -> XmlError {
    XmlError::Encoding { pos: Position::start(), kind, reason }
}

fn error_at(pos: Position, kind: ErrorKind, reason: String) -> XmlError {
    XmlError::Encoding { pos, kind, reason }
}

/// The position just after decoded `prefix` of the document (a leading
/// byte order mark takes no column, as in the lexer).
fn position_after(prefix: &str) -> Position {
    let body = prefix.strip_prefix('\u{FEFF}').unwrap_or(prefix);
    Position { byte_offset: prefix.len(), ..Position::start().advance(body) }
}

/// Where the encoding name declared in `text` starts (for errors about it,
/// reported there as libexpat does), and the name.
fn declared_encoding_at(text: &str) -> Option<(Position, &str)> {
    let name = declared_encoding(text)?;
    // `name` is a slice of `text`, so its offset is the pointer difference.
    let offset = name.as_ptr() as usize - text.as_ptr() as usize;
    Some((position_after(&text[..offset]), name))
}

/// Decode an XML document or external parsed entity to text.
///
/// The encoding comes from the byte order mark, or failing that from the
/// first bytes (Appendix F) and the encoding declaration. A declaration
/// that contradicts the bytes is a fatal error (§4.3.3). A UTF-8 or UTF-16
/// byte order mark is kept as a leading U+FEFF, which the lexer skips.
pub fn decode(bytes: &[u8]) -> Result<Cow<'_, str>> {
    match bytes {
        [0xFE, 0xFF, ..] => decode_utf16(bytes, true),
        [0xFF, 0xFE, ..] => decode_utf16(bytes, false),
        // No byte order mark: as libexpat does, a zero first byte means
        // big-endian UTF-16 and a zero second byte little-endian (this
        // covers '<?' in UTF-16, Appendix F).
        [0x00, ..] => decode_utf16(bytes, true),
        [_, 0x00, ..] => decode_utf16(bytes, false),
        _ => decode_8bit(bytes),
    }
}

/// The code unit reader for big-endian (`be`) or little-endian UTF-16.
fn utf16_unit(be: bool) -> fn([u8; 2]) -> u16 {
    if be { u16::from_be_bytes } else { u16::from_le_bytes }
}

/// UTF-16 code units (`bytes`, an even number of them) as UTF-8, up to the
/// first unpaired surrogate, if any, and its error. Four units at a time
/// while they are ASCII.
fn utf16_to_utf8(bytes: &[u8], be: bool, unit: fn([u8; 2]) -> u16) -> (Vec<u8>, Option<std::char::DecodeUtf16Error>) {
    // Each unit's high byte and the top bit of its low byte, in a word of
    // four units read little-endian: zero for four ASCII units.
    let not_ascii: u64 = if be { 0x80FF_80FF_80FF_80FF } else { 0xFF80_FF80_FF80_FF80 };
    // A unit takes at most three bytes of UTF-8 (a pair, two units, four).
    let mut out = vec![0; bytes.len() / 2 * 3];
    let (mut i, mut o) = (0, 0);
    let mut bad = None;
    while i < bytes.len() {
        if i + 8 <= bytes.len() {
            let word = u64::from_le_bytes(bytes[i..i + 8].try_into().expect("eight bytes"));
            if word & not_ascii == 0 {
                // The four low bytes, gathered into one word.
                let x = if be { word >> 8 } else { word } & 0x00FF_00FF_00FF_00FF;
                let x = (x | (x >> 8)) & 0x0000_FFFF_0000_FFFF;
                let x = (x | (x >> 16)) as u32;
                out[o..o + 4].copy_from_slice(&x.to_le_bytes());
                (i, o) = (i + 8, o + 4);
                continue;
            }
        }
        let u = unit([bytes[i], bytes[i + 1]]);
        let (c, len) = if u < 0x80 {
            (Ok(char::from(u as u8)), 2)
        } else if (0xD800..0xDC00).contains(&u) && i + 4 <= bytes.len() {
            let pair = [u, unit([bytes[i + 2], bytes[i + 3]])];
            match char::decode_utf16(pair).next().expect("a unit") {
                Ok(c) => (Ok(c), 4),
                Err(e) => (Err(e), 2),
            }
        } else {
            (char::decode_utf16([u]).next().expect("a unit"), 2)
        };
        match c {
            Ok(c) => o += c.encode_utf8(&mut out[o..]).len(),
            Err(e) => {
                bad = Some(e);
                break;
            }
        }
        i += len;
    }
    out.truncate(o);
    (out, bad)
}

fn decode_utf16(bytes: &[u8], be: bool) -> Result<Cow<'_, str>> {
    let unit = utf16_unit(be);
    let pairs = bytes.chunks_exact(2);
    let units = pairs.clone().map(|pair| unit([pair[0], pair[1]]));
    if !pairs.remainder().is_empty() {
        // libexpat reports a trailing odd byte as an unclosed token, after
        // the characters before it.
        let before: String = char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect();
        return Err(error_at(position_after(&before), ErrorKind::UnclosedToken, "UTF-16 input ends with an odd byte".into()));
    }
    let text: String = char::decode_utf16(units)
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| error(ErrorKind::InvalidToken, format!("invalid UTF-16: {e}")))?;
    check_utf16_declaration(&text, be)?;
    Ok(Cow::Owned(text))
}

/// UTF-16 text must not declare an 8-bit encoding (§4.3.3).
fn check_utf16_declaration(text: &str, be: bool) -> Result<()> {
    match declared_encoding_at(text) {
        // "UTF-16" for either byte order, or the name of this byte order.
        Some((pos, enc)) if !(enc.eq_ignore_ascii_case("UTF-16")
            || enc.eq_ignore_ascii_case(if be { "UTF-16BE" } else { "UTF-16LE" })) =>
        {
            Err(error_at(pos, ErrorKind::IncorrectEncoding, format!(
                "document is UTF-16{} but declares encoding {enc:?}", if be { "BE" } else { "LE" })))
        }
        _ => Ok(()),
    }
}

/// How 8-bit (non-UTF-16) input is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind8 {
    Utf8,
    Ascii,
    Latin1,
}

/// Choose the decoding for 8-bit input from its first bytes: a UTF-8 byte
/// order mark and the encoding declaration, if any.
fn choose_8bit(bytes: &[u8]) -> Result<Kind8> {
    match choose_8bit_or_unknown(bytes, false)? {
        Ok(kind) => Ok(kind),
        Err((name, pos)) => Err(unknown_encoding(&name, pos)),
    }
}

fn unknown_encoding(name: &str, pos: Position) -> XmlError {
    error_at(pos, ErrorKind::UnknownEncoding, format!("unsupported encoding {name:?}"))
}

/// As `choose_8bit`, but an encoding name it doesn't support comes back as
/// `Err((name, where it is declared))` for the caller to resolve (see
/// `EncodingMap`).
///
/// `lenient_bom`: after a UTF-8 byte order mark, follow a declaration naming
/// another encoding (not UTF-16) instead of rejecting it; the caller then
/// drops the mark before decoding.
fn choose_8bit_or_unknown(bytes: &[u8], lenient_bom: bool) -> Result<std::result::Result<Kind8, (String, Position)>> {
    let has_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    // The declaration itself is ASCII in every supported 8-bit encoding.
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    // A name that isn't a valid EncName (§4.3.3 [81]) is a malformed
    // declaration, for the lexer to report; decode as UTF-8 meanwhile.
    let written = declared_encoding_at(&head).filter(|(_, name)| is_enc_name(name));
    let pos = written.map_or(Position::start(), |(pos, _)| pos);
    let written = written.map(|(_, name)| name);
    let declared = written.map(str::to_ascii_uppercase);
    match declared.as_deref() {
        None | Some("UTF-8") => Ok(Ok(Kind8::Utf8)),
        Some(enc) if has_bom && !(lenient_bom && !is_utf16(enc)) => {
            Err(error_at(pos, ErrorKind::IncorrectEncoding, format!("document has a UTF-8 byte order mark but declares encoding {enc:?}")))
        }
        Some(enc) if is_utf16(enc) => Err(error_at(pos, ErrorKind::IncorrectEncoding, "UTF-16 documents must begin with a byte order mark".into())),
        Some("US-ASCII" | "ASCII") => Ok(Ok(Kind8::Ascii)),
        Some("ISO-8859-1" | "ISO_8859-1" | "LATIN1") => Ok(Ok(Kind8::Latin1)),
        // Unknown: the name as written, as libexpat passes it on.
        Some(_) => Ok(Err((written.unwrap_or_default().to_string(), pos))),
    }
}

fn check_ascii(bytes: &[u8], offset: usize) -> Result<()> {
    match bytes.iter().position(|&b| b >= 0x80) {
        Some(i) => Err(error(ErrorKind::InvalidToken, format!("byte {:#04x} at offset {} is not US-ASCII", bytes[i], offset + i))),
        None => Ok(()),
    }
}

fn decode_8bit(bytes: &[u8]) -> Result<Cow<'_, str>> {
    match choose_8bit(bytes)? {
        Kind8::Utf8 => utf8(bytes),
        Kind8::Ascii => {
            check_ascii(bytes, 0).map_err(|e| match e {
                // Up to the bad byte the input is ASCII, so valid UTF-8.
                XmlError::Encoding { kind, reason, .. } => {
                    let at = bytes.iter().position(|&b| b >= 0x80).unwrap_or(0);
                    error_at(position_after(std::str::from_utf8(&bytes[..at]).unwrap_or("")), kind, reason)
                }
                e => e,
            })?;
            utf8(bytes)
        }
        Kind8::Latin1 => Ok(Cow::Owned(bytes.iter().map(|&b| b as char).collect())),
    }
}

fn utf8(bytes: &[u8]) -> Result<Cow<'_, str>> {
    std::str::from_utf8(bytes)
        .map(Cow::Borrowed)
        .map_err(|e| {
            // No error length: the input just stops mid-character.
            let kind = if e.error_len().is_none() { ErrorKind::PartialChar } else { ErrorKind::InvalidToken };
            // Reported where the bad byte is, as libexpat does.
            let before = std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or("");
            error_at(position_after(before), kind, format!("invalid UTF-8 at offset {}", e.valid_up_to()))
        })
}

/// §4.3.3 [Production 81]: EncName ::= [A-Za-z] ([A-Za-z0-9._] | '-')*
fn is_enc_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A UTF-16 encoding name: UTF-16, or one naming a byte order.
fn is_utf16(enc: &str) -> bool {
    ["UTF-16", "UTF-16LE", "UTF-16BE"].iter().any(|name| enc.eq_ignore_ascii_case(name))
}

/// The `encoding` pseudo-attribute of a leading XML or text declaration,
/// if any. Only locates the value; the lexer checks the declaration's
/// syntax properly.
fn declared_encoding(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let decl = &text[..text.strip_prefix("<?xml")?.find("?>")? + 5];
    let after = &decl[decl.find("encoding")? + "encoding".len()..];
    let after = after.trim_start().strip_prefix('=')?.trim_start();
    let quote = after.chars().next().filter(|q| matches!(q, '"' | '\''))?;
    let value = &after[1..];
    Some(&value[..value.find(quote)?])
}

/// What one byte is in an [`EncodingMap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapEntry {
    /// The byte is this character.
    Char(char),
    /// The byte isn't valid in the encoding.
    Invalid,
    /// The byte starts a sequence of this many bytes (2 to 4), which the
    /// map's converter decodes.
    Lead(u8),
}

/// A sequence converter for an [`EncodingMap`]: the character a whole
/// multi-byte sequence stands for, or `None` if it isn't valid.
pub type SequenceConverter = Box<dyn FnMut(&[u8]) -> Option<char> + Send>;

/// An encoding expat-rs doesn't know, described by the caller: what each
/// byte is and, for a multi-byte encoding, how whole sequences decode. As
/// libexpat's unknown-encoding handler supplies `map` and `convert`.
pub struct EncodingMap {
    entries: Box<[MapEntry; 256]>,
    convert: Option<SequenceConverter>,
}

impl EncodingMap {
    /// A single-byte encoding: each byte's character, `None` for bytes
    /// that aren't valid in it.
    pub fn single_byte(table: [Option<char>; 256]) -> Self {
        Self { entries: Box::new(table.map(|c| c.map_or(MapEntry::Invalid, MapEntry::Char))), convert: None }
    }

    /// A multi-byte encoding: what each byte is, and `convert` for the
    /// sequences [`MapEntry::Lead`] bytes start (given the whole sequence).
    /// A lead length outside 2 to 4 makes that byte invalid.
    pub fn multi_byte(entries: [MapEntry; 256], convert: impl FnMut(&[u8]) -> Option<char> + Send + 'static) -> Self {
        Self { entries: Box::new(entries), convert: Some(Box::new(convert)) }
    }
}

impl fmt::Debug for EncodingMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodingMap").field("multi_byte", &self.convert.is_some()).finish_non_exhaustive()
    }
}

/// A caller-supplied resolver for unknown encodings: given the encoding's
/// name, an [`EncodingMap`] for it, or `None` if it can't be supported.
pub type UnknownEncodingHandler<'l> = Box<dyn FnMut(&str) -> Option<EncodingMap> + 'l>;

/// How a [`StreamDecoder`] decodes, once it has seen enough input.
enum Kind {
    Bit8(Kind8),
    /// UTF-16, big-endian if true.
    Utf16(bool),
    Map(EncodingMap),
}

/// Incremental version of [`decode`], for input that arrives in chunks: a
/// multi-byte character may be split between chunks, and the encoding is
/// chosen once enough of the start of the input has arrived.
#[derive(Default)]
pub struct StreamDecoder {
    /// Bytes received but not yet decoded.
    pending: Vec<u8>,
    kind: Option<Kind>,
    /// Bytes decoded so far, for error offsets.
    offset: usize,
    /// UTF-16 only: the start of the text, until its declaration (if any)
    /// has been checked.
    utf16_head: Option<String>,
    /// Encoding chosen by the caller, overriding detection and the
    /// document's declaration (libexpat's protocol encoding).
    forced: Option<String>,
    /// Follow an encoding declaration after a UTF-8 byte order mark, as
    /// libexpat does (see `StreamParser::with_libexpat_leniency`).
    pub(crate) lenient_bom: bool,
    /// Input bytes dropped ahead of the text (a UTF-8 byte order mark before
    /// a followed declaration of another encoding) that the caller hasn't
    /// yet counted: it takes them with `std::mem::take`.
    pub(crate) skipped: usize,
}

impl StreamDecoder {
    /// A decoder that hasn't seen any input yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// A decoder that decodes as `encoding` whatever the input declares:
    /// UTF-8, UTF-16 (byte order from a byte order mark, big-endian
    /// without one), UTF-16LE, UTF-16BE, US-ASCII, ISO-8859-1, or any other
    /// name the resolver passed to [`decode_with`](Self::decode_with)
    /// knows. Mirrors libexpat's protocol encoding (`XML_SetEncoding`).
    pub fn with_encoding(encoding: &str) -> Self {
        Self { forced: Some(encoding.to_string()), ..Self::default() }
    }

    /// Decode `bytes` onto the end of `out`. With `last`, this is the end
    /// of the input and nothing may be left incomplete. Encodings it
    /// doesn't know are errors; see [`decode_with`](Self::decode_with).
    pub fn decode(&mut self, bytes: &[u8], last: bool, out: &mut String) -> Result<()> {
        self.decode_with(bytes, last, out, &mut |_| None)
    }

    /// As [`decode`](Self::decode), asking `unknown` for an [`EncodingMap`] when
    /// the declared (or forced) encoding is one expat-rs doesn't know;
    /// `None` makes it an unknown-encoding error. Called at most once.
    pub fn decode_with(
        &mut self,
        bytes: &[u8],
        last: bool,
        out: &mut String,
        unknown: &mut dyn FnMut(&str) -> Option<EncodingMap>,
    ) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        if self.kind.is_none() {
            match self.detect(last, unknown)? {
                Some(k) => self.kind = Some(k),
                None => return Ok(()), // need more of the start
            }
        }
        let kind = self.kind.as_mut().expect("set above");
        let start = out.len();
        let used = match kind {
            Kind::Map(map) => {
                // Characters before a bad byte stay in `out`, for the caller
                // to parse before reporting it; a sequence cut off by the end
                // of this chunk waits for the next.
                let p = &self.pending;
                let mut i = 0;
                while i < p.len() {
                    let bad = |i: usize| error(ErrorKind::InvalidToken, format!(
                        "byte {:#04x} at offset {} is not valid in the document's encoding", p[i], self.offset + i));
                    match map.entries[p[i] as usize] {
                        MapEntry::Char(c) => {
                            out.push(c);
                            i += 1;
                        }
                        MapEntry::Lead(n @ 2..=4) => {
                            let n = n as usize;
                            if i + n > p.len() {
                                break;
                            }
                            match map.convert.as_mut().and_then(|convert| convert(&p[i..i + n])) {
                                Some(c) => out.push(c),
                                None => return Err(bad(i)),
                            }
                            i += n;
                        }
                        MapEntry::Lead(_) | MapEntry::Invalid => return Err(bad(i)),
                    }
                }
                i
            }
            Kind::Bit8(Kind8::Latin1) => {
                out.extend(self.pending.iter().map(|&b| b as char));
                self.pending.len()
            }
            Kind::Bit8(k) => {
                let k = *k;
                // A character cut off by the end of the chunk waits for the
                // next one (or, at the end, is reported as cut off): set
                // aside first, so that the rest is checked in one pass that
                // also gives the text.
                let whole = complete_utf8_prefix(&self.pending);
                let (text, bad) = match std::str::from_utf8(&self.pending[..whole]) {
                    Ok(text) => (text, None),
                    // Rare: checked again up to the bad bytes for the text
                    // before them.
                    Err(e) => (
                        std::str::from_utf8(&self.pending[..e.valid_up_to()]).unwrap_or(""),
                        Some(error(ErrorKind::InvalidToken, format!("invalid UTF-8 at offset {}", self.offset + e.valid_up_to()))),
                    ),
                };
                // As for byte maps: what comes before a bad byte is output
                // first.
                let (text, bad) = match (k == Kind8::Ascii).then(|| text.bytes().position(|b| b >= 0x80)).flatten() {
                    Some(i) => (&text[..i], Some(check_ascii(&self.pending[i..i + 1], self.offset + i).unwrap_err())),
                    None => (text, bad),
                };
                out.push_str(text);
                if let Some(bad) = bad {
                    return Err(bad);
                }
                text.len()
            }
            Kind::Utf16(be) => {
                let unit = utf16_unit(*be);
                let mut n = self.pending.len() / 2 * 2;
                // Keep a trailing high surrogate for its partner.
                if n >= 2 && !last && (0xD800..0xDC00).contains(&unit([self.pending[n - 2], self.pending[n - 1]])) {
                    n -= 2;
                }
                let (text, bad) = utf16_to_utf8(&self.pending[..n], *be, unit);
                out.push_str(std::str::from_utf8(&text).expect("UTF-8 from UTF-16"));
                if let Some(e) = bad {
                    return Err(error(ErrorKind::InvalidToken, format!("invalid UTF-16: {e}")));
                }
                n
            }
        };
        self.pending.drain(..used);
        self.offset += used;
        if last && !self.pending.is_empty() {
            // libexpat calls a trailing odd byte of UTF-16 an unclosed token.
            if let Some(Kind::Utf16(_)) = self.kind {
                return Err(error(ErrorKind::UnclosedToken, "UTF-16 input ends with an odd byte".into()));
            }
            return Err(error(ErrorKind::PartialChar, "input ends in the middle of a character".into()));
        }
        if let Some(head) = &mut self.utf16_head {
            head.push_str(&out[start..]);
            let body = head.strip_prefix('\u{FEFF}').unwrap_or(head);
            let undecided = body.starts_with("<?xml") && !body.contains("?>") && body.len() < 256
                || "<?xml".starts_with(body);
            if !undecided || last {
                check_utf16_declaration(head, matches!(self.kind, Some(Kind::Utf16(true))))?;
                self.utf16_head = None;
            }
        }
        Ok(())
    }

    /// Bytes received but not yet decoded (part of a character, or the
    /// start of the input before the encoding is known).
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// How many bytes of input `text`, decoded by this decoder, came from:
    /// its length in UTF-8 and ASCII, one byte per character in single-byte
    /// encodings, two or four per character in UTF-16. (Before the encoding
    /// is known, and for text fed as text, its length.)
    /// Whether each byte of text is a byte of input (UTF-8 and ASCII, or
    /// no input yet): input offsets are then text offsets.
    pub(crate) fn byte_for_byte(&self) -> bool {
        matches!(&self.kind, None | Some(Kind::Bit8(Kind8::Utf8 | Kind8::Ascii)))
    }

    pub(crate) fn input_len(&self, text: &str) -> usize {
        match &self.kind {
            None | Some(Kind::Bit8(Kind8::Utf8 | Kind8::Ascii)) => text.len(),
            // (A multi-byte map's sequences count as one byte each here.)
            Some(Kind::Bit8(Kind8::Latin1) | Kind::Map(_)) => utf8_counts(text).0,
            // Two bytes a character; four beyond U+FFFF (four UTF-8 bytes).
            Some(Kind::Utf16(_)) => {
                let (chars, beyond) = utf8_counts(text);
                2 * chars + 2 * beyond
            }
        }
    }

    /// Choose the decoding from the start of the input, or `None` if more
    /// of it is needed first.
    fn detect(&mut self, last: bool, unknown: &mut dyn FnMut(&str) -> Option<EncodingMap>) -> Result<Option<Kind>> {
        let p = &self.pending[..];
        let utf16 = Kind::Utf16;
        let resolve = |name: &str, pos: Position, unknown: &mut dyn FnMut(&str) -> Option<EncodingMap>| {
            unknown(name).map(Kind::Map).ok_or_else(|| unknown_encoding(name, pos))
        };
        if let Some(forced) = self.forced.clone() {
            // The caller's choice wins over detection and the declaration.
            if p.len() < 2 && !last {
                return Ok(None);
            }
            return Ok(Some(match forced.to_ascii_uppercase().as_str() {
                "UTF-8" => Kind::Bit8(Kind8::Utf8),
                "US-ASCII" | "ASCII" => Kind::Bit8(Kind8::Ascii),
                "ISO-8859-1" | "ISO_8859-1" | "LATIN1" => Kind::Bit8(Kind8::Latin1),
                "UTF-16LE" => utf16(false),
                "UTF-16BE" => utf16(true),
                // Byte order from a byte order mark, else from where the
                // zero byte of the first (ASCII) character is, else big
                // endian, as libexpat decides it.
                "UTF-16" => utf16(!(p.starts_with(&[0xFF, 0xFE]) || matches!(p, [b, 0x00, ..] if *b != 0))),
                _ => resolve(&forced, Position::start(), unknown)?,
            }));
        }
        let kind = match p {
            [0xFE, 0xFF, ..] => utf16(true),
            [0xFF, 0xFE, ..] => utf16(false),
            // Two bytes tell UTF-16 (a zero byte) from 8-bit, except the
            // start of a UTF-8 byte order mark, as libexpat decides.
            _ if (p.len() < 2 || [0xEF, 0xBB, 0xBF].starts_with(p)) && !last => return Ok(None),
            [0x00, ..] => utf16(true),
            [_, 0x00, ..] => utf16(false),
            _ => {
                let body = p.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(p);
                let has_decl = body.starts_with(b"<?xml");
                let decided = if has_decl {
                    p.windows(2).take(256).any(|w| w == b"?>") || p.len() >= 256
                } else {
                    !b"<?xml".starts_with(body)
                };
                if !decided && !last {
                    return Ok(None);
                }
                let kind = match choose_8bit_or_unknown(p, self.lenient_bom)? {
                    Ok(kind) => Kind::Bit8(kind),
                    Err((name, pos)) => resolve(&name, pos, unknown)?,
                };
                // A byte order mark ahead of a followed declaration of
                // another encoding isn't part of the text in that encoding.
                if p.starts_with(&[0xEF, 0xBB, 0xBF]) && !matches!(kind, Kind::Bit8(Kind8::Utf8)) {
                    self.pending.drain(..3);
                    self.offset += 3;
                    self.skipped += 3;
                }
                kind
            }
        };
        if let Kind::Utf16(_) = kind {
            self.utf16_head = Some(String::new());
        }
        Ok(Some(kind))
    }
}

/// The number of characters in `text`, and of those beyond U+FFFF, from
/// its bytes eight at a time: every byte but a continuation byte starts a
/// character, and a lead byte from 0xF0 starts one beyond U+FFFF.
fn utf8_counts(text: &str) -> (usize, usize) {
    let (words, rest) = crate::swar::words(text.as_bytes());
    let (mut continuations, mut beyond) = (0, 0);
    for v in words {
        continuations += crate::swar::continuation_bytes(v) as usize;
        beyond += crate::swar::four_byte_leads(v) as usize;
    }
    continuations += rest.iter().filter(|&&b| b & 0xC0 == 0x80).count();
    beyond += rest.iter().filter(|&&b| b >= 0xF0).count();
    (text.len() - continuations, beyond)
}

/// The length of `bytes` without a UTF-8 character cut off at its end: the
/// start of the last character, if its lead byte promises more bytes than
/// follow it. Invalid bytes are left in, for the check to find.
fn complete_utf8_prefix(bytes: &[u8]) -> usize {
    let n = bytes.len();
    // The last lead byte: at most three continuation bytes back.
    let Some(lead) = (n.saturating_sub(4)..n).rev().find(|&i| bytes[i] & 0xC0 != 0x80) else { return n };
    let wanted = match bytes[lead] {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    };
    if n - lead < wanted { lead } else { n }
}

#[cfg(test)]
mod utf8_tests {
    use super::StreamDecoder;

    /// UTF-8 fed in two pieces, split anywhere: the same text, or an error
    /// at the same offset, as checking all of it at once.
    #[test]
    fn utf8_in_two_pieces_decodes_as_a_whole() {
        // Lead and continuation bytes of 2-, 3- and 4-byte characters, and
        // bytes that are never UTF-8.
        let alphabet = [b'a', 0xC3, 0xA9, 0xE6, 0xBC, 0xA2, 0xF0, 0x9D, 0x84, 0x9E, 0xFF];
        let n = alphabet.len();
        for len in 0..=5u32 {
            for mut code in 0..n.pow(len) {
                let bytes: Vec<u8> = (0..len).map(|_| { let b = alphabet[code % n]; code /= n; b }).collect();
                let whole = std::str::from_utf8(&bytes);
                for cut in 0..=bytes.len() {
                    let mut d = StreamDecoder::with_encoding("UTF-8");
                    let mut out = String::new();
                    let got = d.decode(&bytes[..cut], false, &mut out).and_then(|()| d.decode(&bytes[cut..], true, &mut out));
                    match whole {
                        Ok(text) => assert_eq!((got.is_ok(), out.as_str()), (true, text), "{bytes:x?} cut {cut}"),
                        Err(e) => {
                            assert!(got.is_err(), "{bytes:x?} cut {cut}: accepted {out:?}");
                            // What comes before the bad bytes is output.
                            assert_eq!(out.as_bytes(), &bytes[..e.valid_up_to()], "{bytes:x?} cut {cut}");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod utf16_tests {
    use super::{utf16_to_utf8, utf16_unit, utf8_counts};

    /// Every sequence of up to six units from a mix of ASCII, other BMP
    /// characters, surrogates of both halves and bytes that only look
    /// ASCII in one half, in both byte orders, decodes as
    /// `char::decode_utf16` does, up to the same first error.
    #[test]
    fn utf16_decodes_as_the_standard_library_does() {
        let alphabet: [u16; 9] = [0x41, 0x7F, 0x80, 0x100, 0x4100, 0xE9, 0xD834, 0xDD1E, 0xFFFF];
        let n = alphabet.len();
        for be in [false, true] {
            let unit = utf16_unit(be);
            for len in 0..=6u32 {
                for mut code in 0..n.pow(len) {
                    let units: Vec<u16> = (0..len).map(|_| { let u = alphabet[code % n]; code /= n; u }).collect();
                    let bytes: Vec<u8> = units.iter().flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() }).collect();
                    let mut want = String::new();
                    let mut want_err = None;
                    for c in char::decode_utf16(units.iter().copied()) {
                        match c {
                            Ok(c) => want.push(c),
                            Err(e) => { want_err = Some(e); break; }
                        }
                    }
                    let (got, err) = utf16_to_utf8(&bytes, be, unit);
                    assert_eq!((std::str::from_utf8(&got).unwrap(), err), (want.as_str(), want_err), "{units:x?} be {be}");
                }
            }
        }
    }

    #[test]
    fn utf8_counts_match_counting_characters() {
        let alphabet = ["a", "é", "漢", "𝄞", "\u{7F}", "\u{80}"];
        let n = alphabet.len();
        for len in 0..=12u32 {
            for mut code in 0..n.pow(len.min(6)) {
                let s: String = (0..len).map(|_| { let c = alphabet[code % n]; code /= n; c }).collect();
                let want = (s.chars().count(), s.chars().filter(|&c| c as u32 > 0xFFFF).count());
                assert_eq!(utf8_counts(&s), want, "{s:?}");
            }
        }
    }
}
