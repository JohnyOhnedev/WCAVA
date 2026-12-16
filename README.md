# WCAVA

WCAVA is a cava-style audio spectrum visualizer for the Windows terminal. It captures whatever is playing on the default output device with WASAPI loopback and draws smooth, colorful bars in truecolor. It works with no setup: no Stereo Mix, no virtual audio cable, and no config file.

Run `wcava.exe` in a terminal, play some audio, and press `q` to quit.

## Install

Download `wcava-x86_64-pc-windows-msvc.zip` from the [latest release](https://github.com/JohnyOhnedev/WCAVA/releases/latest), extract `wcava.exe`, and run it in Windows Terminal.

Winget:

```powershell
winget install JohnyOhnedev.WCAVA
```

The winget manifest is pending review in [microsoft/winget-pkgs PR #507926](https://github.com/microsoft/winget-pkgs/pull/507926). If the package is not available yet, use the release zip above.

## Requirements

- **Windows:** Windows 10 version 1607 or later (64-bit), or Windows 11. This is the minimum target. Development and runtime checks used Windows 11.
- **Terminal:** Windows Terminal is recommended. A current Windows console also works because WCAVA enables virtual terminal processing itself. Output must go to a real Windows console; redirected output or a terminal without a console gives a clear error.
- **Privileges:** None. Administrator rights are not needed.
- **Build only:** Rust 1.85 or newer. The default MSVC toolchain needs Visual Studio Build Tools with "Desktop development with C++". A GNU toolchain needs `dlltool.exe` from mingw-w64 binutils on `PATH`.

## Build

```powershell
cargo build --release
.\target\release\wcava.exe
```

The result is one self-contained `wcava.exe` that imports only standard Windows system DLLs.

## Usage

```text
wcava.exe [--fps <FPS>] [--bars <COUNT>] [--theme <NAME>] [--config <PATH>]
```

| Flag | Meaning |
| --- | --- |
| `--fps <FPS>` | Target refresh rate, 10-144. Default: 60. |
| `--bars <COUNT>` | Maximum bar count. Omit it to fit the terminal width automatically. |
| `--theme <NAME>` | `neon`, `aurora`, `sunset`, `fire`, `ice`, or `custom` when a custom gradient is configured. |
| `--config <PATH>` | Use this TOML file instead of `%APPDATA%\winviz\config.toml`. |

CLI flags override values from the config file. Run `wcava.exe --help` for the same summary.

### Controls

| Key | Action |
| --- | --- |
| `q` or `Ctrl+C` | Quit and restore the terminal. |
| `Up` / `Down` | Change sensitivity by 0.05 (range 0.40-2.00). Higher values show more quiet detail. |
| `Left` / `Right` | Cycle color themes. |
| `Space` | Pause or resume. While paused, the bars freeze and incoming audio is discarded. |
| `b` | Cycle bar layout: the configured layout first, then 1-cell bars with 1-cell gaps, 2-cell bars with 1-cell gaps, and solid 1-cell bars with no gap. |

The top row shows the theme, sensitivity, actual bar count, layout, and capture state (`LIVE 48 kHz`, `PAUSED`, `RECONNECTING`, `STOPPED`, or `STARTING`). The bottom row shows the controls, or a capture message when something needs attention. In a narrow window, header items that do not fit are dropped whole and long footer text is shortened with `…`. When the terminal has fewer than 6 rows or fewer than 36 columns, both chrome rows are hidden and the bars use the full height.

## Configuration

The optional config file is `%APPDATA%\winviz\config.toml`. Without it, WCAVA uses the defaults below. An example is in [`config.example.toml`](config.example.toml).

```toml
# All keys are optional. Missing keys use these defaults.
# bars = 96                  # omitted = fit the terminal width automatically
fps = 60
theme = "neon"               # neon, aurora, sunset, fire, ice, custom
# gradient = ["#00E5FF", "#7A5CFF", "#FF2BD6"]   # adds the "custom" theme
sensitivity = 1.0            # 0.40-2.00
gravity = 1.4                # 0.05-20.0 full bar heights per second
freq_min = 50.0              # Hz, at least 20
freq_max = 16000.0           # Hz, greater than freq_min, at most 24000
bar_width = 1                # 1-4 cells per bar
bar_gap = 1                  # 0-4 cells between bars
```

| Key | Default | Notes |
| --- | --- | --- |
| `bars` | auto | Maximum bars, 1-1024. WCAVA always uses fewer bars if the terminal is too narrow. Omit it for automatic width fitting. |
| `fps` | `60` | Display refresh rate, 10-144. |
| `theme` | `"neon"` | Theme name, case-insensitive. `Left`/`Right` cycle the built-in themes and then `custom` if a gradient is set. |
| `gradient` | none | 1-8 colors in `#RRGGBB` form, ordered from the bottom to the top of the bars. Setting it adds a `custom` theme. |
| `sensitivity` | `1.0` | 0.40-2.00. It scales the shown dB range, so higher values make quieter bands taller. `Up`/`Down` change it at runtime. |
| `gravity` | `1.4` | 0.05-20.0. Bar fall speed in full bar heights per second. |
| `freq_min` / `freq_max` | `50.0` / `16000.0` | Displayed range in Hz. `freq_max` must be above `freq_min`. The top is lowered automatically near the device's Nyquist frequency. |
| `bar_width` / `bar_gap` | `1` / `1` | Cells per bar (1-4) and cells between bars (0-4). |

Built-in palettes, from bottom to top: `neon` is cyan → violet → magenta, `aurora` is green → cyan → blue → violet, `sunset` is yellow → orange → pink → violet, `fire` is pale yellow → amber → orange → red, and `ice` is white → cyan → blue → violet.

Invalid values, bad colors, unknown keys, and unknown theme names stop startup with a clear message before the UI opens.

## How it works

WCAVA uses one worker thread for audio capture and the main thread for input, DSP, and rendering. The two sides communicate through an `mpsc` channel, so a slow redraw never blocks WASAPI.

- **`src/capture.rs`** opens the default render endpoint in shared-mode WASAPI loopback and reads its mix format instead of assuming a format. It converts 32/64-bit float or 8/16/24/32-bit PCM at any channel count and sample rate to mono `f32`. It checks the default output device ID every 500 ms and rebuilds the stream when the default changes, for example when headphones are plugged in. A lost stream or missing device is retried with a 250 ms to 2 s backoff. The UI shows `RECONNECTING` and keeps running. If the capture thread itself exits, the header switches to `STOPPED`.
- **`src/dsp.rs`** keeps the most recent 4096 mono samples in a ring buffer. Each frame removes DC, applies a Hann window, and runs a 4096-point FFT with `rustfft`. Bins are grouped into log-spaced bands from `freq_min` to `freq_max`. Band magnitudes become dB values, are mapped against an automatically tracked peak (fast follow for louder audio, slow release, and a silence gate), blurred lightly with neighbors, and then smoothed with a fast attack and a gravity fall-off. The dB mapping and automatic gain let quiet and loud music both fill the display.
- **`src/render.rs`** owns the terminal session: virtual terminal processing, raw mode, alternate screen, hidden cursor, and cleanup. It enables virtual terminal processing through the Win32 console API for legacy consoles. It builds each whole frame in one buffer and writes it with one `write_all` and one flush. Bars use the Unicode blocks `▁▂▃▄▅▆▇█` for eighth-cell resolution and a vertical truecolor gradient. A resize clears and redraws the screen; the bar count adapts to the width.
- **`src/config.rs`** parses CLI flags, loads the optional TOML file, merges values (CLI wins), validates ranges and themes, and defines the built-in and custom gradients.
- **`src/main.rs`** runs the event loop, handles keys and resizes, drains capture messages, and drives the DSP at the target FPS. If no audio packet arrives for 150 ms, it pushes zeros into the ring at the real-time rate so the bars decay during system silence instead of freezing on the last sound.

The terminal is restored on normal exit, on `q` / `Ctrl+C`, and when the main thread panics. A RAII guard handles normal returns and unwinding, the original console mode (including whether VT processing was already enabled) is put back, and a panic hook restores the terminal before a main-thread panic message is printed. A panic on the capture thread leaves the UI running; the header shows `STOPPED` and the footer reports the dropped stream. The release profile keeps unwinding enabled for this reason.

## Capture and format notes

- WCAVA records the **default render device**. If no default output exists, the footer shows a warning and the app retries until one appears.
- It uses shared-mode loopback with the device's mix format, so other apps can keep playing normally.
- Supported mix formats: 32-bit or 64-bit IEEE float, and 8, 16, 24, or 32-bit PCM. Unusual layouts with extra frame padding are fine; the extra bytes are skipped.
- WASAPI loopback often sends no packets at all during digital silence. The 150 ms timer in `src/main.rs` covers that case. When packets of zeros do arrive, they also decay the bars.
- Changing the default output while WCAVA runs triggers a reattach to the new default device. The sample rate, channel count, and format are read again, and buffered audio from the previous device is discarded.
- **Threads and exit:** `q` or `Ctrl+C` stops the capture thread and joins it before the alternate screen is left. A main-thread panic restores the terminal first; a capture-thread panic shows `STOPPED` and an error notice, and does not tear down the UI.

## Troubleshooting

| Symptom | What to do |
| --- | --- |
| `WCAVA must run in an interactive Windows console; could not read the console mode` | Run `wcava.exe` directly in Windows Terminal, PowerShell, or Command Prompt. Do not redirect its output or launch it from a terminal that gives Windows programs no console. |
| Footer says `No audio output device is available` and the header says `RECONNECTING` | Windows has no active default playback device. Connect or enable one in Sound settings. WCAVA retries automatically. |
| Header says `RECONNECTING` after unplugging headphones or changing output | Wait a moment. WCAVA reattaches as soon as the new default output is ready. |
| Bars are empty or low | Start audio playback. Use `Up` to raise sensitivity. Check that the audio is going to the default output device. Digital silence is gated on purpose. |
| Footer reports an unsupported shared-mode format | The device uses a format outside the supported list. Set the device to 16/24-bit PCM or 32-bit float in Windows Sound settings. |
| Config error before the UI opens | Read the printed message. It names the file, value, or key that needs fixing. Run without a config file to use defaults. |
| Colors or blocks look wrong | Use Windows Terminal or a recent console with truecolor and Unicode block support. |

## Stretch goals and packaging

These items from the original brief are not implemented: per-app capture (process loopback), now-playing media title, and mirrored/waveform display modes. WCAVA is published as a GitHub release, and the first winget manifest is pending review. Scoop is not set up yet; the notes below describe how to add it.

### Scoop

1. Publish a GitHub release with a zip that contains `wcava.exe`, for example `wcava-x86_64-pc-windows-msvc.zip`.
2. Put a manifest in your Scoop bucket repository as `bucket/wcava.json`:

   ```json
   {
     "version": "0.1.2",
     "description": "Windows system-audio terminal spectrum visualizer",
     "homepage": "https://github.com/JohnyOhnedev/WCAVA",
     "license": "MIT",
     "architecture": {
       "64bit": {
         "url": "https://github.com/JohnyOhnedev/WCAVA/releases/download/v0.1.2/wcava-x86_64-pc-windows-msvc.zip",
         "hash": "<sha256-of-the-zip>"
       }
     },
     "bin": "wcava.exe",
     "checkver": "github",
     "autoupdate": {
       "architecture": {
         "64bit": {
           "url": "https://github.com/JohnyOhnedev/WCAVA/releases/download/v$version/wcava-x86_64-pc-windows-msvc.zip"
         }
       }
     }
   }
   ```

3. Replace the hash. In PowerShell, run `Get-FileHash .\wcava-x86_64-pc-windows-msvc.zip -Algorithm SHA256`.
4. In Scoop, run `scoop bucket add wcava <your-bucket-repository-url>` and then `scoop install wcava`.

### winget

The package identifier is `JohnyOhnedev.WCAVA`. After the first manifest is accepted, install it with `winget install JohnyOhnedev.WCAVA`.

For future releases:

1. Publish a GitHub release with `wcava-x86_64-pc-windows-msvc.zip`.
2. Install or update the manifest tool with `winget install Microsoft.WingetCreate`.
3. Run `wingetcreate update JohnyOhnedev.WCAVA --version <version> --urls <zip-url>` and submit the generated update.

## Project layout

```text
Cargo.toml              pinned dependencies and release profile
Cargo.lock              exact locked dependency versions
config.example.toml     optional example configuration
src/main.rs             CLI entry, input handling, event loop, capture-to-DSP timer
src/capture.rs          WASAPI loopback thread, format conversion, reconnect logic
src/dsp.rs              ring buffer, FFT, log bands, automatic gain, smoothing
src/render.rs           terminal guard, truecolor frame buffer, bar drawing
src/config.rs           CLI, TOML loading, validation, gradients and themes
```

## License

MIT. See [LICENSE](LICENSE).
