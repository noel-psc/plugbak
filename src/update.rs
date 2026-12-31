//! User-side updates never build as root and never use a checkout from the caller's cwd.
use crate::{SYSTEM_BIN, SYSTEM_CONFIG, service, terminal};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use plugbak::{digest, digest_file};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REPO: &str = "https://github.com/noel-psc/plugbak.git";
const MAIN: &str = "refs/heads/main";
const REVISION: Option<&str> = option_env!("PLUGBAK_GIT_REVISION");

#[derive(Args)]
pub(super) struct Options {
    /// 只查官方 main 的提交，不构建、不安装。
    #[arg(long, conflicts_with_all = ["system", "rollback"])]
    check: bool,
    /// 不联网，只把已安装的 Cargo 命令同步到已有系统副本。
    #[arg(long, conflicts_with = "rollback")]
    system: bool,
    /// 不联网，将系统程序和模板恢复到更新前的版本，保留当前用户命令。
    #[arg(long)]
    rollback: bool,
}

fn valid_revision(value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|c| c.is_ascii_hexdigit())
        && value.bytes().any(|c| c != b'0')
}

fn parse_head(reply: &str) -> Result<&str> {
    let mut lines = reply.lines();
    let (sha, branch) = lines
        .next()
        .and_then(|s| s.split_once('\t'))
        .context("GitHub 没有返回 main 的提交")?;
    ensure!(
        lines.next().is_none() && branch == MAIN && valid_revision(sha),
        "无法唯一确认 GitHub main 的提交"
    );
    Ok(sha)
}

fn tool(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    // In particular, ignore per-project URL rewrites and Cargo/rustup overrides.
    cmd.current_dir("/")
        .env_remove("KOPIA_PASSWORD")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_SSL_NO_VERIFY")
        .env_remove("GIT_ASKPASS")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

fn head(repo: &str) -> Result<String> {
    let result = tool("git")
        .args(["ls-remote", "--exit-code", "--refs", repo, MAIN])
        .output()
        .context("无法运行 git，请先安装 Git")?;
    ensure!(
        result.status.success(),
        "无法读取 GitHub main，请检查网络和仓库访问权限（{}）",
        result.status
    );
    Ok(parse_head(std::str::from_utf8(&result.stdout)?)?.to_owned())
}

fn prompt(label: &str) -> Result<bool> {
    print!("{label} [y/N] › ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "是"
    ))
}

fn user_binary() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let bin = if exe == Path::new(SYSTEM_BIN) {
        let root = env::var_os("CARGO_INSTALL_ROOT")
            .or_else(|| env::var_os("CARGO_HOME"))
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cargo")))
            .context("无法定位 Cargo 安装目录")?;
        root.join("bin/plugbak")
    } else {
        exe
    };
    ensure!(
        bin.is_absolute() && bin.ends_with("bin/plugbak") && bin != Path::new(SYSTEM_BIN),
        "请运行 Cargo 安装的用户命令，如 ~/.cargo/bin/plugbak update"
    );
    Ok(bin)
}

fn open_user_binary(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("无法打开 Cargo 用户命令 {path:?}"))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o022 == 0
            && metadata.mode() & 0o100 != 0,
        "拒绝使用非本人所有或权限不安全的 Cargo 程序：{path:?}"
    );
    Ok(file)
}

fn tracked(root: &Path) -> Result<()> {
    let list = tool("cargo")
        .args(["install", "--list", "--root"])
        .arg(root)
        .output()
        .context("无法运行 cargo，请安装 Rust 和 Cargo")?;
    ensure!(list.status.success(), "无法读取 Cargo 安装记录");
    let mut ours = false;
    for line in std::str::from_utf8(&list.stdout)?.lines() {
        if !line.starts_with(char::is_whitespace) {
            ours = line.starts_with("plugbak v");
        } else if ours && line.trim() == "plugbak" {
            return Ok(());
        }
    }
    bail!("该路径没有 PlugBak 的 Cargo 安装记录，拒绝覆盖")
}

fn install_command(
    repo: &str,
    revision: &str,
    target: &Path,
    root: &Path,
    publish: bool,
) -> Command {
    let mut cmd = tool("cargo");
    cmd.env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
        .env("PLUGBAK_GIT_REVISION", revision)
        .args([
            "install",
            "--locked",
            "--git",
            repo,
            "--rev",
            revision,
            "--bin",
            "plugbak",
            "--target-dir",
        ])
        .arg(target)
        .arg("--root")
        .arg(root);
    if publish {
        // Reuse precisely the staged checkout and build, letting Cargo own its
        // install lock and tracking files. No second network resolution.
        cmd.args(["--offline", "--force"]);
    } else if let Some(path) = env::var_os("PATH") {
        // Cargo would otherwise tell users to add a disposable directory to
        // their shell profile. Append it only in this child, after real tools.
        let dirs = env::split_paths(&path).chain(std::iter::once(root.join("bin")));
        if let Ok(path) = env::join_paths(dirs) {
            cmd.env("PATH", path);
        }
    }
    cmd.arg("plugbak");
    cmd
}

fn check_candidate(bin: &Path) -> Result<()> {
    let help = tool(bin)
        .args(["update", "--help"])
        .output()
        .context("无法运行待安装版本")?;
    let usage = String::from_utf8_lossy(&help.stdout);
    ensure!(
        help.status.success() && usage.contains("--system") && usage.contains("--rollback"),
        "该提交还不支持完整的 plugbak update，保留当前版本"
    );
    if Path::new(SYSTEM_CONFIG).try_exists()? {
        let valid = tool(bin).arg("check-config").output()?;
        ensure!(
            valid.status.success(),
            "新版本无法读取现有系统配置，保留当前版本。请先检查 {SYSTEM_CONFIG}"
        );
    }
    Ok(())
}

