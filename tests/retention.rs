use std::{fs, os::unix::fs::MetadataExt, path::Path};

use anyhow::Result;
use plugbak::{
    Manifest, Policy, Rule, catalog,
    retention::{self, Protection},
    seal, storage,
};

const JOB: &str = "media";
const DAY: u64 = 86_400;

fn rule(path: &str, policy: Policy) -> Rule {
    Rule {
        path: path.into(),
        policy,
    }
}

// Each fixture is a real, sealed capture of a fresh complete source tree.
fn capture(
    base: &Path,
    job: &str,
    id: &str,
    created: u64,
    rules: Vec<Rule>,
    files: &[(&str, &str)],
) -> Result<()> {
    let point = base.join("snapshots").join(job).join(id);
    let data = point.join("data");
    fs::create_dir_all(&data)?;
    for rule in &rules {
        if rule.policy != Policy::Exclude {
            fs::create_dir_all(data.join(&rule.path))?;
        }
    }
    for (relative, contents) in files {
        let file = data.join(relative);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, contents)?;
    }
    let entries = storage::scan(&data, &rules)?;
    seal(
        &point,
        &Manifest {
            job: job.into(),
            id: id.into(),
            created,
            entries,
            rules,
        },
    )
}

#[test]
fn preview_is_read_only_and_bound_to_the_exact_expired_versions() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let rules = vec![rule("drafts", Policy::Snapshot { days: 2 })];
    for (id, day) in [("first", 1), ("second", 2), ("latest", 3)] {
        capture(base, JOB, id, day * DAY, rules.clone(), &[("drafts/a", id)])?;
    }
    let first = retention::preview(base, JOB, 3 * DAY)?;
    assert_eq!(first.versions.len(), 1);
    assert_eq!(first.versions[0].id, "first");
    assert_eq!(first.versions[0].expired_bytes, 5);
    assert_eq!(first.estimated_reclaimable_bytes, None);
    assert_eq!(
        first.token,
        retention::preview(base, JOB, 3 * DAY + 123)?.token
    );
    let later = retention::preview(base, JOB, 40 * DAY)?;
    let ids: Vec<_> = later.versions.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(ids, ["first", "second"]);
    assert_ne!(first.token, later.token);
    assert!(retention::apply(base, JOB, 40 * DAY, &first.token).is_err());
    assert_eq!(catalog(base, JOB)?.len(), 3);
    assert_eq!(fs::read_dir(base)?.count(), 1);
    Ok(())
}

#[test]
fn preserve_follows_the_next_included_scan_and_keeps_ambiguous_scope_changes_visible() -> Result<()>
{
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let mut rules = vec![
        rule("docs", Policy::Snapshot { days: 0 }),
        rule("docs/film", Policy::Preserve { days: 1 }),
        rule("docs/private", Policy::Preserve { days: 1 }),
        rule("notes", Policy::Preserve { days: 1 }),
        rule("docs/old", Policy::Snapshot { days: 90 }),
    ];
    capture(
        base,
        JOB,
        "first",
        DAY,
        rules.clone(),
        &[
            ("docs/film/final", "first cut"),
            ("docs/film/edited", "draft"),
            ("docs/private/name", "secret"),
            ("notes/a", "diary"),
            ("docs/old/ttl", "old promise"),
        ],
    )?;
    rules.retain(|r| r.path != Path::new("notes"));
    rules[1].policy = Policy::Exclude;
    rules[2].policy = Policy::Exclude;
    rules[3].policy = Policy::Snapshot { days: 1 };
    capture(base, JOB, "skipped", 2 * DAY, rules.clone(), &[])?;
    rules[1].policy = Policy::Snapshot { days: 0 };
    capture(
        base,
        JOB,
        "observed",
        3 * DAY,
        rules.clone(),
        &[("docs/film/edited", "new")],
    )?;
    capture(
        base,
        JOB,
        "latest",
        4 * DAY,
        rules,
        &[("docs/film/final", "unrelated")],
    )?;
    let plan = retention::preview(base, JOB, 5 * DAY)?;
    let first = &plan.versions[0];
    assert_eq!(first.id, "first");
    let status = |path: &str| &first.entries[Path::new(path)];
    assert!(
        matches!(status("docs/film/final"), Protection::BeforeDeletion(id) if id == "observed")
    );
    assert!(matches!(
        status("docs/film/edited"),
        Protection::Expired { .. }
    ));
    assert!(matches!(status("docs/private/name"), Protection::Ambiguous));
    assert!(matches!(status("notes/a"), Protection::Ambiguous));
    assert!(matches!(status("docs/old/ttl"), Protection::Until(t) if *t == 91 * DAY));
    assert!(matches!(status("docs"), Protection::Parent));
    assert_eq!(first.expired_bytes, 5);
    Ok(())
}

