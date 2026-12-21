# Security policy

## Reporting a vulnerability

Report privately, not in a public issue:

1. **GitHub private vulnerability reporting** (preferred): the
   [Report a vulnerability](https://github.com/Gordion-Solutions/expat-rs/security/advisories/new)
   button on this repository's Security tab.
2. **Email**: security@gordionsolutions.co.uk.

Please include the version (crate, `expat-capi` tag or PyPI package), the
input that triggers the problem (or a way to produce it), what happens and
what you expected, and the options or API calls used.

## What to expect

- Acknowledgement within 3 working days.
- An initial assessment within 10 working days.
- For high and critical issues, a fix or mitigation within 90 days of the
  report, then coordinated disclosure once the fix has shipped. We agree
  the disclosure date with you and credit you unless you ask us not to.

Before 1.0, fixes are made on the latest minor release only.

## Supported versions

| Component | Supported |
|---|---|
| `expat-rs` crate | 0.4.x |
| `expat-capi` | as built from the same tag as a supported crate release |
| `expat-rs` on PyPI | 0.1.x |

Earlier 0.x releases are not supported.

## Threat model

expat-rs parses untrusted XML. It defends well-formedness checking and
entity expansion against hostile input: linear time on all inputs, bounded
entity amplification (libexpat's billion-laughs limits, on by default) and
no external reads unless the caller supplies a loader. DTD validation and
the external DTD subset are not implemented.

The crate is `#![forbid(unsafe_code)]`. The C ABI boundary in
`expat-capi` is unsafe FFI by nature and is in scope for reports, as is the
Python package. Its compatibility claim: libexpat 2.7.1's API and header,
with behaviour verified against libexpat 2.8.2.
