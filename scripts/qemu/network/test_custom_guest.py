"""Pure transaction evidence checks, without a VM or service manager."""
import unittest

from custom_guest import validate_rollback


class RollbackTests(unittest.TestCase):
    def setUp(self):
        self.evidence = dict(transaction='candidate', boot='first', fault='timeout',
                             deadline='2026-01-01T00:10:00Z')
        self.tx = dict(transaction_id='candidate', phase='rolled_back', updated_at=self.evidence['deadline'])

    def test_timeout_requires_same_boot_and_real_deadline(self):
        validate_rollback(self.evidence, self.tx, 'first')
        for change in [dict(transaction_id='previous'), dict(phase='failed'),
                       dict(updated_at='2026-01-01T00:09:59Z')]:
            with self.assertRaises(AssertionError):
                validate_rollback(self.evidence, self.tx | change, 'first')
        with self.assertRaises(AssertionError):
            validate_rollback(self.evidence, self.tx, 'second')

    def test_powercut_must_recover_on_new_boot_before_deadline(self):
        self.evidence['fault'] = 'powercut'
        with self.assertRaises(AssertionError):
            validate_rollback(self.evidence, self.tx, 'second')
        self.tx['updated_at'] = '2026-01-01T00:01:00Z'
        with self.assertRaises(AssertionError):
            validate_rollback(self.evidence, self.tx, 'first')
        validate_rollback(self.evidence, self.tx, 'second')
