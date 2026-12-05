import unittest

from solver import inclusive_sum


class InclusiveSumTests(unittest.TestCase):
    def test_nonnegative(self):
        for n in (0, 1, 3, 10, 100):
            self.assertEqual(inclusive_sum(n), n * (n + 1) // 2)

    def test_negative(self):
        with self.assertRaises(ValueError):
            inclusive_sum(-1)


if __name__ == "__main__":
    unittest.main()
