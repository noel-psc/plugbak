use std::{
    env, fs,
    os::unix::{
        fs::{PermissionsExt, symlink},
        process::ExitStatusExt,
    },
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use plugbak::{
    disk::{Target, Volume},
    kopia::Kopia,
};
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

fn create(job: &Kopia, path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let status = cli(job)
        .args([
            "repository",
            "create",
            "filesystem",
            "--no-check-for-updates",
            "--path",
        ])
        .arg(path)
        .status()?;
    ensure!(status.success(), "cannot create temporary repository");
    Ok(())
}

fn fixture(base: &Path) -> (Kopia, Target) {
    let target = Target::Directory {
        path: base.join("volume"),
        id: "test-volume".into(),
    };
    let job = Kopia {
        config: base.join("repository.config"),
        source: base.join("source"),
        sample: "etc/example file".into(),
    };
    (job, target)
}

// Keep Kopia credentials, cache, config and PATH local to a single child test.
fn isolated(test: impl FnOnce(&Kopia, &Target) -> Result<()>) -> Result<()> {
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

    let (job, target) = fixture(base);
    fs::create_dir_all(job.source.join("etc"))?;
    fs::write(job.source.join(&job.sample), b"first version")?;
    symlink("etc", job.source.join("link"))?;
    create(&job, &target.path().join("repo"))?;
    test(&job, &target)
}

fn enrolled(test: impl FnOnce(&Kopia, &Volume) -> Result<()>) -> Result<()> {
    isolated(|job, target| {
        target
            .mounted(true, |vol| {
                job.enroll(vol)?;
                test(job, vol)
            })?
            .context("temporary target offline")
    })
}

#[test]
fn binds_the_repository_only_at_explicit_enrollment_and_refuses_same_path_replacement() -> Result<()>
{
    isolated(|job, target| {
        target
            .mounted(true, |vol| {
                assert!(job.backup(vol, "unbound").is_err());
                assert!(snapshots(job)?.is_empty());
                job.enroll(vol)?;
                job.enroll(vol)
            })?
            .context("temporary target offline")?;

        let repo = target.path().join("repo");
        let original = target.path().join("original");
        fs::rename(&repo, &original)?;
        let other = Kopia {
            config: job.config.with_file_name("other.config"),
            ..job.clone()
        };
        create(&other, &repo)?;
        let status = cli(&other)
            .args(["snapshot", "create", "--tags=plugbak:retry"])
            .arg(&job.source)
            .status()?;
        assert!(status.success());
        let before = snapshots(&other)?;
        let id = before[0]["id"].as_str().context("missing manifest ID")?;
        let output = job.config.with_file_name("foreign-file");
        target
            .mounted(false, |vol| {
                assert!(job.enroll(vol).is_err());
                assert!(job.backup(vol, "retry").is_err());
                assert!(job.backup(vol, "fresh").is_err());
                assert!(job.drill(vol, id).is_err());
                assert!(job.restore(vol, id, &job.sample, &output).is_err());
                Ok(())
            })?
            .context("temporary target offline")?;
        assert!(!output.try_exists()?);
        assert_eq!(snapshots(&other)?, before);

        fs::rename(&repo, target.path().join("foreign"))?;
        fs::rename(original, repo)?;
        target
            .mounted(false, |vol| job.backup(vol, "original"))?
            .context("temporary target offline")?;
        assert_eq!(snapshots(job)?.len(), 1);
        Ok(())
    })
}

#[test]
fn refuses_to_write_through_a_detached_repository_after_listing() -> Result<()> {
    enrolled(|job, vol| {
        symlink(vol.root().canonicalize()?, "mounted")?;
        intercept(
            "snapshot list",
            "; mv mounted/repo mounted/detached; mkdir mounted/repo",
        )?;
        assert!(job.backup(vol, "changed").is_err());
        fs::remove_file("bin/kopia")?;
        assert!(fs::read_dir("mounted/repo")?.next().is_none());
        fs::remove_dir("mounted/repo")?;
        fs::rename("mounted/detached", "mounted/repo")?;
        assert!(snapshots(job)?.is_empty());
        Ok(())
    })
}

#[test]
fn kopia_keeps_the_target_busy_after_the_backup_parent_dies() -> Result<()> {
    if let Some(base) = env::var_os("PLUGBAK_KOPIA_PARENT") {
        let (job, target) = fixture(Path::new(&base));
        target.mounted(false, |vol| job.backup(vol, "orphan"))?;
        anyhow::bail!("expected interruption during snapshot creation");
    }
    isolated(|job, target| {
        target
            .mounted(true, |vol| job.enroll(vol))?
            .context("temporary target offline")?;
        let gate = fs::File::create_new("gate")?;
        rustix::fs::flock(&gate, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        // Pause the actual child at exec, with no supervisor left to protect it.
        // The gate is independent of the target lock and bounded on test failure.
        fs::write(
            "bin/kopia",
            r#"#!/bin/sh
set -eu
export PATH=${PATH#*:}
case " $* " in
    *" snapshot create "*)
        kill -KILL "$PPID"
        flock -w 15 "$HOME/gate" true
        exec kopia "$@" > "$HOME/manifest" 2> "$HOME/errors" ;;
    *) exec kopia "$@" ;;
esac
"#,
        )?;
        fs::set_permissions("bin/kopia", fs::Permissions::from_mode(0o700))?;
        let status = Command::new(env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().context("unnamed test")?,
            ])
            .env("PLUGBAK_KOPIA_PARENT", job.config.parent().unwrap())
            .status()?;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let conflict = target.mounted(false, |_| Ok(()));
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !Path::new("manifest").try_exists()? || target.mounted(false, |_| Ok(())).is_err() {
            ensure!(Instant::now() < deadline, "orphan snapshot did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(conflict.is_err(), "concurrent writer acquired the target");
        let result: Value = serde_json::from_slice(&fs::read("manifest")?)?;
        let actual = snapshots(job)?;
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0]["id"], result["id"]);
        Ok(())
    })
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
    isolated(|job, target| {
        let other = Target::Directory {
            path: target.path().with_file_name("other"),
            id: "other".into(),
        };
        fs::create_dir(other.path())?;
        let alias = other.path().join("repo");
        symlink(target.path().join("repo"), &alias)?;
        let mut config: Value = serde_json::from_slice(&fs::read(&job.config)?)?;
        config["storage"]["config"]["path"] = serde_json::to_value(alias)?;
        let wrong = Kopia {
            config: job.config.with_file_name("wrong.config"),
            source: job.source.clone(),
            sample: job.sample.clone(),
        };
        fs::write(&wrong.config, serde_json::to_vec(&config)?)?;
        other
            .mounted(true, |vol| {
                assert!(job.enroll(vol).is_err());
                assert!(wrong.enroll(vol).is_err());
                Ok(())
            })?
            .context("temporary target offline")?;
        assert!(snapshots(job)?.is_empty());
        Ok(())
    })
}

