import operator
import unittest


class OperatorTests(unittest.TestCase):
    def test_arithmetic(self):
        self.assertEqual(operator.add(2, 3), 5)
        self.assertEqual(operator.floordiv(-7, 3), -3)
        self.assertEqual(operator.mod(-7, 3), 2)

    def test_zero_division(self):
        with self.assertRaises(ZeroDivisionError):
            operator.truediv(1, 0)

    def test_compare(self):
        self.assertTrue(operator.lt(1, 2))
        self.assertFalse(operator.eq(1, "1"))

    def test_bit_mask(self):
        self.assertEqual(operator.and_(0b110, 0b011), 2)
        self.assertEqual(operator.xor(3, 1), 2)

    def test_membership(self):
        self.assertTrue(operator.contains("abc", "b"))
        self.assertEqual(operator.indexOf("abc", "c"), 2)

    def test_attribute(self):
        self.assertEqual(operator.attrgetter("imag")(1 + 2j), 2)

    def test_method(self):
        self.assertEqual(operator.methodcaller("replace", "a", "x")("abc"), "xbc")

    def test_in_place(self):
        items = [1]
        self.assertIs(operator.iadd(items, [2]), items)
        self.assertEqual(items, [1, 2])

    def test_operator_multi_key_sort(self):
        records = [("b", 1), ("a", 2), ("a", 1)]
        self.assertEqual(sorted(records, key=operator.itemgetter(1, 0)),
                         [("a", 1), ("b", 1), ("a", 2)])


if __name__ == "__main__":
    unittest.main()
