"""Entity expansion is bounded as libexpat bounds it: a document that
expands entities a lot but in proportion to its size parses, and a
billion-laughs document is rejected.

    python -m unittest discover -s tests
"""

import unittest

import expat_rs

ENTITY = "<!DOCTYPE d [<!ENTITY e 'some replacement text'>]>"


class ExpansionTests(unittest.TestCase):
    def test_many_references_in_proportion(self):
        # 2.1 MiB expanded from a 1.4 MiB document: a factor of about 2.5,
        # well under libexpat's 100.
        n = 100_000
        doc = (ENTITY + "<d>" + "<i>&e;</i>" * n + "</d>").encode()
        seen = []
        p = expat_rs.ParserCreate()
        p.CharacterDataHandler = seen.append
        p.Parse(doc, True)
        self.assertEqual(len("".join(seen)), n * len("some replacement text"))

    def test_billion_laughs_rejected(self):
        decls = "<!ENTITY a0 'xxxxxxxxxx'>" + "".join(
            f"<!ENTITY a{i} '{('&a%d;' % (i - 1)) * 10}'>" for i in range(1, 9))
        doc = f"<!DOCTYPE d [{decls}]><d>&a8;</d>".encode()
        with self.assertRaisesRegex(expat_rs.ExpatError, "amplification"):
            expat_rs.ParserCreate().Parse(doc, True)


if __name__ == "__main__":
    unittest.main()
