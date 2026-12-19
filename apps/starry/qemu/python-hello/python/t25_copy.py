import copy
import unittest


class CopyTests(unittest.TestCase):
    def test_outer_list(self):
        items = [1]
        clone = copy.copy(items)
        clone.append(2)
        self.assertEqual(items, [1])

    def test_cycle(self):
        items = []
        items.append(items)
        clone = copy.deepcopy(items)
        self.assertIs(clone[0], clone)
        self.assertIsNot(clone, items)

    def test_shared_reference(self):
        data = []
        a, b = copy.deepcopy([data, data])
        self.assertIs(a, b)
        self.assertIsNot(a, data)

    def test_custom_copy(self):
        class Label:
            def __copy__(self):
                return "copy"

        self.assertEqual(copy.copy(Label()), "copy")

    def test_custom_deepcopy(self):
        class Label:
            def __deepcopy__(self, memo):
                return "deep"

        self.assertEqual(copy.deepcopy([Label()]), ["deep"])

    def test_frozen_container(self):
        source = ([1],)
        clone = copy.deepcopy(source)
        clone[0].append(2)
        self.assertEqual(source, ([1],))

    def test_memo(self):
        item = []
        self.assertEqual(copy.deepcopy([item], {id(item): "reuse"}), ["reuse"])

    def test_unsupported(self):
        with self.assertRaises(TypeError):
            copy.copy(x for x in [])

    def test_copy_nested_mutation(self):
        original = {"queue": [1]}
        shallow = copy.copy(original)
        deep = copy.deepcopy(original)
        original["queue"].append(2)
        self.assertEqual(shallow["queue"], [1, 2])
        self.assertEqual(deep["queue"], [1])


if __name__ == "__main__":
    unittest.main()
