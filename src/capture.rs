//! WASAPI loopback capture of the default Windows output device.
//!
//! A single capture thread owns all COM/WASAPI objects. It opens the default
//! render endpoint in shared mode, records its mix format (any channel count,
//! sample rate, float or PCM integer samples), converts every packet to mono
//! `f32`, and sends it to the UI over a channel.
//!
//! One polling stream is tied to one endpoint. The thread checks the default
//! render endpoint ID every 500 ms and rebuilds the stream when it changes
//! (for example, when headphones are connected). Read errors and missing
//! devices also rebuild the stream with a capped backoff. The UI thread is
//! never blocked by any of this.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{
    AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction, SampleType, StreamMode,
    WaveFormat, initialize_mta,
};

/// Messages from the capture thread to the UI thread.
pub enum CaptureEvent {
    /// A loopback stream is running. Mono audio follows at this sample rate.
    Format {
        device_name: String,
        sample_rate: u32,
        channels: u16,
    },
    /// Mono `f32` samples at the most recent `Format` sample rate.
    Audio(Vec<f32>),
    /// Recoverable problem. The capture thread keeps retrying.
    Status(String),
    /// Unrecoverable startup problem (for example, COM could not start).
    Fatal(String),
}

const POLL_INTERVAL: Duration = Duration::from_millis(8);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const RECONNECT_MIN: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Start the capture thread. The thread stops soon after `stop` becomes `true`.
pub fn spawn(tx: Sender<CaptureEvent>, stop: Arc<AtomicBool>) -> Result<JoinHandle<()>, String> {
    thread::Builder::new()
        .name("wcava-capture".to_string())
        .spawn(move || run(tx, stop))
        .map_err(|err| format!("Could not start the audio capture thread: {err}"))
}

fn run(tx: Sender<CaptureEvent>, stop: Arc<AtomicBool>) {
    if let Err(err) = initialize_mta().ok() {
        let _ = tx.send(CaptureEvent::Fatal(format!(
            "Could not initialize Windows audio (COM): {err}"
        )));
        return;
    }

    let enumerator = match DeviceEnumerator::new() {
        Ok(enumerator) => enumerator,
        Err(err) => {
            let _ = tx.send(CaptureEvent::Fatal(format!(
                "Could not initialize the Windows audio device enumerator: {err}"
            )));
            return;
        }
    };

    let mut backoff = RECONNECT_MIN;

    while !stop.load(Ordering::Relaxed) {
        let (device, device_id, device_name) = match open_default_device(&enumerator) {
            Ok(found) => found,
            Err(message) => {
                if tx
                    .send(CaptureEvent::Status(format!(
                        "{message} Waiting for an output device..."
                    )))
                    .is_err()
                {
                    return;
                }
                if sleep_or_stop(&stop, backoff) {
                    break;
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }
        };

        let mut stream = match ActiveStream::open(&device, &device_name) {
            Ok(stream) => stream,
            Err(message) => {
                if tx
                    .send(CaptureEvent::Status(format!("{message} Retrying...")))
                    .is_err()
                {
                    return;
                }
                if sleep_or_stop(&stop, backoff) {
                    break;
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }
        };

        if tx
            .send(CaptureEvent::Format {
                device_name: device_name.clone(),
                sample_rate: stream.format.sample_rate,
                channels: stream.format.channels as u16,
            })
            .is_err()
        {
            let _ = stream.client.stop_stream();
            return;
        }

        backoff = RECONNECT_MIN;
        let mut last_device_check = Instant::now();
        let mut stream_error: Option<String> = None;
        let mut device_changed = false;

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }

            let mut batch = Vec::new();
            if let Err(err) = stream.read_mono(&mut batch) {
                stream_error = Some(err.to_string());
                break;
            }
            if !batch.is_empty() && tx.send(CaptureEvent::Audio(batch)).is_err() {
                // The UI is gone.
                let _ = stream.client.stop_stream();
                return;
            }

            // Polling the endpoint ID is cheap and avoids depending on callback
            // threads. A read error covers the case where the old endpoint dies
            // before the next 500 ms check.
            if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
                last_device_check = Instant::now();
                match current_device_id(&enumerator) {
                    Ok(Some(current_id))
                        if device_id
                            .as_deref()
                            .is_some_and(|opened_id| opened_id != current_id) =>
                    {
                        device_changed = true;
                        break;
                    }
                    // A transient failure here (for example, in the middle of a
                    // device switch) is ignored. The next check or the stream
                    // read error will trigger a reconnect. If either ID could
                    // not be read, do not guess: a synthetic fallback would
                    // compare unequal forever and reconnect in a loop.
                    _ => {}
                }
            }

            if sleep_or_stop(&stop, POLL_INTERVAL) {
                break;
            }
        }

        let _ = stream.client.stop_stream();
        if stop.load(Ordering::Relaxed) {
            break;
        }

        if device_changed {
            if tx
                .send(CaptureEvent::Status(
                    "Output device changed. Attaching to the new default output...".to_string(),
                ))
                .is_err()
            {
                return;
            }
            if sleep_or_stop(&stop, Duration::from_millis(120)) {
                break;
            }
            backoff = RECONNECT_MIN;
        } else if let Some(err) = stream_error {
            if tx
                .send(CaptureEvent::Status(format!(
                    "Audio capture was interrupted ({err}). Reconnecting..."
                )))
                .is_err()
            {
                return;
            }
            if sleep_or_stop(&stop, backoff) {
                break;
            }
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    }
}

