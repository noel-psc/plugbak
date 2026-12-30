use anyhow::Result;
use plugbak::storage::{restore, scan, transfer, verify};
use plugbak::{Entries, Kind, Manifest, Policy, Rule, Snapshot, load_snapshot, seal};
use rustix::fs::{XattrFlags, getxattr, setxattr};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;
use tempfile::tempdir;

fn rule(path: &str, policy: Policy) -> Rule {
    Rule {
        path: path.into(),
        policy,
    }
}

#[test]
fn s02_nested_rules_collect_only_requested_paths_and_parents() -> Result<()> {
    let root = tempdir()?;
    let source = root.path();
    fs::create_dir_all(source.join("user/docs/cache/keep/empty"))?;
    fs::write(source.join("user/outside"), b"private")?;
    fs::write(source.join("user/docs/cache/omit"), b"temporary")?;
    fs::write(source.join("user/docs/report"), b"draft")?;
    symlink("../../outside", source.join("user/docs/link"))?;

    let rules = [
        rule("user/docs/cache/keep", Policy::Preserve { days: 14 }),
        rule("user/docs", Policy::Archive),
        rule("user/docs/cache", Policy::Exclude),
    ];
    let entries = scan(source, &rules)?;
    let names: Vec<_> = entries.keys().map(|p| p.to_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "user",
            "user/docs",
            "user/docs/cache",
            "user/docs/cache/keep",
            "user/docs/cache/keep/empty",
            "user/docs/link",
            "user/docs/report"
        ]
    );
    assert_eq!(entries[Path::new("user")].policy, Policy::Exclude);
    assert_eq!(
        entries[Path::new("user/docs/cache")].policy,
        Policy::Exclude
    );
    assert_eq!(
        entries[Path::new("user/docs/cache/keep/empty")].policy,
        Policy::Preserve { days: 14 }
    );
    assert_eq!(
        entries[Path::new("user/docs/report")].policy,
        Policy::Archive
    );
    assert_eq!(entries[Path::new("user/docs/link")].kind, Kind::Symlink);
    Ok(())
}

#[test]
fn s10_only_a_complete_scan_can_report_an_empty_directory() -> Result<()> {
    let root = tempdir()?;
    let source = root.path();
    fs::create_dir(source.join("docs"))?;
    let rules = [
        rule("docs", Policy::Archive),
        rule("docs/skipped", Policy::Exclude),
    ];
    let empty = scan(source, &rules)?;
    assert_eq!(empty.keys().collect::<Vec<_>>(), [Path::new("docs")]);
    assert!(scan(source, &[]).is_err());
    assert!(scan(source, &[rule("docs", Policy::Exclude)]).is_err());
    let _listener = UnixListener::bind(source.join("docs/socket"))?;
    assert!(scan(source, &rules).is_err());
    fs::remove_file(source.join("docs/socket"))?;
    let nested = [
        rule("docs", Policy::Archive),
        rule("docs/missing", Policy::Archive),
    ];
    assert!(scan(source, &nested).is_err());
    assert!(scan(source, &[rule("docs/../docs", Policy::Archive)]).is_err());
    assert!(
        scan(
            source,
            &[rule("docs", Policy::Archive), rule("docs", Policy::Exclude)]
        )
        .is_err()
    );
    fs::remove_dir(source.join("docs"))?;
    assert!(scan(source, &rules).is_err());
    Ok(())
}

#[test]
fn s02_a_link_cannot_supply_a_declared_directory_or_its_ancestor() -> Result<()> {
    let root = tempdir()?;
    let outside = tempdir()?;
    fs::create_dir(outside.path().join("private"))?;
    symlink(outside.path(), root.path().join("docs"))?;
    for path in ["docs", "docs/private"] {
        assert!(scan(root.path(), &[rule(path, Policy::Archive)]).is_err());
    }
    assert!(
        scan(
            &root.path().join("docs"),
            &[rule("private", Policy::Archive)]
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn s04_verify_checks_exact_tree_permissions_and_bytes_despite_matching_mtime() -> Result<()> {
    let root = tempdir()?;
    let data = root.path();
    fs::create_dir(data.join("docs"))?;
    let file = data.join("docs/report");
    fs::write(&file, b"old")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640))?;
    let mtime = file.metadata()?.modified()?;
    let entries = scan(data, &[rule("docs", Policy::Archive)])?;
    let dir = &entries[Path::new("docs")];
    assert_eq!((dir.size, dir.mtime_ns), (0, 0));
    fs::write(data.join("extra"), b"leak")?;
    assert!(verify(data, &entries).is_err());
    fs::remove_file(data.join("extra"))?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    assert!(verify(data, &entries).is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640))?;
    fs::write(&file, b"new")?;
    fs::File::open(&file)?.set_modified(mtime)?;
    assert!(verify(data, &entries).is_err());
    fs::write(&file, b"old")?;
    fs::File::open(&file)?.set_modified(mtime)?;
    verify(data, &entries)?;
    fs::remove_file(&file)?;
    assert!(verify(data, &entries).is_err());
    Ok(())
}

