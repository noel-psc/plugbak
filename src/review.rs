//! Display one completed preview. Neither the repository nor a cleanup action is available here.
use std::{collections::BTreeMap, path::PathBuf};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use plugbak::retention::{Protection, Version};
use serde::Deserialize;
use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::terminal::{Screen, Terminal, Tone, date_time, fit, interactive, size};

// Deliberately omit the confirmation token from the human-facing model.
#[derive(Deserialize)]
struct Preview {
    versions: Vec<Version>,
    ambiguous: BTreeMap<String, Vec<PathBuf>>,
    estimated_reclaimable_bytes: Option<u64>,
    blocked: Option<String>,
}

struct Point {
    id: String,
    created: Option<u64>,
    bytes: Option<u64>,
    paths: Vec<(PathBuf, Protection)>,
    expired: usize,
    uncertain: usize,
}

impl From<Version> for Point {
    fn from(version: Version) -> Self {
        let mut expired = 0;
        let mut uncertain = 0;
        let paths = version
            .entries
            .into_iter()
            .inspect(|(_, reason)| match reason {
                Protection::Expired { .. } => expired += 1,
                Protection::Ambiguous => uncertain += 1,
                _ => {}
            })
            .collect();
        Self {
            id: version.id,
            created: Some(version.created),
            bytes: Some(version.expired_bytes),
            paths,
            expired,
            uncertain,
        }
    }
}

struct Review {
    points: Vec<Point>,
    heading: String,
    scope: Option<String>,
    logical: String,
    physical: String,
    caution: Option<String>,
    next: String,
    blocked: bool,
}

impl Review {
    fn new(job: &str, preview: Preview) -> Self {
        let job = fit(job, 80);
        let logical = preview
            .versions
            .iter()
            .try_fold(0_u64, |n, v| n.checked_add(v.expired_bytes));
        let mut points: Vec<_> = preview.versions.into_iter().map(Point::from).collect();
        let affected = points.len();
        let physical = preview.estimated_reclaimable_bytes;
        let amount = |n: Option<u64>| n.map(size).unwrap_or_else(|| "未知".into());
        let expired: usize = points.iter().map(|p| p.expired).sum();
        let protected: usize = points.iter().map(|p| p.paths.len() - p.expired).sum();
        // Points outside the retirement set only carry the uncertain paths.
        // The preview supplies neither dates nor sizes for these points.
        points.extend(preview.ambiguous.into_iter().map(|(id, paths)| {
            Point {
                id,
                created: None,
                bytes: None,
                expired: 0,
                uncertain: paths.len(),
                paths: paths
                    .into_iter()
                    .map(|p| (p, Protection::Ambiguous))
                    .collect(),
            }
        }));
        let uncertain: usize = points.iter().map(|p| p.uncertain).sum();
        let caution = (uncertain > 0).then(|| format!("扫描范围不明 {uncertain} 项，继续保留。"));
        let blocked = preview.blocked.is_some();
        let scope = (affected > 0)
            .then(|| format!("待退役 {affected} 个恢复点  过期 {expired} 项  保全 {protected} 项"));
        let next = if blocked {
            format!("清理受阻，已发布的备份待核验。请运行 plugbak run {job}。")
        } else if affected == 0 {
            "本次没有待退役的恢复点。".into()
        } else {
            format!("另用 plugbak clean {job} 重新预览，明确确认后才会清理。")
        };
        Self {
            points,
            heading: format!("只读清理预览  {job}"),
            scope,
            logical: amount(logical),
            physical: amount(physical),
            caution,
            next,
            blocked,
        }
    }

    fn space(&self, cols: usize) -> String {
        if cols < 46 {
            format!("逻辑 {}  物理 {}", self.logical, self.physical)
        } else {
            format!(
                "过期逻辑大小 {}  预计物理回收 {}",
                self.logical, self.physical
            )
        }
    }

    fn sort(&mut self, by_size: bool) {
        self.points.sort_unstable_by(|a, b| {
            let key = |p: &Point| if by_size { p.bytes } else { p.created };
            key(b)
                .cmp(&key(a))
                .then_with(|| b.created.cmp(&a.created))
                .then_with(|| b.id.cmp(&a.id))
        });
    }
}

pub fn run(job: &str, plan: Value, json: bool) -> Result<()> {
    if json {
        println!("{plan}");
        return Ok(());
    }
    let view = Review::new(job, serde_json::from_value(plan)?);
    if interactive() {
        return browse(view);
    }
    println!("{}", view.heading);
    if let Some(scope) = &view.scope {
        println!("{scope}");
    }
    println!("{}", view.space(80));
    if let Some(note) = view.caution {
        println!("{note}");
    }
    println!("{}", view.next);
    Ok(())
}