#[test]
fn nonzero_exit_after_commit_fails_then_reconciles_without_a_second_snapshot() -> Result<()> {
    enrolled(|job, vol| {
        intercept("snapshot create", "; exit 42")?;
        assert!(job.backup(vol, "interrupted").is_err());
        let actual = snapshots(job)?;
        assert_eq!(actual.len(), 1);
        let committed = job.backup(vol, "interrupted")?;
        assert_eq!(actual[0]["id"], committed.id);
        assert_eq!(snapshots(job)?.len(), 1);
        Ok(())
    })
}

#[test]
fn retry_preserves_the_snapshot_time_even_years_after_commit() -> Result<()> {
    enrolled(|job, vol| {
        let status = cli(job)
            .args([
                "snapshot",
                "create",
                "--tags=plugbak:historical",
                "--start-time=2001-01-01 00:00:00 UTC",
                "--end-time=2001-01-01 00:01:00 UTC",
            ])
            .arg(&job.source)
            .status()?;
        assert!(status.success());
        let stored = snapshots(job)?;
        let committed = job.backup(vol, "historical")?;
        assert_eq!(stored[0]["id"], committed.id);
        assert_eq!(committed.created, 978_307_200);
        assert_eq!(snapshots(job)?, stored);
        Ok(())
    })
}

