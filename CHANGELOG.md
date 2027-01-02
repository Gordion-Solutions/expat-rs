# Changelog

## Unreleased (0.5.0)

Positions are found when asked for: the parser tracks only byte offsets
as it goes, and works out line and column for an event or an error from
them, so a caller that doesn't ask doesn't pay for them.

### Changed (breaking)
- `Span` holds byte offsets (`start`, `end`: `usize`), not `Position`s.
  For line and column, `Located::start_position` and
  `Located::end_position`, or `Located::positions` for other offsets
  while the event is handled.
- `Parser::next_located` returns a `Located` that borrows the parser
  (its event and text still borrow only the document).
- `Lexer::position` takes `&mut self`.

### Added
- `Positions`, from `Located::positions`: line and column for byte
  offsets in the document while an event is handled.

### Changed
- `StreamParser` delivers each event as it is produced, as libexpat calls
  its handlers, so events can come before an error found later in the
  same tag or declaration, as in libexpat: namespace declarations read
  before an element fails (each then ended again, innermost first), and
  the attribute definitions of an `<!ATTLIST>` before one in error.
  `Parser` returns those events, then the error.

### Fixed
- With namespace processing, a name in a tag that is not a QName is
  reported as libexpat reports it: as the tag is read, before anything
  about the tag, at the character that breaks the rule.
- An error in an attribute default is reported at the default's literal;
  a reference in it to an external or unparsed entity, or a bad
  character reference, at the reference (as in libexpat). A reference to
  an unparsed entity in a document's attribute value is likewise
  reported at the reference.
- `]]>` after the root element is junk after the document element, as
  libexpat reports it, whether the document is parsed whole or fed in
  pieces (whole, it was reported as `]]>` in character data).
- Before the root element, `]`, `[`, `(`, `|`, `,`, `>` and `)` with an
  occurrence mark are syntax errors, as libexpat reports them (they were
  invalid tokens).

## 0.4.1 — 2026-12-22

### Changed
- Entity expansion is bounded as libexpat bounds it. There is no longer a
  cap on the bytes expanded in the whole document: the 1 MiB cap, which
  was documented as per reference but applied to the document, rejected
  valid documents that libexpat accepts (a large document using entities
  throughout). The amplification limit (`AmplificationLimits`) is now
  checked as each entity is entered, not after a reference is expanded,
  and stops billion-laughs and quadratic-blowup payloads early.
  `ExpansionLimits::max_expanded_bytes` defaults to `usize::MAX` (no cap)
  and, when set, applies per reference.
- An entity in content is expanded as it is read, a token at a time, so
  memory doesn't grow with the expansion. Events from an entity's
  replacement text can now come before an error found later in that text,
  as with errors in the document itself (and as in libexpat).

## 0.4.0 — 2026-12-21

The internal subset is read, and reported, declaration by declaration, so
`StreamParser` delivers each declaration as soon as it is complete (it
waited for the end of the DOCTYPE), as libexpat does.

### Changed (breaking)
- `Event::Doctype` comes at the DOCTYPE's `[` (or its `>`): its `body` is
  the external ID only, and its source text the header. The internal
  subset's declarations follow as their own events, then
  `Event::EndDoctype`, whose source text is the closing `]>` (or, without
  an internal subset, the `>`). `Token::Doctype` likewise, followed by the
  new `Token::SubsetDecl`, `Token::SubsetWhitespace` and
  `Token::DoctypeEnd`.
- `Located` has a new field, `entity_raw`: for an event from an entity's
  replacement text, the text in it the event came from (`raw` and `span`
  are the reference's).

### Added
- `Event::OtherDecl`: with `with_outside_whitespace`, a declaration no
  other event reports (not processed after an unread parameter entity
  reference, or an attribute-list declaration that declares nothing); and
  whitespace between declarations comes as `Event::Whitespace`. With that
  option the events' source text covers the whole document.

### Performance
- Events are 128 bytes, not 200, and the lexer steps over a byte without
  a call: 15% fewer instructions than 0.3.0. Throughput is 0.41–0.54x
  libexpat 2.8.2's (0.3.0's README still gave 0.2.0's 0.56–0.79x; 0.3.0
  measured 0.38–0.68x on the same machine).

### Fixed
- After a parameter entity reference that isn't read, entity and
  attribute-list declarations are processed when the document is
  standalone="yes", as XML 1.0 §5.1 requires (they were skipped).
- Columns after a `\r\n` passed over inside a construct (whitespace in a
  tag or in the DOCTYPE) were one too many.
- `StreamParser`: a `\n` starting a chunk after one that ended with `\r`
  began a new line; whitespace outside the root element is delivered up
  to the end of each chunk, as libexpat delivers it; reparse deferral in
  the DOCTYPE follows libexpat's tokens, so declarations aren't held back.
- Input ending inside the DOCTYPE is reported where libexpat reports it;
  with namespaces, a colon in an entity or notation name is a syntax error
  at the name.

## 0.3.0 — 2026-11-15

What the libexpat-compatible C library (`expat-capi`, in this repository,
not published) needs from the parser: the information libexpat's
handlers receive, libexpat's error codes and positions, and its
behaviour with streamed input. CPython's XML test suites and its whole
test suite pass on `expat-capi`, as do Android's uses of libexpat.

### Added
- `Located { event, span, raw }` and `Span`: where each event is and its
  exact source text. `Parser::next_located`, `StreamParser::feed_located`
  / `feed_str_located` / `finish_located`. `Located::input_start` and
  `StreamParser::input_offset` give positions in input bytes, as
  libexpat counts them.
