use std::{
    env, fs,
    os::{
        fd::AsRawFd,
        unix::fs::{PermissionsExt, symlink},
    },
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, ensure};
use plugbak::kopia::Kopia;
use serde_json::Value;

fn cli(job: &Kopia) -> Command {
    let mut cmd = Command::new("kopia");
    cmd.arg("--config-file").arg(&job.config).args([
        "--no-use-keyring",
        "--no-persist-credentials",
        "--no-auto-maintenance",
        "--no-progress",
    ]);
    cmd
}

fn snapshots(job: &Kopia) -> Result<Vec<Value>> {
    let out = cli(job)
        .args([
            "snapshot",
            "list",
            "--all",
            "--show-identical",
            "--incomplete",
            "--json",
        ])
        .output()?;
    ensure!(
        out.status.success(),
        "listing repository failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

// Run the actual CLI, then inject a transport or result failure at its boundary.
fn intercept(operation: &str, filter: &str) -> Result<()> {
    let wrapper = env::current_dir()?.join("bin/kopia");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
export PATH=${{PATH#*:}}
case " $* " in
    *" {operation} "*) result=$(kopia "$@"); printf '%s\n' "$result" {filter} ;;
    *) exec kopia "$@" ;;
esac
"#
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

// Keep Kopia credentials, cache, config and PATH local to a single child test.
fn isolated(test: impl FnOnce(&Kopia, &Path) -> Result<()>) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path();
    if env::var_os("PLUGBAK_KOPIA_TEST").is_none() {
        let bin = base.join("bin");
        fs::create_dir(&bin)?;
        let path = env::var_os("PATH").context("missing PATH")?;
        let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&path)))?;
        let child = Command::new(env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().context("unnamed test")?,
            ])
            .env_clear()
            .env("PLUGBAK_KOPIA_TEST", "1")
            .env("HOME", base)
            .env("TMPDIR", base)
            .env("PATH", path)
            .env("KOPIA_PASSWORD", base.file_name().unwrap())
            .current_dir(base)
            .output()?;
        ensure!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return Ok(());
    }

    let root = base.join("volume");
    let repo = root.join("repo");
    let job = Kopia {
        config: base.join("repository.config"),
        source: base.join("source"),
        sample: "etc/example file".into(),
    };
    fs::create_dir_all(&repo)?;
    fs::create_dir_all(job.source.join("etc"))?;
    fs::write(job.source.join(&job.sample), b"first version")?;
    symlink("etc", job.source.join("link"))?;
    let status = cli(&job)
        .args([
            "repository",
            "create",
            "filesystem",
            "--no-check-for-updates",
            "--path",
        ])
        .arg(repo)
        .status()?;
    ensure!(status.success(), "cannot create temporary repository");
    test(&job, &root)
}

