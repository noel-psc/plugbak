use anyhow::Result;
use chrono::{DateTime, Local};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Print, ResetColor},
    terminal::{
        self, Clear, ClearType, DisableLineWrap, EnableLineWrap, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use std::{
    env,
    io::{self, IsTerminal, Write},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy)]
pub enum Tone {
    Strong,
    Good,
    Live,
    Warn,
    Error,
    Muted,
}

#[derive(Clone, Copy)]
pub struct Terminal {
    pub cols: usize,
    pub rows: usize,
    pub color: bool,
}

fn tty() -> bool {
    io::stdout().is_terminal() && env::var_os("TERM").is_none_or(|term| term != "dumb")
}

pub fn interactive() -> bool {
    tty() && io::stdin().is_terminal()
}

impl Terminal {
    pub fn detect() -> Self {
        let tty = tty();
        let (cols, rows) = if tty {
            terminal::size()
                .ok()
                .filter(|&(w, h)| w != 0 && h != 0)
                .unwrap_or((80, 24))
        } else {
            (80, 24)
        };
        Self {
            cols: usize::from(cols.max(1)),
            rows: usize::from(rows.max(1)),
            color: tty && env::var_os("NO_COLOR").is_none(),
        }
    }
    pub fn paint(&self, tone: Tone, text: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        let code = match tone {
            Tone::Strong => 1,
            Tone::Good => 32,
            Tone::Live => 36,
            Tone::Warn => 33,
            Tone::Error => 31,
            Tone::Muted => 90,
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// Only unstyled text enters this function. Disk-sourced strings must not control the terminal.
pub fn fit(text: &str, cols: usize) -> String {
    if cols == 0 {
        return String::new();
    }
    let mut clean = String::with_capacity(text.len().min(cols.saturating_mul(4)));
    let mut used = 0;
    for c in text.chars() {
        let c = if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
            '�'
        } else {
            c
        };
        used += c.width().unwrap_or(0);
        if used > cols {
            while clean.width() >= cols {
                clean.pop();
            }
            clean.push('…');
            break;
        }
        clean.push(c);
    }
    clean
}

pub fn date_time(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|s| DateTime::from_timestamp(s, 0))
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}

pub fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if n < 1024. {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{n:.2} {unit}")
            };
        }
        n /= 1024.;
    }
    format!("{n:.2} EiB")
}

/// RAII for the two interactive commands. Normal queries never enter raw mode.
pub struct Screen;
impl Screen {
    pub fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, Hide, DisableLineWrap)?;
        Ok(guard)
    }
    pub fn draw(&mut self, lines: &[String]) -> Result<()> {
        let mut out = io::stdout().lock();
        queue!(out, MoveTo(0, 0))?;
        for (row, line) in lines.iter().enumerate() {
            if row > 0 {
                queue!(out, MoveTo(0, row as u16))?;
            }
            queue!(out, Print(line), Clear(ClearType::UntilNewLine))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        out.flush()?;
        Ok(())
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            ResetColor,
            EnableLineWrap,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}
