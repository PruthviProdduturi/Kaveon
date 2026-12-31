import unittest

if __package__:
    from .random_contract import COUNT, valid
else:
    from random_contract import COUNT, valid


class RandomContractTests(unittest.TestCase):
    def test_integer_contract(self):
        def check(values):
            return valid({"columns": [{"type": "integer"}], "rows": [[v] for v in values]},
                         "integer", -2, 2)

        draws = [-2, 1] * (COUNT // 2)
        self.assertTrue(check(draws))
        for invalid in (None, True, 0.5, -3, 2):
            self.assertFalse(check([invalid] + draws[1:]))
        self.assertFalse(check(draws[:-1]))
        self.assertFalse(check([0] * COUNT))
        self.assertFalse(valid({"error": {}}, "integer", -2, 2))
