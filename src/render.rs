//! Terminal control and a single-buffer truecolor renderer.
//!
//! Each frame is assembled in one `String` and written with one `write_all` and
//! one flush. Paragraphs and line ends are cleared as the frame is drawn, so no
//! intermediate blank screen appears and the cursor does not flicker.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::panic;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crossterm::cursor::{Hide, Show};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use windows::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
    STD_OUTPUT_HANDLE, SetConsoleMode,
};

use crate::config::{Rgb, Theme};

/// Unicode lower blocks, indexed by the number of filled eighths (1..=7).
const PARTIAL_BLOCKS: [char; 7] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇'];
const FULL_BLOCK: char = '█';
/// Help text is kept to 47 cells so it fits completely in a 50-column window.
const HELP_TEXT: &str = " q quit  ↑↓ sens  ←→ theme  Space pause  b bars";
/// Reserve enough room for the longest usual status ("LIVE 44.1 kHz", 13 cells)
/// so the left-hand header items do not jump when pause or link state changes.
const STATUS_RESERVE: usize = 13;

const COLOR_LIVE: Rgb = Rgb {
    r: 96,
    g: 235,
    b: 160,
};
const COLOR_PAUSED: Rgb = Rgb {
    r: 255,
    g: 214,
    b: 102,
};
const COLOR_RECONNECTING: Rgb = Rgb {
    r: 255,
    g: 176,
    b: 84,
};
const COLOR_STOPPED: Rgb = Rgb {
    r: 255,
    g: 115,
    b: 115,
};
const COLOR_STARTING: Rgb = Rgb {
    r: 140,
    g: 150,
    b: 170,
};
const COLOR_NOTICE_INFO: Rgb = Rgb {
    r: 130,
    g: 225,
    b: 255,
};
const COLOR_NOTICE_WARNING: Rgb = Rgb {
    r: 255,
    g: 190,
    b: 90,
};
const COLOR_NOTICE_ERROR: Rgb = Rgb {
    r: 255,
    g: 115,
    b: 115,
};

/// `true` while this process owns the alternate screen and raw mode.
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The console output mode from before WCAVA enabled VT processing.
static SAVED_CONSOLE_MODE: AtomicU32 = AtomicU32::new(0);
static CONSOLE_MODE_SAVED: AtomicBool = AtomicBool::new(false);

/// Enable ANSI escape processing on the output console, including legacy conhost.
fn enable_virtual_terminal() -> Result<(), String> {
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
        .map_err(|err| format!("Could not access the terminal output: {err}"))?;
    let mut mode = CONSOLE_MODE(0);
    unsafe { GetConsoleMode(handle, &mut mode) }.map_err(|err| {
        format!(
            "WCAVA must run in an interactive Windows console; could not read the console mode: {err}"
        )
    })?;

    // Remember the mode before trying to change it, so every failure path after
    // this point can restore the console.
    SAVED_CONSOLE_MODE.store(mode.0, Ordering::SeqCst);
    CONSOLE_MODE_SAVED.store(true, Ordering::SeqCst);

    let wanted = CONSOLE_MODE(mode.0 | ENABLE_VIRTUAL_TERMINAL_PROCESSING.0);
    if wanted.0 != mode.0 {
        unsafe { SetConsoleMode(handle, wanted) }.map_err(|err| {
            format!(
                "Could not enable virtual terminal processing: {err}. Use Windows Terminal or a current Windows 10/11 console."
            )
        })?;
    }
    Ok(())
}

/// Put back the console output mode that was active before WCAVA started.
/// Console modes belong to the screen buffer, not the process, so a console
/// left with VT processing enabled keeps interpreting escape sequences printed
/// by commands that run after WCAVA exits.
fn restore_console_mode() {
    if CONSOLE_MODE_SAVED.swap(false, Ordering::SeqCst) {
        if let Ok(handle) = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) } {
            let mode = CONSOLE_MODE(SAVED_CONSOLE_MODE.load(Ordering::SeqCst));
            let _ = unsafe { SetConsoleMode(handle, mode) };
        }
    }
}

/// Restore cursor, colors, alternate screen, raw mode, and the original console
/// mode. Safe to call more than once; only the first call writes anything.
pub fn restore_terminal() {
    // Leave the alternate screen while VT processing is still enabled, then put
    // the original console mode back. Without the second step, a console that
    // did not have VT processing enabled before WCAVA would keep it enabled
    // after exit, and batch files that followed would interpret ANSI codes.
    if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        let mut out = io::stdout();
        let _ = execute!(out, ResetColor, Show, LeaveAlternateScreen);
        let _ = out.flush();
        let _ = disable_raw_mode();
    }
    restore_console_mode();
}

