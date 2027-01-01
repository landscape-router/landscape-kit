"""Pure transaction evidence checks, without a VM or service manager."""
import unittest

from custom_guest import VERSION, validate_commit, validate_rejection, validate_rollback, validate_timeout_start, validate_wan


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

    def test_late_finish_cannot_hide_early_start(self):
        start = self.tx | dict(phase='rolling_back')
        validate_timeout_start(self.evidence, start)
        for change in [dict(transaction_id='stale'), dict(phase='rolled_back'),
                       dict(updated_at='2026-01-01T00:09:59Z'), dict(updated_at='2026-01-01T00:10:31Z')]:
            with self.assertRaises(AssertionError):
                validate_timeout_start(self.evidence, start | change)

    def test_rejection_requires_verification_and_automatic_rollback(self):
        tx = self.tx | dict(target_version=VERSION)
        phases = ['activating', 'verifying', 'rolling_back', 'rolled_back']
        validate_rejection(tx, phases, 5, VERSION)
        for sequence, code in [(phases, 1), (phases, 6), (phases[2:], 5),
                               (phases[::-1], 5), (phases + ['awaiting_trial_confirmation'], 5)]:
            with self.assertRaises(AssertionError):
                validate_rejection(tx, sequence, code, VERSION)

    def test_bootstrap_requires_same_commit_across_distinct_boots(self):
        tx = self.tx | dict(phase='committed', operation='install')
        state = dict(last_transaction_id='candidate', active_version=VERSION)
        validate_commit(self.evidence, tx, state, 'first', 'confirmed')
        validate_commit(self.evidence, tx, state, 'second', 'rebooted')
        for record, installed, boot in [(tx, state, 'first'), (tx, state | dict(last_transaction_id='old'), 'second'),
                                        (tx | dict(phase='rolled_back'), state, 'second'), (tx, state | dict(active_version='old'), 'second')]:
            with self.assertRaises(AssertionError):
                validate_commit(self.evidence, record, installed, boot, 'rebooted')

    def test_bootstrap_checks_live_wan_identity_address_and_gateway(self):
        mac = '52:54:00:12:34:01'
        addresses = [dict(ifname='wan', addr_info=[dict(local='10.0.2.15', prefixlen=24)])]
        routes = [dict(dev='wan', gateway='10.0.2.2')]
        validate_wan('wan', mac, addresses, routes)
        for identity, interfaces, defaults in [('other', addresses, routes), (mac, [], routes),
                                               (mac, addresses, [dict(dev='lan', gateway='10.0.2.2')])]:
            with self.assertRaises(AssertionError):
                validate_wan('wan', identity, interfaces, defaults)
