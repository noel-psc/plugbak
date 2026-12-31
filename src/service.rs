//! System deployment is explicit. No task, target or credential is opened here.
use crate::{
    SYSTEM_BIN, SYSTEM_CONFIG,
    config::{Config, Job},
    doctor,
};
use anyhow::{Context, Result, bail, ensure};
use plugbak::{digest, digest_file, disk::Target, hash, sync_dir};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

mod upgrade;
pub(crate) use upgrade::{check_update_idle, installed, update_system};

const PRIVATE: &str = "/etc/plugbak";
const RECEIPT: &str = "/etc/plugbak/installed.json";
const ROLLBACK: &str = "/etc/plugbak/rollback";
const PENDING: &str = "/etc/plugbak/update.pending";
const PARENTS: [&str; 6] = [
    "/etc",
    "/etc/systemd",
    "/etc/systemd/system",
    "/usr",
    "/usr/local",
    "/usr/local/bin",
];
const COMPONENTS: [&str; 3] = [
    SYSTEM_BIN,
    "/etc/systemd/system/plugbak@.service",
    "/etc/systemd/system/plugbak@.timer",
];
const MODES: [u32; 3] = [0o755, 0o644, 0o644];
const SERVICE: &[u8] = include_bytes!("../systemd/plugbak@.service");
const TIMER: &[u8] = include_bytes!("../systemd/plugbak@.timer");

// The directory stays in place across uninstall/reinstall. Concurrent jobs share
// the lease; deployment must not race a manual invocation or a starting service.
pub(super) fn job_lease() -> Result<Option<File>> {
    if !rustix::process::geteuid().is_root() {
        let exe = File::open("/proc/self/exe")?;
        exe.try_lock_shared().context("PlugBak 用户程序正在更新")?;
        return Ok(Some(exe));
    }
    let dir = match directory(Path::new(PRIVATE)) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    dir.try_lock_shared().context("PlugBak 系统组件正在变更")?;
    Site(Path::new("/")).require_complete_update()?;
    Ok(Some(dir))
}

fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn open_regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "必须是普通文件：{path:?}");
    Ok(file)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn trusted(path: &Path, dir: bool) -> Result<fs::Metadata> {
    owned(path, dir, rustix::process::geteuid().as_raw())
}

fn owned(path: &Path, dir: bool, uid: u32) -> Result<fs::Metadata> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("无法检查 {path:?}"))?;
    ensure!(
        (if dir { meta.is_dir() } else { meta.is_file() })
            && meta.uid() == uid
            && meta.mode() & 0o022 == 0,
        "拒绝操作类型、属主或权限不安全的路径：{path:?}"
    );
    Ok(meta)
}

