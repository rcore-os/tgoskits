import configparser
import unittest


class ConfigparserTests(unittest.TestCase):
    def test_override(self):
        config = configparser.ConfigParser()
        config.read_string("[s]\nx=1")
        config.read_string("[s]\nx=3")
        self.assertEqual(config.getint("s", "x"), 3)

    def test_fallback(self):
        config = configparser.ConfigParser()
        self.assertEqual(config.get("app", "key", fallback="default"), "default")

    def test_normalize(self):
        config = configparser.ConfigParser()
        config.read_dict({"app": {"Name": "A"}})
        self.assertEqual(config["app"]["name"], "A")

    def test_multiline(self):
        config = configparser.ConfigParser()
        config.read_string("[s]\nx=one\n  two")
        self.assertEqual(config["s"]["x"], "one\ntwo")

    def test_missing(self):
        config = configparser.ConfigParser()
        with self.assertRaises(configparser.NoSectionError):
            config.get("absent", "x")

    def test_invalid_boolean(self):
        config = configparser.ConfigParser()
        config.read_string("[s]\nx=maybe")
        with self.assertRaises(ValueError):
            config.getboolean("s", "x")

    def test_remove(self):
        config = configparser.ConfigParser()
        config.read_string("[s]\nx=1")
        self.assertTrue(config.remove_option("s", "x"))
        self.assertNotIn("x", config["s"])

    def test_bad_header(self):
        with self.assertRaises(configparser.MissingSectionHeaderError):
            configparser.ConfigParser().read_string("x=1")

    def test_ini_interpolation_and_types(self):
        config = configparser.ConfigParser()
        config.read_string(
            "[DEFAULT]\nbase=/srv\n[app]\npath=%(base)s/log\nenabled=yes"
        )
        self.assertEqual(config["app"]["path"], "/srv/log")
        self.assertIs(config.getboolean("app", "enabled"), True)
        with self.assertRaises(configparser.DuplicateOptionError):
            config.read_string("[other]\nx=1\nx=2")


if __name__ == "__main__":
    unittest.main()