fn open_default_device(
    enumerator: &DeviceEnumerator,
) -> Result<(Device, Option<String>, String), String> {
    let device = enumerator
        .get_default_device(Direction::Render)
        .map_err(|err| format!("No audio output device is available ({err})."))?;
    let name = device
        .get_friendlyname()
        .unwrap_or_else(|_| "Default output device".to_string());
    // A missing ID is kept as `None` rather than replaced with the name. The
    // poll below only acts when both the opened and current IDs are known.
    let id = device.get_id().ok();
    Ok((device, id, name))
}

fn current_device_id(enumerator: &DeviceEnumerator) -> Result<Option<String>, wasapi::WasapiError> {
    let device = enumerator.get_default_device(Direction::Render)?;
    Ok(device.get_id().ok())
}

/// Sleep in small slices so a long reconnect backoff still exits promptly.
/// Returns `true` when `stop` was requested.
fn sleep_or_stop(stop: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep((deadline - now).min(WAIT_SLICE));
    }
}

/// Description of the device's shared-mode mix format, with a converter to mono.
#[derive(Debug, Clone, Copy)]
struct StreamFormat {
    channels: usize,
    sample_rate: u32,
    bits: usize,
    valid_bits: usize,
    is_float: bool,
    block_align: usize,
    bytes_per_sample: usize,
}

impl StreamFormat {
    fn from_waveformat(format: &WaveFormat) -> Result<Self, String> {
        let channels = format.get_nchannels() as usize;
        let sample_rate = format.get_samplespersec();
        let bits = format.get_bitspersample() as usize;
        let valid_raw = format.get_validbitspersample() as usize;
        let block_align = format.get_blockalign() as usize;

        if channels == 0 || sample_rate == 0 || bits == 0 || bits % 8 != 0 {
            return Err(format!("Unsupported shared-mode audio format ({format})."));
        }
        let bytes_per_sample = bits / 8;
        if block_align < channels.saturating_mul(bytes_per_sample) {
            return Err(format!(
                "Unsupported shared-mode audio frame layout ({format})."
            ));
        }
        let valid_bits = if valid_raw == 0 || valid_raw > bits {
            bits
        } else {
            valid_raw
        };

        let is_float = match format.get_subformat() {
            Ok(SampleType::Float) => true,
            Ok(SampleType::Int) => false,
            Err(err) => {
                return Err(format!(
                    "Unsupported shared-mode audio sample type ({format}): {err}."
                ));
            }
        };

        let supported = if is_float {
            bits == 32 || bits == 64
        } else {
            match bits {
                8 => valid_bits == 8,
                16 => true,
                24 => valid_bits == 24,
                32 => true,
                _ => false,
            }
        };
        if !supported {
            return Err(format!(
                "Unsupported shared-mode audio format ({format}). WCAVA supports 32/64-bit float and 8/16/24/32-bit PCM."
            ));
        }

        Ok(Self {
            channels,
            sample_rate,
            bits,
            valid_bits,
            is_float,
            block_align,
            bytes_per_sample,
        })
    }