fn stage(path: &Path, mut input: impl Read, mode: u32) -> Result<tempfile::NamedTempFile> {
    let parent = path.parent().context("缺少安装目录")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut input, &mut tmp)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn publish(path: &Path, input: impl Read, mode: u32) -> Result<()> {
    stage(path, input, mode)?
        .persist_noclobber(path)
        .with_context(|| format!("无法安装 {path:?}，不覆盖已有文件"))?;
    sync_dir(path.parent().unwrap())
}

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("/usr/bin/systemctl")
        .env_clear()
        .env("LC_ALL", "C")
        .args([
            "--system",
            "--no-ask-password",
            "--no-pager",
            "--no-legend",
            "--plain",
        ])
        .args(args)
        .output()
        .context("无法调用 systemctl")?;
    ensure!(
        out.status.success(),
        "systemctl {} 失败：{}",
        args[0],
        out.status
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn ensure_idle() -> Result<()> {
    // Default list-units includes active, pending and failed instances, even
    // those no longer mentioned in the current config. Never stop one here.
    let active = systemctl(&["list-units", "plugbak@*.service", "plugbak@*.timer"])?;
    ensure!(
        active.trim().is_empty(),
        "仍有活动、排队或失败的实例，请检查 systemctl list-units 'plugbak@*'"
    );
    // Filtering by an unmatched name glob can return exit 1. Query enabled
    // units by state so a failed query cannot be mistaken for an empty result.
    // A template with an enabled non-default instance can be "indirect".
    let enabled = systemctl(&[
        "list-unit-files",
        "--state=enabled,enabled-runtime,indirect",
    ])?;
    ensure!(
        !enabled
            .lines()
            .filter_map(|line| line.split_ascii_whitespace().next())
            .any(|name| name.starts_with("plugbak@")
                && (name.ends_with(".timer") || name.ends_with(".service"))),
        "仍有设置为开机启用的 PlugBak 实例，请先禁用并等待任务结束"
    );
    Ok(())
}

fn requirements(cfg: &Config) -> Result<()> {
    let mut archive = false;
    for (name, job) in &cfg.jobs {
        let physical = matches!(cfg.targets[job.target()], Target::Btrfs { .. });
        let kopia = matches!(job, Job::Kopia { .. });
        let (_, missing) = doctor::executables(cfg, physical, kopia, true);
        ensure!(
            missing.is_empty(),
            "{name} 缺少系统程序：{}",
            missing.join("、")
        );
        archive |= !kopia;
    }
    if archive {
        let user = cfg
            .archive_user
            .as_deref()
            .context("系统归档必须指定普通用户 archive_user；仅手动的目录任务不需要安装系统组件")?;
        let id = Command::new("/usr/bin/id")
            .env_clear()
            .args(["-u", "--", user])
            .output()?;
        ensure!(
            id.status.success() && std::str::from_utf8(&id.stdout)?.trim().parse::<u32>()? != 0,
            "archive_user 必须是已有的非 root 用户"
        );
    }
    Ok(())
}

// The CLI always operates at /. Tests use an isolated filesystem tree. Neither
// user configuration nor the receipt can supply a path to remove.
struct Site<'a>(&'a Path);
impl Site<'_> {
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(&name[1..])
    }

    fn lock(&self, create: bool) -> Result<File> {
        for parent in PARENTS {
            trusted(&self.path(parent), true)?;
        }
        let private = self.path(PRIVATE);
        if create && !present(&private)? {
            fs::DirBuilder::new().mode(0o700).create(&private)?;
        }
        ensure!(
            trusted(&private, true)?.mode() & 0o7777 == 0o700,
            "{PRIVATE} 只应允许 root 访问"
        );
        let dir = directory(&private)?;
        dir.try_lock()
            .context("有任务或安装操作正在使用 PlugBak，请等待结束")?;
        Ok(dir)
    }

    fn config(&self, source: Option<&Path>) -> Result<Config> {
        let installed = self.path(SYSTEM_CONFIG);
        let path = match (source, present(&installed)?) {
            (Some(path), false) => path,
            (None, true) => {
                trusted(&installed, false)?;
                &installed
            }
            (Some(_), true) => bail!("不覆盖 {SYSTEM_CONFIG}；如需复用原配置，请省略 --config"),
            (None, false) => {
                bail!("首次安装请用 install --config ./plugbak.local.toml 指定可信配置")
            }
        };
        let mut file = open_regular(path).with_context(|| format!("无法打开配置 {path:?}"))?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Config::parse(&text).map_err(|_| {
            anyhow::anyhow!("配置无效，请先用 plugbak --config 文件路径 check-config 检查")
        })
    }

    fn require_complete_update(&self) -> Result<()> {
        ensure!(
            !present(&self.path(PENDING))?,
            "系统更新未完成，请先用 Cargo 副本运行 plugbak update --rollback"
        );
        Ok(())
    }

    fn place(&self, cfg: &Config, new_config: bool, exe: File) -> Result<()> {
        self.require_complete_update()?;
        for name in COMPONENTS.into_iter().chain([RECEIPT, ROLLBACK]) {
            ensure!(!present(&self.path(name))?, "已存在 {name}，拒绝覆盖");
        }
        // Publish the receipt first: a stopped installation can be removed
        // safely, including when only a subset of its files made it to disk.
        let hashes = [digest_file(&exe)?, hash(SERVICE), hash(TIMER)];
        publish(
            &self.path(RECEIPT),
            serde_json::to_vec(&hashes)?.as_slice(),
            0o600,
        )?;
        if new_config {
            // Do not publish free-form comments from the private input.
            publish(
                &self.path(SYSTEM_CONFIG),
                toml::to_string_pretty(cfg)?.as_bytes(),
                0o644,
            )?;
        }
        publish(&self.path(COMPONENTS[0]), exe, MODES[0])?;
        publish(&self.path(COMPONENTS[1]), SERVICE, MODES[1])?;
        publish(&self.path(COMPONENTS[2]), TIMER, MODES[2])
    }

    fn remove(&self) -> Result<()> {
        self.require_complete_update()?;
        let receipt = self.path(RECEIPT);
        ensure!(
            present(&receipt)?,
            "没有本版安装记录，拒绝删除旧版或来源不明的文件"
        );
        let hashes = upgrade::receipt(&receipt)?;
        let mut remove = Vec::new();
        for ((name, mode), expected) in COMPONENTS.into_iter().zip(MODES).zip(&hashes).rev() {
            let path = self.path(name);
            if present(&path)? {
                let meta = trusted(&path, false)?;
                ensure!(
                    meta.mode() & 0o7777 == mode && digest(&path)? == *expected,
                    "{name} 已被改动，停止卸载，未删除文件"
                );
                remove.push(path);
            }
        }
        self.remove_rollback(&hashes)?;
        for path in remove {
            fs::remove_file(&path)?;
            sync_dir(path.parent().unwrap())?;
        }
        Ok(())
    }
}

