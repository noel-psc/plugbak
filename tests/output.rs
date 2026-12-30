use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
#[cfg(feature = "fault-injection")]
use std::{
    io::{BufRead, BufReader},
    process::Stdio,
};

struct Session {
    tmp: tempfile::TempDir,
    config: PathBuf,
}

impl Session {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let config = base.join("example.toml");
        let state = base.join("state");
        let disk = base.join("disk");
        let source = base.join("source");
        fs::create_dir(&disk).unwrap();
        fs::create_dir_all(source.join("docs")).unwrap();
        fs::write(source.join("docs/never-display-this-name"), b"draft").unwrap();
        fs::write(
            &config,
            format!(
                r#"state_dir = {state:?}
[targets.media]
type = "directory"
path = {disk:?}
id = "preview"
[jobs.personal]
engine = "archive"
target = "media"
source = {source:?}
rules = [{{path="docs", mode="archive"}}]
[jobs.other]
engine = "archive"
target = "media"
source = {source:?}
rules = [{{path="docs", mode="archive"}}]
"#
            ),
        )
        .unwrap();
        let lab = Self { tmp, config };
        lab.ok(&["enroll", "media"]);
        lab
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        c.env_remove("PLUGBAK_FAULT")
            .env_remove("PLUGBAK_TEST_SPACE")
            .arg("--config")
            .arg(&self.config)
            .args(args);
        c
    }
    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.stdout.contains(&27),
            "redirected output should not use terminal controls"
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("never-display-this-name"));
        out
    }
    fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.ok(args).stdout).unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.ok(args).stdout).unwrap()
    }
}

#[test]
fn compact_and_detailed_views_distinguish_unobserved_jobs_without_live_media() {
    let lab = Session::new();
    lab.ok(&["run", "personal"]);
    let disk = lab.tmp.path().join("disk");
    fs::rename(&disk, lab.tmp.path().join("detached")).unwrap();
    let short = lab.text(&[]);
    assert!(
        short.contains("personal")
            && short.contains("已完成")
            && short.contains("other")
            && short.contains("暂无记录"),
        "{short}"
    );
    assert!(!short.contains("可拔"));
    let table = lab.text(&["status"]);
    for column in ["任务", "状态", "最近成功", "上次可用", "rsync", "media"] {
        assert!(table.contains(column), "{table}");
    }
    assert!(
        !table.contains("已卸载"),
        "directory targets aren't removable mounts"
    );
    let one = lab.text(&["status", "personal"]);
    assert!(!one.contains("other"));
    assert_eq!(lab.json(&["--json"]), lab.json(&["status", "--json"]));
    assert!(!disk.exists());
}

#[test]
fn history_can_identify_and_restore_older_versions_without_exposing_source_paths() {
    let lab = Session::new();
    lab.ok(&["run", "personal"]);
    lab.ok(&["run", "other"]);
    lab.ok(&["run", "personal"]);
    let before = lab.json(&["history", "personal", "--json"]);
    let first = before[0]["id"].as_str().unwrap();
    let second = before[1]["id"].as_str().unwrap();
    let text = lab.text(&["history", "personal"]);
    assert!(text.find(second).unwrap() < text.find(first).unwrap());
    assert!(text.contains("恢复点") && !text.contains("other"), "{text}");
    let all = lab.text(&["history"]);
    assert!(all.contains("other") && all.contains("personal"));
    assert_eq!(lab.json(&["history", "personal", "--json"]), before);
}

#[cfg(feature = "fault-injection")]
fn quit_watch(lab: &Session, columns: u16, key: u8, color: bool) {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut controller = -1;
    let mut terminal = -1;
    let dims = libc::winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes two independent descriptors. Each is then
    // owned by exactly one File, independent of the developer's real tty.
    let (mut master, slave) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut controller,
                &mut terminal,
                std::ptr::null_mut(),
                std::ptr::null(),
                &dims
            ),
            0
        );
        (
            fs::File::from_raw_fd(controller),
            fs::File::from_raw_fd(terminal),
        )
    };
    let mut cmd = lab.command(&["watch", "personal"]);
    cmd.env("TERM", "xterm-256color").env_remove("NO_COLOR");
    if !color {
        cmd.env("NO_COLOR", "1");
    }
    let mut viewer = cmd
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    let mut bytes = Vec::new();
    let mut sent = false;
    let mut fd = libc::pollfd {
        fd: master.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < end {
        // SAFETY: one valid pollfd for the live master descriptor.
        if unsafe { libc::poll(&mut fd, 1, 1000) } <= 0 {
            continue;
        }
        let mut part = [0; 4096];
        let Ok(n) = master.read(&mut part) else {
            break;
        };
        bytes.extend_from_slice(&part[..n]);
        let text = String::from_utf8_lossy(&bytes);
        if !sent && text.contains("退出查看") {
            master.write_all(&[key]).unwrap();
            sent = true;
        }
        if text.contains("\x1b[?1049l") {
            break;
        }
    }
    let screen = String::from_utf8_lossy(&bytes);
    if !screen.contains("\x1b[?1049l") {
        let _ = viewer.kill();
    }
    assert!(viewer.wait().unwrap().success(), "{screen}");
    assert!(
        screen.contains("请勿拔") && screen.contains("\x1b[?25h"),
        "{screen}"
    );
    assert_eq!(screen.contains("\x1b[36m"), color);
    let mut mode = std::mem::MaybeUninit::uninit();
    // SAFETY: inspect the terminal only after a successful tcgetattr.
    unsafe {
        assert_eq!(libc::tcgetattr(slave.as_raw_fd(), mode.as_mut_ptr()), 0);
        assert_ne!(mode.assume_init().c_lflag & libc::ICANON, 0);
    }
}

#[test]
#[cfg(feature = "fault-injection")]
fn observer_exits_without_stopping_the_writer_and_distinguishes_abrupt_exit() {
    let lab = Session::new();
    let mut process = lab
        .command(&["run", "personal"])
        .env("PLUGBAK_FAULT", "pause:transfer")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(process.stderr.take().unwrap());
    let mut line = String::new();
    while stderr.read_line(&mut line).unwrap() != 0 && !line.contains("PLUGBAK_VM_PAUSED:transfer")
    {
        line.clear();
    }
    let result = std::panic::catch_unwind(|| {
        assert!(line.contains("PLUGBAK_VM_PAUSED"), "{line}");
        let live = lab.json(&["watch", "personal", "--json", "--once"]);
        assert_eq!(live["active"], true);
        assert!(
            live["phase"].is_string() && live["progress"].is_object(),
            "{live}"
        );
        let table = lab.text(&["watch", "personal", "--once"]);
        assert!(
            table.contains("请勿拔") && !table.contains("已完成"),
            "{table}"
        );
        quit_watch(&lab, 80, b'q', true);
        quit_watch(&lab, 42, 3, false);
        let diagnosis = lab.json(&["doctor", "personal", "--json"]);
        assert!(
            diagnosis["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["code"] == "running")
        );
    });
    let running = process.try_wait().unwrap().is_none();
    if running {
        process.kill().unwrap();
    }
    process.wait().unwrap();
    result.unwrap();
    assert!(running);
    let stale = lab.json(&["watch", "personal", "--json", "--once"]);
    assert_eq!(stale["active"], false);
    assert!(stale["progress"].is_null());
    let table = lab.text(&["status", "personal"]);
    assert!(
        table.contains("中断") && !table.contains("已完成"),
        "{table}"
    );
    lab.ok(&["run", "personal"]);
    assert!(lab.text(&["watch", "personal"]).contains("已完成"));
}
