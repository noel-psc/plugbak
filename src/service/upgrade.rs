//! Publish a verified copy of the old generation before replacing any file.
//! The rename from update.pending to rollback commits the whole operation.
use super::*;
use serde::{Deserialize, Serialize};

type Hashes = [String; 3];
const RECORD: &str = "update.json";
const OLDER: &str = "older";

// Templates from 8bf1ba1, also deployed by the old receipt-less install.sh.
// Future changes to the embedded units must not expand the accepted set.
const ORIGINAL_SERVICE: &str = "77abf85dcc54a769982f683b73ff24ba02a4858d5fb094dc7844f134c3db35fc";
const ORIGINAL_TIMER: &str = "22ce101b577bc14d903b1901ec5c35dd5b22d3f03a15c42ed56a098df7975ebd";

pub(crate) fn installed() -> Result<bool> {
    Site(Path::new("/")).detect(0)
}

pub(crate) fn check_update_idle() -> Result<()> {
    // A queued service can still be inactive. Query the manager independently
    // of the user's config, without treating a waiting timer as a running job.
    let units = systemctl(&["list-units", "plugbak@*.service"])?;
    let jobs = systemctl(&["list-jobs"])?;
    check_services(&units, &jobs)
}

fn check_services(units: &str, jobs: &str) -> Result<()> {
    let service = |name: &str| name.starts_with("plugbak@") && name.ends_with(".service");
    let active = units.lines().any(|line| {
        let mut columns = line.split_ascii_whitespace();
        columns.next().is_some_and(service)
            && !matches!(columns.nth(1), Some("inactive" | "failed"))
    });
    let queued = jobs
        .lines()
        .any(|line| line.split_ascii_whitespace().nth(1).is_some_and(service));
    ensure!(
        !active && !queued,
        "PlugBak 系统任务正在运行或排队，请等任务结束后再更新"
    );
    Ok(())
}

pub(crate) fn update_system(rollback: bool) -> Result<()> {
    ensure!(
        rustix::process::geteuid().is_root(),
        "更新系统组件需要管理员权限"
    );
    let site = Site(Path::new("/"));
    let _lock = site.lock(false)?;
    // A broken config or missing tool must not strand a pending recovery.
    if !rollback {
        requirements(&site.config(None)?)?;
    }
    check_update_idle()?;
    let candidate = if rollback {
        None
    } else {
        Some(File::open("/proc/self/exe")?)
    };
    site.update(candidate, &mut |managed| {
        restorecon(if managed { &[RECEIPT] } else { &[] })?;
        systemctl(&["daemon-reload"])?;
        Ok(())
    })
}

fn check_file(path: &Path, mode: u32, uid: u32) -> Result<()> {
    let meta = owned(path, false, uid)?;
    ensure!(
        meta.mode() & 0o7777 == mode && meta.nlink() == 1,
        "文件权限或链接数不安全：{path:?}"
    );
    Ok(())
}

fn checked_digest(path: &Path, mode: u32) -> Result<String> {
    check_file(path, mode, rustix::process::geteuid().as_raw())?;
    digest(path)
}

pub(super) fn receipt(path: &Path) -> Result<Hashes> {
    check_file(path, 0o600, rustix::process::geteuid().as_raw())?;
    plugbak::read_json(path)
}

fn component(dir: &Path, index: usize) -> PathBuf {
    dir.join(Path::new(COMPONENTS[index]).file_name().unwrap())
}

// `before` is the old installed.json (synthesized for install.sh). No paths
// from disk are used as destinations or as instructions for cleanup.
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Change {
    before: Hashes,
    after: Hashes,
    legacy: bool,
}

