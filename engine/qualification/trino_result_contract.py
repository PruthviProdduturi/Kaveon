"""Pure result/error equivalence checks shared by local and AKS gates."""
from datetime import datetime, date, time
import math
import re


def equivalent(left, right):
    """Compare decoded protocol values without Python's lossy edge cases.

    Python considers booleans integers, aware datetimes with equal instants
    equal even when their offsets differ, and NaN unequal to itself. The
    client contract preserves scalar/container types, the displayed temporal
    offset, and NaN equality explicitly.
    """
    if type(left) is not type(right):
        return False
    if isinstance(left, float):
        if math.isnan(left):
            return math.isnan(right)
        return left == right
    if isinstance(left, (datetime, date, time)):
        return left.isoformat() == right.isoformat()
    if isinstance(left, dict):
        if len(left) != len(right):
            return False
        unmatched = list(right.items())
        for key, value in left.items():
            index = next((i for i, (candidate, _) in enumerate(unmatched)
                          if type(candidate) is type(key) and candidate == key), None)
            if index is None:
                return False
            _, other_value = unmatched.pop(index)
            if not equivalent(value, other_value):
                return False
        return True
    if isinstance(left, (list, tuple)):
        return len(left) == len(right) and all(equivalent(a, b) for a, b in zip(left, right))
    return left == right


def normalize_error_message(message):
    """Collapse whitespace; canonicalize only the known divide-by-zero pair."""
    normalized = " ".join(str(message).strip().split())
    division = re.sub(r"^arrow:\s*", "", normalized.casefold())
    division = re.sub(r"\s+error[.!]?$", "", division)
    division = re.sub(r"[.!]+$", "", division)
    if division in {"divide by zero", "division by zero"}:
        return "division by zero"
    return normalized


def expected_error_matches(actual, expected):
    """Require every declared expected error field; permit extra diagnostics."""
    if not isinstance(actual, dict) or not isinstance(expected, dict):
        return False
    return all(key in actual and equivalent(actual[key], value) for key, value in expected.items())


def results_match(left, right):
    """Require exact errors, schema semantics, and decoded row values."""
    if "client_error" in left or "client_error" in right:
        return False
    if not equivalent(left.get("error"), right.get("error")):
        return False
    if "error" in left or "error" in right:
        return "error" in left and "error" in right
    return (columns_equivalent(left.get("columns"), right.get("columns"))
            and equivalent(left.get("rows"), right.get("rows"))
            and "client_decode_error" not in left
            and "client_decode_error" not in right)


def columns_equivalent(left, right):
    if not isinstance(left, list) or not isinstance(right, list) or len(left) != len(right):
        return False
    for first, second in zip(left, right):
        if not isinstance(first, dict) or not isinstance(second, dict):
            return False
        if first.keys() != second.keys():
            return False
        if first.get("name") != second.get("name"):
            return False
        first_type = first.get("type")
        second_type = second.get("type")
        if not isinstance(first_type, str) or not isinstance(second_type, str):
            return False
        if first_type.casefold() != second_type.casefold():
            return False
        first_signature = {key: value for key, value in first.items() if key != "type"}
        second_signature = {key: value for key, value in second.items() if key != "type"}
        if not equivalent(first_signature, second_signature):
            return False
    return True
