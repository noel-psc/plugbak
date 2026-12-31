use anyhow::{Context, Result};
use plugbak::{
    Policy, Rule,
    archive::{self, Store},
    disk::Target,
    progress::{Phase, Progress},
};
use std::fs;
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
fn previous_scrub_observations_are_readable_but_have_no_invented_clock_or_eta() -> Result<()> {
    let legacy: Progress = serde_json::from_str(
        r#"{"phase":"scrub","completed":0,"total":null,"bytes_per_second":null}"#,
    )?;
    assert_eq!(legacy.phase, Phase::Scrub);
    assert_eq!(legacy.elapsed_seconds, None);
    assert_eq!(legacy.eta_seconds(), None);
    Ok(())
}
fn with_store(test: impl FnOnce(&Store<'_>) -> Result<()>) -> Result<()> {
    let source = tempdir()?;
    let disk = tempdir()?;
    let target = Target::Directory {
        path: disk.path().to_owned(),
        id: "test-disk".into(),
    };
    fs::create_dir_all(source.path().join("private/skip"))?;
    let rules = [
        Rule {
            path: "private".into(),
            policy: Policy::Archive,
        },
        Rule {
            path: "private/skip".into(),
            policy: Policy::Exclude,
        },
    ];
    target
        .mounted(true, |volume| {
            archive::enroll(volume.root(), &target)?;
            test(&Store {
                root: volume.root(),
                target: &target,
                source: source.path(),
                job: "docs",
                rules: &rules,
            })
        })?
        .context("missing test directory")
}

#[test]
fn s04_s16_progress_counts_logical_bytes_and_files_across_batches_and_history() -> Result<()> {
    with_store(|store| {
        let dir = store.source.join("private");
        fs::write(dir.join("a"), b"hello")?;
        fs::hard_link(dir.join("a"), dir.join("b"))?;
        fs::write(dir.join("c"), b"test")?;
        fs::write(dir.join("empty"), b"")?;
        fs::write(dir.join("skip/secret"), b"omitted")?;
        symlink("a", dir.join("link"))?;

        for (id, ack) in [("first", None), ("second", Some("first"))] {
            let mut events = Vec::new();
            assert_eq!(store.run(id, ack, 42, &mut |p| events.push(p))?, id);
            assert!(!serde_json::to_string(&events)?.contains("private"));
            let stages: Vec<_> = events.chunk_by(|a, b| a.phase == b.phase).collect();
            assert_eq!(
                stages.iter().map(|s| s[0].phase).collect::<Vec<_>>(),
                [
                    Phase::Checking,
                    Phase::Scanning,
                    Phase::Retaining,
                    Phase::Copying,
                    Phase::Verifying,
                    Phase::Scanning,
                    Phase::Publishing,
                ]
            );
            for stage in stages {
                let phase = stage[0].phase;
                let (completed, total) = match phase {
                    Phase::Scanning => (4, None),
                    Phase::Copying => (14, Some(14)),
                    Phase::Verifying => (4, Some(4)),
                    _ => (0, None),
                };
                assert_eq!(stage[0].completed, 0);
                assert_eq!(stage.last().unwrap().completed, completed);
                assert!(stage.windows(2).all(|w| w[0].completed < w[1].completed));
                for event in stage {
                    assert_eq!(event.total, total);
                    if phase != Phase::Copying || event.completed == 0 {
                        assert_eq!(event.bytes_per_second, None);
                    }
                }
            }
        }
        let points = store.points()?;
        assert_eq!(points.len(), 2);
        for point in points {
            assert_eq!(fs::read(point.path.join("data/private/b"))?, b"hello");
            assert!(!point.path.join("data/private/skip").try_exists()?);
        }
        Ok(())
    })
}

#[test]
fn s04_a_completed_copy_cannot_publish_a_changed_source() -> Result<()> {
    with_store(|store| {
        let source = store.source.join("private/document");
        fs::write(&source, b"old")?;
        let mut events = Vec::new();
        let result = store.run("attempt", None, 1, &mut |event| {
            if event.phase == Phase::Verifying && event.completed == 0 {
                fs::write(&source, b"new").unwrap();
            }
            events.push(event);
        });
        assert!(result.is_err());
        assert!(store.points()?.is_empty());
        assert!(
            events
                .iter()
                .any(|p| p.phase == Phase::Copying && p.completed == 3)
        );
        assert_eq!(events.last().unwrap().phase, Phase::Scanning);
        assert!(!events.iter().any(|p| p.phase == Phase::Publishing));
        assert_eq!(fs::read(source)?, b"new");
        Ok(())
    })
}

#[test]
fn s05_retry_verifies_the_unacknowledged_point_without_copying_or_hiding_damage() -> Result<()> {
    with_store(|store| {
        fs::write(store.source.join("private/document"), b"old")?;
        store.run("published", None, 1, &mut |_| {})?;
        let mut events: Vec<Progress> = Vec::new();
        let id = store.run("retry", None, 2, &mut |event| events.push(event))?;
        assert_eq!(id, "published");
        assert!(
            !events
                .iter()
                .any(|p| matches!(p.phase, Phase::Copying | Phase::Publishing))
        );
        let last = events.last().unwrap();
        assert_eq!(
            (last.phase, last.completed, last.total),
            (Phase::Verifying, 1, Some(1))
        );

        let archived = store.points()?[0].path.join("data/private/document");
        let modified = archived.metadata()?.modified()?;
        fs::write(&archived, b"bad")?;
        fs::File::options()
            .write(true)
            .open(&archived)?
            .set_modified(modified)?;
        events.clear();
        assert!(
            store
                .run("retry", None, 3, &mut |event| events.push(event))
                .is_err()
        );
        let last = events.last().unwrap();
        assert_eq!(
            (last.phase, last.completed, last.total),
            (Phase::Verifying, 0, Some(1))
        );
        assert!(
            !events
                .iter()
                .any(|p| matches!(p.phase, Phase::Copying | Phase::Publishing))
        );
        assert_eq!(store.points()?.len(), 1);
        assert_eq!(fs::read(archived)?, b"bad");
        Ok(())
    })
}