#[test]
fn mixed_retirement_preserves_each_archive_version_and_the_last_deleted_cut() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let rules = vec![
        rule("data", Policy::Snapshot { days: 1 }),
        rule("data/film", Policy::Preserve { days: 2 }),
        rule("data/raw", Policy::Archive),
    ];
    for (id, day) in [("one", 1), ("two", 2), ("three", 3)] {
        capture(
            base,
            JOB,
            id,
            day * DAY,
            rules.clone(),
            &[
                ("data/film/clip", id),
                ("data/raw/video", id),
                ("data/cache", "shared"),
            ],
        )?;
    }
    capture(base, JOB, "empty", 4 * DAY, rules, &[])?;
    let short = vec![rule("data", Policy::Snapshot { days: 1 })];
    capture(
        base,
        JOB,
        "new",
        5 * DAY,
        short.clone(),
        &[("data/film/clip", "recreated")],
    )?;
    capture(
        base,
        "other",
        "other",
        DAY,
        short.clone(),
        &[("data/cache", "shared")],
    )?;
    let plan = retention::preview(base, JOB, 100 * DAY)?;
    assert!(matches!(
        plan.versions[0].entries[Path::new("data/cache")],
        Protection::Expired {
            remaining_references: 1
        }
    ));
    retention::apply(base, JOB, 100 * DAY + 1, &plan.token)?;
    retention::recover(base, JOB)?;
    let restored = tempfile::tempdir()?;
    let points = catalog(base, JOB)?;
    for id in ["one", "two", "three"] {
        let point = points.iter().find(|p| p.manifest.id == id).unwrap();
        assert!(point.preserved);
        let data = point.path.join("data");
        storage::verify(&data, &point.manifest.entries)?;
        let out = restored.path().join(id);
        storage::restore(
            &data,
            &point.manifest.entries,
            Path::new("data/raw/video"),
            &out,
        )?;
        assert_eq!(fs::read_to_string(out)?, id);
        assert!(!data.join("data/cache").try_exists()?);
        if id == "three" {
            assert_eq!(fs::read_to_string(data.join("data/film/clip"))?, "three");
        } else {
            assert!(!data.join("data/film/clip").try_exists()?);
        }
    }
    assert_eq!(
        fs::read_to_string(base.join("snapshots/other/other/data/data/cache"))?,
        "shared"
    );
    let original = base.join("preserved/media/three/data/data/film/clip");
    let before = original.metadata()?;
    capture(base, JOB, "later", 101 * DAY, short, &[])?;
    let next = retention::preview(base, JOB, 200 * DAY)?;
    retention::apply(base, JOB, 200 * DAY, &next.token)?;
    assert_eq!(fs::read_to_string(&original)?, "three");
    let after = original.metadata()?;
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.modified()?, before.modified()?);
    assert!(!base.join("snapshots/media/new").try_exists()?);
    assert!(base.join("snapshots/media/later").is_dir());
    Ok(())
}

#[test]
fn cleanup_rejects_stale_approval_and_broken_cross_job_evidence() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    retention::recover(base, JOB)?;
    assert!(fs::read_dir(base)?.next().is_none());
    let rules = vec![rule("temp", Policy::Snapshot { days: 1 })];
    for id in ["a", "b"] {
        capture(
            base,
            JOB,
            id,
            DAY,
            rules.clone(),
            &[("temp/file", "original")],
        )?;
    }
    let stale = retention::preview(base, JOB, 2 * DAY)?;
    capture(base, "other", "c", DAY, rules, &[("temp/file", "original")])?;
    for invalid in ["", " ", "confirm", stale.token.as_str()] {
        assert!(retention::apply(base, JOB, 2 * DAY, invalid).is_err());
    }
    let plan = retention::preview(base, JOB, 2 * DAY)?;
    let other = base.join("snapshots/other/c");
    fs::write(other.join("data/temp/file"), "tampered")?;
    assert!(retention::apply(base, JOB, 2 * DAY, &plan.token).is_err());
    fs::remove_file(other.join("manifest.json"))?;
    assert!(retention::preview(base, JOB, 2 * DAY).is_err());
    assert!(retention::apply(base, JOB, 2 * DAY, &plan.token).is_err());
    assert_eq!(
        fs::read_to_string(base.join("snapshots/media/a/data/temp/file"))?,
        "original"
    );
    Ok(())
}

