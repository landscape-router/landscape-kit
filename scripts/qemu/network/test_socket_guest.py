"""Check the VM assertions without a daemon or access to host paths."""
from contextlib import contextmanager
from io import BytesIO
import json
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import Mock, patch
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
            client = Mock()
            client.sendfile.side_effect = lambda stream: self.assertEqual(stream.read(), path.read_bytes())

            @contextmanager
            def exchange(version, method, params):
                if version == 2:
                    self.assertEqual((method, params), (preview['kind'] + '.upload', {'size': 9}))
                    frames = [dict(ready=True, upload_id=uid), preview]
                elif method == 'upload.preview':
                    self.assertEqual(params, {'upload_id': uid})
                    frames = [preview]
                else:
                    self.assertEqual(method, preview['kind'] + '.apply')
                    self.assertNotIn('authorize_root_execution', params)
                    yield client, BytesIO(b'{"success":false,"error":{"code":"confirmation_required"}}\n')
                    return
                yield client, BytesIO(b''.join(json.dumps(dict(success=True, result=r)).encode() + b'\n'
                                               for r in frames))

            with patch.object(guest, 'connection', exchange):
                for kind in ('package', 'backup'):
                    preview['kind'] = kind
                    approval = guest.upload(kind, path)
                    self.assertTrue(approval['authorize_root_execution'])
                    self.assertEqual(approval.get('allow_same_version', False), kind == 'package')
                    client.shutdown.assert_called_with(socket.SHUT_WR)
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