/// Restore the terminal before the default panic message is printed. The default
/// hook still runs, so the panic text and location remain visible.
///
/// Only a panic on the main thread tears down the UI. The capture thread is
/// allowed to die on its own: the event loop notices the dropped channel and
/// shows an error notice while the terminal stays usable.
pub fn install_panic_hook() {
    let main_thread = std::thread::current().id();
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main_thread {
            restore_terminal();
            eprintln!();
        }
        previous(info);
    }));
}

/// RAII terminal session. Drop restores the terminal on normal exits and on
/// unwinding; `install_panic_hook` covers the panic path before unwinding.
pub struct TerminalGuard {
    _private: (),
}

impl TerminalGuard {
    pub fn enter() -> Result<Self, String> {
        if let Err(err) = enable_virtual_terminal() {
            restore_console_mode();
            return Err(err);
        }
        if let Err(err) = enable_raw_mode() {
            // The alternate screen was not entered yet; only undo the console
            // mode change. A panic hook would do the same through
            // `restore_terminal` because `TERMINAL_ACTIVE` is still false.
            restore_console_mode();
            return Err(format!("Could not enable raw terminal mode: {err}"));
        }
        // Raw mode is on now, so cleanup must disable it and leave the alternate
        // screen even if the next command fails.
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

        let mut out = io::stdout();
        if let Err(err) = execute!(out, EnterAlternateScreen, Hide) {
            restore_terminal();
            return Err(format!("Could not switch to the alternate screen: {err}"));
        }
        Ok(Self { _private: () })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Current terminal size in cells. Falls back to 80x24 if the query fails.
pub fn terminal_size() -> (u16, u16) {
    match crossterm::terminal::size() {
        Ok((cols, rows)) => (cols.max(1), rows.max(1)),
        Err(_) => (80, 24),
    }
}

/// How many bars fit in `cols` cells. `cap` limits the count when configured.
/// A trailing gap is not required after the final bar.
pub fn fit_bar_count(cols: usize, bar_width: usize, bar_gap: usize, cap: Option<usize>) -> usize {
    let per_bar = bar_width.saturating_add(bar_gap);
    if per_bar == 0 {
        return 0;
    }
    let fit = cols.saturating_add(bar_gap) / per_bar;
    match cap {
        Some(limit) => fit.min(limit),
        None => fit,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Starting,
    Live { sample_rate: u32 },
    Reconnecting,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeStyle {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub struct Notice<'a> {
    pub style: NoticeStyle,
    pub text: &'a str,
}

pub struct FrameParams<'a> {
    pub bars: &'a [f32],
    pub theme: &'a Theme,
    pub sensitivity: f32,
    pub bar_width: usize,
    pub bar_gap: usize,
    pub paused: bool,
    pub link: LinkState,
    pub notice: Option<Notice<'a>>,
}

pub struct Renderer {
    out: io::Stdout,
    buffer: String,
    /// Bar heights in eighths of a cell, rebuilt once per frame.
    units: Vec<usize>,
    last_size: Option<(u16, u16)>,
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            out: io::stdout(),
            buffer: String::new(),
            units: Vec::new(),
            last_size: None,
        }
    }

    /// Draw a complete frame. The caller supplies the terminal size so the DSP
    /// and the renderer use the same bar count.
    pub fn draw(&mut self, size: (u16, u16), params: &FrameParams<'_>) -> Result<(), String> {
        let cols = (size.0 as usize).max(1);
        let rows = (size.1 as usize).max(1);
        let rows_u16 = rows as u16;

        let bar_width = params.bar_width.max(1);
        let bar_gap = params.bar_gap;
        let fit = fit_bar_count(cols, bar_width, bar_gap, None);
        let draw_bars = params.bars.len().min(fit);

        // A status row and a help row are shown only when there is enough room.
        let show_chrome = rows >= 6 && cols >= 36;
        let bar_rows = if show_chrome { rows - 2 } else { rows };

        self.buffer.clear();
        let estimated = cols.saturating_mul(rows).saturating_mul(24).min(1_048_576);
        self.buffer.reserve(estimated);

        // Clear the whole screen after a resize; otherwise overwrite in place.
        if self.last_size != Some((cols as u16, rows_u16)) {
            self.buffer.push_str("\x1b[2J");
        }
        self.buffer.push_str("\x1b[H");

        if show_chrome {
            // Clear the row before drawing it. Erasing after drawing would wipe
            // the last character whenever a row fills the final column.
            self.buffer.push_str("\x1b[K");
            self.push_header(cols, params);
            self.buffer.push_str("\r\n");
        }

        // Convert bar heights to eighth-cell units once for every plot row.
        let total_units = bar_rows * 8;
        self.units.clear();
        for &value in params.bars.iter().take(draw_bars) {
            let value = if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let units = (value * total_units as f32).round() as usize;
            self.units.push(units.min(total_units));
        }

        for row in 0..bar_rows {
            // Cursor is at column 0 here; erase the old row before redrawing.
            self.buffer.push_str("\x1b[K");
            let from_bottom = bar_rows - 1 - row;
            // Vertical gradient: 0 at the bottom of the plot, 1 at the top.
            let t = if bar_rows <= 1 {
                0.6
            } else {
                from_bottom as f32 / (bar_rows - 1) as f32
            };
            let color = params.theme.color_at(t);
            // The color is the same for every bar in a row, so emit it once.
            let _ = write!(
                self.buffer,
                "\x1b[38;2;{};{};{}m",
                color.r, color.g, color.b
            );

            let mut column = 0_usize;
            for (bar_index, &units) in self.units.iter().enumerate() {
                let full_cells = units / 8;
                let partial = units % 8;
                let glyph = if from_bottom < full_cells {
                    FULL_BLOCK
                } else if from_bottom == full_cells && partial > 0 {
                    PARTIAL_BLOCKS[partial - 1]
                } else {
                    ' '
                };

                let cells = bar_width.min(cols.saturating_sub(column));
                for _ in 0..cells {
                    self.buffer.push(glyph);
                }
                column += cells;

                if bar_index + 1 < draw_bars {
                    let gap_cells = bar_gap.min(cols.saturating_sub(column));
                    for _ in 0..gap_cells {
                        self.buffer.push(' ');
                    }
                    column += gap_cells;
                }
            }

            self.buffer.push_str("\x1b[0m");
            if row + 1 < bar_rows || show_chrome {
                self.buffer.push_str("\r\n");
            }
        }

        if show_chrome {
            self.buffer.push_str("\x1b[K");
            self.push_footer(cols, params);
        }

        self.last_size = Some((cols as u16, rows_u16));

        self.out
            .write_all(self.buffer.as_bytes())
            .map_err(|err| format!("Could not write to the terminal: {err}"))?;
        self.out
            .flush()
            .map_err(|err| format!("Could not flush the terminal: {err}"))?;
        Ok(())
    }

    fn push_header(&mut self, cols: usize, params: &FrameParams<'_>) {
        let brand = " WCAVA ";
        let brand_width = 7_usize;
        let (status, status_color) = if params.paused {
            ("PAUSED".to_string(), COLOR_PAUSED)
        } else {
            match params.link {
                LinkState::Starting => ("STARTING".to_string(), COLOR_STARTING),
                LinkState::Reconnecting => ("RECONNECTING".to_string(), COLOR_RECONNECTING),
                LinkState::Stopped => ("STOPPED".to_string(), COLOR_STOPPED),
                LinkState::Live { sample_rate } => {
                    (format!("LIVE {}", format_khz(sample_rate)), COLOR_LIVE)
                }
            }
        };
        let status_width = status.chars().count();

        let items = [
            params.theme.name.clone(),
            format!("sens {:.2}x", params.sensitivity),
            format!("bars {}", params.bars.len()),
            format!("layout {}+{}", params.bar_width.max(1), params.bar_gap),
        ];
        let reserved_status = status_width.max(STATUS_RESERVE);
        let available_info = cols.saturating_sub(brand_width + reserved_status + 3);
        let shown_info = header_info(available_info, &items);
        let info_width = shown_info.len();

        let accent = params
            .theme
            .stops
            .first()
            .copied()
            .unwrap_or(Rgb::new(0, 229, 255));
        let _ = write!(
            self.buffer,
            "\x1b[1;38;2;10;12;22m\x1b[48;2;{};{};{}m{brand}\x1b[0m",
            accent.r, accent.g, accent.b
        );

        let mut used = brand_width;
        if info_width > 0 {
            self.buffer.push_str("  \x1b[2m");
            self.buffer.push_str(&shown_info);
            self.buffer.push_str("\x1b[0m");
            used += 2 + info_width;
        }

        // Reserve one space before the status even if a very long sample-rate
        // label is wider than STATUS_RESERVE.
        let padding = cols.saturating_sub(used + status_width).max(1);
        for _ in 0..padding {
            self.buffer.push(' ');
        }
        let _ = write!(
            self.buffer,
            "\x1b[1;38;2;{};{};{}m{status}\x1b[0m",
            status_color.r, status_color.g, status_color.b
        );
    }

    fn push_footer(&mut self, cols: usize, params: &FrameParams<'_>) {
        match params.notice {
            Some(notice) => {
                let (prefix, color) = match notice.style {
                    NoticeStyle::Info => (" ", COLOR_NOTICE_INFO),
                    NoticeStyle::Warning => (" ! ", COLOR_NOTICE_WARNING),
                    NoticeStyle::Error => (" ! ", COLOR_NOTICE_ERROR),
                };
                let _ = write!(
                    self.buffer,
                    "\x1b[38;2;{};{};{}m{prefix}",
                    color.r, color.g, color.b
                );
                let available = cols.saturating_sub(prefix.chars().count());
                // Keep the footer on one line even if a device name is odd.
                let clean: String = notice
                    .text
                    .chars()
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .collect();
                self.buffer.push_str(&fit_with_ellipsis(&clean, available));
                self.buffer.push_str("\x1b[0m");
            }
            None => {
                self.buffer.push_str("\x1b[2m");
                self.buffer.push_str(&fit_with_ellipsis(HELP_TEXT, cols));
                self.buffer.push_str("\x1b[0m");
            }
        }
    }
}

/// Add whole header items from left to right, separated by two spaces, and stop
/// at the first item that does not fit in `available` cells. This avoids cutting
/// a word like "layout" down to "layo". Every built-in theme name is ASCII, so
/// byte length equals cell width here.
fn header_info(available: usize, items: &[String]) -> String {
    let mut shown = String::new();
    for item in items {
        let extra = if shown.is_empty() {
            item.len()
        } else {
            2 + item.len()
        };
        if shown.len() + extra > available {
            break;
        }
        if !shown.is_empty() {
            shown.push_str("  ");
        }
        shown.push_str(item);
    }
    shown
}

/// Fit `text` into `max_chars` cells. If it is too long, keep the start and
/// replace the cut with an ellipsis, so the cut is visible and never mid-byte.
fn fit_with_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

pub fn format_khz(sample_rate: u32) -> String {
    let khz = sample_rate as f32 / 1000.0;
    if (khz - khz.round()).abs() < 0.05 {
        format!("{} kHz", khz.round() as u32)
    } else {
        format!("{khz:.1} kHz")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_fit_without_a_trailing_gap() {
        assert_eq!(fit_bar_count(120, 1, 1, None), 60);
        assert_eq!(fit_bar_count(120, 2, 1, None), 40);
        assert_eq!(fit_bar_count(120, 1, 0, None), 120);
        assert_eq!(fit_bar_count(120, 1, 1, Some(32)), 32);
        assert_eq!(fit_bar_count(20, 2, 1, Some(64)), 7);
        assert_eq!(fit_bar_count(1, 2, 1, None), 0);
    }

    #[test]
    fn sample_rate_is_formatted_compactly() {
        assert_eq!(format_khz(48_000), "48 kHz");
        assert_eq!(format_khz(44_100), "44.1 kHz");
        assert_eq!(format_khz(96_000), "96 kHz");
    }

    #[test]
    fn short_text_is_kept_and_long_text_gets_an_ellipsis() {
        assert_eq!(fit_with_ellipsis("abc", 3), "abc");
        assert_eq!(fit_with_ellipsis("abcdef", 4), "abc…");
        assert_eq!(fit_with_ellipsis("abcdef", 1), "…");
        assert_eq!(fit_with_ellipsis("abcdef", 0), "");
        // The compact help fits in 47 cells, leaving room inside a 50-cell console.
        assert_eq!(HELP_TEXT.chars().count(), 47);
    }

    #[test]
    fn header_items_are_dropped_whole_when_space_is_tight() {
        let items = vec![
            "neon".to_string(),
            "sens 1.00x".to_string(),
            "bars 48".to_string(),
            "layout 1+1".to_string(),
        ];
        assert_eq!(header_info(27, &items), "neon  sens 1.00x  bars 48");
        assert_eq!(header_info(25, &items), "neon  sens 1.00x  bars 48");
        assert_eq!(header_info(24, &items), "neon  sens 1.00x");
        assert_eq!(header_info(4, &items), "neon");
        assert_eq!(header_info(3, &items), "");
    }
}