    fn read_sample(&self, bytes: &[u8]) -> f32 {
        if self.is_float {
            if self.bits == 64 {
                let mut raw = [0_u8; 8];
                raw.copy_from_slice(&bytes[..8]);
                return f64::from_le_bytes(raw) as f32;
            }
            let mut raw = [0_u8; 4];
            raw.copy_from_slice(&bytes[..4]);
            return f32::from_le_bytes(raw);
        }

        match self.bits {
            8 => (bytes[0] as f32 - 128.0) / 128.0,
            16 => {
                let mut raw = [0_u8; 2];
                raw.copy_from_slice(&bytes[..2]);
                i16::from_le_bytes(raw) as f32 / 32_768.0
            }
            24 => {
                // Sign-extend a packed 3-byte little-endian integer by placing
                // it in the top three bytes of an i32 and shifting arithmetically.
                let raw = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
                raw as f32 / 8_388_608.0
            }
            _ => {
                let mut raw = [0_u8; 4];
                raw.copy_from_slice(&bytes[..4]);
                let value = i32::from_le_bytes(raw);
                let shift = self.bits.saturating_sub(self.valid_bits);
                let shifted = value >> shift;
                let scale = (1_u64 << (self.valid_bits - 1)) as f32;
                shifted as f32 / scale
            }
        }
    }

    /// Append one mono sample per frame by averaging all channels.
    fn convert(&self, bytes: &[u8], output: &mut Vec<f32>) {
        let channels = self.channels.max(1);
        for frame in bytes.chunks_exact(self.block_align) {
            let mut sum = 0.0_f32;
            for channel in 0..channels {
                let start = channel * self.bytes_per_sample;
                let end = start + self.bytes_per_sample;
                sum += self.read_sample(&frame[start..end]);
            }
            let monaural = sum / channels as f32;
            output.push(if monaural.is_finite() {
                monaural.clamp(-1.0, 1.0)
            } else {
                0.0
            });
        }
    }
}

struct ActiveStream {
    client: AudioClient,
    capture: AudioCaptureClient,
    format: StreamFormat,
    bytes: Vec<u8>,
}

impl ActiveStream {
    fn open(device: &Device, device_name: &str) -> Result<Self, String> {
        let mut client = device.get_iaudioclient().map_err(|err| {
            format!("Could not open the output device '{device_name}' for loopback: {err}.")
        })?;

        // Use the exact shared-mode mix format. This avoids asking the audio
        // engine for format conversion and works with any channel layout.
        let mix_format = client.get_mixformat().map_err(|err| {
            format!("Could not read the shared-mode format of '{device_name}': {err}.")
        })?;
        let format = StreamFormat::from_waveformat(&mix_format)?;

        let (default_period, _minimum_period) = client.get_device_period().map_err(|err| {
            format!("Could not read timing information for '{device_name}': {err}.")
        })?;
        let buffer_duration_hns = default_period.max(200_000);

        // PollingShared is simple and robust for a visualizer: the UI already
        // ticks at the target FPS, so we poll the loopback buffer every 8 ms.
        // Direction::Render + Direction::Capture selects WASAPI loopback.
        let mode = StreamMode::PollingShared {
            autoconvert: false,
            buffer_duration_hns,
        };
        client
            .initialize_client(&mix_format, Direction::Capture, mode, None)
            .map_err(|err| {
                format!(
                    "Could not start shared-mode loopback on '{device_name}' ({mix_format}): {err}."
                )
            })?;

        let capture = client.get_audiocaptureclient().map_err(|err| {
            format!("Could not open the loopback capture stream on '{device_name}': {err}.")
        })?;
        client.start_stream().map_err(|err| {
            format!("Could not start loopback capture on '{device_name}': {err}.")
        })?;

        Ok(Self {
            client,
            capture,
            format,
            bytes: Vec::new(),
        })
    }