#[cfg(feature = "fault-injection")]
#[test]
fn s05_interrupted_retirement_blocks_other_jobs_until_the_owner_recovers() -> Result<()> {
    const TOKEN: &str = "PLUGBAK_RETIREMENT_TEST_TOKEN";
    if let Ok(token) = std::env::var(TOKEN) {
        return retention::apply(&std::env::current_dir()?, JOB, DAY, &token);
    }

    for stage in ["preserved", "retired"] {
        let repo = tempfile::tempdir()?;
        let base = repo.path();
        for id in ["a", "b"] {
            capture(
                base,
                JOB,
                id,
                DAY,
                vec![
                    rule("docs", Policy::Archive),
                    rule("tmp", Policy::Snapshot { days: 0 }),
                ],
                &[("docs/file", id), ("tmp/cache", "shared")],
            )?;
            capture(
                base,
                "other",
                id,
                DAY,
                vec![rule("tmp", Policy::Snapshot { days: 0 })],
                &[("tmp/cache", "shared")],
            )?;
        }
        let plan = retention::preview(base, JOB, DAY)?;
        let other = retention::preview(base, "other", DAY)?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(TOKEN, plan.token)
            .env("PLUGBAK_FAULT", format!("exit:{stage}"))
            .current_dir(base)
            .status()?;
        assert_eq!(status.code(), Some(86), "interruption at {stage}");

        assert_eq!(retention::pending_job(base)?.as_deref(), Some(JOB));
        if stage == "preserved" {
            let records = base.join("retention/media");
            let conflict = records.join("purging.json");
            fs::copy(records.join("pending.json"), &conflict)?;
            assert!(retention::pending_job(base).is_err());
            assert!(retention::recover(base, JOB).is_err());
            fs::remove_file(conflict)?;
        }
        for error in [
            retention::recover(base, "other").unwrap_err(),
            retention::preview(base, "other", DAY).unwrap_err(),
            retention::apply(base, "other", DAY, &other.token).unwrap_err(),
            retention::automatic(base, "other", DAY).unwrap_err(),
        ] {
            assert!(error.to_string().contains(JOB), "{error:#}");
        }
        assert_eq!(
            fs::read(base.join("snapshots/other/a/data/tmp/cache"))?,
            b"shared"
        );

        // An out-of-band change to another job still invalidates the journal.
        let latest = base.join("snapshots/other/b");
        let displaced = base.join("displaced");
        fs::rename(&latest, &displaced)?;
        assert!(retention::recover(base, JOB).is_err());
        assert_eq!(retention::pending_job(base)?.as_deref(), Some(JOB));
        fs::rename(displaced, latest)?;

        retention::recover(base, JOB)?;
        retention::recover(base, JOB)?;
        assert_eq!(retention::pending_job(base)?, None);
        assert_eq!(
            fs::read(base.join("preserved/media/a/data/docs/file"))?,
            b"a"
        );
        assert!(!base.join("snapshots/media/a").try_exists()?);
        let next = retention::preview(base, "other", DAY)?;
        retention::apply(base, "other", DAY, &next.token)?;
        assert!(!base.join("snapshots/other/a").try_exists()?);
        assert_eq!(
            fs::read(base.join("snapshots/other/b/data/tmp/cache"))?,
            b"shared"
        );
    }
    Ok(())
}

#[test]
fn s05_unpublished_work_is_inert_but_unknown_retirement_entries_block_other_jobs() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let records = base.join("retention/media");
    let work = records.join("txn-unpublished");
    fs::create_dir_all(&work)?;
    fs::write(work.join("pending.json"), b"partial")?;
    assert_eq!(retention::pending_job(base)?, None);
    retention::preview(base, "other", DAY)?;

    let journal = records.join("pending.json");
    fs::write(&journal, b"{}")?;
    assert!(retention::pending_job(base).is_err());
    assert!(retention::preview(base, "other", DAY).is_err());
    assert!(retention::recover(base, "other").is_err());
    let unknown = records.join("unrecognized");
    fs::rename(journal, &unknown)?;
    assert!(retention::pending_job(base).is_err());
    fs::remove_file(unknown)?;

    let outside = tempfile::tempdir()?;
    std::os::unix::fs::symlink(outside.path(), records.join("txn-linked"))?;
    assert!(retention::pending_job(base).is_err());
    assert!(retention::preview(base, "other", DAY).is_err());
    assert_eq!(fs::read(work.join("pending.json"))?, b"partial");
    assert!(fs::read_dir(outside.path())?.next().is_none());
    Ok(())
}

