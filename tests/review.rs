use std::{fs, path::PathBuf, process::Command};

use serde_json::Value;
use tempfile::TempDir;

const PRIVATE: &str = "scratch/私人草稿\x1b[2J";

struct Lab {
    home: TempDir,
    config: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let config = root.join("jobs.toml");
        let disk = root.join("disk");
        let state = root.join("state");
        let source = root.join("source");
        fs::create_dir(&disk).unwrap();
        fs::create_dir_all(source.join("docs")).unwrap();
        fs::create_dir_all(source.join("scratch")).unwrap();
        fs::write(source.join("docs/keep"), b"permanent").unwrap();
        fs::write(source.join(PRIVATE), b"draft").unwrap();
        fs::write(
            &config,
            format!(
                r#"
state_dir = {state:?}
[targets.usb]
type = "directory"
path = {disk:?}
id = "test-disk"
[jobs.media]
engine = "archive"
target = "usb"
source = {source:?}
rules = [
    {{ path = "docs", mode = "archive" }},
    {{ path = "scratch", mode = "snapshot", days = 0 }},
]
"#
            ),
        )
        .unwrap();
        let lab = Self { home, config };
        lab.ok(&["enroll", "usb"]);
        lab.ok(&["run", "media"]);
        lab
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        cmd.env_remove("PLUGBAK_FAULT")
            .env_remove("PLUGBAK_TEST_SPACE")
            .arg("--config")
            .arg(&self.config)
            .args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, command: &str) -> Value {
        serde_json::from_str(&self.ok(&[command, "media", "--json"])).unwrap()
    }
}

#[test]
fn s15_s17_review_explains_shared_data_without_exposing_names_or_authorizing_cleanup() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let before = lab.json("history");
    let clean = lab.json("clean");
    let plain = lab.ok(&["review", "media"]);
    assert!(plain.contains("只读") && plain.contains("5 B"));
    assert!(plain.contains("逻辑") && plain.contains("物理") && plain.contains("未知"));
    assert!(plain.contains("plugbak clean media") && plain.contains("确认"));
    assert!(!plain.contains("私人") && !plain.contains("docs/keep") && !plain.contains('\x1b'));
    assert!(!plain.contains(clean["token"].as_str().unwrap()));
    let rejected = lab
        .command(&[
            "review",
            "media",
            "--confirm",
            clean["token"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());

    let review = lab.json("review");
    assert_eq!(review, clean);
    let old = &review["versions"][0];
    assert_eq!(
        old["entries"][PRIVATE]["expired"]["remaining_references"],
        1
    );
    assert_eq!(old["entries"]["docs/keep"], "archive");
    assert!(review["estimated_reclaimable_bytes"].is_null());
    assert_eq!(lab.json("history"), before);
    let data = lab
        .home
        .path()
        .join("disk/PlugBak/snapshots/media")
        .join(old["id"].as_str().unwrap())
        .join("data");
    assert_eq!(fs::read(data.join(PRIVATE)).unwrap(), b"draft");
}

#[test]
fn s13_s15_out_of_scope_paths_are_retained_even_without_retirement_candidates() {
    let lab = Lab::new();
    let empty = lab.ok(&["review", "media"]);
    assert!(empty.contains("没有待退役") && !empty.contains("未知"));
    let rules = fs::read_to_string(&lab.config).unwrap();
    fs::write(
        &lab.config,
        rules.replace("mode = \"snapshot\", days = 0", "mode = \"exclude\""),
    )
    .unwrap();
    lab.ok(&["run", "media"]);
    let plain = lab.ok(&["review", "media"]);
    assert!(plain.contains("范围不明") && plain.contains("保留"));
    assert!(!plain.contains("私人") && !plain.contains('\x1b'));
    let preview = lab.json("review");
    assert_eq!(preview["versions"], serde_json::json!([]));
    let paths = preview["ambiguous"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert!(paths.as_array().unwrap().iter().any(|p| p == PRIVATE));
}

#[cfg(feature = "fault-injection")]
#[test]
fn s15_s20_read_only_review_preserves_the_unverified_publication_barrier() {
    let lab = Lab::new();
    let failure = lab
        .command(&["run", "media"])
        .env("PLUGBAK_FAULT", "exit:published")
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(86));
    let before = lab.json("history");
    let plain = lab.ok(&["review", "media"]);
    assert!(plain.contains("清理受阻") && plain.contains("核验"));
    assert!(!plain.contains("plugbak clean") && !plain.contains("--confirm"));
    let preview = lab.json("review");
    assert!(preview["blocked"].is_string() && preview["token"].is_null());
    assert_eq!(preview, lab.json("clean"));
    assert_eq!(lab.json("history"), before);
}
