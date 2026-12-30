use crate::{
    config::Config,
    jobs::Task,
    live,
    terminal::{Screen, Terminal, Tone, date_time, fit, interactive, size},
};
use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::Value;
use std::{
    io::{self, Write},
    time::Duration,
};
use unicode_width::UnicodeWidthStr;

fn text<'a>(job: &'a Value, key: &str) -> &'a str {
    job[key].as_str().unwrap_or("—")
}
fn running(job: &Value) -> bool {
    job["active"] == true
}

fn stamp(when: &Value, now: u64) -> String {
    let Some(secs) = when.as_u64() else {
        return "—".into();
    };
    let full = date_time(secs);
    let today = date_time(now);
    if full.len() != 16 || today.len() != 16 {
        return full;
    }
    if full[..10] == today[..10] {
        format!("今天 {}", &full[11..])
    } else if full[..4] == today[..4] {
        full[5..].into()
    } else {
        full[..10].into()
    }
}

fn phase(job: &Value) -> &'static str {
    match text(job, "phase") {
        "checking" => "检查",
        "scanning" => "扫描",
        "retaining" => "保全",
        "copying" => "传输",
        "verifying" => "校验",
        "publishing" => "发布",
        "syncing" => "落盘",
        "kopia" => "快照",
        "drill" => "演练",
        "scrub" => "巡检",
        "releasing" => "收尾",
        _ => "处理",
    }
}

fn label(job: &Value) -> (Tone, String) {
    if running(job) {
        return (Tone::Live, format!("› {}中", phase(job)));
    }
    match text(job, "attempt") {
        "complete" => (Tone::Good, "✓ 已完成".into()),
        "failed" => (Tone::Error, format!("× {}失败", phase(job))),
        "running" => (Tone::Warn, "! 中断待查".into()),
        "waiting" => (Tone::Warn, "· 等待接入".into()),
        _ => (Tone::Muted, "· 暂无记录".into()),
    }
}

fn mount(job: &Value) -> &'static str {
    match text(job, "mount") {
        "directory" => "本地目录",
        "released" => "已卸载",
        "borrowed" => "借用挂载",
        "in_use" if running(job) => "使用中",
        "offline" => "未接入",
        _ => "未知",
    }
}

