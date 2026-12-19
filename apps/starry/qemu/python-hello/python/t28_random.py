import random
import unittest


class RandomTests(unittest.TestCase):
    def test_seed_reset(self):
        rng = random.Random(1)
        value = rng.getrandbits(16)
        rng.seed(1)
        self.assertEqual(rng.getrandbits(16), value)

    def test_range_step(self):
        rng = random.Random(1)
        self.assertIn(rng.randrange(2, 10, 2), [2, 4, 6, 8])

    def test_single_value(self):
        self.assertEqual(random.Random(1).randint(7, 7), 7)

    def test_empty_choice(self):
        with self.assertRaises(IndexError):
            random.Random(1).choice([])

    def test_weights(self):
        self.assertEqual(random.Random(2).choices("ab", weights=[0, 1], k=3), ["b"] * 3)

    def test_oversample(self):
        with self.assertRaises(ValueError):
            random.Random(1).sample([1], 2)

    def test_shuffle(self):
        items = list(range(8))
        random.Random(42).shuffle(items)
        self.assertCountEqual(items, range(8))
        self.assertNotEqual(items, list(range(8)))

    def test_invalid_range(self):
        with self.assertRaises(ValueError):
            random.Random(1).randrange(5, 5)

    def test_seeded_random_state_replay(self):
        rng = random.Random(42)
        self.assertEqual(rng.random(), 0.6394267984578837)
        checkpoint = rng.getstate()
        first = rng.sample(range(10), 10)
        self.assertEqual(sorted(first), list(range(10)))
        rng.setstate(checkpoint)
        self.assertEqual(rng.sample(range(10), 10), first)


if __name__ == "__main__":
    unittest.main()
