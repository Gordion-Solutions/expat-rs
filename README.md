# expat-rs

[![CI](https://github.com/Gordion-Solutions/expat-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/Gordion-Solutions/expat-rs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/expat-rs.svg)](https://crates.io/crates/expat-rs)
[![PyPI](https://img.shields.io/pypi/v/expat-rs.svg)](https://pypi.org/project/expat-rs/)

A Rust XML 1.0 parser. Follows the Fifth Edition by default, with an
option for Fourth Edition name rules (`Edition::Fourth`) to match parsers
built on the older spec, such as libexpat. Aims for the same conformance
as [libexpat](https://github.com/libexpat/libexpat) without C's
memory-safety bugs.

Project page: <https://gordionsolutions.co.uk/software/#expat-rs>

> **Status:** released, 0.4.0 on
> [crates.io](https://crates.io/crates/expat-rs); in active development.
> Shipped: well-formedness checking, DOCTYPE /
> internal-subset handling, entity expansion with billion-laughs /
> quadratic-blowup defences, opt-in external entity loading, UTF-8 /
> UTF-16 / ASCII / Latin-1 decoding, and events carrying the document's
> real content (normalised text and attribute values, entity content,
> DTD defaults). On the W3C XML suite: **1441 / 1501 (96.0%)**
> well-formedness tests that apply to the Fifth Edition (**1750 / 1810**
> under Fourth Edition rules), and **327 / 373 (87.7%)** expected
> canonical outputs matched. Opt-in namespace processing passes all 48
> W3C Namespaces 1.0 tests. Input can be whole (`Parser`) or pushed in
> chunks (`StreamParser`, like libexpat's `XML_Parse`), with identical
> results. Hardened against hostile input (linear time on all inputs,
> bounded entity expansion, no external reads by default) and fuzzed;
> currently 0.41-0.54x libexpat's throughput. A libexpat-compatible C
> library, [`expat-capi`](expat-capi/), is built on it: CPython's XML and
> whole test suites pass on it, as do Android's uses of libexpat. Not yet
> built: the external DTD subset and parameter-entity expansion, and DTD
> validation. See `conformance/STATUS.md`.

## For Python users

A drop-in for the standard library's `xml.parsers.expat`, published on PyPI
as [`expat-rs`](https://pypi.org/project/expat-rs/). Prebuilt wheels for
Linux (glibc and musl), macOS and Windows, on x86-64 and ARM; CPython 3.10
and later; no Rust toolchain needed.

```sh
pip install expat-rs
```

Use it directly:

```python
import expat_rs

p = expat_rs.ParserCreate()
p.StartElementHandler = lambda name, attrs: print(name, attrs)
p.Parse(b"<doc a='1'/>", True)
```

Or make the standard library use it for the rest of the process, so
ElementTree (including its C accelerator), minidom, SAX and the rest parse
with expat-rs:

```python
import expat_rs
expat_rs.install()   # before importing xml.etree, xml.sax, ...
```

The API is libexpat 2.7.1's; behaviour is verified against libexpat 2.8.2.
CPython's XML test suites pass through `install()` on Linux, macOS and
Windows. Source, tests and details: [`python/`](python/).

## What this is

A from-scratch Rust implementation of an XML 1.0 parser, designed to:

1. **Pass the W3C XML Conformance Test Suite**, the suite libexpat is measured against.
2. **Eliminate an entire class of memory-safety vulnerabilities.** libexpat has a long history of CVEs spanning integer overflows (e.g. CVE-2024-45491, -45492, -45493), denial-of-service via resource exhaustion (e.g. CVE-2024-8176, CVE-2023-52425), external entity issues (e.g. CVE-2024-28757, CVE-2013-0340), and other logic-level vulnerabilities (e.g. CVE-2018-20843). Rust eliminates the memory-safety subset by construction; the remaining classes require careful implementation regardless of language.
3. **Provide a drop-in replacement** for libexpat's C ABI: [`expat-capi`](expat-capi/) builds a `libexpat` with libexpat's own `expat.h`. CPython's `pyexpat` and Android's uses of libexpat have been tested on it; other consumers may work but haven't been tested yet.

## What this is not

- **Not a translation of libexpat.** It is an independent implementation; see `METHODOLOGY.md`. The implementation is built from the W3C XML 1.0 Fifth Edition specification (plus the Fourth Edition's Appendix B for `Edition::Fourth`), with no code derived from the libexpat source.
- **Not a fork of an existing Rust XML parser.** `quick-xml`, `xml-rs`,`roxmltree` exist and are good, but none target full libexpat-compatible conformance (DTDs, entity expansion, namespace processing, encoding detection).

## Why

libexpat parses XML in CPython's stdlib (xml.parsers.expat), Android, Apache HTTPD's mod_dav, D-Bus, fontconfig, CMake, and many embedded systems, so a memory-safety bug in libexpat can affect all of them.
A memory-safe parser removes that class of bug.

## Usage

```toml
[dependencies]
expat-rs = "0.4"
```

```rust
use expat_rs::{Event, Parser};

fn main() -> Result<(), expat_rs::XmlError> {
    let mut parser = Parser::new("<greeting lang='en'>Hello, &amp; welcome</greeting>");
    while let Some(event) = parser.next_event()? {
        match event {
            Event::StartElement { name, attributes, .. } => println!("<{name}> {} attribute(s)", attributes.len()),
            Event::Text(text) => println!("text: {text}"),
            _ => {}
        }
    }
    Ok(())
}
```

- **Bytes:** `expat_rs::decode(&bytes)?` detects UTF-8, UTF-16, US-ASCII
  and ISO-8859-1.
- **Chunks:** `StreamParser::new()` then `feed(chunk, |event| ...)` and
  `finish(...)`, like libexpat's `XML_Parse`.
- **Namespaces:** `.with_namespaces()`.
- **External entities:** never read unless you call
  `.with_external_loader(...)`.

Full documentation with examples: [docs.rs/expat-rs](https://docs.rs/expat-rs).
The `xmlwf` binary checks files from the command line
(`xmlwf --help` lists its options).

## Build & test

```sh
cargo build --release
cargo test --release
```

Conformance: download the W3C suite and run `conformance/runner.sh`,
`conformance/output.py` and `conformance/namespaces.py` (see
`conformance/README.md`). Fuzzing: `cd fuzz && cargo +nightly fuzz run
parse` (or `stream_vs_whole`). Benchmarks: `bench/generate.py` then
`bench/compare.py`.

## Project layout

```
.
├── METHODOLOGY.md          # how it is written
├── src/
│   ├── lib.rs              # public API
│   ├── token.rs            # Token enum (every W3C production cited)
│   ├── lexer.rs            # tokeniser
│   ├── lexer/dtd.rs        # DOCTYPE + internal-subset syntax
│   ├── chars.rs            # §2.2 Char, Name rules per Edition, char refs
│   ├── edition4.rs         # 4th ed. Appendix B tables (generated)
│   ├── event.rs            # Event enum, spans, content models
│   ├── parser.rs           # well-formedness checker
│   ├── entities.rs         # entity declarations, expansion and amplification limits
│   ├── expand.rs           # entity expansion checks, bounded
│   ├── external.rs         # external entity references and their parsers
│   ├── encoding.rs         # byte → text decoding, caller-supplied encodings
│   ├── namespaces.rs       # Namespaces in XML 1.0 layer (opt-in)
│   ├── stream.rs           # StreamParser: incremental (push) parsing
│   ├── error.rs            # XmlError, ErrorKind, Position
│   └── bin/xmlwf.rs        # command-line checker
├── tests/                  # integration tests, one file per area
├── fuzz/                   # cargo-fuzz targets (parse, stream_vs_whole)
├── bench/                  # benchmark documents + comparison with libexpat
├── expat-capi/             # the libexpat-compatible C library (not on crates.io)
├── tools/
│   └── gen_edition4_tables.py # generates src/edition4.rs from the W3C spec
└── conformance/            # W3C suite runners and STATUS.md
```

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md): privately, through
GitHub's private vulnerability reporting or by email, not in a public issue.

## License

MIT — see `LICENSE`. Same as libexpat (so contributions can flow either way
if a consumer needs a feature in both).

## Roadmap

- [x] Tokeniser (every W3C XML 1.0 production)
- [x] Well-formedness checker (tag balance, root uniqueness,
      attribute uniqueness, prolog/epilog rules, built-in entities)
- [x] Full Unicode `NameStartChar` / `NameChar` per §2.3
- [x] Edition selection: Fifth (default) or Fourth Edition name rules
- [x] §2.2 Char enforcement and validated character references
- [x] Entity expansion with defensive limits, including billion-laughs and
      quadratic-blowup defences
- [x] Edition-aware W3C XML conformance runner — 1441 / 1501 (Fifth),
      1750 / 1810 (Fourth)
- [x] DOCTYPE and internal-subset syntax (all markup declarations)
- [x] Strict XML declaration; references checked in attribute values
- [x] Entity expansion checks (replacement text, No Recursion, attribute rules)
- [x] External parsed entities via an opt-in loader (off by default: no XXE)
- [x] Encoding detection: UTF-8, UTF-16, US-ASCII, ISO-8859-1
- [x] Accurate events: normalised text and attribute values, entity content,
      DTD default attributes, notations — 327 / 373 canonical outputs match
- [x] Namespaces (W3C XML Namespaces 1.0), opt-in — 48 / 48 W3C tests
- [x] Incremental (chunked) input — `StreamParser`, same results at any chunk size
- [x] Hardening — linear time on all inputs, cargo-fuzz targets, benchmarks vs libexpat
- [ ] External DTD subset, parameter-entity expansion, conditional sections
- [ ] DTD validity constraints
- [ ] Full W3C conformance, as libexpat
- [x] libexpat-compatible C library — [`expat-capi`](expat-capi/): CPython's
      test suites and Android's uses of libexpat pass on it
- [x] Python package — [`expat-rs` on PyPI](https://pypi.org/project/expat-rs/),
      a drop-in for `xml.parsers.expat` (0.1.0, 21 December 2026)
