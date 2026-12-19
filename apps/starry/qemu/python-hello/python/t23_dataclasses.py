import dataclasses
import unittest


class DataclassesTests(unittest.TestCase):
    def test_replace(self):
        @dataclasses.dataclass
        class Item:
            price: int

        old = Item(3)
        new = dataclasses.replace(old, price=5)
        self.assertEqual((old.price, new.price), (3, 5))

    def test_frozen(self):
        @dataclasses.dataclass(frozen=True)
        class Point:
            x: int

        point = Point(1)
        with self.assertRaises(dataclasses.FrozenInstanceError):
            setattr(point, "x", 3)

    def test_ordering(self):
        @dataclasses.dataclass(order=True)
        class Score:
            value: int

        self.assertLess(Score(1), Score(2))

    def test_tuple(self):
        Point = dataclasses.make_dataclass("Point", ["x", "y"])
        self.assertEqual(dataclasses.astuple(Point(1, 2)), (1, 2))

    def test_fields(self):
        Item = dataclasses.make_dataclass("Item", ["key", "value"])
        self.assertEqual([f.name for f in dataclasses.fields(Item)], ["key", "value"])

    def test_ignored_field(self):
        @dataclasses.dataclass
        class Row:
            key: int
            note: str = dataclasses.field(compare=False)

        self.assertEqual(Row(1, "a"), Row(1, "b"))

    def test_post_init(self):
        @dataclasses.dataclass
        class Label:
            name: str
            def __post_init__(self):
                self.name = self.name.strip()

        self.assertEqual(Label(" a ").name, "a")

    def test_required(self):
        Item = dataclasses.make_dataclass("Item", ["key"])
        with self.assertRaises(TypeError):
            Item()

    def test_dataclass_defaults_and_export(self):
        @dataclasses.dataclass
        class Batch:
            items: list = dataclasses.field(default_factory=list)

        first, second = Batch(), Batch()
        first.items.append("A")
        exported = dataclasses.asdict(first)
        first.items.append("B")
        self.assertEqual(exported, {"items": ["A"]})
        self.assertEqual(second.items, [])


if __name__ == "__main__":
    unittest.main()