#[test]
fn validates_local_configuration_without_mounting_the_volume() -> Result<()> {
    isolated(|job, _| {
        job.validate()?;
        let mut invalid = job.clone();
        invalid.source = "relative".into();
        assert!(invalid.validate().is_err());
        invalid.source.clone_from(&job.source);
        invalid.sample = "../etc/file".into();
        assert!(invalid.validate().is_err());
        for storage in [
            r#"{"type":"filesystem","config":{}}"#,
            r#"{"type":"s3","config":{"path":"/tmp"}}"#,
        ] {
            fs::write(
                &job.config,
                format!(r#"{{"username":"u","hostname":"h","storage":{storage}}}"#),
            )?;
            assert!(job.validate().is_err());
        }
        Ok(())
    })
}

#[test]
fn rejects_another_volume_and_links_before_writing() -> Result<()> {
    isolated(|job, root| {
        let other = root.with_file_name("other");
        fs::create_dir(&other)?;
        assert!(job.backup(&other, "other").is_err());
        let alias = other.join("repo");
        symlink(root.join("repo"), &alias)?;
        let mut config: Value = serde_json::from_slice(&fs::read(&job.config)?)?;
        config["storage"]["config"]["path"] = serde_json::to_value(alias)?;
        let wrong = Kopia {
            config: other.join("repository.config"),
            source: job.source.clone(),
            sample: job.sample.clone(),
        };
        fs::write(&wrong.config, serde_json::to_vec(&config)?)?;
        assert!(wrong.backup(&other, "link").is_err());
        assert!(snapshots(job)?.is_empty());
        Ok(())
    })
}

#[test]
fn nonzero_exit_after_commit_fails_then_reconciles_without_a_second_snapshot() -> Result<()> {
    isolated(|job, root| {
        intercept("snapshot create", "; exit 42")?;
        assert!(job.backup(root, "interrupted").is_err());
        let actual = snapshots(job)?;
        assert_eq!(actual.len(), 1);
        let id = job.backup(root, "interrupted")?;
        assert_eq!(actual[0]["id"], id);
        assert_eq!(snapshots(job)?.len(), 1);
        Ok(())
    })
}

#[test]
fn neither_an_incomplete_result_nor_a_different_id_can_be_accepted() -> Result<()> {
    isolated(|job, root| {
        intercept(
            "snapshot create",
            r#"| sed 's/"rootEntry":/"incomplete":"checkpoint","rootEntry":/'"#,
        )?;
        assert!(job.backup(root, "partial").is_err());
        intercept(
            "snapshot create",
            r#"| sed 's/"id":"[^"]*"/"id":"0123456789abcdef0123456789abcdef"/'"#,
        )?;
        assert!(job.backup(root, "swapped").is_err());
        intercept("snapshot create", "; echo 'snapshot flush failed' >&2")?;
        assert!(job.backup(root, "reported_error").is_err());
        assert_eq!(snapshots(job)?.len(), 3);
        Ok(())
    })
}

#[test]
fn rechecks_stored_failures_and_rejects_ambiguous_transactions() -> Result<()> {
    isolated(|job, root| {
        let id = job.backup(root, "retry")?;
        for filter in [
            r#"| sed 's/"numFailed":0/"numFailed":1/'"#,
            r#"| sed 's/"errorCount":0/"errorCount":1/'"#,
            r#"| sed 's/"ignoredErrorCount":0/"ignoredErrorCount":1/'"#,
            r#"| sed 's/"numFailed":0/"missing":0/'"#,
        ] {
            intercept("snapshot list", filter)?;
            assert!(job.backup(root, "retry").is_err(), "accepted {filter}");
        }
        fs::remove_file("bin/kopia")?;
        assert_eq!(snapshots(job)?[0]["id"], id);
        let status = cli(job)
            .args(["snapshot", "create", "--tags=plugbak:retry"])
            .arg(&job.source)
            .status()?;
        assert!(status.success());
        assert!(job.backup(root, "retry").is_err());
        assert_eq!(snapshots(job)?.len(), 2);
        Ok(())
    })
}

#[test]
fn restores_the_named_version_after_source_loss_through_a_leased_volume() -> Result<()> {
    isolated(|job, root| {
        let volume = fs::File::open(root)?;
        let lease = std::path::PathBuf::from(format!("/proc/self/fd/{}", volume.as_raw_fd()));
        let id = job.backup(&lease, "old")?;
        fs::write(job.source.join(&job.sample), b"new contents")?;
        job.backup(&lease, "new")?;
        fs::rename(&job.source, root.with_file_name("offline"))?;
        let output = root.with_file_name("restored.zip");
        job.restore(&lease, &id, &job.sample, &output)?;
        assert_eq!(fs::read(&output)?, b"first version");
        fs::write(&output, b"keep")?;
        assert!(job.restore(&lease, &id, &job.sample, &output).is_err());
        assert_eq!(fs::read(&output)?, b"keep");
        Ok(())
    })
}

#[test]
fn refuses_directory_or_symlink_restores_and_linked_destinations() -> Result<()> {
    isolated(|job, root| {
        let id = job.backup(root, "links")?;
        let output = root.with_file_name("output");
        for path in ["etc", "link", "link/example file", "../outside"] {
            assert!(job.restore(root, &id, Path::new(path), &output).is_err());
            assert!(output.symlink_metadata().is_err());
        }
        let sentinel = root.with_file_name("sentinel");
        fs::write(&sentinel, b"keep")?;
        symlink(&sentinel, &output)?;
        assert!(job.restore(root, &id, &job.sample, &output).is_err());
        assert_eq!(fs::read_link(&output)?, sentinel);
        assert_eq!(fs::read(&sentinel)?, b"keep");
        let alias = root.with_file_name("alias");
        symlink(root, &alias)?;
        assert!(
            job.restore(root, &id, &job.sample, &alias.join("file"))
                .is_err()
        );
        assert!(!root.join("file").exists());
        Ok(())
    })
}

#[test]
fn drill_requires_both_verified_objects_and_matching_sample_bytes() -> Result<()> {
    isolated(|job, root| {
        let id = job.backup(root, "drill")?;
        job.drill(root, &id)?;
        fs::write(job.source.join(&job.sample), b"other version")?;
        assert!(job.drill(root, &id).is_err());
        fs::write(job.source.join(&job.sample), b"first version")?;
        intercept(
            "snapshot verify",
            r#"| sed 's/"errorCount":0/"errorCount":1/'"#,
        )?;
        assert!(job.drill(root, &id).is_err());
        assert_eq!(fs::read(job.source.join(&job.sample))?, b"first version");
        Ok(())
    })
}

#[test]
fn failed_restore_leaves_no_output_even_when_kopia_produced_the_file() -> Result<()> {
    isolated(|job, root| {
        let id = job.backup(root, "restore")?;
        intercept("restore", "; exit 42")?;
        let output = root.with_file_name("output");
        assert!(job.restore(root, &id, &job.sample, &output).is_err());
        assert!(output.symlink_metadata().is_err());
        assert_eq!(fs::read(job.source.join(&job.sample))?, b"first version");
        Ok(())
    })
}

#[test]
fn returns_the_manifest_of_this_run_and_reuses_only_that_commit() -> Result<()> {
    isolated(|job, root| {
        let first = job.backup(root, "run_one")?;
        let second = job.backup(root, "run_two")?;
        assert_ne!(first, second);
        fs::write(job.source.join(&job.sample), b"changed after commit")?;
        assert_eq!(job.backup(root, "run_one")?, first);
        let mut other = job.clone();
        other.source = job.source.join("etc");
        assert!(other.backup(root, "run_one").is_err());
        let actual = snapshots(job)?;
        assert_eq!(actual.len(), 2);
        for (id, run) in [(first, "run_one"), (second, "run_two")] {
            assert!(
                actual
                    .iter()
                    .any(|s| s["id"] == id && s["tags"]["tag:plugbak"] == run)
            );
        }
        Ok(())
    })
}