fn deploy_user(repo: &str, revision: &str, bin: &Path, system: bool) -> Result<File> {
    let root = bin
        .parent()
        .and_then(Path::parent)
        .context("无效的用户安装目录")?;
    let previous = open_user_binary(bin)?;
    tracked(root)?;
    let idle = || -> Result<()> {
        if system {
            service::check_update_idle()?;
        }
        previous
            .try_lock()
            .context("用户程序正在执行任务，请等待结束")?;
        Ok(())
    };
    idle()?;
    previous.unlock()?;
    let stage = tempfile::Builder::new()
        .prefix(".plugbak-update-")
        .tempdir_in(root)?;
    let build = stage.path().join("build");
    let candidate = stage.path().join("bin/plugbak");
    println!("1 / 2  在临时目录构建并检查所选提交，现有程序仍可用…");
    let build_status = install_command(repo, revision, &build, stage.path(), false)
        .status()
        .context("无法运行 cargo install")?;
    ensure!(
        build_status.success(),
        "Cargo 构建失败（{build_status}），保留当前版本"
    );
    check_candidate(&candidate)?;
    let expected = digest(&candidate)?;
    // A backup or another update may have started during compilation.
    idle()?;
    let original = previous.metadata()?;
    let current = bin.symlink_metadata()?;
    ensure!(
        (original.dev(), original.ino()) == (current.dev(), current.ino()),
        "构建期间用户程序已变更，请重新检查"
    );
    println!("2 / 2  从本地构建缓存更新 Cargo 命令…");
    let install_status = install_command(repo, revision, &build, root, true)
        .status()
        .context("无法运行 cargo install")?;
    ensure!(
        install_status.success(),
        "Cargo 安装失败（{install_status}），未同步系统副本"
    );
    let installed = open_user_binary(bin)?;
    ensure!(
        digest_file(&installed)? == expected,
        "Cargo 安装结果与已检查的候选程序不同，未同步系统副本"
    );
    println!("已更新 Cargo 命令：{bin:?}");
    Ok(installed)
}

fn pinned(file: &File) -> String {
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
}

fn authorize(file: &File, rollback: bool) -> Result<()> {
    service::check_update_idle()?;
    let question = if rollback {
        "只回退系统程序和模板，保留当前 Cargo 命令。继续使用 sudo？"
    } else {
        println!("系统副本：{SYSTEM_BIN} 和 systemd 模板。保留配置、凭据和定时器设置。");
        println!("更新前保存回退副本。没有安装记录时将接管经核对的旧版安装。");
        "允许通过 sudo 同步系统副本？"
    };
    if !prompt(question)? {
        println!("未更改系统副本。");
        if !rollback {
            println!("稍后运行 plugbak update --system 即可同步，无需重新构建。");
        }
        return Ok(());
    }
    // Keep the selected inode open while sudo authenticates. Do not resolve a
    // new user-writable path after confirmation or rely on sudo's PATH.
    file.try_lock()
        .context("用户程序正在执行任务，请等待结束")?;
    let executable = pinned(file);
    let status = Command::new("/usr/bin/sudo")
        .current_dir("/")
        .env_remove("KOPIA_PASSWORD")
        .args([
            "--",
            &executable,
            "update",
            if rollback { "--rollback" } else { "--system" },
        ])
        .status()
        .context("无法运行 sudo，请检查管理员权限")?;
    ensure!(
        status.success(),
        "系统操作未完成（{status}）。请检查上面的提示，用户命令与系统副本可能不一致"
    );
    Ok(())
}

pub(super) fn run(options: Options) -> Result<()> {
    if rustix::process::geteuid().is_root() {
        ensure!(
            options.system || options.rollback,
            "请用普通用户执行 plugbak update，不要用 root 下载或编译源码"
        );
        return service::update_system(options.rollback);
    }
    ensure!(
        options.check || terminal::interactive(),
        "请在交互终端确认更新。只读查看请用 plugbak update --check"
    );
    if options.rollback {
        return authorize(&File::open("/proc/self/exe")?, true);
    }
    if options.system {
        ensure!(
            service::installed()?,
            "没有系统副本。首次安装请用 install --config 指定配置"
        );
        let bin = user_binary()?;
        let user = open_user_binary(&bin)?;
        check_candidate(Path::new(&pinned(&user)))?;
        return authorize(&user, false);
    }
    println!("正在查询 {REPO} 的 main 分支…");
    let revision = head(REPO)?;
    let local = REVISION.filter(|s| valid_revision(s));
    println!(
        "当前提交  {}",
        local.unwrap_or("未记录（本地构建或直接安装）")
    );
    println!("远端提交  {revision}");
    println!("https://github.com/noel-psc/plugbak/commit/{revision}");
    let same_revision = local == Some(revision.as_str());
    if options.check {
        if same_revision {
            println!("当前运行的程序已是该提交。");
        }
        return Ok(());
    }
    let bin = user_binary()?;
    let system = service::installed()?;
    let user = if same_revision
        && (bin == env::current_exe()?
            || digest(&bin)? == digest_file(&File::open("/proc/self/exe")?)?)
    {
        println!("当前用户命令已是该提交。");
        open_user_binary(&bin)?
    } else {
        println!("目标程序  {bin:?}");
        println!("main 是开发分支。确认后将以当前用户身份编译并运行该提交的代码。");
        if !prompt("从该提交构建并更新当前用户的 PlugBak？")? {
            println!("已取消，未更改程序。");
            return Ok(());
        }
        deploy_user(REPO, &revision, &bin, system)?
    };
    if system {
        if digest_file(&user)? == digest(Path::new(SYSTEM_BIN))? {
            println!("系统副本与用户命令一致。");
        } else {
            authorize(&user, false)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
