"""Disk checks and Kopia operations on mounts verified by the dispatcher."""

import json
import logging
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile


_SOURCE = Path("/")
_SAMPLE = Path("etc/hostname")
_MIN_FREE = 64 * 1024**3


def _smart(device: Path) -> None:
    parent = subprocess.check_output(
        ["lsblk", "-dnro", "PKNAME", device], text=True
    ).strip()
    if not parent or len(parent.split()) != 1 or "/" in parent:
        raise RuntimeError(f"Cannot identify a single parent disk for {device}")
    disk = Path("/dev") / parent
    result = subprocess.run(
        ["smartctl", "--json=o", "-i", "-H", disk], stdout=subprocess.PIPE
    )
    report = json.loads(result.stdout)
    passed = report.get("smart_status", {}).get("passed")
    # Bit 3 is a failing disk. Bits 1 and 2 alone can also mean an I/O error.
    if passed is False or (result.returncode > 0 and result.returncode & 8):
        raise RuntimeError(f"SMART health check failed on {disk}")
    output = report["smartctl"].get("output", [])
    unsupported = report.get("smart_support", {}).get("available") is False or any(
        "Unknown USB bridge" in line for line in output
    )
    if unsupported and result.returncode in (0, 2, 4, 6):
        logging.warning("SMART unavailable on %s, continuing with Btrfs checks", disk)
        return
    result.check_returncode()
    if passed is not True:
        raise RuntimeError(f"No SMART health result for {disk}")


def health(device: Path, root: Path, scrub: bool) -> None:
    _smart(device)
    subprocess.run(["btrfs", "device", "stats", "--check", root], check=True)
    if not scrub:
        return
    # Exit status misses corrected errors. The aggregate omits unverified errors.
    report = subprocess.check_output(
        ["btrfs", "scrub", "start", "-B", "-r", "-R", "-d", root], text=True
    )
    devices = report.split("Scrub device ")[1:]
    if not devices:
        raise RuntimeError(f"Missing Btrfs scrub result on {root}")
    for details in devices:
        fields = dict(line.strip().split(":", 1) for line in details.splitlines() if ":" in line)
        if (
            fields.get("Status", "").strip() != "finished"
            or "uncorrectable_errors" not in fields
            or any(int(v) for k, v in fields.items() if k.endswith("_errors"))
        ):
            raise RuntimeError(f"Btrfs scrub failed on {root}: {details.strip()}")


def _check_repository(root: Path) -> None:
    # Check the local configuration before even opening a potentially wrong repo.
    config = Path(os.environ["KOPIA_CONFIG_PATH"])
    if not config.is_absolute():
        raise ValueError("KOPIA_CONFIG_PATH must be absolute")
    storage = json.loads(config.read_bytes())["storage"]
    if storage["type"] != "filesystem":
        raise ValueError("Kopia requires a filesystem repository")
    path = Path(storage["config"]["path"])
    if (
        ".." in path.parts
        or not path.is_relative_to(root)
        or not path.resolve(strict=True).is_relative_to(root)
    ):
        raise ValueError(f"Kopia repository outside {root}")
    info = path.stat()
    if not stat.S_ISDIR(info.st_mode) or info.st_dev != root.stat().st_dev:
        raise ValueError(f"Kopia repository is not a directory on {root}")


def _check_snapshot(entry: dict) -> None:
    summary = entry["rootEntry"]["summ"]
    if (
        entry["source"]["path"] != str(_SOURCE)
        or not entry["rootEntry"]["obj"]
        or entry.get("incomplete")
        or summary.get("incomplete")
        or summary["numFailed"]
    ):
        raise RuntimeError("Missing or incomplete Kopia snapshot")


def snapshot(root: Path) -> None:
    _check_repository(root)
    if shutil.disk_usage(root).free < _MIN_FREE:
        raise RuntimeError(f"Less than 64 GiB free on {root}")
    created = subprocess.check_output(
        ["kopia", "snapshot", "create", "--parallel=4", "--json", _SOURCE]
    )
    _check_snapshot(json.loads(created))


def drill(root: Path) -> None:
    _check_repository(root)
    listing = subprocess.check_output(
        ["kopia", "snapshot", "list", "--json", "--incomplete", "--max-results=1", _SOURCE]
    )
    latest = json.loads(listing)
    if not latest:
        raise RuntimeError(f"No Kopia snapshot of {_SOURCE}")
    _check_snapshot(latest[0])
    subprocess.run(["kopia", "snapshot", "verify", "--verify-files-percent=1"], check=True)
    source = f"{latest[0]['rootEntry']['obj']}/{_SAMPLE}"
    with tempfile.TemporaryDirectory(prefix="backup-restore-") as directory:
        restored = Path(directory) / _SAMPLE.name
        subprocess.run(["kopia", "snapshot", "restore", source, restored], check=True)
        if (
            not stat.S_ISREG(restored.lstat().st_mode)
            or restored.read_bytes() != (_SOURCE / _SAMPLE).read_bytes()
        ):
            raise RuntimeError(f"Kopia restore mismatch for {_SAMPLE}")
