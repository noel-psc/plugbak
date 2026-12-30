import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import maintenance


class HealthTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.partition = self.root / "nvme0n1p2"
        self.output = self.enterContext(patch("subprocess.check_output"))
        self.output.return_value = "nvme0n1\n"
        self.run = self.enterContext(patch("subprocess.run"))

    def smart(self, status, **data):
        return subprocess.CompletedProcess([], status, json.dumps({"smartctl": {}, **data}))

    def test_disk_failure_is_fatal_even_if_support_is_unclear(self):
        self.run.return_value = self.smart(8, smart_support={"available": False})
        with self.assertRaisesRegex(RuntimeError, "SMART health check failed on /dev/nvme0n1$"):
            maintenance.health(self.partition, self.root, False)

    def test_device_open_failure_is_not_treated_as_unsupported(self):
        self.run.return_value = self.smart(2)
        with self.assertRaises(subprocess.CalledProcessError):
            maintenance.health(self.partition, self.root, False)

    def test_unknown_usb_bridge_still_checks_btrfs(self):
        self.run.side_effect = [
            self.smart(2, smartctl={"output": ["Unknown USB bridge [0x0000:0x0000]"]}),
            subprocess.CalledProcessError(64, "btrfs device stats"),
        ]
        with self.assertLogs(level="WARNING"), self.assertRaises(subprocess.CalledProcessError) as error:
            maintenance.health(self.partition, self.root, False)
        self.assertEqual(error.exception.returncode, 64)

    def test_scrub_rejects_errors_on_any_device_even_when_exit_is_zero(self):
        self.run.return_value = self.smart(0, smart_status={"passed": True})
        clean = "Scrub device /dev/a (id 1) done\nStatus: finished\n\tuncorrectable_errors: 0\n"
        for reason in ("corrected_errors: 1", "unverified_errors: 1", "Status: aborted"):
            with self.subTest(reason=reason):
                self.output.side_effect = ["nvme0n1\n", clean + reason + "\n" + clean]
                with self.assertRaisesRegex(RuntimeError, reason):
                    maintenance.health(self.partition, self.root, True)


class KopiaTests(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.root = self.home / "backup"
        self.root.mkdir()
        self.repo = self.root / "repo"
        self.config = self.home / "repository.config"
        self.source = self.home / "source"
        self.enterContext(patch.object(maintenance, "_SOURCE", self.source))
        self.enterContext(patch.dict(os.environ, {
            "PATH": os.environ["PATH"],
            "HOME": str(self.home),
            "KOPIA_CONFIG_PATH": str(self.config),
            "KOPIA_PASSWORD": os.urandom(16).hex(),
            "KOPIA_USE_KEYRING": "false",
            "KOPIA_PERSIST_CREDENTIALS_ON_CONNECT": "false",
        }, clear=True))

    def configure(self, kind="filesystem"):
        storage = {"type": kind, "config": {"path": str(self.repo)}}
        self.config.write_text(json.dumps({"storage": storage}))

    def test_rejects_other_backend_and_symlink_escape_before_open(self):
        self.repo.mkdir()
        with patch("subprocess.run", side_effect=AssertionError("opened wrong repo")):
            for kind in ("sftp", "filesystem"):
                if kind == "filesystem":
                    self.repo = self.root / "escape"
                    self.repo.symlink_to(self.home, target_is_directory=True)
                self.configure(kind)
                for operation in (maintenance.snapshot, maintenance.drill):
                    with self.subTest(kind=kind, operation=operation), self.assertRaises(ValueError):
                        operation(self.root)

    def test_insufficient_space_blocks_snapshot(self):
        self.repo.mkdir()
        self.configure()
        with patch("shutil.disk_usage", return_value=SimpleNamespace(free=64 * 1024**3 - 1)):
            with self.assertRaisesRegex(RuntimeError, "64 GiB"):
                maintenance.snapshot(self.root)

    def test_rejects_incomplete_snapshot_even_with_success_exit(self):
        self.repo.mkdir()
        self.configure()
        entry = {
            "source": {"path": str(self.source)},
            "rootEntry": {"obj": "k123", "summ": {"numFailed": 0}},
            "incomplete": "limit reached",
        }
        with patch("shutil.disk_usage", return_value=SimpleNamespace(free=64 * 1024**3)):
            with patch("subprocess.check_output", return_value=json.dumps(entry)):
                with self.assertRaisesRegex(RuntimeError, "incomplete"):
                    maintenance.snapshot(self.root)

    @unittest.skipUnless(shutil.which("kopia"), "Kopia CLI unavailable")
    def test_snapshot_and_restore_against_private_local_repository(self):
        sample = self.source / "etc/hostname"
        sample.parent.mkdir(parents=True)
        sample.write_bytes(b"example\n")
        subprocess.run([
            "kopia", "repository", "create", "filesystem", "--path", self.repo,
            "--no-check-for-updates", "--no-persist-credentials", "--no-use-keyring",
        ], check=True, stdout=subprocess.DEVNULL)
        with patch("shutil.disk_usage", return_value=SimpleNamespace(free=64 * 1024**3)):
            maintenance.snapshot(self.root)
        maintenance.drill(self.root)
        sample.write_bytes(b"changed\n")
        with self.assertRaisesRegex(RuntimeError, "restore mismatch"):
            maintenance.drill(self.root)
        self.assertEqual(sample.read_bytes(), b"changed\n")
