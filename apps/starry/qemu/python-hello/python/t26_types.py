import types
import unittest


class TypesTests(unittest.TestCase):
    def test_namespace(self):
        a = types.SimpleNamespace(x=1)
        a.y = 2
        self.assertEqual(a, types.SimpleNamespace(y=2, x=1))

    def test_absent_attribute(self):
        with self.assertRaises(AttributeError):
            getattr(types.SimpleNamespace(), "missing")

    def test_dynamic_class(self):
        Items = types.new_class("Items", (list,))
        self.assertIsInstance(Items(), list)
        self.assertEqual(Items([1]) + [2], [1, 2])

    def test_bound_method(self):
        obj = types.SimpleNamespace(value=3)
        add = types.MethodType(lambda obj, n: obj.value + n, obj)
        self.assertEqual(add(4), 7)

    def test_function(self):
        def double(x):
            return 2 * x

        f = types.FunctionType(double.__code__, {})
        self.assertEqual(f(4), 8)

    def test_generator(self):
        seq = (n * 2 for n in range(2))
        self.assertIsInstance(seq, types.GeneratorType)
        self.assertEqual(list(seq), [0, 2])

    def test_generic_alias(self):
        self.assertEqual(types.GenericAlias(list, int), list[int])

    def test_view_keys(self):
        obj = {"a": 1}
        view = types.MappingProxyType(obj)
        del obj["a"]
        with self.assertRaises(KeyError):
            view["a"]

    def test_mapping_proxy_tracks_source(self):
        source = {"k": 1}
        view = types.MappingProxyType(source)
        source["k"] = 2
        self.assertEqual(view["k"], 2)
        with self.assertRaises(TypeError):
            view["k"] = 3

        self.assertEqual(source["k"], 2)


if __name__ == "__main__":
    unittest.main()