impl Change {
    fn read(dir: &Path, allow_older: bool) -> Result<Self> {
        ensure!(
            trusted(dir, true)?.mode() & 0o7777 == 0o700,
            "回退目录权限不安全：{dir:?}"
        );
        plugbak::same_mount(dir.parent().unwrap(), dir)?;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            plugbak::same_mount(dir, &path)?;
            ensure!(
                path == dir.join(RECORD)
                    || (allow_older && path == dir.join(OLDER))
                    || (0..COMPONENTS.len()).any(|i| path == component(dir, i)),
                "回退目录含有未知文件：{path:?}"
            );
        }
        let record = dir.join(RECORD);
        check_file(&record, 0o600, rustix::process::geteuid().as_raw())?;
        let change: Self = plugbak::read_json(&record)?;
        for (i, mode) in MODES.into_iter().enumerate() {
            let saved = component(dir, i);
            ensure!(
                checked_digest(&saved, mode)? == change.before[i],
                "回退文件已被改动：{saved:?}"
            );
        }
        Ok(change)
    }

    fn check_previous(&self, hashes: &Hashes) -> Result<()> {
        ensure!(self.after == *hashes, "回退记录与当前安装不匹配");
        Ok(())
    }
}

// Only called for a verified generation. Detach it before unlinking its fixed
// members, so an interruption cannot leave a half-deleted rollback in use.
impl Site<'_> {
    fn discard(&self, dir: &Path) -> Result<()> {
        let private = self.path(PRIVATE);
        let detached = tempfile::Builder::new()
            .prefix(".retired-")
            .tempdir_in(&private)?
            .keep();
        fs::rename(dir, &detached)?;
        sync_dir(&private)?;
        if dir.parent() != Some(private.as_path()) {
            sync_dir(dir.parent().unwrap())?;
        }
        for i in 0..COMPONENTS.len() {
            fs::remove_file(component(&detached, i))?;
        }
        fs::remove_file(detached.join(RECORD))?;
        fs::remove_dir(&detached)?;
        sync_dir(&private)
    }
}

enum Source<'a> {
    Running(&'a File),
    Saved(&'a Path),
}

impl Source<'_> {
    fn stage(&self, i: usize, dest: &Path) -> Result<tempfile::NamedTempFile> {
        match self {
            Self::Saved(dir) => stage(dest, open_regular(&component(dir, i))?, MODES[i]),
            Self::Running(exe) => match i {
                0 => stage(dest, *exe, MODES[i]),
                1 => stage(dest, SERVICE, MODES[i]),
                _ => stage(dest, TIMER, MODES[i]),
            },
        }
    }
}

