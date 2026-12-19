import collections
import unittest
from collections import Counter, deque


class CollectionsTests(unittest.TestCase):
    def test_frequencies(self):
        self.assertEqual(Counter("abbc").most_common(1), [("b", 2)])

    def test_counter_math(self):
        counts = Counter("aba")
        counts.subtract("abc")
        self.assertEqual(counts["c"], -1)
        self.assertEqual(+counts, {"a": 1})

    def test_rotate(self):
        queue = deque([1, 2, 3])
        queue.rotate(1)
        self.assertEqual(list(queue), [3, 1, 2])

    def test_empty_queue(self):
        with self.assertRaises(IndexError):
            deque().popleft()

    def test_grouping(self):
        groups = collections.defaultdict(list)
        groups["A"].append(1)
        self.assertEqual(groups["A"], [1])
        self.assertEqual(groups["B"], [])

    def test_ordered(self):
        items = collections.OrderedDict(a=1, b=2)
        items.move_to_end("a")
        self.assertEqual(items.popitem(last=False), ("b", 2))

    def test_layered(self):
        config = collections.ChainMap({}, {"port": 80})
        config["port"] = 443
        self.assertEqual(config["port"], 443)
        self.assertEqual(config.parents["port"], 80)

    def test_named_tuple(self):
        Point = collections.namedtuple("Point", "x y")
        point = Point(1, 2)
        self.assertEqual(point._replace(x=3), (3, 2))
        self.assertEqual(point.x, 1)

    def test_sliding_window_counts(self):
        window = deque("abb", maxlen=3)
        window.extend("cb")
        self.assertEqual(list(window), ["b", "c", "b"])
        self.assertEqual(Counter(window) - Counter("ac"), {"b": 2})


if __name__ == "__main__":
    unittest.main()