    /// Drain every packet that is ready and append its mono samples to `output`.
    fn read_mono(&mut self, output: &mut Vec<f32>) -> Result<(), wasapi::WasapiError> {
        loop {
            let frames = match self.capture.get_next_packet_size()? {
                Some(frames) if frames > 0 => frames as usize,
                _ => break,
            };
            let needed = frames.saturating_mul(self.format.block_align);
            if needed == 0 {
                break;
            }
            if self.bytes.len() < needed {
                self.bytes.resize(needed, 0);
            }

            // Silent loopback packets arrive as zeros; packets with no audio at
            // all are simply not produced when nothing is playing.
            let (frames_read, _info) = self.capture.read_from_device(&mut self.bytes[..needed])?;
            if frames_read == 0 {
                break;
            }
            let used = frames_read as usize * self.format.block_align;
            self.format.convert(&self.bytes[..used], output);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_mix_format_is_detected() {
        let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
        let parsed = StreamFormat::from_waveformat(&format).expect("float32 stereo is supported");
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.sample_rate, 48_000);
        assert!(parsed.is_float);
        assert_eq!(parsed.block_align, 8);

        let pcm = WaveFormat::new(24, 24, SampleType::Int, 44_100, 2, None);
        let parsed = StreamFormat::from_waveformat(&pcm).expect("PCM24 stereo is supported");
        assert!(!parsed.is_float);
        assert_eq!(parsed.bytes_per_sample, 3);

        let unusual = WaveFormat::new(32, 32, SampleType::Float, 48_000, 6, None);
        let parsed = StreamFormat::from_waveformat(&unusual).expect("multichannel is supported");
        assert_eq!(parsed.channels, 6);
    }

    #[test]
    fn float32_stereo_is_averaged_to_mono() {
        let format = StreamFormat {
            channels: 2,
            sample_rate: 48_000,
            bits: 32,
            valid_bits: 32,
            is_float: true,
            block_align: 8,
            bytes_per_sample: 4,
        };
        let mut bytes = Vec::new();
        for (left, right) in [(0.5_f32, -0.5_f32), (1.0, 0.0), (0.25, 0.75)] {
            bytes.extend_from_slice(&left.to_le_bytes());
            bytes.extend_from_slice(&right.to_le_bytes());
        }
        let mut mono = Vec::new();
        format.convert(&bytes, &mut mono);
        assert_eq!(mono.len(), 3);
        assert!(mono[0].abs() < 1.0e-6);
        assert!((mono[1] - 0.5).abs() < 1.0e-6);
        assert!((mono[2] - 0.5).abs() < 1.0e-6);
    }

    #[test]
    fn integer_pcm_formats_are_converted() {
        let format = StreamFormat {
            channels: 1,
            sample_rate: 48_000,
            bits: 16,
            valid_bits: 16,
            is_float: false,
            block_align: 2,
            bytes_per_sample: 2,
        };
        let mut bytes = Vec::new();
        for sample in [0_i16, i16::MAX, i16::MIN] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let mut mono = Vec::new();
        format.convert(&bytes, &mut mono);
        assert_eq!(mono.len(), 3);
        assert!(mono[0].abs() < 1.0e-6);
        assert!((mono[1] - 0.99997).abs() < 0.001);
        assert!((mono[2] + 1.0).abs() < 1.0e-6);

        let format24 = StreamFormat {
            channels: 1,
            sample_rate: 48_000,
            bits: 24,
            valid_bits: 24,
            is_float: false,
            block_align: 3,
            bytes_per_sample: 3,
        };
        let mut mono24 = Vec::new();
        // +0.5 and -0.5 in packed 24-bit little-endian.
        format24.convert(&[0x00, 0x00, 0x40, 0x00, 0x00, 0xC0], &mut mono24);
        assert_eq!(mono24.len(), 2);
        assert!((mono24[0] - 0.5).abs() < 1.0e-6);
        assert!((mono24[1] + 0.5).abs() < 1.0e-6);

        let format32 = StreamFormat {
            channels: 1,
            sample_rate: 48_000,
            bits: 32,
            valid_bits: 24,
            is_float: false,
            block_align: 4,
            bytes_per_sample: 4,
        };
        let mut mono32 = Vec::new();
        // 0.5 in a 24-valid-bit sample stored in 32 bits (left aligned).
        format32.convert(&[0x00, 0x00, 0x00, 0x40], &mut mono32);
        assert_eq!(mono32.len(), 1);
        assert!((mono32[0] - 0.5).abs() < 1.0e-6);
    }
}
