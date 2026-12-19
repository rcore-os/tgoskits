import graphlib
import unittest


class GraphlibTests(unittest.TestCase):
    def test_chain(self):
        graph = {"run": ["build"], "build": ["read"]}
        self.assertEqual(
            list(graphlib.TopologicalSorter(graph).static_order()),
            ["read", "build", "run"],
        )

    def test_empty(self):
        self.assertEqual(list(graphlib.TopologicalSorter().static_order()), [])

    def test_independent(self):
        graph = graphlib.TopologicalSorter({"a": [], "b": []})
        self.assertCountEqual(graph.static_order(), ["a", "b"])

    def test_duplicate_edges(self):
        graph = graphlib.TopologicalSorter()
        graph.add("b", "a", "a")
        self.assertEqual(list(graph.static_order()), ["a", "b"])

    def test_before_prepare(self):
        with self.assertRaises(ValueError):
            graphlib.TopologicalSorter().get_ready()

    def test_late_add(self):
        graph = graphlib.TopologicalSorter()
        graph.prepare()
        with self.assertRaises(ValueError):
            graph.add("x")

    def test_premature_done(self):
        graph = graphlib.TopologicalSorter({"a": ["b"]})
        graph.prepare()
        with self.assertRaises(ValueError):
            graph.done("a")

    def test_graph_waits_for_all_dependencies(self):
        tasks = graphlib.TopologicalSorter({"link": {"a", "b"}, "run": {"link"}})
        tasks.prepare()
        self.assertCountEqual(tasks.get_ready(), ["a", "b"])
        tasks.done("a")
        self.assertEqual(tasks.get_ready(), ())
        tasks.done("b")
        self.assertEqual(tasks.get_ready(), ("link",))
        tasks.done("link")
        self.assertEqual(tasks.get_ready(), ("run",))
        tasks.done("run")
        self.assertFalse(tasks.is_active())

    def test_graph_cycle(self):
        tasks = graphlib.TopologicalSorter({"a": {"b"}, "b": {"a"}})
        with self.assertRaises(graphlib.CycleError):
            tasks.prepare()


if __name__ == "__main__":
    unittest.main()
