//! Read only XDG's directory hints. Never run a shell or enumerate the user's files.
use super::{Dialog, overlap, policy_label, unsafe_text};
use anyhow::{Context, Result, ensure};
use plugbak::{Policy, Rule, check_relative};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use std::{
    env,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

const WITHIN_HOME: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_XDEV)
    .union(ResolveFlags::NO_SYMLINKS);

fn user_dirs(home: &Path, root: &File) -> Option<String> {
    let path = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("user-dirs.dirs");
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match path.strip_prefix(home) {
        Ok(relative) => sys::openat2(root, relative, flags, Mode::empty(), WITHIN_HOME),
        Err(_) => sys::openat2(
            sys::CWD,
            &path,
            flags,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        ),
    }
    .ok()?;
    let file = File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    const LIMIT: u64 = 64 * 1024;
    io::read_to_string(file.take(LIMIT + 1))
        .ok()
        .filter(|s| s.len() <= LIMIT as usize)
}

// An explicit but disabled, invalid or unavailable assignment suppresses the
// English fallback for that category. Accept literal paths, never shell syntax.
fn directory<'a>(home: &Path, text: &'a str, key: &str, fallback: &'a str) -> Option<&'a Path> {
    let value = text
        .lines()
        .rev()
        .filter_map(|line| line.split_once('='))
        .find(|(name, _)| name.trim() == key);
    let Some((_, value)) = value else {
        return Some(Path::new(fallback));
    };
    let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
    let path = value
        .strip_prefix("$HOME/")
        .or_else(|| value.strip_prefix("${HOME}/"))
        .or_else(|| {
            value
                .strip_prefix(home.to_str()?.trim_end_matches('/'))?
                .strip_prefix('/')
        })?
        .trim_end_matches('/');
    if unsafe_text(path) || path.contains(['$', '`', '"', '\\']) {
        return None;
    }
    Some(Path::new(path))
}

pub(super) fn discover(home: &Path) -> Vec<Rule> {
    if !home
        .strip_prefix("/")
        .is_ok_and(|path| check_relative(path).is_ok())
    {
        return Vec::new();
    }
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let Ok(root) = sys::openat2(
        sys::CWD,
        home,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) else {
        return Vec::new();
    };
    let root = File::from(root);
    let text = user_dirs(home, &root).unwrap_or_default();
    let mut rules = Vec::<Rule>::new();
    for (key, fallback, policy) in [
        ("XDG_DOCUMENTS_DIR", "Documents", Policy::Archive),
        ("XDG_PICTURES_DIR", "Pictures", Policy::Archive),
        ("XDG_VIDEOS_DIR", "Videos", Policy::Preserve { days: 180 }),
        ("XDG_MUSIC_DIR", "Music", Policy::Preserve { days: 30 }),
    ] {
        let Some(path) = directory(home, &text, key, fallback) else {
            continue;
        };
        if check_relative(path).is_err()
            || rules.iter().any(|rule| overlap(&rule.path, path))
            || sys::openat2(&root, path, flags, Mode::empty(), WITHIN_HOME).is_err()
        {
            continue;
        }
        rules.push(Rule {
            path: path.to_owned(),
            policy,
        });
    }
    rules
}

impl Dialog {
    pub(super) fn quick_rules(&mut self, choices: &[Rule]) -> Result<Option<Vec<Rule>>> {
        if choices.is_empty() {
            return Ok(None);
        }
        if self.cursor == self.answers.len() {
            self.section("1 / 2  个人资料归档 · personal");
            for (i, rule) in choices.iter().enumerate() {
                println!(
                    "  {}  {}\n     {}",
                    i + 1,
                    self.home.join(&rule.path).display(),
                    policy_label(&rule.policy)
                );
            }
        }
        self.ask(
            "选择编号（逗号分隔，c 自定义）",
            "全部",
            |s| {
                if s.eq_ignore_ascii_case("c") {
                    return Ok(None);
                }
                if s == "全部" {
                    return Ok(Some(choices.to_vec()));
                }
                let mut rules = Vec::new();
                for item in s.split([',', '，']) {
                    let n = item
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=choices.len()).contains(n))
                        .with_context(|| format!("请输入 1 到 {} 之间的编号。", choices.len()))?;
                    let rule = &choices[n - 1];
                    ensure!(!rules.contains(rule), "编号 {n} 重复了。请重新选择。");
                    rules.push(rule.clone());
                }
                Ok(Some(rules))
            },
        )
    }
}
