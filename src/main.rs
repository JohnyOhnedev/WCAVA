//! WCAVA: a Windows system-audio terminal spectrum visualizer.
//!
//! Threads:
//! * `capture.rs` owns WASAPI loopback and sends `CaptureEvent`s through a channel.
//! * The main thread drains those events, runs the DSP at the display rate, and
//!   renders one buffered frame. Input polling and rendering never block capture.

#[cfg(not(windows))]
compile_error!("WCAVA captures Windows system audio with WASAPI and builds on Windows only.");

mod capture;
mod config;
mod dsp;
mod render;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use capture::CaptureEvent;
use config::{Cli, Config, Theme};
use dsp::Dsp;
use render::{
    FrameParams, LinkState, Notice, NoticeStyle, Renderer, TerminalGuard, fit_bar_count,
    format_khz, terminal_size,
};

const SENSITIVITY_STEP: f32 = 0.05;
const SILENCE_GRACE: Duration = Duration::from_millis(150);
const INFO_NOTICE_LIFETIME: Duration = Duration::from_millis(2500);
const DEFAULT_CAPTURE_RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    None,
    Quit,
    TogglePause,
}

struct UiState {
    paused: bool,
    sensitivity: f32,
    theme_idx: usize,
    layouts: Vec<(usize, usize)>,
    layout_idx: usize,
    /// Keys whose press has been handled but whose release has not arrived.
    /// crossterm's Windows backend reports auto-repeat as another press, so
    /// this is what stops held one-shot keys from acting repeatedly.
    keys_down: HashSet<KeyCode>,
}

impl UiState {
    fn new(config: &Config, theme_idx: usize) -> Self {
        // The configured layout comes first. `b` cycles through the other
        // presets: slim bars, wide bars, then solid bars with no gap.
        let mut layouts = Vec::new();
        for option in [(config.bar_width, config.bar_gap), (1, 1), (2, 1), (1, 0)] {
            if !layouts.contains(&option) {
                layouts.push(option);
            }
        }
        Self {
            paused: false,
            sensitivity: config.sensitivity,
            theme_idx,
            layouts,
            layout_idx: 0,
            keys_down: HashSet::new(),
        }
    }

    fn layout(&self) -> (usize, usize) {
        self.layouts.get(self.layout_idx).copied().unwrap_or((1, 1))
    }
}

struct NoticeState {
    style: NoticeStyle,
    text: String,
    expires_at: Option<Instant>,
}

fn step_sensitivity(current: f32, delta: f32) -> f32 {
    ((current + delta).clamp(config::SENSITIVITY_MIN, config::SENSITIVITY_MAX) * 100.0).round()
        / 100.0
}

fn key_guard(code: KeyCode) -> KeyCode {
    // Letter case can differ between a press and its release (for example when
    // Shift is let go first), so track letters in lowercase.
    match code {
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    }
}

fn handle_key(key: KeyEvent, ui: &mut UiState, theme_count: usize) -> KeyAction {
    // Releases only clear the pressed state. Holding an arrow key sends
    // repeated presses (useful for fast adjustments), and holding Space or `b`
    // does too; the set of keys currently down makes those one-shot actions
    // fire once per physical press. crossterm's Windows backend never emits
    // `Repeat`, so the set is the actual guard there.
    if key.kind == KeyEventKind::Release {
        ui.keys_down.remove(&key_guard(key.code));
        return KeyAction::None;
    }
    let repeat = key.kind == KeyEventKind::Repeat;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Char('c') | KeyCode::Char('C') if ctrl => KeyAction::Quit,
        KeyCode::Char('q') | KeyCode::Char('Q') if !ctrl => KeyAction::Quit,
        KeyCode::Up => {
            ui.sensitivity = step_sensitivity(ui.sensitivity, SENSITIVITY_STEP);
            KeyAction::None
        }
        KeyCode::Down => {
            ui.sensitivity = step_sensitivity(ui.sensitivity, -SENSITIVITY_STEP);
            KeyAction::None
        }
        KeyCode::Left if theme_count > 0 => {
            ui.theme_idx = (ui.theme_idx + theme_count - 1) % theme_count;
            KeyAction::None
        }
        KeyCode::Right if theme_count > 0 => {
            ui.theme_idx = (ui.theme_idx + 1) % theme_count;
            KeyAction::None
        }
        KeyCode::Char(' ') if !ctrl => {
            if repeat || !ui.keys_down.insert(key_guard(key.code)) {
                return KeyAction::None;
            }
            ui.paused = !ui.paused;
            KeyAction::TogglePause
        }
        KeyCode::Char('b') | KeyCode::Char('B') if !ctrl => {
            if repeat || !ui.keys_down.insert(key_guard(key.code)) {
                return KeyAction::None;
            }
            if !ui.layouts.is_empty() {
                ui.layout_idx = (ui.layout_idx + 1) % ui.layouts.len();
            }
            KeyAction::None
        }
        _ => KeyAction::None,
    }
}

