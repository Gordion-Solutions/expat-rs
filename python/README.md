# expat-rs for Python

A memory-safe drop-in for Python's XML parser, `xml.parsers.expat`
(CPython's `pyexpat` module), running on
[expat-rs](https://github.com/Gordion-Solutions/expat-rs), an XML parser
written in Rust.

```sh
pip install expat-rs
```

Wheels for Linux (glibc and musl), macOS and Windows, on x86-64 and ARM,
for CPython 3.10 and later.

```python
from expat_rs import ParserCreate

p = ParserCreate()
p.StartElementHandler = lambda name, attrs: print(name, attrs)
p.Parse(b"<doc a='1'/>", True)
```

## Making the standard library use it

```python
import expat_rs
expat_rs.install()

import xml.etree.ElementTree as ET   # now parses with expat-rs
```

`install()` puts this module in place of `pyexpat` and `xml.parsers.expat`,
and gives ElementTree's C accelerator (`_elementtree`) the same table of
parser functions that `pyexpat` gives it. ElementTree, SAX, minidom,
pulldom, plistlib, xmlrpc and anything else built on `xml.parsers.expat`
then parse with expat-rs.

Call it at start-up, before anything imports those modules: it raises
`RuntimeError` if one of them already has, since that module would go on
using libexpat. On Python 3.10 and 3.11, `_elementtree` can't be made to
switch once imported.

On interpreters from before libexpat 2.6's reparse deferral (older than
CPython 3.10.14, 3.11.9 and 3.12.3), whose standard library can't turn it
off, `install()` makes parsers start with it off, as their libexpat had it.

The change is process-wide: every thread and every library in the process
then parses with expat-rs.

## Compatibility

The API of libexpat 2.7.1, the version `EXPAT_VERSION` and `version_info`
report; behaviour verified against libexpat 2.8.2. `features` lists what
this build does, as libexpat 2.7.1's list would: general entities
(`XML_GE`) and billion-laughs protection with its default limits
(`XML_BLAP_MAX_AMP` 100, `XML_BLAP_ACT_THRES` 8388608). It has no
`XML_DTD`, since parameter entities and the external DTD subset aren't read
yet, and no `XML_CONTEXT_BYTES`, since no input context is kept
(`GetInputContext()` returns None).

Each release says which expat-rs it is built on: 0.1.1 embeds expat-rs
0.4.0.


## Threads

As with `pyexpat`, a parser may be used from any thread, though not from
two at once.

## Testing

```sh
pip install expat-rs     # or: maturin develop, from this directory
python -m unittest discover -s tests
python tests/stdlib.py   # CPython's XML test suites, through install()
```

`tests/stdlib.py` runs the interpreter's own test suites for `pyexpat`,
ElementTree, SAX, minidom, pulldom, plistlib and xmlrpc with `install()` in
effect; the interpreter needs its `test` package (or a CPython checkout's
`Lib` directory of the same version on `PYTHONPATH`). CI does this on
Linux, macOS and Windows for every supported CPython version.

Results for 0.1.0, from its release run: all 11 test modules pass on
CPython 3.10 to 3.15 on Linux (x86-64), macOS (arm64) and Windows (x64),
and on the oldest and newest of those versions on Linux (aarch64), macOS
(x86-64) and Windows (arm64; 3.11 and 3.15, as there is no 3.10 for it),
each with the test files of its own interpreter version. The
allocation-limit tests skip, as on a libexpat before 2.7.2, and 3.15's
`test_error_path_no_crash` is left out: it injects failures into Python's
allocator, which the parser's Rust allocations don't go through.