#[test]
fn retries_a_real_partial_upload_without_accepting_it_as_a_commit() -> Result<()> {
    enrolled(|job, vol| {
        fs::File::create_new(job.source.join("large"))?.set_len(3 * 1024 * 1024)?;
        let status = cli(job)
            .args([
                "snapshot",
                "create",
                "--tags=plugbak:partial",
                "--parallel=1",
                "--upload-limit-mb=1",
            ])
            .arg(&job.source)
            .status()?;
        assert!(status.success());
        let records = snapshots(job)?;
        assert_eq!(records[0]["incomplete"], "limit reached");
        let partial = records[0]["id"].as_str().context("missing partial ID")?;
        let output = job.config.with_file_name("output");
        assert!(job.restore(vol, partial, &job.sample, &output).is_err());
        assert!(!output.try_exists()?);
        let committed = job.backup(vol, "partial")?;
        assert_ne!(committed.id, partial);
        assert_eq!(job.backup(vol, "partial")?, committed);
        job.restore(vol, &committed.id, &job.sample, &output)?;
        assert_eq!(fs::read(output)?, b"first version");
        Ok(())
    })
}

#[test]
fn neither_an_incomplete_result_nor_a_different_id_can_be_accepted() -> Result<()> {
    enrolled(|job, vol| {
        intercept(
            "snapshot create",
            r#"| sed 's/"rootEntry":/"incomplete":"checkpoint","rootEntry":/'"#,
        )?;
        assert!(job.backup(vol, "partial").is_err());
        intercept(
            "snapshot create",
            r#"| sed 's/"id":"[^"]*"/"id":"0123456789abcdef0123456789abcdef"/'"#,
        )?;
        assert!(job.backup(vol, "swapped").is_err());
        intercept(
            "snapshot create",
            r#"; echo "snapshot flush failed: $KOPIA_PASSWORD" >&2"#,
        )?;
        let error = job.backup(vol, "reported_error").unwrap_err();
        assert!(!format!("{error:#}").contains(&env::var("KOPIA_PASSWORD")?));
        assert_eq!(snapshots(job)?.len(), 3);
        Ok(())
    })
}

#[test]
fn rechecks_stored_failures_and_rejects_ambiguous_transactions() -> Result<()> {
    enrolled(|job, vol| {
        let id = job.backup(vol, "retry")?.id;
        for filter in [
            r#"| sed 's/"numFailed":0/"numFailed":1/'"#,
            r#"| sed 's/"errorCount":0/"errorCount":1/'"#,
            r#"| sed 's/"ignoredErrorCount":0/"ignoredErrorCount":1/'"#,
            r#"| sed 's/"numFailed":0/"missing":0/'"#,
            r#"| sed 's/"startTime"/"missing"/'"#,
            r#"| sed 's/"startTime":"[^"]*"/"startTime":"invalid"/'"#,
        ] {
            intercept("snapshot list", filter)?;
            assert!(job.backup(vol, "retry").is_err(), "accepted {filter}");
        }
        fs::remove_file("bin/kopia")?;
        assert_eq!(snapshots(job)?[0]["id"], id);
        let status = cli(job)
            .args(["snapshot", "create", "--tags=plugbak:retry"])
            .arg(&job.source)
            .status()?;
        assert!(status.success());
        assert!(job.backup(vol, "retry").is_err());
        assert_eq!(snapshots(job)?.len(), 2);
        Ok(())
    })
}

