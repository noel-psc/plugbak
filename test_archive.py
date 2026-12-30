import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import archive


class ArchiveTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / 'disk'
        self.root.mkdir()
        self.source = Path(tmp.name) / 'home'
        self.docs = self.source / 'Documents'
        self.docs.mkdir(parents=True)
        self.note = self.docs / 'note'
        self.note.write_bytes(b'first')
        self.base = self.root / 'backup-dispatch'
        self.versions = self.base / 'versions'
        self.preserved = self.base / 'preserved'
        # Keep the cases independent of actual CI disk utilization.
        usage = patch('archive.shutil.disk_usage', return_value=(10**9, 0, 10**9))
        self.usage = usage.start()
        self.addCleanup(usage.stop)

    def backup(self, day):
        archive.backup(self.root, self.source, ['Documents'], True, day)
        return self.versions / day / 'Documents'

    def test_exact_content_hardlinks_symlinks_and_idempotence(self):
        (self.docs / 'broken').symlink_to('../missing')
        (self.docs / 'loop').symlink_to('.')
        (self.docs / 'xwechat_files').mkdir()
        os.link(self.note, self.docs / 'alias')
        original = self.backup('2025-01-01')
        self.assertFalse((original / 'xwechat_files').exists())
        self.assertEqual(os.readlink(original / 'loop'), '.')
        self.assertEqual(os.readlink(original / 'broken'), '../missing')
        self.assertTrue((original / 'note').samefile(original / 'alias'))
        later = self.backup('2025-01-02')
        self.assertTrue((original / 'note').samefile(later / 'note'))
        stamp = self.note.stat().st_mtime_ns
        self.note.write_bytes(b'other')
        os.utime(self.note, ns=(stamp, stamp))
        self.backup('2025-01-02')
        changed = self.backup('2025-01-03')
        self.assertEqual((later / 'note').read_bytes(), b'first')
        self.assertEqual((changed / 'alias').read_bytes(), b'other')
        self.assertTrue((changed / 'note').samefile(changed / 'alias'))

    def test_only_marked_legacy_basis_used_and_fully_verified(self):
        old = self.root / 'versions' / '2025-01-01' / 'Documents'
        old.mkdir(parents=True)
        shutil.copy2(self.note, old / 'note')
        shutil.copy2(self.note, self.docs / 'bad')
        (old / 'bad').write_bytes(b'stale')
        shutil.copystat(self.note, old / 'bad')
        (self.root / 'LAST-SYNC.txt').write_text('2025-01-01T04:12:00+00:00\n')
        partial = self.versions / '2025-01-02' / 'Documents'
        partial.mkdir(parents=True)
        shutil.copy2(self.note, partial / 'note')
        first = self.backup('2025-01-03')
        self.assertTrue((first / 'note').samefile(old / 'note'))
        self.assertFalse((first / 'note').samefile(partial / 'note'))
        self.assertEqual((first / 'bad').read_bytes(), b'first')
        self.assertEqual((old / 'bad').read_bytes(), b'stale')

    def test_rejects_bad_transfer_and_retries_in_clean_stage(self):
        day = '2025-02-01'
        run = subprocess.run

        def corrupt(*args, **kwargs):
            run(*args, **kwargs)
            (args[0][-1] / 'Documents' / 'note').write_bytes(b'wrong')

        with patch('archive.subprocess.run', side_effect=corrupt), self.assertRaises(RuntimeError):
            self.backup(day)
        self.assertFalse((self.versions / day).exists())
        self.assertEqual((self.backup(day) / 'note').read_bytes(), b'first')

    def test_control_symlinks_and_same_day_partial_fail_closed(self):
        self.base.mkdir()
        self.versions.symlink_to(self.docs)
        with self.assertRaises(ValueError):
            self.backup('2025-01-01')
        self.versions.unlink()
        partial = self.versions / '2025-01-01'
        partial.mkdir(parents=True)
        with self.assertRaises(FileExistsError):
            self.backup(partial.name)
        self.assertEqual(list(partial.iterdir()), [])
        (partial / archive.MANIFEST).symlink_to(self.note)
        with self.assertRaises(ValueError):
            self.backup('2025-01-02')
        self.assertEqual(self.note.read_bytes(), b'first')

    def test_failed_rsync_leaves_no_completed_day(self):
        with patch('archive.subprocess.run', side_effect=subprocess.CalledProcessError(23, 'rsync')):
            with self.assertRaises(subprocess.CalledProcessError):
                self.backup('2025-01-01')
        self.assertFalse((self.versions / '2025-01-01').exists())
        self.assertEqual((self.backup('2025-01-02') / 'note').read_bytes(), b'first')

    def test_incremental_estimate_reserves_floor(self):
        self.note.write_bytes(b'a' * 200_000)
        self.backup('2025-01-01')
        self.usage.return_value = (1_000_000, 900_000, 100_000)
        later = self.backup('2025-01-02')
        self.note.write_bytes(b'b' * 200_000)
        with self.assertRaisesRegex(RuntimeError, 'insufficient'):
            self.backup('2025-01-03')
        self.assertFalse((self.versions / '2025-01-03').exists())
        self.assertEqual((later / 'note').read_bytes(), b'a' * 200_000)

    def test_retention_protects_annual_recent_changes_and_deletions(self):
        (self.docs / 'same').write_bytes(b'unchanged')
        (self.docs / 'deleted').write_bytes(b'deleted')
        (self.docs / 'dangling').symlink_to('deleted')
        self.backup('2024-12-30')
        self.note.write_bytes(b'draft')
        self.backup('2024-12-31')
        self.note.write_bytes(b'other')
        self.backup('2025-01-01')
        (self.docs / 'deleted').unlink()
        (self.docs / 'dangling').unlink()
        self.note.write_bytes(b'latest')
        for number in range(2, 16):
            self.backup(f'2025-01-{number:02}')
        self.usage.return_value = (10**9, 920_000_000, 80_000_000)
        moved = self.source / 'moved'
        self.docs.rename(moved)
        with self.assertRaises(FileNotFoundError):
            self.backup('2025-01-16')
        self.docs.symlink_to('moved')
        with self.assertRaises(ValueError):
            self.backup('2025-01-16')
        self.assertTrue((self.versions / '2024-12-30/Documents/note').is_file())
        self.docs.unlink()
        moved.rename(self.docs)
        latest = self.backup('2025-01-16')
        self.assertTrue((self.versions / '2024-12-31').is_dir())
        self.assertTrue((self.versions / '2025-01-02').is_dir())
        for day, expected in [('2024-12-30', b'first'), ('2025-01-01', b'other')]:
            self.assertFalse((self.versions / day).exists())
            saved = self.preserved / day / 'Documents'
            self.assertEqual((saved / 'note').read_bytes(), expected)
            self.assertFalse((saved / 'same').exists())
        self.assertFalse((latest / 'deleted').exists())
        self.assertEqual((latest / 'note').read_bytes(), b'latest')

    def test_failed_scan_collision_or_preservation_keeps_original(self):
        day = '2025-02-01'
        (self.docs / 'deleted').write_bytes(b'important')
        (self.docs / 'link').symlink_to('/outside')
        original = self.backup(day)
        path = self.versions / day
        scan = os.scandir

        def fail(directory):
            if directory == original:
                raise OSError('read failure')
            return scan(directory)

        with patch('archive.os.scandir', side_effect=fail), self.assertRaises(OSError):
            archive._preserve(path, self.preserved, set())
        with patch('archive.os.link', side_effect=OSError('no space')), self.assertRaises(OSError):
            archive._preserve(path, self.preserved, set())
        collision = self.preserved / day
        collision.symlink_to(self.docs)
        with self.assertRaises(FileExistsError):
            archive._preserve(path, self.preserved, set())
        self.assertEqual((original / 'deleted').read_bytes(), b'important')
        self.assertEqual((self.docs / 'deleted').read_bytes(), b'important')
        collision.unlink()
        archive._preserve(path, self.preserved, set())
        self.assertEqual(os.readlink(collision / 'Documents/link'), '/outside')
        self.assertEqual((collision / 'Documents/deleted').read_bytes(), b'important')

    def test_drill_detects_damaged_history_and_bad_restoration(self):
        original = self.backup('2025-02-01') / 'note'
        archive.drill(self.root)

        def damage(source, target, **kwargs):
            target.write_bytes(b'wrong')

        with patch('archive.shutil.copyfile', side_effect=damage), self.assertRaisesRegex(RuntimeError, 'restored'):
            archive.drill(self.root)
        original.write_bytes(b'wrong')
        with self.assertRaisesRegex(RuntimeError, 'hash mismatch'):
            archive.drill(self.root)
