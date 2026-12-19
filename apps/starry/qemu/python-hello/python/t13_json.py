import json
import unittest


class JsonTests(unittest.TestCase):
    def test_sorted_keys(self):
        self.assertEqual(json.dumps({"z": 1, "a": 2}, sort_keys=True), '{"a": 2, "z": 1}')

    def test_ascii_escape(self):
        self.assertEqual(json.dumps("中"), '"\\u4e2d"')

    def test_indent(self):
        self.assertEqual(json.dumps([1], indent=2), "[\n  1\n]")

    def test_tuple_to_list(self):
        self.assertEqual(json.loads(json.dumps((1, 2))), [1, 2])

    def test_exact_number(self):
        self.assertEqual(json.loads("1.20", parse_float=str), "1.20")

    def test_custom_encoder(self):
        self.assertEqual(json.dumps({2, 1}, default=sorted), "[1, 2]")

    def test_duplicate_keys(self):
        self.assertEqual(
            json.loads('{"a":1,"a":2}', object_pairs_hook=list),
            [("a", 1), ("a", 2)],
        )

    def test_nonfinite(self):
        with self.assertRaises(ValueError):
            json.dumps(float("nan"), allow_nan=False)

    def test_unsupported(self):
        with self.assertRaises(TypeError):
            json.dumps(b"abc")

    def test_circular(self):
        data = []
        data.append(data)
        with self.assertRaises(ValueError):
            json.dumps(data)

    def test_json_nested_and_unicode(self):
        data = {"消息": [True, None, {"code": 2**65}]}
        encoded = json.dumps(data, ensure_ascii=False, separators=(",", ":"))
        self.assertEqual(encoded, '{"消息":[true,null,{"code":36893488147419103232}]}')
        decoded = json.loads(encoded)
        self.assertEqual(decoded, data)
        self.assertIs(decoded["消息"][0], True)

    def test_json_rejects_trailing_comma(self):
        with self.assertRaises(json.JSONDecodeError) as error:
            json.loads("[1,]")

        self.assertEqual(error.exception.pos, 3)


if __name__ == "__main__":
    unittest.main()