#[test]
fn s02_s04_transfer_preserves_literal_names_links_and_only_listed_files() -> Result<()> {
    let root = tempdir()?;
    let source = root.path();
    let data = tempdir()?;
    let docs = source.join("#docs");
    fs::create_dir_all(docs.join("skip/keep"))?;
    fs::write(docs.join("skip/private"), b"private")?;
    fs::write(docs.join("skip/keep/report\n1"), b"first")?;
    fs::set_permissions(
        docs.join("skip/keep/report\n1"),
        fs::Permissions::from_mode(0o640),
    )?;
    symlink("skip/private", docs.join("link"))?;
    let entries = scan(
        source,
        &[
            rule("#docs", Policy::Archive),
            rule("#docs/skip", Policy::Exclude),
            rule("#docs/skip/keep", Policy::Snapshot { days: 3 }),
        ],
    )?;
    transfer(source, data.path(), &entries, &[])?;
    let copy = data.path().join("#docs");
    assert!(!copy.join("skip/private").try_exists()?);
    assert_eq!(fs::read_link(copy.join("link"))?, Path::new("skip/private"));
    let report = copy.join("skip/keep/report\n1");
    assert_eq!(fs::read(&report)?, b"first");
    assert_eq!(report.metadata()?.mode() & 0o7777, 0o640);
    assert_eq!(
        report.metadata()?.modified()?,
        docs.join("skip/keep/report\n1").metadata()?.modified()?
    );
    Ok(())
}

#[test]
fn s02_transfer_rejects_a_swapped_parent_and_an_occupied_stage() -> Result<()> {
    let root = tempdir()?;
    let data = tempdir()?;
    let source = root.path();
    let docs = source.join("docs");
    fs::create_dir(&docs)?;
    fs::write(docs.join("report"), b"known")?;
    let entries = scan(source, &[rule("docs", Policy::Archive)])?;
    let external = source.join("external");
    fs::rename(&docs, &external)?;
    symlink(&external, &docs)?;
    assert!(transfer(source, data.path(), &entries, &[]).is_err());
    assert!(!data.path().join("docs/report").try_exists()?);
    fs::remove_file(&docs)?;
    fs::rename(&external, &docs)?;
    symlink(&docs, data.path().join("docs"))?;
    assert!(transfer(source, data.path(), &entries, &[]).is_err());
    assert_eq!(fs::read(docs.join("report"))?, b"known");
    Ok(())
}

#[cfg(feature = "fault-injection")]
#[test]
fn s14_without_reflinks_all_copies_must_fit_before_the_first_write() -> Result<()> {
    // 160 KiB free on a 1280 KiB volume leaves 96 KiB above the 5% reserve.
    if std::env::var_os("PLUGBAK_STORAGE_TEST").is_none() {
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("PLUGBAK_STORAGE_TEST", "1")
            .env("PLUGBAK_TEST_SPACE", "1310720,163840")
            .env("PLUGBAK_FAULT", "clone-unsupported")
            .output()?;
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return Ok(());
    }

    let source = tempdir()?;
    let data = tempdir()?;
    let docs = source.path().join("docs");
    fs::create_dir(&docs)?;
    let rules = [rule("docs", Policy::Archive)];
    let bytes = vec![37; 64 * 1024];
    for name in ["a", "b"] {
        fs::write(docs.join(name), &bytes)?;
    }
    let entries = scan(source.path(), &rules)?;
    let error = transfer(source.path(), data.path(), &entries, &[]).unwrap_err();
    assert!(
        error.to_string().contains("insufficient space"),
        "{error:#}"
    );
    for name in ["a", "b"] {
        assert!(!data.path().join("docs").join(name).try_exists()?);
        assert_eq!(fs::read(docs.join(name))?, bytes);
    }

    // Both independent copies now fit with their metadata.
    let retry = tempdir()?;
    for name in ["a", "b"] {
        fs::write(docs.join(name), &bytes[..32 * 1024])?;
    }
    let entries = scan(source.path(), &rules)?;
    transfer(source.path(), retry.path(), &entries, &[])?;
    for name in ["a", "b"] {
        assert_eq!(
            fs::read(retry.path().join("docs").join(name))?,
            &bytes[..32 * 1024]
        );
    }
    Ok(())
}

