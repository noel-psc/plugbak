use crate::{
    config::{Config, Job},
    state::Point,
};
use anyhow::{Context, Result, ensure};
use plugbak::{
    archive::{self, Store},
    check_name,
    disk::{Target, Volume},
    fault,
    progress::Progress,
    same_mount,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    process::{Command, Stdio},
};

#[derive(Serialize, Deserialize)]
pub enum Action {
    Enroll,
    Analyze {
        by_directory: bool,
    },
    Backup {
        id: String,
        acknowledged: Option<String>,
    },
    Verify {
        id: Option<String>,
    },
    Restore {
        id: String,
        relative: PathBuf,
        output: PathBuf,
    },
    Clean {
        confirmation: Option<String>,
        acknowledged: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Default)]
pub struct ResultSet {
    pub point: Option<Point>,
    pub history: Vec<Point>,
    pub plan: Option<Value>,
    pub analysis: Option<plugbak::analysis::ArchiveSummary>,
}

#[derive(Serialize, Deserialize)]
struct Request {
    root: PathBuf,
    target: Target,
    job: Job,
    name: String,
    now: u64,
    action: Action,
}

impl Request {
    fn execute(self, report: &mut dyn FnMut(Progress)) -> Result<ResultSet> {
        ensure!(
            !rustix::process::geteuid().is_root(),
            "archive operations require an unprivileged account"
        );
        self.target.check_root(&self.root)?;
        let Job::Archive { source, rules, .. } = self.job else {
            anyhow::bail!("not an archive job");
        };
        let store = Store {
            target: &self.target,
            root: &self.root,
            job: &self.name,
            source: &source,
            rules: &rules,
        };
        let mut result = ResultSet::default();
        let selected = match self.action {
            Action::Analyze { by_directory } => {
                result.analysis = Some(plugbak::analysis::archive(&store, by_directory)?);
                return Ok(result);
            }
            Action::Enroll => {
                archive::enroll(&self.root, &self.target)?;
                return Ok(result);
            }
            Action::Restore {
                id,
                relative,
                output,
            } => {
                store.restore(&id, &relative, &output)?;
                return Ok(result);
            }
            Action::Backup { id, acknowledged } => {
                Some(store.run(&id, acknowledged.as_deref(), self.now, report)?)
            }
            Action::Verify { id } => {
                let id = match id {
                    Some(id) => id,
                    None => {
                        store
                            .points()?
                            .into_iter()
                            .rev()
                            .find(|p| !p.preserved)
                            .context("no committed snapshot")?
                            .manifest
                            .id
                    }
                };
                fault("drill")?;
                store.verify_point(&id, true)?;
                Some(id)
            }
            Action::Clean {
                confirmation,
                acknowledged,
            } => {
                result.plan = Some(store.clean(
                    confirmation.as_deref(),
                    self.now,
                    acknowledged.as_deref(),
                )?);
                if confirmation.is_none() {
                    return Ok(result);
                }
                None
            }
        };
        self.target.check_root(&self.root)?;
        for point in store.points()? {
            let p = Point {
                id: point.manifest.id,
                created: point.manifest.created,
                preserved: point.preserved,
            };
            if selected.as_ref() == Some(&p.id) {
                result.point = Some(p.clone());
            }
            result.history.push(p);
        }
        ensure!(
            selected.is_none() || result.point.is_some(),
            "missing committed snapshot"
        );
        Ok(result)
    }
}

#[derive(Serialize, Deserialize)]
enum Message {
    Progress(Progress),
    Completed(Box<ResultSet>),
}

pub fn child() -> Result<()> {
    let request: Request = serde_json::from_reader(io::stdin().lock())?;
    let mut out = io::stdout().lock();
    let mut send = |msg: Message| -> Result<()> {
        serde_json::to_writer(&mut out, &msg)?;
        out.write_all(b"\n")?;
        out.flush()?;
        Ok(())
    };
    let mut stream_error = None;
    let result = request.execute(&mut |p| {
        if stream_error.is_none() {
            stream_error = send(Message::Progress(p)).err();
        }
    })?;
    if let Some(error) = stream_error {
        return Err(error);
    }
    send(Message::Completed(Box::new(result)))
}