fn elapsed(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn progress(term: Terminal, job: &Value, now: u64) -> Vec<String> {
    let w = term.cols.saturating_sub(1);
    let frame = &job["progress"];
    let done = frame["completed"].as_u64().unwrap_or(0);
    let total = frame["total"].as_u64().filter(|n| *n > 0 && *n >= done);
    let mut lines = Vec::new();
    let age = now.saturating_sub(job["attempted_at"].as_u64().unwrap_or(now));
    let mut meta = format!("耗时 {}", elapsed(age));
    match text(job, "phase") {
        "copying" => {
            let mut bytes = size(done);
            if let Some(total) = total {
                let pct = u128::from(done) * 100 / u128::from(total);
                bytes = format!("{pct:>3}%  {bytes} / {}", size(total));
                let length = w.saturating_sub(bytes.width() + 5).min(55);
                if length >= 8 {
                    let filled = (u128::from(done) * length as u128 / u128::from(total)) as usize;
                    bytes = format!(
                        "{}{}  {bytes}",
                        term.paint(Tone::Live, &"━".repeat(filled)),
                        term.paint(Tone::Muted, &"─".repeat(length - filled))
                    );
                } else {
                    bytes = fit(&bytes, w.saturating_sub(2));
                }
            }
            lines.push(format!("  {bytes}"));
            if let Some(rate) = frame["bytes_per_second"].as_u64().filter(|n| *n != 0) {
                let mut speed = format!("{}/s", size(rate));
                if let Some(n) = total.filter(|n| *n > done) {
                    speed += &format!("  预计剩余 {}", elapsed((n - done).div_ceil(rate)));
                }
                if meta.width() + speed.width() + 6 <= w {
                    meta += &format!("    {speed}");
                } else {
                    lines.push(format!("  {}", fit(&speed, w.saturating_sub(2))));
                }
            }
        }
        "scanning" | "verifying" => {
            let count = total.map_or_else(|| done.to_string(), |n| format!("{done}/{n}"));
            meta = format!("已处理 {count} 个文件  {meta}");
        }
        _ => {}
    }
    lines.push(term.paint(Tone::Muted, &fit(&format!("  {meta}"), w)));
    lines
}

fn jobs(value: &Value) -> &[Value] {
    match value {
        Value::Array(all) => all,
        _ => std::slice::from_ref(value),
    }
}

fn guidance(term: Terminal, items: &[Value], out: &mut Vec<String>) {
    let w = term.cols.saturating_sub(1);
    if items.iter().any(running) {
        out.push(term.paint(Tone::Warn, &fit("任务进行中，请勿拔出目标盘。", w)));
    }
    if let Some(failed) = items
        .iter()
        .find(|j| !running(j) && matches!(text(j, "attempt"), "failed" | "running"))
    {
        out.push(term.paint(
            Tone::Warn,
            &fit(&format!("诊断  plugbak doctor {}", text(failed, "job")), w),
        ));
    } else if items.iter().any(|j| text(j, "mount") == "borrowed") {
        out.push(term.paint(Tone::Warn, &fit("借用的挂载未解除，拔盘前请先检查。", w)));
    }
}

fn compact(term: Terminal, items: &[Value], now: u64) -> Vec<String> {
    let w = term.cols.saturating_sub(1);
    let name = items
        .iter()
        .map(|j| text(j, "job").len())
        .max()
        .unwrap_or(0)
        .min(w / 3);
    let mut out = Vec::new();
    for job in items {
        let (tone, status) = label(job);
        let title = fit(text(job, "job"), name);
        let last = stamp(&job["last_success"]["created"], now);
        let remaining = w.saturating_sub(name + 10 + 4);
        let right = if remaining >= last.width() + 10 {
            format!("最近成功  {last}")
        } else if remaining >= last.width() {
            last
        } else {
            String::new()
        };
        let mut line = format!(
            "{}{}  {}{}",
            term.paint(Tone::Strong, &title),
            " ".repeat(name.saturating_sub(title.width())),
            term.paint(tone, &status),
            " ".repeat(10usize.saturating_sub(status.width()))
        );
        let target = format!("{} · {}", text(job, "target"), mount(job));
        if target.width() + right.width() + 2 <= remaining {
            line.push_str(&format!("  {target}"));
            line.push_str(&" ".repeat(remaining - right.width() - target.width() - 2));
        }
        if !right.is_empty() {
            line.push_str("  ");
            line.push_str(&term.paint(Tone::Muted, &right));
        }
        out.push(line);
    }
    guidance(term, items, &mut out);
    out
}

// The same columns always line up across jobs. Hide secondary observations
// before truncating names; never imply a cached free-space value is live.
fn table(term: Terminal, items: &[Value], now: u64) -> Vec<String> {
    let w = term.cols.saturating_sub(1);
    if w < 34 {
        return compact(term, items, now);
    }
    let mut columns = vec![(0, 8usize), (2, 10), (3, 11)];
    for (i, n) in [(4, 8), (6, 10), (5, 8), (1, 5), (7, 11)] {
        if columns.iter().map(|(_, n)| n + 2).sum::<usize>() + n > w {
            break;
        }
        columns.push((i, n));
    }
    columns.sort_unstable();
    let mut spare = w + 2 - columns.iter().map(|(_, n)| n + 2).sum::<usize>();
    for (idx, n) in &mut columns {
        if *idx == 0 || *idx == 4 {
            let field = if *idx == 0 { "job" } else { "target" };
            let needed = items
                .iter()
                .map(|j| text(j, field).len())
                .max()
                .unwrap_or_default()
                .max(10);
            let extra = needed.saturating_sub(*n).min(spare);
            *n += extra;
            spare -= extra;
        }
    }
    let row = |fields: [&str; 8], tone: Option<Tone>| {
        let mut line = String::new();
        for &(i, width) in &columns {
            let t = fit(fields[i], width);
            let pad = width.saturating_sub(t.width());
            if !line.is_empty() {
                line.push_str("  ");
            }
            if i == 6 {
                line.push_str(&" ".repeat(pad));
            }
            line.push_str(&match (i, tone) {
                (_, None) => term.paint(Tone::Muted, &t),
                (2, Some(color)) => term.paint(color, &t),
                (0, Some(_)) => term.paint(Tone::Strong, &t),
                (6 | 7, _) => term.paint(Tone::Muted, &t),
                _ => t,
            });
            if i != 6 {
                line.push_str(&" ".repeat(pad));
            }
        }
        line.trim_end().to_string()
    };
    let mut out = vec![row(
        [
            "任务",
            "引擎",
            "状态",
            "最近成功",
            "目标盘",
            "挂载记录",
            "上次可用",
            "采集时间",
        ],
        None,
    )];
    let rule = columns.iter().map(|(_, n)| n + 2).sum::<usize>() - 2;
    out.push(term.paint(Tone::Muted, &"─".repeat(rule)));
    let shown = |field| columns.iter().any(|&(i, _)| i == field);
    let mut space_time_missing = false;
    for j in items {
        let (tone, description) = label(j);
        let last = stamp(&j["last_success"]["created"], now);
        let free = j["space_free"].as_u64().map_or_else(|| "—".into(), size);
        let sampled = stamp(&j["space_at"], now);
        out.push(row(
            [
                text(j, "job"),
                text(j, "engine"),
                &description,
                &last,
                text(j, "target"),
                mount(j),
                &free,
                &sampled,
            ],
            Some(tone),
        ));
        let mut extra = Vec::new();
        if !shown(1) {
            extra.push(text(j, "engine"));
        }
        if !shown(4) {
            extra.push(text(j, "target"));
        }
        if !shown(5) {
            extra.push(mount(j));
        }
        if !extra.is_empty() {
            out.push(term.paint(Tone::Muted, &fit(&format!("  {}", extra.join(" · ")), w)));
        }
        if j["space_free"].is_number() && !shown(7) {
            if !shown(6) {
                out.push(term.paint(
                    Tone::Muted,
                    &fit(&format!("  上次可用 {free}  {sampled}"), w),
                ));
            } else if text(j, "attempt") == "waiting" || items.len() == 1 {
                out.push(term.paint(Tone::Muted, &format!("  容量采集 {sampled}")));
            } else {
                space_time_missing = true;
            }
        }
        if running(j) {
            out.extend(progress(term, j, now));
        }
    }
    if items.len() == 1 {
        let j = &items[0];
        let mut hint = Vec::new();
        for (field, label) in [("last_drill", "演练"), ("last_scrub", "巡检")] {
            if j[field].is_number() {
                hint.push(format!("{label} {}", stamp(&j[field], now)));
            }
        }
        if !hint.is_empty() {
            out.push(term.paint(Tone::Muted, &fit(&hint.join("  "), w)));
        }
    } else if space_time_missing {
        out.push(term.paint(Tone::Muted, "容量为历史记录，非实时读数。"));
    }
    guidance(term, items, &mut out);
    out
}

pub fn status(value: &Value, brief: bool, now: u64) {
    let term = Terminal::detect();
    let lines = if brief {
        compact(term, jobs(value), now)
    } else {
        table(term, jobs(value), now)
    };
    for line in lines {
        println!("{line}");
    }
}

pub fn query(cfg: &Config, name: Option<&str>, now: u64) -> Result<Value> {
    if let Some(name) = name {
        Task::new(cfg, name, now)?.query()
    } else {
        Ok(Value::Array(
            cfg.jobs
                .keys()
                .map(|name| Task::new(cfg, name, now)?.query())
                .collect::<Result<_>>()?,
        ))
    }
}

pub fn history(cfg: &Config, name: Option<&str>, now: u64, json: bool) -> Result<()> {
    let mut snapshot = query(cfg, name, now)?;
    if json && name.is_some() {
        println!("{}", snapshot["history"]);
        return Ok(());
    }
    let mut events = vec![];
    for item in match &mut snapshot {
        Value::Array(all) => all.as_mut_slice(),
        v => std::slice::from_mut(v),
    } {
        let job = item["job"].clone();
        for mut p in item["history"]
            .as_array_mut()
            .context("missing job history")?
            .drain(..)
        {
            p["job"] = job.clone();
            events.push(p);
        }
    }
    events.sort_by(|a, b| {
        (b["created"].as_u64(), text(b, "id")).cmp(&(a["created"].as_u64(), text(a, "id")))
    });
    if json {
        println!("{}", serde_json::to_string(&events)?);
        return Ok(());
    }
    let term = Terminal::detect();
    if events.is_empty() {
        println!("暂无恢复点记录");
        return Ok(());
    }
    for e in &events {
        let date = stamp(&e["created"], now);
        let (tone, label) = if e["preserved"] == true {
            (Tone::Warn, "保全版本")
        } else {
            (Tone::Good, "恢复点")
        };
        let job = text(e, "job");
        let id = text(e, "id");
        plugbak::check_name(id)?;
        let prefix = format!(
            "{}  {}  {}",
            term.paint(Tone::Muted, &date),
            term.paint(tone, label),
            term.paint(Tone::Strong, job)
        );
        if date.width() + label.width() + job.width() + id.width() + 6 < term.cols {
            println!("{prefix}  {id}");
        } else {
            println!("{prefix}\n  {} {id}", term.paint(Tone::Muted, "└"));
        }
    }
    Ok(())
}

pub fn watch(cfg: &Config, name: Option<&str>, once: bool, json: bool) -> Result<()> {
    let mut value = query(cfg, name, live::now())?;
    if once || !interactive() || json || !jobs(&value).iter().any(running) {
        if json {
            println!("{value}");
        } else {
            status(&value, false, live::now());
        }
        return Ok(());
    }
    let mut screen = Screen::enter()?;
    let mut offset = 0usize;
    loop {
        let term = Terminal::detect();
        let mut lines = table(term, jobs(&value), live::now());
        let page = term.rows.saturating_sub(2).max(1);
        let max = lines.len().saturating_sub(page);
        offset = offset.min(max);
        lines = lines.into_iter().skip(offset).take(page).collect();
        if max > 0 {
            lines.push(term.paint(Tone::Muted, "↑↓ 滚动"));
        }
        lines.push(term.paint(
            Tone::Muted,
            &fit(
                "Ctrl+C / q  退出查看，备份继续",
                term.cols.saturating_sub(1),
            ),
        ));
        screen.draw(&lines)?;
        if event::poll(Duration::from_millis(500))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(());
                    }
                    KeyCode::Down => offset = offset.saturating_add(1),
                    KeyCode::Up => offset = offset.saturating_sub(1),
                    _ => {}
                },
                Event::Resize(..) => offset = 0,
                _ => {}
            }
        }
        value = query(cfg, name, live::now())?;
        if !jobs(&value).iter().any(running) {
            break;
        }
    }
    drop(screen);
    status(&value, false, live::now());
    io::stdout().flush()?;
    Ok(())
}