#[test]
fn restores_the_named_version_after_source_loss_through_a_leased_volume() -> Result<()> {
    enrolled(|job, vol| {
        let id = job.backup(vol, "old")?.id;
        fs::write(job.source.join(&job.sample), b"new contents")?;
        job.backup(vol, "new")?;
        fs::rename(&job.source, job.source.with_file_name("offline"))?;
        let output = job.config.with_file_name("restored.zip");
        job.restore(vol, &id, &job.sample, &output)?;
        assert_eq!(fs::read(&output)?, b"first version");
        fs::write(&output, b"keep")?;
        assert!(job.restore(vol, &id, &job.sample, &output).is_err());
        assert_eq!(fs::read(&output)?, b"keep");
        Ok(())
    })
}

#[test]
fn refuses_directory_or_symlink_restores_and_linked_destinations() -> Result<()> {
    enrolled(|job, vol| {
        let root = vol.root().canonicalize()?;
        let id = job.backup(vol, "links")?.id;
        let output = root.with_file_name("output");
        for path in ["etc", "link", "link/example file", "../outside"] {
            assert!(job.restore(vol, &id, Path::new(path), &output).is_err());
            assert!(output.symlink_metadata().is_err());
        }
        let sentinel = root.with_file_name("sentinel");
        fs::write(&sentinel, b"keep")?;
        symlink(&sentinel, &output)?;
        assert!(job.restore(vol, &id, &job.sample, &output).is_err());
        assert_eq!(fs::read_link(&output)?, sentinel);
        assert_eq!(fs::read(&sentinel)?, b"keep");
        let alias = root.with_file_name("alias");
        symlink(&root, &alias)?;
        assert!(
            job.restore(vol, &id, &job.sample, &alias.join("file"))
                .is_err()
        );
        assert!(!root.join("file").exists());
        Ok(())
    })
}

#[test]
fn drill_requires_both_verified_objects_and_matching_sample_bytes() -> Result<()> {
    enrolled(|job, vol| {
        let id = job.backup(vol, "drill")?.id;
        job.drill(vol, &id)?;
        fs::write(job.source.join(&job.sample), b"other version")?;
        assert!(job.drill(vol, &id).is_err());
        fs::write(job.source.join(&job.sample), b"first version")?;
        intercept(
            "snapshot verify",
            r#"| sed 's/"errorCount":0/"errorCount":1/'"#,
        )?;
        assert!(job.drill(vol, &id).is_err());
        assert_eq!(fs::read(job.source.join(&job.sample))?, b"first version");
        Ok(())
    })
}

#[test]
fn failed_restore_leaves_no_output_even_when_kopia_produced_the_file() -> Result<()> {
    enrolled(|job, vol| {
        let id = job.backup(vol, "restore")?.id;
        intercept("restore", "; exit 42")?;
        let output = job.config.with_file_name("output");
        assert!(job.restore(vol, &id, &job.sample, &output).is_err());
        assert!(output.symlink_metadata().is_err());
        assert_eq!(fs::read(job.source.join(&job.sample))?, b"first version");
        Ok(())
    })
}

#[test]
fn returns_the_manifest_of_this_run_and_reuses_only_that_commit() -> Result<()> {
    enrolled(|job, vol| {
        let first = job.backup(vol, "run_one")?;
        let second = job.backup(vol, "run_two")?;
        assert_ne!(first.id, second.id);
        fs::write(job.source.join(&job.sample), b"changed after commit")?;
        assert_eq!(job.backup(vol, "run_one")?, first);
        let mut other = job.clone();
        other.source = job.source.join("etc");
        assert!(other.backup(vol, "run_one").is_err());
        let actual = snapshots(job)?;
        assert_eq!(actual.len(), 2);
        for (commit, run) in [(first, "run_one"), (second, "run_two")] {
            let stored = actual
                .iter()
                .find(|s| s["id"] == commit.id)
                .context("missing commit")?;
            assert_eq!(stored["tags"]["tag:plugbak"], run);
            let time = stored["startTime"]
                .as_str()
                .context("missing snapshot time")?;
            assert_eq!(
                commit.created,
                chrono::DateTime::parse_from_rfc3339(time)?.timestamp() as u64
            );
        }
        Ok(())
    })
}