fn restorecon(extra: &[&str]) -> Result<()> {
    if let Some(cmd) = ["/usr/sbin/restorecon", "/usr/bin/restorecon"]
        .iter()
        .find(|p| Path::new(p).is_file())
    {
        let status = Command::new(cmd)
            .env_clear()
            .args(COMPONENTS)
            .args(extra)
            .status()?;
        ensure!(
            status.success(),
            "系统文件已写入，restorecon 失败，请检查 SELinux 标签"
        );
    }
    Ok(())
}

pub(super) fn install(source: Option<&Path>) -> Result<()> {
    ensure!(
        rustix::process::geteuid().is_root(),
        "安装系统组件需要管理员权限，请用 sudo 运行可信的 PlugBak 可执行文件"
    );
    let site = Site(Path::new("/"));
    let cfg = site.config(source)?;
    requirements(&cfg)?;
    ensure_idle()?;
    let _lock = site.lock(true)?;
    site.place(&cfg, source.is_some(), File::open("/proc/self/exe")?)?;
    restorecon(&[SYSTEM_CONFIG, PRIVATE, RECEIPT])?;
    systemctl(&["daemon-reload"]).context("已写入系统组件，请检查 systemctl daemon-reload")?;
    println!("已安装系统副本和 systemd 模板。未登记磁盘，未启用定时器。");
    for (name, job) in &cfg.jobs {
        if matches!(job, Job::Kopia { .. }) {
            println!("  {name}：另行准备 {PRIVATE}/{name}.env（root，0600，KOPIA_PASSWORD）");
        }
    }
    println!("确认目标后逐个登记：");
    for key in cfg.targets.keys() {
        println!("  sudo {} enroll {key}", COMPONENTS[0]);
    }
    Ok(())
}

pub(super) fn uninstall(confirm: bool) -> Result<()> {
    println!("仅移除安装记录匹配的系统组件：");
    for file in COMPONENTS.into_iter().chain([RECEIPT, ROLLBACK]) {
        println!("  {file}");
    }
    println!("保留配置、凭据、状态索引、所有备份和 Cargo 安装的程序。");
    if !confirm {
        println!(
            "仅预览。先禁用定时器并等待任务结束，再执行 sudo {} uninstall --confirm",
            COMPONENTS[0]
        );
        return Ok(());
    }
    ensure!(
        rustix::process::geteuid().is_root(),
        "卸载系统组件需要管理员权限"
    );
    let site = Site(Path::new("/"));
    let _lock = site.lock(false)?;
    ensure_idle()?;
    site.remove()?;
    systemctl(&["daemon-reload"])
        .context("系统文件已移除，重载失败，请从 Cargo 副本重新执行卸载")?;
    fs::remove_file(RECEIPT)?;
    sync_dir(Path::new(PRIVATE))?;
    println!("已卸载系统组件。要移除当前用户的命令，另行运行 cargo uninstall plugbak。");
    Ok(())
}

#[cfg(test)]
mod tests;
