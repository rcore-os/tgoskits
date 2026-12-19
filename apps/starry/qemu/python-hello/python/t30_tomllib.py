import tomllib
import unittest


class TomllibTests(unittest.TestCase):
    def test_dotted_key(self):
        self.assertEqual(tomllib.loads("app.port=8080"), {"app": {"port": 8080}})

    def test_number_formats(self):
        self.assertEqual(tomllib.loads("hex=0x10\nn=1_000"), {"hex": 16, "n": 1000})

    def test_float_parser(self):
        self.assertEqual(tomllib.loads("n=1.20", parse_float=str), {"n": "1.20"})

    def test_local_date(self):
        self.assertEqual(tomllib.loads("d=2024-02-29")["d"].isoformat(), "2024-02-29")

    def test_array_of_tables(self):
        data = tomllib.loads("[[task]]\nid=1\n[[task]]\nid=2")
        self.assertEqual(data["task"], [{"id": 1}, {"id": 2}])

    def test_escapes(self):
        self.assertEqual(tomllib.loads(r'x="a\nb"')["x"], "a\nb")

    def test_inline_table(self):
        self.assertEqual(tomllib.loads("p={x=1,y=2}"), {"p": {"x": 1, "y": 2}})

    def test_invalid_array(self):
        with self.assertRaises(tomllib.TOMLDecodeError):
            tomllib.loads("a=[1,")

    def test_toml_nested_values_and_duplicate_key(self):
        result = tomllib.loads('[app]\nname="测试"\nports=[80, 443]\nenabled=true')
        self.assertEqual(
            result, {"app": {"name": "测试", "ports": [80, 443], "enabled": True}}
        )
        with self.assertRaises(tomllib.TOMLDecodeError):
            tomllib.loads("x=1\nx=2")


if __name__ == "__main__":
    unittest.main()
