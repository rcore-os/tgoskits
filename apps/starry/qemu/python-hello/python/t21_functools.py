import functools
import unittest


class FunctoolsTests(unittest.TestCase):
    def test_reduce(self):
        self.assertEqual(functools.reduce(int.__add__, [1, 2, 3], 10), 16)

    def test_empty_reduce(self):
        with self.assertRaises(TypeError):
            functools.reduce(max, [])

    def test_partial(self):
        binary = functools.partial(int, base=2)
        self.assertEqual(binary("101"), 5)

    def test_cache(self):
        build = functools.cache(list)
        self.assertIs(build("abc"), build("abc"))
        build.cache_clear()
        self.assertEqual(build.cache_info().currsize, 0)

    def test_cached_property(self):
        class Example:
            @functools.cached_property
            def items(self):
                return []

        obj = Example()
        obj.items.append(1)
        self.assertEqual(obj.items, [1])
        del obj.items
        self.assertEqual(obj.items, [])

    def test_wraps(self):
        @functools.wraps(len)
        def count(items):
            return len(items)

        self.assertEqual(count.__name__, "len")
        self.assertIs(count.__wrapped__, len)

    def test_dispatch(self):
        convert = functools.singledispatch(str)
        convert.register(int, hex)
        self.assertEqual(convert(16), "0x10")
        self.assertEqual(convert(2.5), "2.5")

    def test_comparison(self):
        key = functools.cmp_to_key(lambda a, b: b - a)
        self.assertEqual(sorted([1, 3, 2], key=key), [3, 2, 1])

    def test_lru_cache_eviction(self):
        calls = []

        @functools.lru_cache(maxsize=2)
        def square(value):
            calls.append(value)
            return value * value

        self.assertEqual([square(x) for x in (1, 2, 1, 3, 2)], [1, 4, 1, 9, 4])
        self.assertEqual(calls, [1, 2, 3, 2])


if __name__ == "__main__":
    unittest.main()
