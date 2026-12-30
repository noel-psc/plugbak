from contextlib import nullcontext
from datetime import date, timedelta
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import dispatch as d
from migrate import extract

UUID = '12345678-0000-4000-8000-000000000009'
TODAY = date(2026, 1, 1)


class VolumeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.enterContext(patch.dict(d.ROOTS, archive=self.root))
        self.run_cmd = self.enterContext(patch.object(subprocess, 'run'))
        self.mount = self.enterContext(patch.object(d, 'mounted', return_value=(UUID, '1')))

    def test_wrong_disk_never_enrolled_or_unmounted(self):
        self.mount.return_value = ('other', '1')
        with self.assertRaisesRegex(RuntimeError, 'UUID'), d.volume('archive', UUID, True):
            self.fail()
        self.assertEqual(list(self.root.iterdir()), [])
        self.run_cmd.assert_not_called()

    def test_missing_mismatched_and_symlink_markers_fail_closed(self):
        marker = self.root / '.backup-dispatch-id'
        with self.assertRaises(FileNotFoundError):
            d.identify(self.root, 'archive', UUID, False)
        d.identify(self.root, 'archive', UUID, True)
        d.identify(self.root, 'archive', UUID, False)
        with self.assertRaises(RuntimeError):
            d.identify(self.root, 'kopia', UUID, True)
        marker.rename(self.root / 'valid')
        marker.symlink_to('valid')
        with self.assertRaises(OSError):
            d.identify(self.root, 'archive', UUID, True)

    def test_borrowed_mount_survives_error(self):
        with self.assertRaises(FileNotFoundError), d.volume('archive', UUID):
            self.fail()
        self.run_cmd.assert_not_called()

    def test_owned_mount_released_unless_replaced(self):
        for final_id in ('1', '2'):
            self.run_cmd.reset_mock()
            self.mount.side_effect = [None, (UUID, '1'), (UUID, final_id)]
            with patch.object(Path, 'exists', return_value=True):
                with self.assertRaises(FileNotFoundError), d.volume('archive', UUID):
                    self.fail()
            commands = [call.args[0][0] for call in self.run_cmd.call_args_list]
            self.assertEqual(commands, ['mount', 'umount'] if final_id == '1' else ['mount'])


class StateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.state = Path(tmp.name)
        self.enterContext(patch.object(d, 'STATE', self.state))
        self.disk = self.enterContext(patch.object(d, 'volume', return_value=nullcontext(Path('/disk'))))
        self.health = self.enterContext(patch.object(d.maintenance, 'health'))
        self.worker = self.enterContext(patch.object(d, 'archive_worker'))
        self.notice = self.enterContext(patch.object(d, 'notify'))
        self.enterContext(patch.object(subprocess, 'run'))

    def job(self, days=0):
        d.dispatch('archive', {'archive_uuid': UUID}, None, TODAY + timedelta(days), False)

    def test_disconnection_and_reminders(self):
        self.disk.return_value = nullcontext(None)
        for day in [0, 6, 7, 8, 14, 15]:
            self.job(day)
        self.assertEqual([c.args[-1] for c in self.notice.call_args_list], [False, True])
        self.worker.assert_not_called()
        self.disk.return_value = nullcontext(Path('/disk'))
        self.job(15)
        self.job(15)
        self.assertEqual(self.worker.call_count, 2)
        self.disk.return_value = nullcontext(None)
        self.job(22)
        self.assertEqual(self.notice.call_count, 3)

    def test_failed_copy_does_not_advance_state(self):
        self.worker.side_effect = OSError('disk full')
        with self.assertRaises(OSError):
            self.job()
        self.assertNotIn('backup', json.loads(next(self.state.glob('*.json')).read_text()))

    def test_failed_drill_retries_without_recopy(self):
        self.worker.side_effect = [None, RuntimeError('bad restore'), None, None, None, None]
        with self.assertRaises(RuntimeError):
            self.job()
        self.job()
        self.job(1)
        self.job(30)
        self.assertEqual([c.args[0] for c in self.worker.call_args_list],
                         ['backup', 'drill', 'drill', 'backup', 'backup', 'drill'])

    def test_scrub_failure_only_retries_scrub(self):
        self.health.side_effect = [None, RuntimeError('scrub failed'), None]
        with self.assertRaises(RuntimeError):
            self.job()
        self.job()
        self.assertEqual(self.worker.call_count, 2)
        self.assertEqual([c.args[-1] for c in self.health.call_args_list], [False, True, True])

    def test_kopia_has_independent_success_state(self):
        with patch.object(d.maintenance, 'snapshot') as snapshot, patch.object(d.maintenance, 'drill') as drill:
            for _ in range(2):
                d.dispatch('kopia', {'kopia_uuid': UUID}, None, TODAY, False)
            snapshot.assert_called_once()
            drill.assert_called_once()
        self.job()
        self.assertEqual(self.worker.call_count, 2)

    def test_health_failure_blocks_archive(self):
        self.health.side_effect = RuntimeError('device error')
        with self.assertRaises(RuntimeError):
            self.job()
        self.worker.assert_not_called()

    def test_migration_whitelists_fields(self):
        data = extract('''SRC_ROOT="${SRC_ROOT:-/home/example}"
SYNC_USER="${SYNC_USER-example}" # legacy
SOURCES=(Documents Music)
EXCLUDE_DOCS_XWECHAT="${EXCLUDE_DOCS_XWECHAT:-1}"
ARCHIVE_UUID="${ARCHIVE_UUID:-12345678-0000-4000-8000-000000000009}"
BACKUP_UUID="${BACKUP_UUID:-12345678-0000-4000-8000-000000000010}"
UNRELATED="ignore"''')
        self.assertEqual(data['folders'], ['Documents', 'Music'])
        self.assertEqual(data['archive_uuid'], UUID)
        self.assertNotIn('UNRELATED', data)