fn snapshot(root: &Path, entries: Entries) -> Snapshot {
    Snapshot {
        path: root.to_owned(),
        preserved: false,
        manifest: Manifest {
            id: "old".into(),
            job: "other".into(),
            created: 1,
            entries,
            rules: vec![rule("docs", Policy::Archive)],
        },
    }
}

#[test]
fn s16_same_bytes_and_source_hardlinks_keep_independent_modes_and_writes() -> Result<()> {
    let source = tempdir()?;
    let data = tempdir()?;
    let docs = source.path().join("docs");
    fs::create_dir(&docs)?;
    let bytes = vec![37; 131_073];
    fs::write(docs.join("a"), &bytes)?;
    fs::set_permissions(docs.join("a"), fs::Permissions::from_mode(0o600))?;
    fs::hard_link(docs.join("a"), docs.join("b"))?;
    fs::write(docs.join("c"), &bytes)?;
    fs::set_permissions(docs.join("c"), fs::Permissions::from_mode(0o640))?;
    let entries = scan(source.path(), &[rule("docs", Policy::Archive)])?;
    transfer(source.path(), data.path(), &entries, &[])?;
    let copy = data.path().join("docs");
    fs::write(copy.join("a"), b"overwrite")?;
    fs::set_permissions(copy.join("a"), fs::Permissions::from_mode(0o400))?;
    for (name, mode) in [("b", 0o600), ("c", 0o640)] {
        assert_eq!(copy.join(name).metadata()?.mode() & 0o7777, mode);
        assert_eq!(fs::read(copy.join(name))?, bytes);
    }
    assert_eq!(fs::read(docs.join("a"))?, bytes);
    Ok(())
}

#[test]
fn s16_stale_history_digest_cannot_authorize_reuse_even_for_equal_length() -> Result<()> {
    let source = tempdir()?;
    let previous = tempdir()?;
    let data = tempdir()?;
    let docs = source.path().join("docs");
    let old = previous.path().join("data");
    fs::create_dir(&docs)?;
    fs::create_dir(&old)?;
    fs::write(docs.join("a"), b"intact")?;
    let entries = scan(source.path(), &[rule("docs", Policy::Archive)])?;
    transfer(source.path(), &old, &entries, &[])?;
    let stale = old.join("docs/a");
    let mtime = stale.metadata()?.modified()?;
    fs::write(&stale, b"broken")?;
    fs::File::open(&stale)?.set_modified(mtime)?;
    let history = snapshot(previous.path(), entries.clone());
    transfer(source.path(), data.path(), &entries, &[history])?;
    assert_eq!(fs::read(data.path().join("docs/a"))?, b"intact");
    assert_eq!(fs::read(stale)?, b"broken");
    Ok(())
}

#[test]
fn s12_restore_rejects_existing_paths_symlink_parents_and_corrupt_bytes() -> Result<()> {
    let root = tempdir()?;
    let output = tempdir()?;
    let external = tempdir()?;
    let data = root.path();
    let rel = Path::new("docs/report");
    fs::create_dir(data.join("docs"))?;
    fs::write(data.join(rel), b"saved")?;
    let entries = scan(data, &[rule("docs", Policy::Archive)])?;
    let existing = output.path().join("mine");
    fs::write(&existing, b"keep")?;
    let modified = existing.metadata()?.modified()?;
    assert!(restore(data, &entries, rel, &existing).is_err());
    assert_eq!(fs::read(&existing)?, b"keep");
    assert_eq!(existing.metadata()?.modified()?, modified);
    let link = output.path().join("alias");
    symlink(external.path(), &link)?;
    fs::create_dir(external.path().join("deeper"))?;
    assert!(restore(data, &entries, rel, &link.join("deeper/report")).is_err());
    assert!(!external.path().join("deeper/report").try_exists()?);
    let dangling = output.path().join("dangling");
    symlink(external.path().join("missing"), &dangling)?;
    assert!(restore(data, &entries, rel, &dangling).is_err());
    assert_eq!(fs::read_link(&dangling)?, external.path().join("missing"));
    assert!(!external.path().join("missing").try_exists()?);
    let dest = output.path().join("restored");
    let stamp = data.join(rel).metadata()?.modified()?;
    fs::write(data.join(rel), b"wrong")?;
    fs::File::open(data.join(rel))?.set_modified(stamp)?;
    assert!(restore(data, &entries, rel, &dest).is_err());
    assert!(!dest.try_exists()?);
    assert_eq!(fs::read(&existing)?, b"keep");
    Ok(())
}

