"""Unprivileged rsync snapshots. The dispatcher holds the volume lock."""
import hashlib
import json
import os
import random
import re
import shutil
import stat
import subprocess
import tempfile
from datetime import date, datetime
from pathlib import Path
from typing import NamedTuple


MANIFEST = '.manifest.json'


class File(NamedTuple):
    device: int
    inode: int
    size: int
    mtime_ns: int
    ctime_ns: int
    sha256: str


def _stamp(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _digest(path, info):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        if _stamp(os.fstat(stream.fileno())) != _stamp(info):
            raise RuntimeError(f'file changed during verification: {path}')
        return digest


def _root(path):
    if path.resolve(strict=True) != path.absolute():
        raise ValueError(f'unsafe archive or source root: {path}')
    return _directory(path)


def _directory(path, create=False):
    if create:
        path.mkdir(mode=0o700, exist_ok=True)
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise ValueError(f'expected a directory, not a link: {path}')
    return path


def _marker(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f'invalid archive marker: {path}')
    return True


def _completed(parent):
    result = []
    for path in parent.iterdir():
        if re.fullmatch(r'\d{4}-\d\d-\d\d', path.name):
            date.fromisoformat(path.name)
            if _marker(_directory(path) / MANIFEST):
                result.append(path)
    return sorted(result)


def _scan(root, folders=None, exclude_wechat=False, *, snapshot=False):
    # scandir and lstat errors must propagate, including failures partway through a tree.
    tree = {}

    def visit(name, info):
        if exclude_wechat and name == 'Documents/xwechat_files':
            return
        tree[name] = info
        if stat.S_ISDIR(info.st_mode):
            with os.scandir(root / name) as children:
                for child in children:
                    visit(f'{name}/{child.name}', child.stat(follow_symlinks=False))
        elif not (stat.S_ISREG(info.st_mode) or stat.S_ISLNK(info.st_mode)):
            raise ValueError(f'unsupported file type: {root / name}')

    if folders is not None:
        for name in folders:
            visit(name, _directory(root / name).lstat())
    else:
        with os.scandir(root) as children:
            for child in children:
                if not (snapshot and child.name == MANIFEST):
                    visit(child.name, child.stat(follow_symlinks=False))
    return tree


def _inventory(root, tree, verified):
    # Directory = null, symlink = literal target, regular file = identity and SHA-256.
    records = {}
    for name, info in tree.items():
        if stat.S_ISREG(info.st_mode):
            key = _stamp(info)[:4]  # link(2) itself changes ctime
            if key not in verified:
                verified[key] = _digest(root / name, info)
            records[name] = File(*_stamp(info), verified[key])
        elif stat.S_ISLNK(info.st_mode):
            records[name] = os.readlink(root / name)
        else:
            records[name] = None
    return records


def _load(path):
    # Only names actually encountered on disk are ever used for filesystem operations.
    with os.fdopen(os.open(_directory(path) / MANIFEST, os.O_RDONLY | os.O_NOFOLLOW)) as stream:
        data = json.load(stream)
    tree = _scan(path, snapshot=True)
    records = data['entries']
    if data['date'] != path.name or records.keys() != tree.keys():
        raise ValueError(f'incomplete archive: {path}')
    for name, info in tree.items():
        entry = records[name]
        if stat.S_ISREG(info.st_mode):
            file = File(*entry)
            if file.size != info.st_size or not re.fullmatch('[0-9a-f]{64}', file.sha256):
                raise ValueError(f'invalid file record: {path / name}')
            records[name] = file
        elif entry != (os.readlink(path / name) if stat.S_ISLNK(info.st_mode) else None):
            raise ValueError(f'archive entry changed: {path / name}')
    return tree, records


def _require_absent(path):
    try:
        path.lstat()
    except FileNotFoundError:
        return
    raise FileExistsError(path)


def _publish(stage, dest, records):
    with (stage / MANIFEST).open('x') as stream:
        json.dump({'date': dest.name, 'entries': records}, stream, separators=(',', ':'))
        stream.flush()
        os.fsync(stream.fileno())
    # The volume lock serializes publishers. Never replace even an empty dated directory.
    _require_absent(dest)
    stage.rename(dest)


def _legacy(root):
    marker = root / 'LAST-SYNC.txt'
    if _marker(marker):
        with os.fdopen(os.open(marker, os.O_RDONLY | os.O_NOFOLLOW)) as stream:
            day = datetime.fromisoformat(stream.read().strip()).date().isoformat()
        return _directory(_directory(root / 'versions') / day)
    return None


def _plan(previous, legacy, tree, records):
    prior = {}
    verified = {}
    checksum = legacy
    if previous:
        if legacy:
            prior = _scan(previous)
        else:
            prior, old = _load(previous)
            for name, entry in old.items():
                if isinstance(entry, File) and entry[:5] == _stamp(prior[name]):
                    verified[entry[:4]] = entry.sha256
        # Never let --link-dest resolve a previous symlink as a parent directory.
        if any(stat.S_ISDIR(info.st_mode) and name in prior and stat.S_ISLNK(prior[name].st_mode)
               for name, info in tree.items()):
            previous, prior, verified = None, {}, {}

    # Allow a block per entry for directory/manifest overhead in addition to payload.
    required = 4096 * (1 + len(tree))
    counted = set()
    for name, entry in records.items():
        if not isinstance(entry, File):
            continue
        info = tree[name]
        other = prior.get(name)
        if other and stat.S_ISREG(other.st_mode) and _stamp(other)[2:4] == entry[2:4]:
            key = _stamp(other)[:4]
            if key not in verified:
                verified[key] = _digest(previous / name, other)
            if verified[key] != entry.sha256:
                checksum = True  # equal size and timestamp would fool the quick check
            elif (info.st_mode, info.st_uid, info.st_gid) == (other.st_mode, other.st_uid, other.st_gid):
                continue
        if entry[:2] not in counted:
            required += entry.size
            counted.add(entry[:2])
    return previous, checksum, verified, required


def _check(records, actual):
    if records.keys() != actual.keys():
        raise RuntimeError('archive paths differ')
    for name, entry in records.items():
        other = actual[name]
        if isinstance(entry, File):
            if isinstance(other, File) and entry.size == other.size and entry.sha256 == other.sha256:
                continue
        elif entry == other:
            continue
        raise RuntimeError(f'archive content mismatch: {name}')


def _identity(name, info, entry):
    content = entry.sha256 if isinstance(entry, File) else entry
    return name, info.st_dev, info.st_ino, content


def _preserve(path, preserved, kept):
    dest = preserved / path.name
    retiring = path.with_name('.retiring-' + path.name)
    _require_absent(dest)
    _require_absent(retiring)
    tree, records = _load(path)
    with tempfile.TemporaryDirectory(dir=preserved, prefix='.partial-') as tmp:
        stage = Path(tmp)
        unique = {}
        for name, info in tree.items():
            if stat.S_ISDIR(info.st_mode) or _identity(name, info, records[name]) in kept:
                continue
            target = stage / name
            target.parent.mkdir(parents=True, exist_ok=True)
            os.link(path / name, target, follow_symlinks=False)
            unique[name] = records[name]
        if unique:
            actual = _inventory(stage, _scan(stage), {})
            _check(unique, {k: v for k, v in actual.items() if v is not None})
        # Recheck membership after copying. Link creation changes ctime, never mtime.
        final = _scan(path, snapshot=True)
        if tree.keys() != final.keys() or any(_stamp(info)[:4] != _stamp(final[name])[:4]
                                             for name, info in tree.items()):
            raise RuntimeError(f'archive changed during cleanup: {path}')
        if unique:
            _publish(stage, dest, actual)
            subprocess.run(['sync', '-f', preserved], check=True)

    # An interrupted removal must never leave a truncated completed snapshot.
    path.rename(retiring)
    shutil.rmtree(retiring)


def _space(root, required):
    total, _, free = shutil.disk_usage(root)
    if total <= 0:
        raise RuntimeError('cannot determine archive capacity')
    if required * 100 > total * 95:
        raise RuntimeError('insufficient archive capacity even on an empty volume')
    return 100 * (free - required) // total


def _reserve(root, history, preserved, required):
    available = _space(root, required)
    if available < 10:
        annual = {path.name[:4]: path for path in history}
        keep = set(history[-14:]) | set(annual.values())
        if len(keep) < len(history):
            kept = set()
            for path in keep:
                tree, records = _load(path)
                kept.update(_identity(name, info, records[name]) for name, info in tree.items()
                            if not stat.S_ISDIR(info.st_mode))
            for path in history:
                if path not in keep:
                    _preserve(path, preserved, kept)
                    available = _space(root, required)
                    if available >= 15:
                        break
    if available < 5:
        raise RuntimeError(f'insufficient archive space for estimated {required} bytes plus 5% reserve')


def backup(root: Path, source: Path, folders: list[str], exclude_wechat: bool, today: str):
    if date.fromisoformat(today).isoformat() != today or not folders or any(
            not name or name in ('.', '..', MANIFEST) or '/' in name for name in folders):
        raise ValueError('invalid date or source folders')
    base = _directory(_root(root) / 'backup-dispatch', create=True)
    versions = _directory(base / 'versions', create=True)
    preserved = _directory(base / 'preserved', create=True)
    history = _completed(versions)
    dest = versions / today
    if dest in history:
        _load(dest)
        return
    if history and history[-1] > dest:
        raise ValueError('archive contains a future snapshot')
    _require_absent(dest)
    _root(source)
    if any(base.absolute().is_relative_to(source.absolute() / name) for name in folders):
        raise ValueError('archive inside source folder')
    tree = _scan(source, folders, exclude_wechat)
    records = _inventory(source, tree, {})
    previous = history[-1] if history else _legacy(root)
    previous, checksum, verified, required = _plan(previous, not history and previous is not None, tree, records)
    _reserve(root, history, preserved, required)
    with tempfile.TemporaryDirectory(dir=versions, prefix='.partial-') as tmp:
        stage = Path(tmp)
        command = ['rsync', '-aHAX', '--sparse', '--modify-window=-1']
        if checksum:
            command.append('--checksum')
        if previous:
            command.append(f'--link-dest={previous.absolute()}')
        if exclude_wechat:
            command.append('--exclude=/Documents/xwechat_files')
        subprocess.run([*command, '--', *(source.absolute() / name for name in folders), stage], check=True)
        actual = _inventory(stage, _scan(stage), verified)
        _check(records, actual)
        final = _scan(source, folders, exclude_wechat)
        if tree.keys() != final.keys() or any(_stamp(info) != _stamp(final[name])
                                             for name, info in tree.items()):
            raise RuntimeError('source changed during archive transfer')
        if _space(root, 0) < 5:
            raise RuntimeError('archive below 5% reserve after transfer')
        _publish(stage, dest, actual)


def drill(root: Path):
    base = _directory(_root(root) / 'backup-dispatch')
    restore = None
    for group in ('versions', 'preserved'):
        history = _completed(_directory(base / group))
        random.shuffle(history)
        for path in history:
            tree, records = _load(path)
            files = [name for name, entry in records.items() if isinstance(entry, File)]
            if not files:
                continue
            for name in random.sample(files, (len(files) + 99) // 100):
                entry = records[name]
                if _digest(path / name, tree[name]) != entry.sha256:
                    raise RuntimeError(f'archive hash mismatch: {path / name}')
                if restore is None or entry.size < restore[1].size:
                    restore = path / name, entry
            break
    if restore is None:
        raise RuntimeError('no archived files available for restore drill')
    original, entry = restore
    with tempfile.TemporaryDirectory() as tmp:
        copy = Path(tmp) / 'restored'
        shutil.copyfile(original, copy, follow_symlinks=False)
        if _digest(copy, copy.lstat()) != entry.sha256:
            raise RuntimeError('restored file failed verification')
