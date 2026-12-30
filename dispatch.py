"""One systemd instance per removable Btrfs volume."""
import argparse
from contextlib import contextmanager
from datetime import date
import fcntl
import json
import os
from pathlib import Path
import pwd
import signal
import stat
import subprocess
import sys
import tomllib
from uuid import UUID

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import maintenance

CONFIG = Path('/etc/backup-dispatch.toml')
STATE = Path('/var/lib/backup-dispatch')
ROOTS = {'archive': Path('/mnt/archive'), 'kopia': Path('/mnt/backup')}


def mounted(root):
    result = subprocess.run(['findmnt', '-rnM', root, '-o', 'UUID,FSTYPE,FSROOT,ID'],
                            text=True, stdout=subprocess.PIPE)
    if result.returncode == 1 and not result.stdout and not root.is_mount():
        return None
    result.check_returncode()
    uuid, fs, subvol, mount_id = result.stdout.split()
    if fs != 'btrfs' or subvol != '/':
        raise RuntimeError('expected a Btrfs top-level mount')
    return uuid, mount_id


def identify(root, job, uuid, enroll):
    marker = root / '.backup-dispatch-id'
    expected = f'{job} {uuid}\n'.encode()
    if enroll and not marker.is_symlink() and not marker.exists():
        with marker.open('xb') as stream:
            stream.write(expected)
            stream.flush()
            os.fsync(stream.fileno())
    with os.fdopen(os.open(marker, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as f:
        if not stat.S_ISREG(os.fstat(f.fileno()).st_mode) or f.read(len(expected) + 1) != expected:
            raise RuntimeError('wrong volume marker')


@contextmanager
def volume(job, uuid, enroll=False):
    root = ROOTS[job]
    if root.resolve(strict=True) != root or not root.is_dir():
        raise RuntimeError('mount point must be a real directory')
    device = Path('/dev/disk/by-uuid') / uuid
    current = mounted(root)
    owned = current is None
    if owned:
        if not device.exists():
            yield None
            return
        if any(root.iterdir()):
            raise RuntimeError('refusing to hide files at mount point')
        subprocess.run(['mount', '-t', 'btrfs', '-o', 'noexec,nosuid,nodev,subvolid=5', device, root], check=True)
    try:
        current = mounted(root)
        if not current or current[0] != uuid:
            raise RuntimeError('wrong filesystem UUID')
        identify(root, job, uuid, enroll)
        yield device.resolve(strict=True)
    finally:
        if owned and current and mounted(root) == current:
            subprocess.run(['umount', root], check=True)


def save(path, data):
    temp = path.with_suffix('.new')
    temp.write_text(json.dumps(data) + '\n')
    temp.replace(path)


def notify(user, message, critical=False):
    print(('<3>' if critical else '<4>') + message, file=sys.stderr, flush=True)
    runtime = f'/run/user/{user.pw_uid}'
    if Path(runtime, 'bus').is_socket() and Path('/usr/bin/notify-send').exists():
        try:
            subprocess.run(['/usr/bin/notify-send', '-u', 'critical' if critical else 'normal',
                            'DiskDuet', message], timeout=5, user=user.pw_uid,
                           group=user.pw_gid, extra_groups=[], env={'XDG_RUNTIME_DIR': runtime,
                           'DBUS_SESSION_BUS_ADDRESS': f'unix:path={runtime}/bus'})
        except (OSError, subprocess.TimeoutExpired) as error:
            print(error, file=sys.stderr)


def age(today, last):
    days = (today - date.fromisoformat(last)).days
    if days < 0:
        raise ValueError('clock earlier than last successful operation')
    return days


def remind(state, today, job, user):
    days = age(today, state.get('backup', state['since']))
    level = 14 if days >= 14 else 7 if days >= 7 else 0
    if level > state.get('alert', 0):
        notify(user, f'{job} 已有 {days} 天未成功备份', level == 14)
        state['alert'] = level
        return True
    return False


def archive_worker(action, cfg, user, today):
    subprocess.run([sys.executable, '-I', '-B', __file__, 'archive', '--worker', action],
                   input=json.dumps([cfg, today.isoformat()]), text=True, check=True,
                   user=user.pw_uid, group=user.pw_gid,
                   extra_groups=os.getgrouplist(user.pw_name, user.pw_gid),
                   env={'PATH': '/usr/bin:/bin', 'HOME': user.pw_dir, 'LC_ALL': 'C.UTF-8'})


def worker(action):
    if not os.getuid():
        raise RuntimeError('archive worker must be unprivileged')
    import archive
    cfg, stamp = json.load(sys.stdin)
    root = ROOTS['archive']
    if action == 'backup':
        archive.backup(root, Path(cfg['source']), cfg['folders'], cfg['exclude_wechat'], stamp)
    else:
        archive.drill(root)


def dispatch(job, cfg, user, today, enroll):
    uuid = str(UUID(cfg[job + '_uuid']))
    root = ROOTS[job]
    path = STATE / f'{job}-{uuid}.json'
    stamp = today.isoformat()
    state = json.loads(path.read_text()) if path.exists() else {'since': stamp}
    if remind(state, today, job, user) or not path.exists():
        save(path, state)
    backup = 'backup' not in state or age(today, state['backup']) > 0
    monthly = 'drill' not in state or age(today, state['drill']) >= 30
    scrub = 'scrub' not in state or age(today, state['scrub']) >= 30
    if not (enroll or backup or monthly or scrub):
        return
    with volume(job, uuid, enroll) as device:
        if device is None:
            if enroll:
                raise RuntimeError('connect the configured disk before enrollment')
            if not state.get('waiting'):
                print('Waiting for', job)
                state['waiting'] = True
                save(path, state)
            return
        if enroll:
            if job == 'archive':
                base = root / 'backup-dispatch'
                fresh = not base.exists()
                if fresh:
                    base.mkdir(mode=0o700)
                fd = os.open(base, os.O_DIRECTORY | os.O_NOFOLLOW)
                try:
                    if fresh and os.fstat(fd).st_uid == 0:
                        os.fchown(fd, user.pw_uid, user.pw_gid)
                    if os.fstat(fd).st_uid != user.pw_uid:
                        raise RuntimeError('archive directory must belong to archive user')
                finally:
                    os.close(fd)
            print('Enrolled', job)
            return
        state.pop('waiting', None)
        if backup:
            maintenance.health(device, root, False)
            if job == 'archive':
                archive_worker('backup', cfg, user, today)
            else:
                maintenance.snapshot(root)
            subprocess.run(['sync', '-f', root], check=True)
            state.update(backup=stamp, alert=0)
            save(path, state)
            print(job, 'backup complete', stamp, flush=True)
        if monthly:
            if job == 'archive':
                archive_worker('drill', cfg, user, today)
            else:
                maintenance.drill(root)
            state['drill'] = stamp
            save(path, state)
            print(job, 'restore drill complete', flush=True)
        if scrub:
            maintenance.health(device, root, True)
            state['scrub'] = stamp
            save(path, state)
            print(job, 'scrub complete', flush=True)


def interrupted(signum, frame):
    raise InterruptedError('stopped by service manager')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('job', choices=ROOTS)
    parser.add_argument('--enroll', action='store_true')
    parser.add_argument('--worker', choices=['backup', 'drill'], help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.worker:
        return worker(args.worker)
    if os.getuid():
        parser.error('run through the system service')
    os.umask(0o077)
    signal.signal(signal.SIGTERM, interrupted)
    with CONFIG.open('rb') as stream:
        cfg = tomllib.load(stream)
    user = pwd.getpwnam(cfg['user'])
    if not user.pw_uid or UUID(cfg['archive_uuid']) == UUID(cfg['kopia_uuid']):
        raise ValueError('use a non-root user and two different volumes')
    STATE.mkdir(mode=0o700, exist_ok=True)
    with (STATE / (args.job + '.lock')).open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if args.enroll:
                raise
            return
        failure = STATE / (args.job + '.failure')
        today = date.today()
        try:
            dispatch(args.job, cfg, user, today, args.enroll)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
            if not failure.exists() or failure.read_text() != today.isoformat():
                notify(user, f'{args.job} 任务失败，请查看 systemd 日志', True)
                failure.write_text(today.isoformat())
            raise


if __name__ == '__main__':
    main()
