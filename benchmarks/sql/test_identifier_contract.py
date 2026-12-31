import base64
import unittest
from unittest.mock import patch
from uuid import UUID

if __package__:
    from . import identifier_contract as identifiers
else:
    import identifier_contract as identifiers


class IdentifierTests(unittest.TestCase):
    def test_replayed_batch_fails(self):
        batch = {"columns": [{"type": "uuid"}, {"type": "ObjectId"}], "rows": [
            [identifiers.compare.normalize_value(UUID(int=i, version=4)),
             base64.b64encode(i.to_bytes(12, "big")).decode()]
            for i in range(128)
        ]}
        with (patch.object(identifiers.compare, "run_query", return_value=batch),
              self.assertRaisesRegex(ValueError, "Repeated identifiers")):
            identifiers.measure(None)