- `ErrorKind` and `XmlError::kind()`: one kind per libexpat error code
  expat-rs can produce, classified as libexpat classifies them.
- Declaration events: `ElementDecl` (with a flat `ContentModel` of
  `ContentNode`s, `ContentKind`, `Quantifier`), `AttlistDecl`,
  `EntityDecl`, `ParameterEntityRef`.
- `AmplificationLimits`: libexpat's billion-laughs protection (on by
  default with libexpat's defaults), `with_amplification_limits` and
  `StreamParser::set_amplification_limits`.
- `StreamParser`:
  - `with_reparse_deferral` / `set_reparse_deferral` /
    `reparse_deferral`;
  - `with_encoding`: decode as the caller says, whatever the document
    declares;
  - `with_unknown_encoding`: other encodings through an `EncodingMap`,
    single-byte or with 2–4 byte sequences decoded by a converter
    (libexpat's `XML_Encoding`); also `StreamDecoder::decode_with`;
  - `with_external_entity_refs`: external parsed entities reported as
    `Event::ExternalEntityRef`, with an `EntityContext` whose `parser()`
    parses the entity's content;
  - `with_outside_whitespace`: whitespace outside the root element as
    `Event::Whitespace`;
  - `with_cdata_pieces`: CDATA sections as `Event::StartCData`,
    `Event::CData` pieces as the input arrives, and `Event::EndCData`.
- `with_libexpat_leniency` (on `Parser` and `StreamParser`): accept what
  libexpat accepts beyond XML 1.0: any version number made of
  `[A-Za-z0-9._-]`, and an encoding declaration after a UTF-8 byte order
  mark naming another encoding.

### Changed (breaking)
- `Event::Doctype` has `system_id`, `public_id` and
  `has_internal_subset`.
- Minimum Rust version 1.83 (was 1.94), the version AOSP builds with.

### Changed
- Errors are reported at the position libexpat reports them, and
  duplicate attributes at the second attribute.
- `StreamParser`, as libexpat: reparse deferral retries when libexpat
  does; a `]]>` in content is an error as soon as it is fed; input
  forced to UTF-16 without a byte order mark takes its byte order from
  the first character; UTF-16 without a byte order mark is detected as
  libexpat detects it. `StreamDecoder` decides between UTF-16 and 8-bit
  input from the first two bytes (it waited for four).

### Fixed
- `StreamParser` was quadratic with UTF-16 fed in very small pieces
  (400,000 characters in 2-byte pieces took 60 s; now 0.03 s).

## 0.2.0 — 2026-10-03

Well-formedness checking is close to complete, events carry the
document's real content, and the parser is hardened, fuzzed and
benchmarked against libexpat.

### Conformance (W3C XML Conformance Test Suite)
- 1441 / 1501 well-formedness tests that apply to XML 1.0 Fifth Edition
  (was 927 / 1810 in 0.1.0); every well-formed test is accepted.
- 327 / 373 expected canonical outputs matched; the remaining 46 depend
  on external DTD subsets and parameter entities.
- 48 / 48 Namespaces in XML 1.0 tests.

### Added
- `Edition`: XML 1.0 Fifth Edition name rules (default) or Fourth
  Edition (Appendix B), on `Parser` and `StreamParser`.
- DOCTYPE and internal-subset parsing: every markup declaration checked.
- Entity handling: replacement text checked where it is used, No
  Recursion, the attribute-value entity rules, Entity Declared where it
  applies, first declaration binding. External entities are read only
  through an opt-in loader (`with_external_loader`).
- `decode` / `StreamDecoder`: UTF-8, UTF-16 (BOM or detected), US-ASCII
  and ISO-8859-1, with declaration consistency checks.
- Events with real content: line endings normalised, character and
  entity references expanded (entity markup delivered as events),
  attribute values normalised per §3.3.3, DTD default attributes
  (`Attribute::specified`), `NotationDecl`, `EndDoctype`, DTD processing
  instructions and comments, `SkippedEntity`.
- Namespace processing (`with_namespaces`): resolved element and
  attribute namespaces, `StartNamespace` / `EndNamespace`, all
  Namespaces 1.0 constraints.
- `StreamParser`: incremental parsing (`feed` / `feed_str` / `finish`),
  same results at any chunk size, with reparse deferral.
- `xmlwf`: `--edition`, `--external`, `--namespaces`, `--canonical`,
  `--chunk`.

### Security and robustness
- Linear time on all inputs: fixed a stack overflow on deeply nested
  content models and quadratic behaviour with many attributes, deep
  namespace nesting, and huge constructs streamed in small chunks (the
  class of libexpat CVE-2023-52425).
- cargo-fuzz targets (`fuzz/`): no-panic and stream-vs-whole
  differential.
- Bounded entity expansion (unchanged defaults: depth 20, 1 MiB).

### Changed (breaking)
- `Event` strings are `Cow<'a, str>`; `StartElement` has `namespace`
  and `Vec<Attribute>`.
- Modules are private; use the crate-root re-exports. `EntityTable` is
  no longer public.
- Errors report the real line and column (they were always 1:1 in
  parser-level errors); columns count characters.

### Performance
- 0.56–0.79x libexpat 2.8.2's throughput on 25–56 MB documents
  (`bench/`).

### Not yet supported
- Reading the external DTD subset and expanding parameter entities, DTD
  validation, XML 1.1, a libexpat-compatible C API.

## 0.1.0 — 2026-05-15

Initial release: tokeniser, well-formedness checker, bounded entity
expansion, conformance runner.
