import heapq
import unittest


class HeapqTests(unittest.TestCase):
    def test_push_pop(self):
        heap = [2, 5]
        heapq.heappush(heap, 1)
        self.assertEqual(heapq.heappop(heap), 1)
        self.assertEqual(heap[0], 2)

    def test_replace(self):
        heap = [2, 4]
        self.assertEqual(heapq.heapreplace(heap, 1), 2)
        self.assertEqual(heap[0], 1)

    def test_empty_replace(self):
        with self.assertRaises(IndexError):
            heapq.heapreplace([], 1)

    def test_largest(self):
        self.assertEqual(heapq.nlargest(2, [1, 3, 3, 2]), [3, 3])

    def test_smallest(self):
        self.assertEqual(heapq.nsmallest(2, ["abc", "a", "bb"], key=len), ["a", "bb"])

    def test_merge(self):
        self.assertEqual(list(heapq.merge([1, 4], [], [2, 3])), [1, 2, 3, 4])

    def test_reverse_merge(self):
        self.assertEqual(list(heapq.merge([4, 2], [3, 1], reverse=True)), [4, 3, 2, 1])

    def test_ordered_tasks(self):
        heap = [(3, "run")]
        heapq.heappush(heap, (1, "build"))
        self.assertEqual(heapq.heappop(heap), (1, "build"))

    def test_heap_order_and_exhaustion(self):
        pending = [5, -1, 5, 0]
        heapq.heapify(pending)
        self.assertEqual(heapq.heappushpop(pending, 2), -1)
        self.assertEqual([heapq.heappop(pending) for _ in range(4)], [0, 2, 5, 5])
        with self.assertRaises(IndexError):
            heapq.heappop(pending)


if __name__ == "__main__":
    unittest.main()
