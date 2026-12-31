use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

#[test]
fn a_revision_must_be_a_single_exact_main_ref() {
    let id = "aa11000011112222333344445555666677778888";
    let valid = format!("{id}\trefs/heads/main\n");
    assert_eq!(parse_head(&valid).unwrap(), id);
    for reply in [
        String::new(),
        valid.repeat(2),
        valid.replace("heads", "tags"),
        valid.replace(id, "--upload-pack=bad"),
        valid.replace(id, &id[..8]),
        valid.replace(id, &"0".repeat(40)),
        valid.replace(id, &"g".repeat(40)),
    ] {
        assert!(parse_head(&reply).is_err());
    }
}

#[test]
fn links_and_group_writable_programs_cannot_be_authorized() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let program = dir.path().join("program");
    fs::write(&program, b"another file")?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o775))?;
    assert!(open_user_binary(&program).is_err());
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
    let link = dir.path().join("link");
    symlink(&program, &link)?;
    assert!(open_user_binary(&link).is_err());
    Ok(())
}

// An isolated, dependency-free Cargo package lets us advance main between
// inspection and install without relying on GitHub, a developer checkout or keys.
fn revision(repo: &Path, previous: Option<&str>, code: &str) -> Result<()> {
    let mut git = tool("git")
        .arg("-C")
        .arg(repo)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = git.stdin.take().unwrap();
    writeln!(
        input,
        "commit refs/heads/main\ncommitter Test <test@example.invalid> 1000000000 +0000\ndata 4\ntest"
    )?;
    if let Some(parent) = previous {
        writeln!(input, "from {parent}")?;
    }
    for (name, contents) in [
        (
            "Cargo.toml",
            "[package]\nname='plugbak'\nversion='1.0.0'\nedition='2024'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname='plugbak'\nversion='1.0.0'\n",
        ),
        ("src/main.rs", code),
    ] {
        writeln!(
            input,
            "M 100644 inline {name}\ndata {}\n{contents}",
            contents.len()
        )?;
    }
    writeln!(input, "\ndone")?;
    drop(input);
    ensure!(git.wait()?.success(), "cannot create test revision");
    Ok(())
}

#[test]
fn moving_main_cannot_change_the_approved_build_or_its_offline_install() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("remote");
    let url = format!("file://{}", repo.display());
    let target = temp.path().join("target");
    let user = temp.path().join("user");
    let stage = temp.path().join("candidate");
    assert!(
        tool("git")
            .args(["init", "--quiet", "--bare", "--initial-branch=main"])
            .arg(&repo)
            .status()?
            .success()
    );
    revision(
        &repo,
        None,
        "fn main() { println!(\"{}\", env!(\"CARGO_PKG_VERSION\")); }\n",
    )?;
    let approved = head(&url)?;
    revision(
        &repo,
        Some(&approved),
        "compile_error!(\"main moved after review\");\n",
    )?;
    assert_ne!(approved, head(&url)?);
    let install = |root: &Path, publish| {
        install_command(&url, &approved, &target, root, publish)
            .env("CARGO_HOME", temp.path().join("cache"))
            .output()
    };
    let build = install(&stage, false)?;
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(!String::from_utf8_lossy(&build.stderr).contains("to your PATH"));
    let candidate = stage.join("bin/plugbak");
    assert!(
        check_candidate(&candidate).is_err(),
        "a release without update support must be rejected"
    );
    assert!(!user.exists());
    // Exercise the publication command independently of the compatibility gate.
    fs::rename(&repo, temp.path().join("offline"))?;
    let publish = install(&user, true)?;
    assert!(
        publish.status.success(),
        "{}",
        String::from_utf8_lossy(&publish.stderr)
    );
    assert_eq!(digest(&candidate)?, digest(&user.join("bin/plugbak"))?);
    tracked(&user)?;
    Ok(())
}