fn point_row(point: &Point, width: usize) -> String {
    let (Some(created), Some(bytes)) = (point.created, point.bytes) else {
        return format!("保留  范围不明 {} 项  {}", point.uncertain, point.id);
    };
    let date = date_time(created);
    let date = if width < 29 {
        date.split(' ').next().unwrap_or(&date)
    } else {
        &date
    };
    let size = size(bytes);
    if width < 47 {
        return format!("{date}  {size:>10}");
    }
    let mut row = format!(
        "{date}  {size:>10}  过期 {:>3}  保全 {:>3}",
        point.expired,
        point.paths.len() - point.expired
    );
    if point.uncertain > 0 {
        row.push_str(&format!("  范围不明 {}", point.uncertain));
    } else if width >= 60 {
        // Show a distinguishing suffix when several captures share a timestamp.
        let suffix = &point.id[point.id.len().saturating_sub(10)..];
        row.push_str(&format!("  {suffix}"));
    }
    row
}

fn reason(why: &Protection, full: bool) -> String {
    match why {
        Protection::Expired {
            remaining_references: n,
        } if full => format!("已过期，清理后剩余引用 {n}"),
        Protection::Expired {
            remaining_references: n,
        } => format!("过期  余 {n} 引用"),
        Protection::Archive => "永久归档".into(),
        Protection::Until(t) if full => format!("保留至 {}", date_time(*t)),
        Protection::Until(_) => "保留期内".into(),
        Protection::BeforeDeletion(id) if full => {
            format!("永久保留删除前最后一版，恢复点 {id} 确认路径消失")
        }
        Protection::BeforeDeletion(_) => "删除前最后一版".into(),
        Protection::Parent => "保留子项的上级目录".into(),
        Protection::Ambiguous if full => "后续扫描未覆盖此路径，继续保留".into(),
        Protection::Ambiguous => "范围不明".into(),
    }
}

// Page the focused line without losing the end of a long path or splitting a wide character.
fn fragment(text: String, cols: usize, index: &mut usize) -> String {
    if text.width() <= cols {
        *index = 0;
        return text;
    }
    let (mut page, mut start, mut used) = (0, 0, 0);
    for (at, c) in text.char_indices() {
        let n = c.width().unwrap_or(0);
        if used + n > cols - 4 {
            if page == *index {
                let left = if page == 0 { "" } else { "‹ " };
                return format!("{left}{} ›", &text[start..at]);
            }
            start = at;
            used = 0;
            page += 1;
        }
        used += n;
    }
    *index = page;
    format!("‹ {}", &text[start..])
}

#[derive(Default)]
struct Cursor {
    point: usize,
    path: Option<usize>,
    part: usize,
    by_size: bool,
}

