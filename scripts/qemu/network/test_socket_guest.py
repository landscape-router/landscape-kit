"""Check the VM assertions without a daemon or access to host paths."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import MagicMock, patch
from uuid import uuid4

import socket_guest as guest


class UploadEvidenceTests(unittest.TestCase):
    def test_client_checks_preview_and_does_not_approve_in_the_upload_step(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(guest, 'OPS', Path(tmp)), \
                patch.object(guest, 'JOURNEY', Path(tmp)):
            path = Path(tmp) / 'input'
            path.write_bytes(b'payload\x00\n')
            (Path(tmp) / 'backup-id').write_text('external')
            uid = str(uuid4())
            preview = dict(version=guest.VERSION, upload_id=uid, size=path.stat().st_size,
                           sha256=guest.digest(path), frontend='package', same_version=True,
                           backup_id='external')
            client = MagicMock()
            client.sock.sendfile.side_effect = lambda stream: self.assertEqual(stream.read(), path.read_bytes())
            response = client.getresponse.return_value.__enter__.return_value

            def exchange(method, route, body, headers):
                if route == '/v1/uploads':
                    self.assertEqual((method, json.loads(body)), ('POST', {'kind': preview['kind'], 'size': 9}))
                    response.status, value = 201, dict(upload_id=uid)
                elif route == f'/v1/uploads/{uid}':
                    self.assertEqual(method, 'GET')
                    response.status, value = 200, preview
                else:
                    self.assertEqual((method, route), ('POST', f'/v1/uploads/{uid}/apply'))
                    self.assertEqual(json.loads(body)['kind'], preview['kind'])
                    self.assertNotIn('authorize_root_execution', json.loads(body))
                    response.status, value = 409, {'error': {'code': 'confirmation_required'}}
                response.read.return_value = json.dumps(value).encode()

            def content():
                client.putrequest.assert_called_with('PUT', f'/v1/uploads/{uid}/content')
                client.putheader.assert_any_call('Content-Length', '9')
                response.status = 200
                response.read.return_value = json.dumps(preview).encode()

            client.request.side_effect = exchange
            client.endheaders.side_effect = content
            with patch.object(guest, 'Daemon', return_value=client):
                for kind in ('package', 'backup'):
                    preview['kind'] = kind
                    approval = guest.upload(kind, path)
                    self.assertTrue(approval['authorize_root_execution'])
                    self.assertEqual(approval.get('allow_same_version', False), kind == 'package')
                    client.sock.sendfile.assert_called_once()
                    client.sock.sendfile.reset_mock()
                preview['sha256'] = '0' * 64
                with self.assertRaisesRegex(AssertionError, 'preview'):
                    guest.upload('backup', path)

    def test_rollback_requires_correct_exit_code_and_input_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(guest, 'OPS', Path(tmp)), \
                patch.object(guest, 'status') as status:
            result = dict(kind='custom', status='failed', stage='finished', exit_code=5)
            status.return_value = result | dict(exit_code=1)
            with self.assertRaisesRegex(AssertionError, 'exit code'):
                guest.wait('task', 'custom', 'failed', 5)
            status.return_value = result
            path = Path(tmp) / 'task.pkg'
            path.touch()
            with self.assertRaisesRegex(AssertionError, 'leaked'):
                guest.wait('task', 'custom', 'failed', 5)
            path.unlink()
            self.assertEqual(guest.wait('task', 'custom', 'failed', 5), result)


class TakeoverHandoffTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        for name in ('OPS', 'TX', 'HANDOFF', 'STATE'):
            self.enterContext(patch.object(guest, name, root / name))
        guest.OPS.mkdir()
        guest.TX.mkdir()
        self.target = dict(transaction_id='tx', operation_id='install', deadline='deadline')
        guest.HANDOFF.write_text(json.dumps(dict(instance='old', supervisor=10, child=11, target=self.target)))
        self.pending = dict(self.target, kind='network', restore=False, phase='awaiting_network_confirmation',
                            available_actions=['rollback', 'confirm'])
        self.snapshot = dict(daemon_id='replacement', pending_confirmation=self.pending)
        self.enterContext(patch.object(guest, 'await_replacement'))
        self.enterContext(patch.object(guest, 'request', return_value=self.snapshot))
        self.cli = self.enterContext(patch.object(guest, 'cli'))
        self.wait = self.enterContext(patch.object(guest, 'wait'))

    def test_interrupt_saves_only_an_actionable_install_before_stopping_the_child(self):
        with patch.object(guest, 'pid', return_value=10), patch.object(guest, 'daemon_pid', return_value=11), \
                patch.object(guest, 'status', return_value=dict(kind='install', status='awaiting_confirmation')), \
                patch.object(guest, 'interrupt_daemon') as stop:
            with patch.dict(self.pending, {'available_actions': []}), self.assertRaises(AssertionError):
                guest.interrupt_takeover()
            stop.assert_not_called()
            guest.interrupt_takeover()
            stop.assert_called_once_with(11)
            self.assertEqual(guest.read(guest.HANDOFF), dict(instance='replacement', supervisor=10,
                                                            child=11, target=self.target))

    def test_handoff_refuses_stale_or_changed_confirmation_before_submission(self):
        self.snapshot['daemon_id'] = 'old'
        with self.assertRaisesRegex(AssertionError, 'stale'):
            guest.confirm_takeover()
        self.snapshot['daemon_id'] = 'new'
        for key, value in [('transaction_id', 'other'), ('operation_id', 'other'),
                           ('deadline', 'extended'), ('available_actions', [])]:
            with self.subTest(key=key), patch.dict(self.pending, {key: value}), self.assertRaises(AssertionError):
                guest.confirm_takeover()
        self.cli.assert_not_called()

    def test_handoff_pins_the_transaction_and_checks_both_receipts(self):
        guest.STATE.write_text(json.dumps(dict(last_transaction_id='tx')))
        (guest.TX / 'tx.json').write_text(json.dumps(dict(phase='committed')))
        record = dict(id='decision', kind='network_confirm', network_transaction='tx')
        (guest.OPS / 'decision.json').write_text(json.dumps(record))
        guest.confirm_takeover()
        self.cli.assert_called_once_with('network', 'confirm', '--transaction', 'tx')
        self.wait.assert_any_call('install', 'install', 'succeeded')
        self.wait.assert_any_call('decision', 'network_confirm', 'succeeded')
        (guest.OPS / 'extra.json').write_text(json.dumps(record | dict(id='other')))
        with self.assertRaisesRegex(AssertionError, 'duplicate decision'):
            guest.confirm_takeover()