fn handle_event(event: Event, ui: &mut UiState, theme_count: usize) -> KeyAction {
    match event {
        Event::Key(key) => handle_key(key, ui, theme_count),
        // A key released while the window was unfocused never reaches us.
        // Clear the pressed set so the next press is not mistaken for a repeat.
        Event::FocusLost => {
            ui.keys_down.clear();
            KeyAction::None
        }
        // The next frame queries the terminal size directly, so resize events
        // need no extra state. Other events (focus, mouse) are ignored.
        _ => KeyAction::None,
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let config = config::load(&cli)?;

    // Install the panic hook before entering raw mode or the alternate screen.
    render::install_panic_hook();

    // Declared before the renderer/capture setup so every later early return
    // drops this guard and restores the terminal.
    let _terminal = TerminalGuard::enter()?;
    let mut renderer = Renderer::new();

    let themes = config.themes();
    let theme_idx = config.theme_index(&themes);

    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let capture_handle = capture::spawn(tx, Arc::clone(&stop))?;

    let result = event_loop(&config, &themes, theme_idx, &rx, &mut renderer);

    // Ask capture to stop and wait for it so COM/WASAPI objects are released
    // before the alternate screen is left. The join is bounded by the capture
    // thread's small sleep slices.
    stop.store(true, Ordering::SeqCst);
    let _ = capture_handle.join();

    result
}

fn event_loop(
    config: &Config,
    themes: &[Theme],
    initial_theme: usize,
    rx: &Receiver<CaptureEvent>,
    renderer: &mut Renderer,
) -> Result<(), String> {
    let mut ui = UiState::new(config, initial_theme);

    // Start with the usual 48 kHz rate. The first `Format` event replaces it
    // with the device's real sample rate before any audio is processed.
    let mut dsp = Dsp::new(
        DEFAULT_CAPTURE_RATE,
        1,
        config.freq_min,
        config.freq_max,
        config.gravity,
    );

    let frame_interval = Duration::from_secs_f64(1.0 / config.fps as f64);
    let mut next_frame = Instant::now() + frame_interval;
    let mut last_frame = Instant::now();
    let mut last_audio = Instant::now();

    let mut link = LinkState::Starting;
    let mut notice: Option<NoticeState> = None;
    let mut capture_connected = true;

    'frames: loop {
        // Wait for the next frame tick, but wake at least every 50 ms and
        // immediately on keyboard input so quitting and controls feel instant.
        loop {
            let now = Instant::now();
            if now >= next_frame {
                break;
            }
            let wait = (next_frame - now).min(Duration::from_millis(50));
            let ready =
                event::poll(wait).map_err(|err| format!("Could not poll terminal input: {err}"))?;
            if ready {
                let event =
                    event::read().map_err(|err| format!("Could not read terminal input: {err}"))?;
                match handle_event(event, &mut ui, themes.len()) {
                    KeyAction::Quit => break 'frames,
                    KeyAction::TogglePause => {
                        // Never mix pre-pause audio into the first frame after
                        // resume. The frozen bars stay visible while paused.
                        dsp.clear_ring();
                        last_audio = Instant::now();
                    }
                    KeyAction::None => {}
                }
            }
        }

        // Drain input that arrived together with the frame tick.
        loop {
            let ready = event::poll(Duration::ZERO)
                .map_err(|err| format!("Could not poll terminal input: {err}"))?;
            if !ready {
                break;
            }
            let event =
                event::read().map_err(|err| format!("Could not read terminal input: {err}"))?;
            match handle_event(event, &mut ui, themes.len()) {
                KeyAction::Quit => break 'frames,
                KeyAction::TogglePause => {
                    dsp.clear_ring();
                    last_audio = Instant::now();
                }
                KeyAction::None => {}
            }
        }

        let now = Instant::now();
        let dt = now
            .duration_since(last_frame)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        last_frame = now;

        // Fixed-rate pacing. If the loop fell far behind, skip the missed ticks
        // instead of rendering a burst of catch-up frames.
        next_frame += frame_interval;
        if next_frame <= now {
            next_frame = now + frame_interval;
        }

        // Drain capture messages without ever blocking the render loop.
        if capture_connected {
            loop {
                match rx.try_recv() {
                    Ok(CaptureEvent::Format {
                        device_name,
                        sample_rate,
                        channels,
                    }) => {
                        dsp.set_sample_rate(sample_rate);
                        // A new stream may reuse the previous sample rate (for
                        // example, two 48 kHz output devices), so clear the ring
                        // explicitly instead of relying on set_sample_rate.
                        dsp.clear_ring();
                        link = LinkState::Live { sample_rate };
                        last_audio = Instant::now();
                        notice = Some(NoticeState {
                            style: NoticeStyle::Info,
                            text: format!(
                                "{device_name} · {} · {channels} ch",
                                format_khz(sample_rate)
                            ),
                            expires_at: Some(Instant::now() + INFO_NOTICE_LIFETIME),
                        });
                    }
                    Ok(CaptureEvent::Audio(samples)) => {
                        if !ui.paused {
                            dsp.push_samples(&samples);
                            last_audio = Instant::now();
                        }
                    }
                    Ok(CaptureEvent::Status(message)) => {
                        link = LinkState::Reconnecting;
                        notice = Some(NoticeState {
                            style: NoticeStyle::Warning,
                            text: message,
                            expires_at: None,
                        });
                    }
                    Ok(CaptureEvent::Fatal(message)) => return Err(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        capture_connected = false;
                        link = LinkState::Stopped;
                        notice = Some(NoticeState {
                            style: NoticeStyle::Error,
                            text: "Audio capture stopped unexpectedly. Press q to quit."
                                .to_string(),
                            expires_at: None,
                        });
                        break;
                    }
                }
            }
        }

        // Expire short-lived info notices; warnings and errors stay until fixed.
        if notice
            .as_ref()
            .is_some_and(|item| item.expires_at.is_some_and(|time| now >= time))
        {
            notice = None;
        }

        // Size is the single source of truth for both the DSP and the renderer,
        // so a live resize changes the bar count on the very next frame.
        let size = terminal_size();
        let cols = size.0 as usize;
        let (bar_width, bar_gap) = ui.layout();
        let fit = fit_bar_count(cols, bar_width, bar_gap, config.bars);
        let bar_count = fit.max(1);
        if dsp.bar_count() != bar_count {
            dsp.set_bar_count(bar_count);
        }

        if !ui.paused {
            // WASAPI loopback produces no packets while the system is silent.
            // After a short grace period, push zeros at the real-time rate so
            // the FFT ring empties and the bars fall under gravity instead of
            // freezing on the last sound.
            if last_audio.elapsed() >= SILENCE_GRACE {
                let zero_samples =
                    ((dsp.sample_rate() as f32 * dt).round() as usize).clamp(1, 16_384);
                dsp.push_silence(zero_samples);
            }
            dsp.process_frame(dt, ui.sensitivity);
        }

        let theme = themes
            .get(ui.theme_idx)
            .ok_or_else(|| format!("Color theme index {} is out of range.", ui.theme_idx))?;
        let notice_view = notice.as_ref().map(|item| Notice {
            style: item.style,
            text: item.text.as_str(),
        });
        let params = FrameParams {
            bars: dsp.bars(),
            theme,
            sensitivity: ui.sensitivity,
            bar_width,
            bar_gap,
            paused: ui.paused,
            link,
            notice: notice_view,
        };
        renderer.draw(size, &params)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ui() -> UiState {
        UiState {
            paused: false,
            sensitivity: 1.0,
            theme_idx: 0,
            layouts: vec![(1, 1), (2, 1), (1, 0)],
            layout_idx: 0,
            keys_down: HashSet::new(),
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    #[test]
    fn held_space_toggles_once_until_release() {
        let mut ui = test_ui();
        let space = KeyCode::Char(' ');

        // An auto-repeat arrives as another press with no release in between.
        assert_eq!(handle_key(press(space), &mut ui, 0), KeyAction::TogglePause);
        assert_eq!(handle_key(press(space), &mut ui, 0), KeyAction::None);
        assert!(ui.paused);

        handle_key(release(space), &mut ui, 0);
        assert_eq!(handle_key(press(space), &mut ui, 0), KeyAction::TogglePause);
        assert!(!ui.paused);
    }

    #[test]
    fn held_b_cycles_layout_once_until_release() {
        let mut ui = test_ui();
        let b = KeyCode::Char('b');

        handle_key(press(b), &mut ui, 0);
        handle_key(press(b), &mut ui, 0);
        assert_eq!(ui.layout_idx, 1);

        handle_key(release(b), &mut ui, 0);
        handle_key(press(b), &mut ui, 0);
        assert_eq!(ui.layout_idx, 2);
    }

    #[test]
    fn shifted_letter_release_clears_the_guard() {
        let mut ui = test_ui();

        handle_key(press(KeyCode::Char('B')), &mut ui, 0);
        assert_eq!(ui.layout_idx, 1);
        // Shift may be released before the letter, changing the reported case.
        handle_key(release(KeyCode::Char('b')), &mut ui, 0);
        handle_key(press(KeyCode::Char('b')), &mut ui, 0);
        assert_eq!(ui.layout_idx, 2);
    }

    #[test]
    fn held_arrow_still_repeats() {
        let mut ui = test_ui();

        for _ in 0..3 {
            handle_key(press(KeyCode::Up), &mut ui, 0);
        }
        assert!((ui.sensitivity - 1.15).abs() < f32::EPSILON);
    }

    #[test]
    fn focus_loss_clears_the_pressed_set() {
        let mut ui = test_ui();
        handle_key(press(KeyCode::Char(' ')), &mut ui, 0);
        assert_eq!(handle_event(Event::FocusLost, &mut ui, 0), KeyAction::None);
        assert!(ui.keys_down.is_empty());
        // The next press works even though its release was never delivered.
        assert_eq!(
            handle_key(press(KeyCode::Char(' ')), &mut ui, 0),
            KeyAction::TogglePause
        );
    }
}