impl Site<'_> {
    fn detect(&self, uid: u32) -> Result<bool> {
        // After uninstall, both the private directory and config remain.
        // No unprivileged caller needs to traverse /etc/plugbak.
        let mut count = 0;
        for name in COMPONENTS {
            count += usize::from(present(&self.path(name))?);
        }
        if count == 0 {
            return Ok(false);
        }
        ensure!(count == COMPONENTS.len(), "系统组件不完整，拒绝更新");
        for name in PARENTS {
            owned(&self.path(name), true, uid)?;
        }
        ensure!(
            owned(&self.path(PRIVATE), true, uid)?.mode() & 0o7777 == 0o700,
            "{PRIVATE} 权限不安全"
        );
        owned(&self.path(SYSTEM_CONFIG), false, uid)?;
        for (name, mode) in COMPONENTS.into_iter().zip(MODES) {
            check_file(&self.path(name), mode, uid)?;
        }
        Ok(true)
    }

    fn hashes(&self) -> Result<Hashes> {
        let [exe, service, timer] = COMPONENTS;
        Ok([
            checked_digest(&self.path(exe), MODES[0])?,
            checked_digest(&self.path(service), MODES[1])?,
            checked_digest(&self.path(timer), MODES[2])?,
        ])
    }

    fn check_legacy(&self, hashes: &Hashes) -> Result<()> {
        ensure!(
            hashes[1] == ORIGINAL_SERVICE && hashes[2] == ORIGINAL_TIMER,
            "没有安装记录，且模板与旧版 install.sh 不匹配，拒绝接管"
        );
        // Old local builds have no published binary hash. Identify the
        // root-owned executable statically; never run an unknown file as root.
        let mut bytes = Vec::new();
        open_regular(&self.path(SYSTEM_BIN))?.read_to_end(&mut bytes)?;
        let contains = |s: &[u8]| bytes.windows(s.len()).any(|w| w == s);
        // Check the native ELF identification and type (executable or PIE).
        let mut header = [0; 24];
        File::open("/proc/self/exe")?.read_exact(&mut header)?;
        ensure!(
            bytes.len() >= header.len()
                && bytes[..7] == header[..7]
                && bytes[18..24] == header[18..24]
                && matches!(u16::from_ne_bytes([bytes[16], bytes[17]]), 2 | 3)
                && contains(b"Verified Linux backups for removable disks")
                && contains(b"Scheduler entry point: daily backup, monthly drill and Btrfs scrub")
                && contains(b"/etc/plugbak.toml"),
            "没有安装记录，无法确认 {SYSTEM_BIN} 是旧版 PlugBak，拒绝接管"
        );
        println!("将备份并接管旧版系统副本，原程序 SHA-256：{}", hashes[0]);
        Ok(())
    }

    fn previous(&self, current: &Hashes) -> Result<Option<Change>> {
        let dir = self.path(ROLLBACK);
        if !present(&dir)? {
            return Ok(None);
        }
        let saved = Change::read(&dir, true)?;
        saved.check_previous(current)?;
        // A crash just after commit may have left the older generation here.
        let older = dir.join(OLDER);
        if present(&older)? {
            Change::read(&older, false)?.check_previous(&saved.before)?;
            self.discard(&older)?;
        }
        Ok(Some(saved))
    }

    pub(super) fn remove_rollback(&self, current: &Hashes) -> Result<()> {
        if self.previous(current)?.is_some() {
            self.discard(&self.path(ROLLBACK))?;
        }
        Ok(())
    }

    fn save(&self, change: &Change) -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix(".update-")
            .tempdir_in(self.path(PRIVATE))?;
        let dir = temp.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for (i, name) in COMPONENTS.into_iter().enumerate() {
            publish(
                &component(dir, i),
                open_regular(&self.path(name))?,
                MODES[i],
            )?;
        }
        publish(&dir.join(RECORD), &serde_json::to_vec(change)?[..], 0o600)?;
        ensure!(Change::read(dir, false)? == *change, "系统回退副本核对失败");
        plugbak::publish(dir, &self.path(PENDING))?;
        let _ = temp.keep();
        Ok(())
    }

    fn activate(
        &self,
        source: Source<'_>,
        current: &Hashes,
        recorded: Option<&Hashes>,
        desired: &Hashes,
        legacy: bool,
        refresh: &mut impl FnMut(bool) -> Result<()>,
    ) -> Result<()> {
        // Each destination can be on a different filesystem. Finish and sync
        // all copies in their own directories before the first replacement.
        let mut staged = Vec::new();
        for (i, name) in COMPONENTS.into_iter().enumerate() {
            if current[i] == desired[i] {
                continue;
            }
            let path = self.path(name);
            let tmp = source.stage(i, &path)?;
            ensure!(
                digest_file(tmp.as_file())? == desired[i],
                "暂存文件校验失败"
            );
            staged.push((i, path, tmp));
        }
        let record = self.path(RECEIPT);
        let next_record = if legacy {
            None
        } else {
            Some(stage(&record, &serde_json::to_vec(desired)?[..], 0o600)?)
        };
        for (i, path, tmp) in staged {
            ensure!(
                checked_digest(&path, MODES[i])? == current[i],
                "文件已被改动：{path:?}"
            );
            tmp.persist(&path)?;
            sync_dir(path.parent().unwrap())?;
            plugbak::fault("update-component")?;
        }
        if let Some(expected) = recorded {
            ensure!(receipt(&record)? == *expected, "安装记录已被改动");
            if let Some(tmp) = next_record {
                tmp.persist(&record)?;
            } else {
                fs::remove_file(&record)?;
            }
        } else if let Some(tmp) = next_record {
            tmp.persist_noclobber(&record)?;
        }
        sync_dir(&self.path(PRIVATE))?;
        ensure!(
            self.hashes()? == *desired && (legacy || receipt(&record)? == *desired),
            "系统组件校验失败"
        );
        refresh(!legacy)
    }

    fn recover(&self, refresh: &mut impl FnMut(bool) -> Result<()>) -> Result<()> {
        let dir = self.path(PENDING);
        let change = Change::read(&dir, true)?;
        let older = dir.join(OLDER);
        let previous = self.path(ROLLBACK);
        if present(&older)? {
            ensure!(!present(&previous)?, "回退目录冲突");
            Change::read(&older, false)?.check_previous(&change.before)?;
        }
        let current = self.hashes()?;
        for (i, actual) in current.iter().enumerate() {
            ensure!(
                *actual == change.before[i] || *actual == change.after[i],
                "{} 在更新期间被改动，拒绝覆盖",
                COMPONENTS[i]
            );
        }
        let record = self.path(RECEIPT);
        let recorded = if present(&record)? {
            let hashes = receipt(&record)?;
            ensure!(
                hashes == change.after || (!change.legacy && hashes == change.before),
                "安装记录在更新期间被改动，拒绝覆盖"
            );
            Some(hashes)
        } else {
            ensure!(change.legacy, "安装记录丢失");
            None
        };
        self.activate(
            Source::Saved(&dir),
            &current,
            recorded.as_ref(),
            &change.before,
            change.legacy,
            refresh,
        )?;
        if present(&older)? {
            plugbak::publish(&older, &previous)?;
        }
        self.discard(&dir)
    }

    fn update(
        &self,
        candidate: Option<File>,
        refresh: &mut impl FnMut(bool) -> Result<()>,
    ) -> Result<()> {
        let pending = self.path(PENDING);
        let rollback = self.path(ROLLBACK);
        if candidate.is_none() && present(&pending)? {
            self.recover(refresh)?;
            println!("已恢复更新中断前的系统组件。");
            return Ok(());
        }
        self.require_complete_update()?;
        let before = self.hashes()?;
        let record = self.path(RECEIPT);
        let legacy = !present(&record)?;
        if legacy {
            ensure!(
                candidate.is_some() && !present(&rollback)?,
                "缺少安装记录，无法回退或接管已有回退副本的安装"
            );
            self.check_legacy(&before)?;
        } else {
            ensure!(
                receipt(&record)? == before,
                "系统组件与安装记录不符，拒绝覆盖"
            );
        }
        let previous = self.previous(&before)?;
        let (source, after) = if let Some(exe) = &candidate {
            (
                Source::Running(exe),
                [digest_file(exe)?, hash(SERVICE), hash(TIMER)],
            )
        } else {
            let saved = previous.as_ref().context("没有可回退的系统副本")?;
            (Source::Saved(&rollback), saved.before.clone())
        };
        if !legacy && before == after {
            println!("系统组件已一致，保留现有回退副本。");
            return Ok(());
        }
        let change = Change {
            before,
            after,
            legacy,
        };
        self.save(&change).context(
            "未能完成系统回退副本，如果出现未完成的更新请运行 plugbak update --rollback",
        )?;
        let result = (|| -> Result<()> {
            self.activate(
                source,
                &change.before,
                (!legacy).then_some(&change.before),
                &change.after,
                false,
                refresh,
            )?;
            // Keep the previous rollback reachable until the new generation
            // has been verified, relabelled and accepted by systemd.
            if let Some(saved) = &previous {
                ensure!(
                    Change::read(&rollback, false)? == *saved,
                    "回退副本在更新期间被改动"
                );
                plugbak::publish(&rollback, &pending.join(OLDER))?;
            }
            plugbak::publish(&pending, &rollback)
        })();
        if let Err(error) = result {
            ensure!(
                present(&pending)?,
                "更新已切换，但无法确认记录已持久化：{error:#}。请检查 {ROLLBACK}"
            );
            return match self.recover(refresh) {
                Ok(()) => Err(error.context("更新失败，已恢复原系统组件")),
                Err(recovery) => bail!(
                    "更新失败：{error:#}。恢复失败：{recovery:#}。请保留 {PENDING} 并运行 plugbak update --rollback"
                ),
            };
        }
        if previous.is_some() {
            self.discard(&rollback.join(OLDER))
                .context("切换已完成，但旧回退副本清理失败")?;
        }
        if candidate.is_some() {
            println!("已同步系统组件，原副本保存在 {ROLLBACK}。");
        } else {
            println!("已回退系统组件，替换前的副本保存在 {ROLLBACK}。");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
