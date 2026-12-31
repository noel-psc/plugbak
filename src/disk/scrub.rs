//! Observation only. The blocking read-only scrub and its final report remain
//! authoritative, including when the progress ioctl is unavailable or ends early.
use super::{btrfs_identity, syscall};
use crate::progress::{Phase, Progress, rate};
use std::{
    fs::File,
    os::fd::AsRawFd,
    path::Path,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

// DEV_INFO.bytes_used includes empty space reserved for block groups. Use
// physical occupancy instead: it includes DUP copies but not unused extents.
fn used_bytes(root: &Path) -> Option<u64> {
    ["data", "metadata", "system"]
        .into_iter()
        .try_fold(0u64, |sum, group| {
            let bytes = std::fs::read_to_string(root.join(group).join("disk_used")).ok()?;
            sum.checked_add(bytes.trim().parse().ok()?)
        })
}

fn checked(dir: &File, id: u64) -> Option<u64> {
    let mut args = [0u64; 128];
    args[0] = id;
    // SAFETY: BTRFS_IOC_SCRUB_PROGRESS reads devid and fills the progress
    // member in a 1024-byte btrfs_ioctl_scrub_args. No active scrub means
    // ENOTCONN, not completion. Do not consult an earlier scrub's status file.
    unsafe {
        syscall(libc::ioctl(
            dir.as_raw_fd(),
            libc::_IOWR::<[u64; 128]>(0x94, 29),
            args.as_mut_ptr(),
        ))
        .ok()?;
    }
    // Four header words and two extent counts precede data and tree bytes.
    args[6].checked_add(args[7])
}

fn sample(last: u64, current: Option<u64>, estimate: Option<u64>, elapsed: Duration) -> Progress {
    let mut frame = Progress::stage(Phase::Scrub);
    frame.elapsed_seconds = Some(elapsed.as_secs());
    frame.completed = last;
    if let Some(bytes) = current.filter(|&n| n >= last) {
        frame.completed = bytes;
        // Allocations can change on borrowed mounts. Never clamp real bytes to
        // a stale estimate, or turn a missing counter into a synthetic 0%.
        frame.total = estimate.filter(|&n| n > 0 && n >= bytes);
        frame.bytes_per_second = rate(bytes, elapsed);
    }
    frame
}

pub(super) fn observe<T>(
    dir: &File,
    report: &mut (dyn FnMut(Progress) + Send),
    run: impl FnOnce() -> T,
) -> T {
    thread::scope(|scope| {
        let (stop, receiver) = mpsc::channel::<()>();
        let started = Instant::now();
        let observer = thread::Builder::new().spawn_scoped(scope, move || {
            // On a single-device filesystem max_id is the sole device's ID,
            // which need not be 1 after a replacement.
            let device = btrfs_identity(dir)
                .ok()
                .filter(|fs| fs.members == 1 && fs.max_id != 0);
            let total = device
                .as_ref()
                .and_then(|fs| used_bytes(&fs.allocation_root().ok()?));
            let mut last = 0;
            while let Err(RecvTimeoutError::Timeout) = receiver.recv_timeout(Duration::from_secs(1))
            {
                let current = device.as_ref().and_then(|fs| checked(dir, fs.max_id));
                let frame = sample(last, current, total, started.elapsed());
                last = frame.completed;
                report(frame);
            }
        });
        if let Err(error) = observer {
            eprintln!("scrub progress unavailable: {error}");
        }
        let result = run();
        // Wake immediately, joining before the supervisor leaves its mount namespace.
        drop(stop);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_physical_extents_not_unused_chunk_space_or_single_copy_sizes() {
        let root = tempfile::tempdir().unwrap();
        for (name, bytes, copies) in [("data", 100, 1), ("metadata", 8, 2), ("system", 1, 2)] {
            let group = root.path().join(name);
            std::fs::create_dir(&group).unwrap();
            std::fs::write(group.join("disk_total"), "2048").unwrap();
            std::fs::write(group.join("bytes_used"), bytes.to_string()).unwrap();
            std::fs::write(group.join("disk_used"), (bytes * copies).to_string()).unwrap();
        }
        assert_eq!(used_bytes(root.path()), Some(118));
        std::fs::remove_file(root.path().join("system/disk_used")).unwrap();
        assert_eq!(used_bytes(root.path()), None);
    }

    #[test]
    fn scrub_uses_its_own_clock_and_rounds_up_the_remaining_time() {
        let frame = sample(10, Some(40), Some(101), Duration::from_secs(2));
        assert_eq!(frame.elapsed_seconds, Some(2));
        assert_eq!(frame.bytes_per_second, Some(20));
        assert_eq!(frame.eta_seconds(), Some(4));
        let zero = sample(0, Some(0), Some(100), Duration::from_secs(1));
        assert_eq!(zero.bytes_per_second, None);
        assert_eq!(zero.eta_seconds(), None);
    }

    #[test]
    fn missing_regressed_or_outgrown_scrub_counters_never_claim_completion() {
        let elapsed = Duration::from_secs(3);
        for reading in [None, Some(3)] {
            let frame = sample(40, reading, Some(100), elapsed);
            assert_eq!(frame.completed, 40);
            assert_eq!(frame.total, None);
            assert_eq!(frame.bytes_per_second, None);
            assert_eq!(frame.eta_seconds(), None);
        }
        for estimate in [None, Some(0), Some(80)] {
            let frame = sample(40, Some(123), estimate, elapsed);
            assert_eq!(frame.completed, 123);
            assert_eq!(frame.total, None);
            assert_eq!(frame.eta_seconds(), None);
        }
    }
}
