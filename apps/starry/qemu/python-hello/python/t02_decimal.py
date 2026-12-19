import decimal
import unittest
from decimal import Decimal, ROUND_HALF_EVEN, localcontext


class DecimalTests(unittest.TestCase):
    def test_exact_sum(self):
        self.assertEqual(Decimal("0.1") + Decimal("0.2"), Decimal("0.3"))

    def test_money(self):
        self.assertEqual(Decimal("1.20") * 3 - Decimal("0.60"), Decimal(3))

    def test_ratio(self):
        self.assertEqual(Decimal("1.25").as_integer_ratio(), (5, 4))

    def test_scale(self):
        self.assertEqual(Decimal("12.34").scaleb(2), Decimal(1234))

    def test_sqrt(self):
        self.assertEqual(Decimal("2.25").sqrt(), Decimal("1.5"))

    def test_normalize(self):
        self.assertEqual(str(Decimal("1.2300").normalize()), "1.23")

    def test_divide_zero(self):
        with self.assertRaises(decimal.DivisionByZero):
            Decimal(1) / Decimal(0)

    def test_special(self):
        self.assertTrue(Decimal("NaN").is_nan())
        self.assertTrue(Decimal("-Infinity").is_signed())

    def test_precision(self):
        with localcontext() as ctx:
            ctx.prec = 3
            self.assertEqual(Decimal(2) / 3, Decimal("0.667"))

    def test_decimal_invoice_rounding(self):
        with localcontext() as ctx:
            ctx.rounding = ROUND_HALF_EVEN
            cent = Decimal("0.01")
            self.assertEqual(Decimal("1.225").quantize(cent), Decimal("1.22"))
            self.assertEqual(Decimal("1.235").quantize(cent), Decimal("1.24"))


if __name__ == "__main__":
    unittest.main()
