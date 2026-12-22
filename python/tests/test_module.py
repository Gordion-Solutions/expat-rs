"""The module's own attributes: ``__version__`` is the package's version as
installed, and ``features`` says what this build does, as libexpat 2.7.1's
list would.

    python -m unittest discover -s tests
"""

import importlib.metadata
import unittest

import expat_rs


class VersionTests(unittest.TestCase):
    def test_version(self):
        self.assertEqual(expat_rs.__version__, importlib.metadata.version("expat-rs"))

    def test_features(self):
        self.assertEqual(expat_rs.features, [
            ("sizeof(XML_Char)", 1),
            ("sizeof(XML_LChar)", 1),
            ("XML_NS", 0),
            ("XML_BLAP_MAX_AMP", 100),
            ("XML_BLAP_ACT_THRES", 8388608),
            ("XML_GE", 0),
        ])


if __name__ == "__main__":
    unittest.main()