#[test]
fn s02_s12_restore_keeps_external_link_literal_and_edits_private() -> Result<()> {
    let root = tempdir()?;
    let output = tempdir()?;
    let data = root.path();
    fs::create_dir(data.join("docs"))?;
    fs::write(data.join("docs/file"), b"protected")?;
    fs::set_permissions(data.join("docs/file"), fs::Permissions::from_mode(0o640))?;
    symlink("../../private", data.join("docs/link"))?;
    let entries = scan(data, &[rule("docs", Policy::Archive)])?;
    let dest = output.path().join("renamed");
    restore(data, &entries, Path::new("docs/file"), &dest)?;
    assert_eq!(fs::read(&dest)?, b"protected");
    assert_eq!(dest.metadata()?.mode() & 0o7777, 0o640);
    assert_eq!(
        dest.metadata()?.modified()?,
        data.join("docs/file").metadata()?.modified()?
    );
    fs::write(&dest, b"edit")?;
    assert_eq!(fs::read(data.join("docs/file"))?, b"protected");
    let link = output.path().join("a link");
    restore(data, &entries, Path::new("docs/link"), &link)?;
    assert_eq!(fs::read_link(link)?, Path::new("../../private"));
    Ok(())
}

#[test]
fn s17_retiring_another_jobs_version_leaves_the_renamed_copy_restorable() -> Result<()> {
    let source = tempdir()?;
    let previous = tempdir()?;
    let current = tempdir()?;
    let output = tempdir()?;
    let docs = source.path().join("docs");
    fs::create_dir(&docs)?;
    let bytes = vec![94; 131_073];
    fs::write(docs.join("a"), &bytes)?;
    fs::set_permissions(docs.join("a"), fs::Permissions::from_mode(0o600))?;
    let rules = [rule("docs", Policy::Archive)];
    let original = scan(source.path(), &rules)?;
    let old = previous.path().join("data");
    fs::create_dir(&old)?;
    transfer(source.path(), &old, &original, &[])?;
    fs::rename(docs.join("a"), docs.join("b"))?;
    fs::set_permissions(docs.join("b"), fs::Permissions::from_mode(0o640))?;
    setxattr(
        docs.join("b"),
        "user.note",
        b"revision",
        XattrFlags::empty(),
    )?;
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789);
    fs::File::open(docs.join("b"))?.set_modified(stamp)?;
    let renamed = scan(source.path(), &rules)?;
    let history = snapshot(previous.path(), original);
    transfer(source.path(), current.path(), &renamed, &[history])?;
    assert_eq!(old.join("docs/a").metadata()?.mode() & 0o7777, 0o600);
    previous.close()?;
    source.close()?;
    let dest = output.path().join("copy");
    restore(current.path(), &renamed, Path::new("docs/b"), &dest)?;
    assert_eq!(fs::read(&dest)?, bytes);
    assert_eq!(dest.metadata()?.mode() & 0o7777, 0o640);
    assert_eq!(dest.metadata()?.modified()?, stamp);
    let mut note = [0; 32];
    let len = getxattr(&dest, "user.note", &mut note[..])?;
    assert_eq!(&note[..len], b"revision");
    Ok(())
}

#[test]
fn s18_each_local_tree_has_its_own_manifest_and_restores_without_its_peer() -> Result<()> {
    let source = tempdir()?;
    let output = tempdir()?;
    let targets = [tempdir()?, tempdir()?];
    fs::create_dir(source.path().join("docs"))?;
    fs::write(source.path().join("docs/report"), b"standalone")?;
    for target in &targets {
        let stage = target.path().join("snapshots/other/old");
        let data = stage.join("data");
        fs::create_dir_all(&data)?;
        let entries = scan(source.path(), &[rule("docs", Policy::Archive)])?;
        transfer(source.path(), &data, &entries, &[])?;
        seal(&stage, &snapshot(&stage, entries).manifest)?;
    }
    source.close()?;
    for (index, target) in targets.iter().enumerate() {
        let peer = targets[1 - index].path();
        let offline = peer.join("offline");
        fs::rename(peer.join("snapshots"), &offline)?;
        let path = target.path().join("snapshots/other/old");
        let selected = load_snapshot(target.path(), &path, false)?;
        let dest = output.path().join(index.to_string());
        restore(
            &selected.path.join("data"),
            &selected.manifest.entries,
            Path::new("docs/report"),
            &dest,
        )?;
        assert_eq!(fs::read(dest)?, b"standalone");
        fs::rename(offline, peer.join("snapshots"))?;
    }
    Ok(())
}