#[test]
fn unrelated_preservation_and_untrusted_recovery_records_are_left_alone() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let rules = vec![
        rule("docs", Policy::Archive),
        rule("tmp", Policy::Snapshot { days: 0 }),
    ];
    for id in ["a", "b"] {
        capture(
            base,
            JOB,
            id,
            DAY,
            rules.clone(),
            &[("docs/file", id), ("tmp/cache", "discardable")],
        )?;
    }
    let plan = retention::preview(base, JOB, DAY)?;
    let conflict = base.join("preserved/media/a");
    fs::create_dir_all(&conflict)?;
    fs::write(conflict.join("important"), "unrelated")?;
    assert!(retention::apply(base, JOB, DAY, &plan.token).is_err());
    let records = base.join("retention/media");
    fs::create_dir_all(&records)?;
    fs::write(records.join("pending.json"), b"{}")?;
    assert!(retention::recover(base, JOB).is_err());
    assert_eq!(fs::read_to_string(conflict.join("important"))?, "unrelated");
    assert_eq!(
        fs::read_to_string(base.join("snapshots/media/a/data/docs/file"))?,
        "a"
    );
    assert_eq!(
        fs::read_to_string(base.join("snapshots/media/a/data/tmp/cache"))?,
        "discardable"
    );
    Ok(())
}

#[test]
fn deleting_the_only_witness_cannot_cancel_an_earlier_preserve_commitment() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let preserve = vec![rule("movie", Policy::Preserve { days: 90 })];
    capture(
        base,
        JOB,
        "film",
        DAY,
        preserve,
        &[("movie/cut", "last cut")],
    )?;
    let short = vec![rule("movie", Policy::Snapshot { days: 0 })];
    capture(base, JOB, "gap", 2 * DAY, short.clone(), &[])?;
    capture(
        base,
        JOB,
        "replacement",
        3 * DAY,
        short.clone(),
        &[("movie/cut", "different")],
    )?;
    let plan = retention::preview(base, JOB, 4 * DAY)?;
    retention::apply(base, JOB, 4 * DAY, &plan.token)?;
    assert!(!base.join("snapshots/media/gap").try_exists()?);
    capture(
        base,
        JOB,
        "new",
        100 * DAY,
        short,
        &[("movie/cut", "another edit")],
    )?;
    let plan = retention::preview(base, JOB, 101 * DAY)?;
    retention::apply(base, JOB, 101 * DAY, &plan.token)?;
    let film = catalog(base, JOB)?
        .into_iter()
        .find(|p| p.manifest.id == "film")
        .unwrap();
    assert_eq!(
        fs::read_to_string(film.path.join("data/movie/cut"))?,
        "last cut"
    );
    Ok(())
}

#[test]
fn pressure_and_confirmation_leave_only_protected_history_intact() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let base = repo.path();
    let original = vec![
        rule("raw", Policy::Archive),
        rule("private", Policy::Preserve { days: 0 }),
    ];
    capture(
        base,
        JOB,
        "old",
        DAY,
        original,
        &[("raw/a", "permanent"), ("private/b", "uncertain")],
    )?;
    capture(
        base,
        JOB,
        "new",
        2 * DAY,
        vec![rule("raw", Policy::Snapshot { days: 0 })],
        &[],
    )?;
    let plan = retention::preview(base, JOB, 100 * DAY)?;
    assert!(plan.versions.is_empty());
    assert!(
        plan.ambiguous["old"]
            .iter()
            .any(|p| p == Path::new("private/b"))
    );
    retention::apply(base, JOB, 100 * DAY, &plan.token)?;
    retention::automatic(base, JOB, 100 * DAY)?;
    assert_eq!(
        fs::read_to_string(base.join("snapshots/media/old/data/raw/a"))?,
        "permanent"
    );
    assert_eq!(
        fs::read_to_string(base.join("snapshots/media/old/data/private/b"))?,
        "uncertain"
    );
    Ok(())
}