fn receive(pipe: std::process::ChildStdout, report: &mut dyn FnMut(Progress)) -> Result<ResultSet> {
    let messages =
        serde_json::Deserializer::from_reader(io::BufReader::new(pipe)).into_iter::<Message>();
    let mut result = None;
    for message in messages {
        ensure!(result.is_none(), "unexpected message after archive result");
        match message? {
            Message::Progress(frame) => report(frame),
            Message::Completed(out) => result = Some(*out),
        }
    }
    result.context("archive worker did not produce a final result")
}

pub fn uid(user: &str) -> Result<u32> {
    let out = Command::new("id").args(["-u", "--", user]).output()?;
    ensure!(out.status.success(), "unknown account");
    let uid = std::str::from_utf8(&out.stdout)?.trim().parse()?;
    ensure!(uid != 0, "choose an unprivileged account");
    Ok(uid)
}

pub fn perform(
    cfg: &Config,
    volume: &Volume,
    name: &str,
    now: u64,
    action: Action,
    mut observer: Option<&mut crate::live::Recorder>,
) -> Result<ResultSet> {
    let mut report = |progress| {
        if let Some(live) = observer.as_deref_mut() {
            live.update(progress);
        }
    };
    let (job, target) = cfg.job(name)?;
    let req = Request {
        root: volume.root().to_owned(),
        target: target.clone(),
        name: name.into(),
        job: job.clone(),
        now,
        action,
    };
    if !rustix::process::geteuid().is_root() {
        return req.execute(&mut report);
    }
    let user = cfg
        .archive_user
        .as_deref()
        .context("configure archive_user before running as root")?;
    let uid = uid(user)?;
    if matches!(req.action, Action::Enroll) {
        let base = volume.root().join("PlugBak");
        if !base.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&base)?;
            same_mount(volume.root(), &base)?;
            let dir = File::from(rustix::fs::openat2(
                File::open(volume.root())?,
                "PlugBak",
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
                rustix::fs::ResolveFlags::NO_XDEV | rustix::fs::ResolveFlags::NO_SYMLINKS,
            )?);
            ensure!(
                dir.metadata()?.is_dir() && dir.metadata()?.uid() == 0,
                "unexpected archive owner"
            );
            rustix::fs::fchown(&dir, Some(rustix::process::Uid::from_raw(uid)), None)?;
            dir.sync_all()?;
            plugbak::sync_dir(volume.root())?;
        }
    }
    // No Kopia repository credentials or root configuration are inherited by rsync.
    let mut cmd = Command::new("setpriv");
    let gid = Command::new("id").args(["-g", "--", user]).output()?;
    ensure!(gid.status.success(), "unknown group");
    let gid = std::str::from_utf8(&gid.stdout)?.trim().parse::<u32>()?;
    cmd.args([
        "--no-new-privs",
        "--init-groups",
        "--reuid",
        user,
        "--regid",
        &gid.to_string(),
        "--",
    ])
    .arg(std::env::current_exe()?)
    .arg("archive-worker")
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("LC_ALL", "C.UTF-8")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped());
    volume.inherit(&mut cmd)?;
    let input = serde_json::to_vec(&req)?;
    let mut child = cmd.spawn()?;
    let sent = child
        .stdin
        .take()
        .context("missing worker input")?
        .write_all(&input);
    let received = receive(child.stdout.take().expect("piped stdout"), &mut report);
    let status = child.wait()?;
    sent?;
    ensure!(status.success(), "archive worker exited with {status}");
    let result = received?;
    for p in result.history.iter().chain(&result.point) {
        check_name(&p.id)?;
    }
    Ok(result)
}
