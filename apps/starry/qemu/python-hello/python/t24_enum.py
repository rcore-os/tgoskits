import enum
import unittest


class EnumTests(unittest.TestCase):
    def test_by_name(self):
        Color = enum.Enum("Color", "RED BLUE")
        self.assertIs(Color["BLUE"], Color(2))

    def test_unknown_name(self):
        Color = enum.Enum("Color", "RED BLUE")
        with self.assertRaises(KeyError):
            Color["GREEN"]

    def test_auto(self):
        class Level(enum.Enum):
            LOW = enum.auto()
            HIGH = enum.auto()

        self.assertEqual(Level.HIGH.value, 2)

    def test_integer(self):
        Code = enum.IntEnum("Code", {"OK": 200})
        self.assertEqual(Code.OK + 1, 201)

    def test_flags(self):
        Access = enum.Flag("Access", "READ WRITE")
        both = Access.READ | Access.WRITE
        self.assertIn(Access.READ, both)
        self.assertEqual(both & ~Access.READ, Access.WRITE)

    def test_invalid_flag(self):
        Access = enum.Flag("Access", "READ WRITE")
        with self.assertRaises(ValueError):
            Access(4)

    def test_unique(self):
        Alias = enum.Enum("Alias", {"A": 1, "B": 1})
        with self.assertRaises(ValueError):
            enum.unique(Alias)

    def test_ordered(self):
        Color = enum.Enum("Color", "RED BLUE")
        self.assertEqual([c.name for c in reversed(Color)], ["BLUE", "RED"])

    def test_enum_alias_lookup(self):
        class State(enum.Enum):
            IDLE = 0
            READY = 1
            AVAILABLE = 1

        self.assertIs(State(1), State.AVAILABLE)
        self.assertEqual(list(State), [State.IDLE, State.READY])
        with self.assertRaises(ValueError):
            State(2)


if __name__ == "__main__":
    unittest.main()