impl Cursor {
    fn navigate(&mut self, view: &mut Review, key: KeyCode, page: usize) {
        let Some(point) = view.points.get(self.point) else {
            return;
        };
        let (index, count) = match &mut self.path {
            Some(path) => (path, point.paths.len()),
            None => (&mut self.point, view.points.len()),
        };
        match key {
            KeyCode::Up | KeyCode::Char('k') => *index = index.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *index = (*index + 1).min(count - 1),
            KeyCode::PageUp => *index = index.saturating_sub(page),
            KeyCode::PageDown => *index = (*index + page).min(count - 1),
            KeyCode::Home => *index = 0,
            KeyCode::End => *index = count - 1,
            KeyCode::Left => {
                self.part = self.part.saturating_sub(1);
                return;
            }
            KeyCode::Right => {
                self.part += 1;
                return;
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.path = self.path.is_none().then_some(0),
            KeyCode::Backspace => self.path = None,
            KeyCode::Char('s') if self.path.is_none() => {
                self.by_size = !self.by_size;
                view.sort(self.by_size);
                self.point = 0;
            }
            _ => return,
        }
        self.part = 0;
    }

    fn draw(&mut self, screen: &mut Screen, view: &Review) -> Result<usize> {
        let term = Terminal::detect();
        let cols = term.cols.saturating_sub(1);
        let paint = |tone, text: &str| term.paint(tone, &fit(text, cols));
        if cols < 26 || term.rows < 8 {
            screen.draw(&[paint(Tone::Muted, "q 退出  只读  请放大窗口")])?;
            return Ok(1);
        }
        let mut lines = vec![paint(Tone::Strong, &view.heading)];
        if view.blocked {
            lines.push(paint(Tone::Warn, &view.next));
        }
        let tall = term.rows >= 11;
        if self.path.is_none() {
            if tall && let Some(scope) = &view.scope {
                lines.push(fit(scope, cols));
            }
            lines.push(fit(&view.space(cols), cols));
            if let Some(note) = &view.caution {
                lines.push(paint(Tone::Warn, note));
            }
        }
        let Some(point) = view.points.get(self.point) else {
            if !view.blocked {
                lines.push(fit(&view.next, cols));
            }
            lines.push(paint(Tone::Muted, "q / Esc 退出"));
            screen.draw(&lines)?;
            return Ok(1);
        };
        let (index, count, focus) = if let Some(path) = self.path {
            lines.push(fit(&format!("恢复点  {}", point.id), cols));
            let (name, why) = &point.paths[path];
            let count = point.paths.len();
            if let (Some(created), Some(bytes)) = (point.created, point.bytes) {
                let info = format!("过期逻辑大小 {}  {}", size(bytes), date_time(created));
                lines.push(fit(&info, cols));
                lines.push(paint(
                    Tone::Muted,
                    &format!(
                        "路径 {}/{}   过期 {} 项   保留 {} 项",
                        path + 1,
                        count,
                        point.expired,
                        count - point.expired
                    ),
                ));
            } else {
                lines.push(paint(
                    Tone::Warn,
                    &format!("仅列范围不明的路径  {}/{}", path + 1, count),
                ));
            }
            (path, count, format!("{}  {name:?}", reason(why, true)))
        } else {
            let order = if self.by_size {
                "过期逻辑大小 ↓"
            } else {
                "日期 ↓"
            };
            let count = view.points.len();
            lines.push(paint(
                Tone::Muted,
                &format!("恢复点 {}/{}   {order}", self.point + 1, count),
            ));
            (self.point, count, format!("ID  {}", point.id))
        };
        // Keep at least one row for navigation, even with a warning on a short screen.
        let available = term.rows - lines.len() - 2;
        let wrap_next = view.next.width() > cols;
        let note_height = 1 + usize::from(wrap_next);
        let show_next = self.path.is_none() && !view.blocked && available > note_height;
        let page = if show_next {
            available - note_height
        } else {
            available
        };
        let start = index
            .saturating_sub(page / 2)
            .min(count.saturating_sub(page));
        for i in start..count.min(start + page) {
            let (text, warn) = if self.path.is_some() {
                let (path, why) = &point.paths[i];
                let label = reason(why, false);
                let pad = if cols >= 48 {
                    20_usize.saturating_sub(label.width())
                } else {
                    2
                };
                (
                    format!("{label}{:pad$}{path:?}", ""),
                    matches!(why, Protection::Ambiguous),
                )
            } else {
                let p = &view.points[i];
                (point_row(p, cols - 2), p.uncertain != 0)
            };
            lines.push(if i == index {
                paint(Tone::Live, &format!("› {text}"))
            } else if warn {
                paint(Tone::Warn, &format!("  {text}"))
            } else {
                fit(&format!("  {text}"), cols)
            });
        }
        lines.push(paint(Tone::Strong, &fragment(focus, cols, &mut self.part)));
        if show_next && wrap_next {
            for part in view.next.split('，') {
                lines.push(fit(part, cols));
            }
        } else if show_next {
            lines.push(fit(&view.next, cols));
        }
        let action = if self.path.is_some() {
            "返回"
        } else {
            "展开"
        };
        let sort = if self.path.is_none() {
            "  s 排序"
        } else {
            ""
        };
        let keys = if cols >= 60 {
            format!("↑↓ 选择  Enter {action}{sort}  ←→ 长行  PgUp/PgDn 翻页  q 退出")
        } else {
            format!("q 退 ↑↓ ↵{action}{sort} ←→")
        };
        lines.push(paint(Tone::Muted, &keys));
        screen.draw(&lines)?;
        Ok(page)
    }
}

fn browse(mut view: Review) -> Result<()> {
    view.sort(false);
    let mut cursor = Cursor::default();
    let mut screen = Screen::enter()?;
    loop {
        let page = cursor.draw(&mut screen, &view)?;
        match event::read()? {
            Event::Key(key) if !key.is_release() => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'Q'))
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C')))
                {
                    return Ok(());
                }
                cursor.navigate(&mut view, key.code, page);
            }
            Event::Resize(..) => cursor.part = 0,
            _ => {}
        }
    }
}
