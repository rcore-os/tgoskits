import csv
import io
import unittest


class CsvTests(unittest.TestCase):
    def test_dictionary(self):
        rows = csv.DictReader(["name,age", "Ann,21"])
        self.assertEqual(next(rows), {"name": "Ann", "age": "21"})

    def test_write_dict(self):
        buf = io.StringIO()
        writer = csv.DictWriter(buf, ["x", "y"], lineterminator="\n")
        writer.writeheader()
        writer.writerow({"y": 2})
        self.assertEqual(buf.getvalue(), "x,y\n,2\n")

    def test_delimiter(self):
        self.assertEqual(next(csv.reader(["a|b|"], delimiter="|")), ["a", "b", ""])

    def test_escape(self):
        self.assertEqual(next(csv.reader([r"a\,b,c"], escapechar="\\")), ["a,b", "c"])

    def test_skip_space(self):
        self.assertEqual(next(csv.reader(["a,  b"], skipinitialspace=True)), ["a", "b"])

    def test_missing(self):
        rows = csv.DictReader(["a,b", "x"])
        self.assertEqual(next(rows), {"a": "x", "b": None})

    def test_extra_columns(self):
        writer = csv.DictWriter(io.StringIO(), ["x"])
        with self.assertRaises(ValueError):
            writer.writerow({"y": 2})

    def test_unclosed_quote(self):
        with self.assertRaises(csv.Error):
            list(csv.reader(['"ab'], strict=True))

    def test_csv_quoted_multiline_field(self):
        buf = io.StringIO(newline="")
        row = ["x,y", 'a"b', "two\nlines", ""]
        csv.writer(buf).writerow(row)
        self.assertEqual(buf.getvalue(), '"x,y","a""b","two\nlines",\r\n')
        buf.seek(0)
        self.assertEqual(list(csv.reader(buf)), [row])


if __name__ == "__main__":
    unittest.main()
