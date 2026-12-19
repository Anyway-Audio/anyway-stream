// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-wincapture`: WASAPI gate tool for the Anyway Card on Windows, in
//! three modes:
//!
//! - `tone` (stage 1): opens the capture endpoint in shared mode, reads it
//!   for the given time, and reports the 1 kHz tone's frequency (left
//!   channel) and the stream's rate, both against QPC, and every
//!   discontinuity, including any splice of the frame ramp on the right
//!   channel (see `analysis.rs` for the method);
//! - `roundtrip` (stage 2): plays a pattern to the render endpoint and
//!   checks, frame by frame, that it comes back exactly on the capture
//!   endpoint, at one constant round trip (`pattern.rs`), with a test owner
//!   (`anyway-card-win loop`) looping the card's rings;
//! - `rate` (stage 2): the capture position against QPC
//!   (`IAudioCaptureClient::GetBuffer`'s position and QPC time), as a rate
//!   in ppm per window, for the steering gate;
//! - `play`: plays the round trip's pattern to the render endpoint only,
//!   for `--seconds`, as an application playing into the card would (for
//!   `anyway card` sending the card's outputs);
//! - `check-wav`: checks a recording of that pattern (`anyway receive
//!   --wav`) frame by frame as `roundtrip` checks the capture: every frame
//!   exact, at one constant offset (`pattern.rs`). Runs on any system.
//!
//! The capture and render threads run at MMCSS "Pro Audio" priority and do
//! no I/O: what they report is queued to a logger thread (`rtlog.rs`).
//!
//! Exit status 0 = pass, 1 = fail, 2 = could not measure.

// Off Windows only the analysis and its tests are used.
#![cfg_attr(not(windows), allow(dead_code))]

#[macro_use]
mod rtlog;
mod analysis;
mod jumps;
mod pattern;
mod rate;
mod speakers;
mod wav;

use clap::Parser;

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Tone,
    Roundtrip,
    Rate,
    Play,
    CheckWav,
}

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// What to measure.
    #[arg(long, value_enum, default_value_t = Mode::Tone)]
    mode: Mode,
    /// roundtrip: render endpoint whose friendly name contains this text.
    #[arg(long, default_value = "Anyway Card")]
    render_device: String,
    /// rate: seconds per rate window.
    #[arg(long, default_value_t = 10.0)]
    window: f64,
    /// rate: also write every packet's QPC time (100 ns) and position here.
    #[arg(long)]
    csv: Option<std::path::PathBuf>,
    /// Open both endpoints in exclusive mode at float32 with this many
    /// channels, with the card's channel mask for that count (KSAUDIO_SPEAKER_*
    /// at 2, 4, 6 and 8, none otherwise), instead of shared mode at the mix
    /// format: for channel counts the shared-mode engine has not taken up.
    #[arg(long)]
    exclusive: Option<u16>,
    /// --exclusive: the buffer to ask for, in ms.
    #[arg(long, default_value_t = 100)]
    exclusive_buffer_ms: u32,
    /// Seconds to run (the gates are 600).
    #[arg(long, default_value_t = 600)]
    seconds: u64,
    /// Capture endpoint whose friendly name contains this text.
    #[arg(long, default_value = "Anyway Card")]
    device: String,
    /// The tone the card sends, in Hz.
    #[arg(long, default_value_t = 1000.0)]
    tone_hz: f64,
    /// Pass if the tone is within this many ppm of nominal (gate: 0.01 % = 100 ppm).
    #[arg(long, default_value_t = 100.0)]
    max_ppm: f64,
    /// A sample breaks the sine when its residual exceeds this fraction of the peak.
    #[arg(long, default_value_t = 1e-3)]
    tolerance: f64,
    /// A ramp step (right channel) is wrong when off by more than this
    /// (full scale; default 4 LSB of 24 bits).
    #[arg(long, default_value_t = analysis::Settings::DEFAULT_RAMP_TOLERANCE)]
    ramp_tolerance: f64,
    /// Skip at most this many milliseconds of leading all-zero frames.
    #[arg(long, default_value_t = 500)]
    max_leading_silence_ms: u64,
    /// List the active capture endpoints and exit.
    #[arg(long)]
    list: bool,
    /// Write this channel count (float32, 48 kHz, the card's channel mask
    /// for that count, as --exclusive) as the shared-mode device format
    /// (PKEY_AudioEngine_DeviceFormat) of every active render and capture
    /// endpoint named like --device, and exit. Needs an administrator
    /// (IMMDevice::OpenPropertyStore, STGM_READWRITE).
    #[arg(long)]
    set_device_format: Option<u16>,
    /// Write the output to this file (ordinary cached writes) instead of
    /// stdout. Errors still go to stderr.
    #[arg(long)]
    log: Option<std::path::PathBuf>,
    /// check-wav: the recording to check (24-bit PCM or 32-bit float).
    #[arg(long)]
    wav: Option<std::path::PathBuf>,
}

fn main() {
    let args = Args::parse();
    std::process::exit(run(&args));
}

#[cfg(not(windows))]
fn run(args: &Args) -> i32 {
    if args.mode == Mode::CheckWav {
        return check_wav(args);
    }
    eprintln!("anyway-wincapture: WASAPI capture needs Windows");
    2
}

#[cfg(windows)]
fn run(args: &Args) -> i32 {
    if let Some(path) = &args.log {
        if let Err(e) = rtlog::set_log_file(path) {
            eprintln!("anyway-wincapture: --log {e}");
            return 2;
        }
    }
    if args.mode == Mode::CheckWav {
        return check_wav(args);
    }
    match wasapi::run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("anyway-wincapture: {e}");
            2
        }
    }
}

/// Where a recording's first frame is put for the check: one wrap of the
/// pattern's frame number in, less one. The check finds the pattern frame
/// at or before the position it is at, within one wrap (a capture starts
/// after the render), and a recording starts with whatever frame the
/// player had reached, so its frames are taken to be this much later than
/// their index in the file: right for a player that started up to
/// 2^23 - 1 frames (174 s) before the recording did.
const RECORDING_BASE: u64 = pattern::WRAP - 1;

/// The pattern's check over every frame of a recording, at positions
/// [`RECORDING_BASE`] plus the frame's index in the file.
fn check_recording(recording: &wav::Wav) -> pattern::Check {
    let mut check = pattern::Check::new();
    for (index, frame) in recording
        .samples
        .chunks_exact(recording.channels)
        .enumerate()
    {
        check.frame(RECORDING_BASE + index as u64, frame);
    }
    check.finish();
    check
}

/// The least share of a recording's frames that must be checked for a
/// pass: the rest is the silence before the pattern came and the
/// [`pattern::SETTLE_FRAMES`] it takes to find it. A recording that is
/// mostly silence, then a few seconds of pattern, does not pass.
const LEAST_CHECKED_SHARE: f64 = 0.99;

/// Whether a check passes: every frame after the pattern was found exact
/// at one offset, no zero run, and at least [`LEAST_CHECKED_SHARE`] of the
/// frames checked. Then whether it was exact (all but the share).
fn verdict(check: &pattern::Check) -> (bool, bool) {
    let exact = check.round_trip.is_some()
        && check.wrong == 0
        && check.round_trip_change_count == 0
        && check.checked > 0;
    let share = check.checked as f64 / check.frames.max(1) as f64;
    (
        exact && check.zero_run_count == 0 && share >= LEAST_CHECKED_SHARE,
        exact,
    )
}

/// `check-wav`: reads `--wav`, checks it, prints the report; 0 when it
/// passes ([`verdict`]), 1 otherwise, 2 when the file cannot be read.
fn check_wav(args: &Args) -> i32 {
    let Some(path) = &args.wav else {
        eprintln!("anyway-wincapture: check-wav needs --wav FILE");
        return 2;
    };
    let recording = match std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| wav::read(&bytes))
    {
        Ok(recording) => recording,
        Err(e) => {
            eprintln!("anyway-wincapture: {}: {e}", path.display());
            return 2;
        }
    };
    let check = check_recording(&recording);
    outln!(
        "recording             {}: {} channels, {} Hz",
        path.display(),
        recording.channels,
        recording.rate
    );
    outln!("frames                {}", check.frames);
    outln!("leading zero frames   {}", check.leading_zeros);
    outln!(
        "before settled        {} frames (until {} matching frames in a row)",
        check.before_settled,
        pattern::SETTLE_FRAMES
    );
    outln!(
        "checked frames        {} ({:.4} % of the frames; a pass needs {} %)",
        check.checked,
        100.0 * check.checked as f64 / check.frames.max(1) as f64,
        100.0 * LEAST_CHECKED_SHARE
    );
    // Positions in the file: the check's, less the base.
    let base = RECORDING_BASE as i64;
    let index = |position: u64| position as i64 - base;
    outln!(
        "offset                {:?} frames (file frame minus pattern frame)",
        check.round_trip.map(|r| r - base)
    );
    outln!(
        "offset changes        {} {:?}",
        check.round_trip_change_count,
        check
            .round_trip_changes
            .iter()
            .map(|&(at, r)| (index(at), r - base))
            .collect::<Vec<_>>()
    );
    outln!(
        "wrong frames          {} (first at file frames {:?})",
        check.wrong,
        check
            .first_wrong
            .iter()
            .map(|&at| index(at))
            .collect::<Vec<_>>()
    );
    for run in &check.wrong_runs {
        outln!(
            "  wrong run           file frames [{}, {}) {} frames: {}",
            index(run.start),
            index(run.end),
            run.frames(),
            run.summary(None)
        );
    }
    outln!("zero runs             {}", check.zero_run_count);
    for z in check.zero_runs.iter().take(20) {
        outln!(
            "  zero run            at file frame {} for {} frames",
            index(z.position),
            z.frames
        );
    }
    let (pass, exact) = verdict(&check);
    outln!(
        "RESULT                {}",
        if pass {
            "PASS (bit-exact, one constant offset, no zero runs)"
        } else if exact && check.zero_run_count > 0 {
            "EXACT WITH ZERO RUNS"
        } else if exact {
            "EXACT BUT TOO LITTLE CHECKED"
        } else {
            "FAIL"
        }
    );
    i32::from(!pass)
}

/// Prints the report and returns the exit status.
fn print_report(report: &analysis::Report, args: &Args, rate_hz: f64) -> i32 {
    let opt =
        |v: Option<f64>, digits: usize| v.map_or("n/a".to_string(), |x| format!("{x:.digits$}"));
    outln!("packets               {}", report.packets);
    outln!("frames                {}", report.frames);
    outln!("QPC seconds           {:.3}", report.qpc_seconds);
    outln!("stream rate           {rate_hz} Hz nominal");
    outln!(
        "measured rate (QPC)   {} Hz",
        opt(report.measured_rate_hz, 4)
    );
    outln!(
        "rate error            {} ppm",
        opt(report.rate_error_ppm, 2)
    );
    outln!("tone (QPC)            {} Hz", opt(report.tone_hz, 6));
    outln!(
        "tone error            {} ppm (limit {} ppm)",
        opt(report.tone_error_ppm, 2),
        args.max_ppm
    );
    outln!("peak                  {:.6}", report.peak);
    outln!(
        "first-packet DISCONTINUITY flag  {}",
        report.first_packet_discontinuity
    );
    outln!("DISCONTINUITY flags   {}", report.flagged_discontinuities);
    outln!("SILENT packets        {}", report.silent_packets);
    outln!("TIMESTAMP_ERROR       {}", report.timestamp_errors);
    outln!(
        "position gaps         {} ({} frames)",
        report.position_gaps,
        report.position_gap_frames
    );
    outln!(
        "leading silence       {} frames skipped before the checks",
        report.leading_silence_frames
    );
    outln!("sine breaks (left)    {}", report.sine_breaks);
    outln!("ramp breaks (right)   {}", report.ramp_breaks);
    outln!(
        "ramp wraps            {} ({} frames checked)",
        report.ramp_wraps,
        report.ramp_frames
    );
    match report.ramp_level_error_percent() {
        Some(e) => {
            outln!(
                "ramp peak-to-peak     {:.6} ({e:+.3} % against nominal)",
                report.ramp_max - report.ramp_min
            );
            if e.abs() > 1.0 {
                outln!(
                    "WARNING               the ramp level is off by more than 1 %: set the capture endpoint's volume to 100 %"
                );
            }
        }
        None => outln!("ramp peak-to-peak     n/a (less than one ramp period captured)"),
    }
    let pass = report.passes(args.tone_hz, args.max_ppm);
    outln!(
        "RESULT                {}",
        if pass { "PASS" } else { "FAIL" }
    );
    if pass {
        0
    } else {
        1
    }
}

#[cfg(windows)]
mod wasapi {
    use super::analysis::{Analyser, Settings};
    use super::jumps::{self, Away, Jump, Jumps};
    use super::pattern::{self, Check};
    use super::rate::{Rate, Window};
    use super::rtlog::{self, Logger, Producer};
    use super::speakers;
    use super::{print_report, Args, Mode};
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows::core::GUID;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::PKEY_AudioEngine_DeviceFormat;
    use windows::Win32::Media::Audio::{
        eCapture, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClock,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::System::Com::StructuredStorage::{PropVariantToStringAlloc, PROPVARIANT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree, BLOB, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ, STGM_READWRITE,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    /// Shared-mode buffer: one second, so a slow poll never loses data.
    const BUFFER_100NS: i64 = 10_000_000;
    /// `--exclusive-buffer-ms`, in 100 ns units.
    static EXCLUSIVE_BUFFER_100NS: AtomicU64 = AtomicU64::new(1_000_000);
    /// `--exclusive`: the channel count, or 0 for shared mode.
    pub static EXCLUSIVE: AtomicUsize = AtomicUsize::new(0);
    /// AUDCLNT_BUFFERFLAGS_SILENT.
    const FLAG_SILENT: u32 = 0x2;
    /// Events a real-time thread can queue before the logger catches up.
    const LOG_EVENTS: usize = 4096;
    /// A capture pass (wake to wake) longer than this is logged.
    const CAPTURE_GAP_LOG: Duration = Duration::from_millis(40);
    /// A render pass longer than this is logged.
    const RENDER_GAP_LOG: Duration = Duration::from_millis(30);

    /// What the capture and render threads report while streaming. They
    /// queue it (no I/O on a real-time thread); the logger thread prints.
    #[derive(Clone, Copy)]
    enum Event {
        Progress {
            frames: u64,
            checked: u64,
            round_trip: Option<i64>,
            wrong: u64,
            zero_runs: u64,
            gaps: u64,
        },
        Jump(Jump),
        CaptureGap {
            ms: f64,
            qpc: u64,
            work_ms: f64,
            sleep_ms: f64,
        },
        RenderDry {
            qpc: u64,
        },
        RenderGap {
            ms: f64,
            qpc: u64,
            padding: u32,
        },
        Window {
            clock: bool,
            window: Window,
            ppm: f64,
        },
        Csv {
            qpc: u64,
            position: u64,
            clock_qpc: u64,
            clock_position: u64,
        },
    }

    /// `rate --csv`, owned by the logger thread's `show`. It is flushed when
    /// the logger thread ends (the closure is dropped there), and a failed
    /// flush is reported, so a full queue cannot lose the flush.
    struct Csv(std::io::BufWriter<std::fs::File>);

    impl Drop for Csv {
        fn drop(&mut self) {
            if let Err(e) = self.0.flush() {
                rtlog::write_failed("CSV", &e);
            }
        }
    }

    /// The logger thread's side: one event, one line.
    fn show(e: Event, rate: u32, csv: &mut Option<Csv>) {
        match e {
            Event::Progress {
                frames,
                checked,
                round_trip,
                wrong,
                zero_runs,
                gaps,
            } => outln!(
                "progress              {frames} frames, {checked} checked, round trip {round_trip:?}, wrong {wrong}, zero runs {zero_runs}, gaps {gaps}"
            ),
            Event::Jump(j) => outln!("{}", j.line(rate)),
            Event::CaptureGap {
                ms,
                qpc,
                work_ms,
                sleep_ms,
            } => outln!(
                "capture pass gap      {ms:.2} ms ending at qpc100ns {qpc} (previous pass: work {work_ms:.2} ms, sleep {sleep_ms:.2} ms)"
            ),
            Event::RenderDry { qpc } => {
                outln!("render                the buffer ran dry at qpc100ns {qpc}")
            }
            Event::RenderGap { ms, qpc, padding } => outln!(
                "render pass gap       {ms:.2} ms ending at qpc100ns {qpc}, padding {padding} frames"
            ),
            Event::Window { clock, window, ppm } => outln!(
                "{}qpc100ns {} {} {} rate {:.4} Hz ppm {ppm:+.3}",
                if clock {
                    "clock window          "
                } else {
                    "window                "
                },
                window.start_100ns,
                if clock { "samples" } else { "packets" },
                window.packets,
                window.rate
            ),
            Event::Csv {
                qpc,
                position,
                clock_qpc,
                clock_position,
            } => {
                if let Some(w) = csv.as_mut() {
                    if let Err(e) = writeln!(w.0, "{qpc},{position},{clock_qpc},{clock_position}") {
                        rtlog::write_failed("CSV", &e);
                    }
                }
            }

        }
    }

    /// A logger for one real-time thread's events.
    fn start_logger(rate: u32, mut csv: Option<Csv>) -> (Producer<Event>, Logger) {
        rtlog::spawn(LOG_EVENTS, move |e| show(e, rate, &mut csv))
    }

    /// Stops a logger and reports events it had to drop.
    fn finish(logger: Logger, thread: &str) {
        match logger.finish() {
            Ok(0) => {}
            Ok(dropped) => {
                outln!("log events dropped    {dropped} from the {thread} thread (queue full)")
            }
            Err(e) => eprintln!("anyway-wincapture: {thread} log: {e}"),
        }
    }

    /// QPC now, in 100 ns units (GetBuffer's unit).
    fn qpc_100ns() -> u64 {
        use windows::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let (mut count, mut freq) = (0i64, 0i64);
        // SAFETY: valid out pointers; these cannot fail on Windows XP or later.
        unsafe {
            let _ = QueryPerformanceCounter(&mut count);
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        (i128::from(count) * 10_000_000 / i128::from(freq.max(1))) as u64
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SampleType {
        Float32,
        Int16,
        Int32,
    }

    struct Format {
        rate: u32,
        channels: usize,
        block_align: usize,
        sample: SampleType,
    }

    /// Puts this thread in the MMCSS "Pro Audio" task, as an audio
    /// engine's real-time thread would be.
    fn real_time() {
        let mut index = 0u32;
        // SAFETY: a constant task name and a valid out pointer.
        if unsafe {
            windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(
                windows::core::w!("Pro Audio"),
                &mut index,
            )
        }
        .is_err()
        {
            eprintln!("MMCSS Pro Audio unavailable");
        }
    }

    fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |e| format!("{what}: {e}")
    }

    fn friendly_name(device: &IMMDevice) -> windows::core::Result<String> {
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ)?;
            let value = store.GetValue(&PKEY_Device_FriendlyName)?;
            let text = PropVariantToStringAlloc(&value)?;
            let name = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0 as *const _));
            Ok(name)
        }
    }

    /// Reads the shared-mode mix format the engine gives the client.
    unsafe fn format_of(pointer: *const WAVEFORMATEX) -> Result<Format, String> {
        let base = std::ptr::read_unaligned(pointer);
        let mut tag = base.wFormatTag;
        if tag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
            let ext = std::ptr::read_unaligned(pointer as *const WAVEFORMATEXTENSIBLE);
            let sub: GUID = ext.SubFormat;
            // KSDATAFORMAT_SUBTYPE_PCM / _IEEE_FLOAT are the WAVE_FORMAT_*
            // tag in the GUID's first field (ksmedia.h, mmreg.h).
            tag = sub.data1 as u16;
        }
        let sample = match (tag, base.wBitsPerSample) {
            (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleType::Float32,
            (WAVE_FORMAT_PCM, 16) => SampleType::Int16,
            (WAVE_FORMAT_PCM, 32) => SampleType::Int32,
            (t, b) => return Err(format!("unsupported mix format: tag {t:#x}, {b} bits")),
        };
        Ok(Format {
            rate: base.nSamplesPerSec,
            channels: usize::from(base.nChannels),
            block_align: usize::from(base.nBlockAlign),
            sample,
        })
    }

    fn sample_at(data: &[u8], offset: usize, kind: SampleType) -> f64 {
        match kind {
            SampleType::Float32 => f64::from(f32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ])),
            SampleType::Int16 => {
                f64::from(i16::from_le_bytes([data[offset], data[offset + 1]])) / 32768.0
            }
            SampleType::Int32 => {
                f64::from(i32::from_le_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ])) / 2_147_483_648.0
            }
        }
    }

    /// Float32, 48 kHz, `channels` channels, the card's channel mask for
    /// that count (`speakers.rs`).
    fn float_format(channels: u16) -> WAVEFORMATEXTENSIBLE {
        let block = channels * 4;
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: channels,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * u32::from(block),
                nBlockAlign: block,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: speakers::channel_mask(channels),
            // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT (ksmedia.h).
            SubFormat: GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71),
        }
    }

    /// `--set-device-format`: writes the shared-mode device format of
    /// every active endpoint named like `name`, both directions, and reads
    /// it back. PKEY_AudioEngine_DeviceFormat is a VT_BLOB holding a
    /// WAVEFORMATEX(TENSIBLE) (Learn, PKEY_AudioEngine_DeviceFormat).
    unsafe fn set_device_format(name: &str, channels: u16) -> Result<i32, String> {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(err("MMDeviceEnumerator"))?;
        let mut done = 0;
        for flow in [eRender, eCapture] {
            let devices = enumerator
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                .map_err(err("EnumAudioEndpoints"))?;
            for i in 0..devices.GetCount().map_err(err("GetCount"))? {
                let device = devices.Item(i).map_err(err("Item"))?;
                let n = friendly_name(&device).unwrap_or_default();
                if !n.contains(name) {
                    continue;
                }
                // The blob is CoTaskMemAlloc memory, as a PROPVARIANT's
                // own data is (PropVariantClear frees it so): with a
                // pointer to the stack instead, this process hit heap
                // corruption (0xC0000374) when the store was released.
                // It is not freed here; the process exits next.
                let bytes = size_of::<WAVEFORMATEXTENSIBLE>();
                let blob = CoTaskMemAlloc(bytes) as *mut WAVEFORMATEXTENSIBLE;
                if blob.is_null() {
                    return Err("CoTaskMemAlloc failed".into());
                }
                blob.write_unaligned(float_format(channels));
                let mut value = PROPVARIANT::default();
                {
                    let inner = &mut *value.Anonymous.Anonymous;
                    inner.vt = VT_BLOB;
                    inner.Anonymous.blob = BLOB {
                        cbSize: bytes as u32,
                        pBlobData: blob.cast(),
                    };
                }
                let store = device
                    .OpenPropertyStore(STGM_READWRITE)
                    .map_err(err("OpenPropertyStore (read/write; run elevated)"))?;
                store
                    .SetValue(&PKEY_AudioEngine_DeviceFormat, &value)
                    .map_err(err("SetValue"))?;
                store.Commit().map_err(err("Commit"))?;
                let back = device
                    .OpenPropertyStore(STGM_READ)
                    .and_then(|s| s.GetValue(&PKEY_AudioEngine_DeviceFormat))
                    .map_err(err("GetValue"))?;
                let inner = &*back.Anonymous.Anonymous;
                let read = if inner.vt == VT_BLOB
                    && inner.Anonymous.blob.cbSize as usize >= size_of::<WAVEFORMATEX>()
                {
                    let f = &*(inner.Anonymous.blob.pBlobData as *const WAVEFORMATEX);
                    let mask = if std::ptr::addr_of!(f.wFormatTag).read_unaligned()
                        == WAVE_FORMAT_EXTENSIBLE
                        && inner.Anonymous.blob.cbSize as usize >= size_of::<WAVEFORMATEXTENSIBLE>()
                    {
                        let x = &*(inner.Anonymous.blob.pBlobData as *const WAVEFORMATEXTENSIBLE);
                        format!(
                            ", mask {:#x}",
                            std::ptr::addr_of!(x.dwChannelMask).read_unaligned()
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "{} channels, {} Hz, {} bits{mask}",
                        std::ptr::addr_of!(f.nChannels).read_unaligned(),
                        std::ptr::addr_of!(f.nSamplesPerSec).read_unaligned(),
                        std::ptr::addr_of!(f.wBitsPerSample).read_unaligned()
                    )
                } else {
                    format!("type {}", inner.vt.0)
                };
                let direction = if flow == eRender { "render" } else { "capture" };
                outln!("device format set     {direction} {n}: now {read}");
                done += 1;
            }
        }
        if done == 0 {
            return Err(format!("no active endpoint named like \"{name}\""));
        }
        Ok(0)
    }

    /// Activates the first active endpoint of `flow` whose friendly name
    /// contains `name`, initialised in shared mode at its mix format.
    unsafe fn open(
        flow: EDataFlow,
        name: &str,
        list: bool,
    ) -> Result<Option<(IAudioClient, Format)>, String> {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(err("MMDeviceEnumerator"))?;
        let devices = enumerator
            .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            .map_err(err("EnumAudioEndpoints"))?;
        let count = devices.GetCount().map_err(err("GetCount"))?;
        let mut chosen = None;
        for i in 0..count {
            let device = devices.Item(i).map_err(err("Item"))?;
            let n = friendly_name(&device).unwrap_or_default();
            if list {
                outln!("{n}");
            } else if chosen.is_none() && n.contains(name) {
                outln!("endpoint              {n}");
                chosen = Some(device);
            }
        }
        if list {
            return Ok(None);
        }
        let device = chosen.ok_or_else(|| format!("no active endpoint named like \"{name}\""))?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err("Activate"))?;
        let exclusive = EXCLUSIVE.load(Ordering::Relaxed);
        if exclusive > 0 {
            let ext = float_format(exclusive as u16);
            let pointer = &ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
            let format = format_of(pointer)?;
            if let Err(e) = client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                0,
                EXCLUSIVE_BUFFER_100NS.load(Ordering::Relaxed) as i64,
                0,
                pointer,
                None,
            ) {
                let supported =
                    client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, pointer, None);
                let (mut default, mut minimum) = (0i64, 0i64);
                let _ = client.GetDevicePeriod(Some(&mut default), Some(&mut minimum));
                return Err(format!(
                    "Initialize (exclusive): {e}; IsFormatSupported {:#x}; device period {default} min {minimum}",
                    supported.0
                ));
            }
            outln!(
                "exclusive format      {:?}, {} Hz, {} channels, mask {:#x}",
                format.sample,
                format.rate,
                format.channels,
                speakers::channel_mask(exclusive as u16)
            );
            return Ok(Some((client, format)));
        }
        let mix = client.GetMixFormat().map_err(err("GetMixFormat"))?;
        let format = format_of(mix);
        let mask = if (*mix).wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            let ext = &*(mix as *const WAVEFORMATEXTENSIBLE);
            std::ptr::addr_of!(ext.dwChannelMask).read_unaligned()
        } else {
            0
        };
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_100NS, 0, mix, None);
        CoTaskMemFree(Some(mix as *const _));
        let format = format?;
        outln!(
            "mix format            {:?}, {} Hz, {} channels, mask {mask:#x}",
            format.sample,
            format.rate,
            format.channels
        );
        init.map_err(err("Initialize"))?;
        Ok(Some((client, format)))
    }

    /// What `capture_loop` saw of the stream itself.
    struct LoopStats {
        jumps: Jumps,
        /// `IAudioClient::GetBufferSize`, frames.
        buffer_frames: u32,
        longest_gap: Duration,
    }

    /// Reads every capture packet for `seconds`, handing each to `packet`
    /// as (log, position, QPC time in 100 ns, flags, frames, bytes). Runs on
    /// the calling thread at MMCSS priority: nothing here or in `packet`
    /// may do I/O; lines go to `log`.
    unsafe fn capture_loop(
        client: &IAudioClient,
        format: &Format,
        seconds: u64,
        log: &mut Producer<Event>,
        mut packet: impl FnMut(&mut Producer<Event>, u64, u64, u32, usize, &[u8]),
    ) -> Result<LoopStats, String> {
        let capture: IAudioCaptureClient = client.GetService().map_err(err("GetService"))?;
        let buffer_frames = client.GetBufferSize().map_err(err("GetBufferSize"))?;
        let mut jumps = Jumps::default();
        real_time();
        client.Start().map_err(err("Start"))?;
        let start = Instant::now();
        let duration = Duration::from_secs(seconds);
        let mut last_wake = Instant::now();
        // Time away before each packet (jumps.rs `Away`), in 100 ns from
        // `start`: timing reads only.
        let mut away = Away::default();
        let now_100ns = || (start.elapsed().as_nanos() / 100) as u64;
        let (mut work, mut slept, mut longest_gap) =
            (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        while start.elapsed() < duration {
            let asleep = Instant::now();
            std::thread::sleep(Duration::from_millis(10));
            let woke = Instant::now();
            let gap = woke - last_wake;
            if gap > CAPTURE_GAP_LOG {
                log.push(Event::CaptureGap {
                    ms: gap.as_secs_f64() * 1e3,
                    qpc: qpc_100ns(),
                    work_ms: work.as_secs_f64() * 1e3,
                    sleep_ms: slept.as_secs_f64() * 1e3,
                });
            }
            longest_gap = longest_gap.max(gap);
            last_wake = woke;
            slept = woke - asleep;
            away.wake(now_100ns());
            while capture
                .GetNextPacketSize()
                .map_err(err("GetNextPacketSize"))?
                > 0
            {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut position = 0u64;
                let mut qpc = 0u64;
                let away_100ns = away.before_packet(now_100ns());
                capture
                    .GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        Some(&mut position),
                        Some(&mut qpc),
                    )
                    .map_err(err("GetBuffer"))?;
                let n = frames as usize;
                if let Some(jump) = jumps.packet(position, n as u64, flags, qpc, away_100ns) {
                    log.push(Event::Jump(jump));
                }
                let bytes: &[u8] = if data.is_null() || n == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(data, n * format.block_align)
                };
                packet(log, position, qpc, flags, n, bytes);
                capture
                    .ReleaseBuffer(frames)
                    .map_err(err("ReleaseBuffer"))?;
                away.released(now_100ns());
            }
            work = woke.elapsed();
        }
        client.Stop().map_err(err("Stop"))?;
        Ok(LoopStats {
            jumps,
            buffer_frames,
            longest_gap,
        })
    }

    /// The capture stream's own lines in the summary.
    fn print_loop_stats(stats: &LoopStats, rate: u32) {
        let j = &stats.jumps;
        outln!("capture buffer        {} frames", stats.buffer_frames);
        outln!(
            "capture longest pass  {:.2} ms (wake to wake)",
            stats.longest_gap.as_secs_f64() * 1e3
        );
        outln!(
            "position jumps        {} (DATA_DISCONTINUITY set on {} of them)",
            j.count,
            j.flagged
        );
        for jump in &j.list {
            outln!("  {}", jump.line(rate));
        }
        if j.count > j.list.len() as u64 {
            outln!("  ... {} more not listed", j.count - j.list.len() as u64);
        }
        outln!(
            "DATA_DISCONTINUITY    {} packets after the first; first packet flags {:#x}",
            j.discontinuity_packets,
            j.first_packet_flags.unwrap_or(0)
        );
    }

    pub fn run(args: &Args) -> Result<i32, String> {
        EXCLUSIVE.store(usize::from(args.exclusive.unwrap_or(0)), Ordering::Relaxed);
        EXCLUSIVE_BUFFER_100NS.store(
            u64::from(args.exclusive_buffer_ms) * 10_000,
            Ordering::Relaxed,
        );
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(err("CoInitializeEx"))?;
            if let Some(channels) = args.set_device_format {
                return set_device_format(&args.device, channels);
            }
            if args.mode == Mode::Play {
                return play(args);
            }
            let Some((client, format)) = open(eCapture, &args.device, args.list)? else {
                return Ok(0);
            };
            match args.mode {
                Mode::Tone => tone(args, &client, &format),
                Mode::Roundtrip => roundtrip(args, &client, &format),
                Mode::Rate => rate(args, &client, &format),
                Mode::Play | Mode::CheckWav => unreachable!("handled above"),
            }
        }
    }

    unsafe fn tone(args: &Args, client: &IAudioClient, format: &Format) -> Result<i32, String> {
        if format.channels < 2 {
            return Err("the mix format has one channel; the card sends two".into());
        }
        let mut analyser = Analyser::new(Settings {
            rate_hz: f64::from(format.rate),
            tone_hz: args.tone_hz,
            tolerance: args.tolerance,
            ramp_tolerance: args.ramp_tolerance,
            max_leading_silence: args.max_leading_silence_ms * u64::from(format.rate) / 1000,
        });
        let mut left = Vec::with_capacity(1 << 16);
        let mut right = Vec::with_capacity(1 << 16);
        let width = format.block_align / format.channels;
        let (mut log, logger) = start_logger(format.rate, None);
        let stats = capture_loop(
            client,
            format,
            args.seconds,
            &mut log,
            |_log, position, qpc, flags, n, bytes| {
                left.clear();
                right.clear();
                if !bytes.is_empty() {
                    for f in 0..n {
                        let at = f * format.block_align;
                        left.push(sample_at(bytes, at, format.sample));
                        right.push(sample_at(bytes, at + width, format.sample));
                    }
                }
                analyser.packet(position, qpc, flags, &left, &right);
            },
        );
        finish(logger, "capture");
        let stats = stats?;
        let report = analyser.finish();
        print_loop_stats(&stats, format.rate);
        Ok(print_report(&report, args, f64::from(format.rate)))
    }

    /// What the render thread saw.
    struct RenderStats {
        buffer_frames: u32,
        longest_gap: Duration,
        least_padding: u32,
        dry: u64,
    }

    /// Plays the pattern to the render endpoint until `stop`. Runs at MMCSS
    /// priority once streaming: no I/O; lines go to `log`.
    fn render(
        name: String,
        stop: Arc<AtomicBool>,
        written: Arc<AtomicU64>,
        mut log: Producer<Event>,
    ) -> Result<RenderStats, String> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(err("CoInitializeEx"))?;
            let (client, format) = open(eRender, &name, false)?.ok_or("no render endpoint")?;
            if format.sample != SampleType::Float32 {
                return Err(format!(
                    "render mix format is {:?}; the gate needs float32",
                    format.sample
                ));
            }
            let size = client.GetBufferSize().map_err(err("GetBufferSize"))?;
            let out: IAudioRenderClient = client.GetService().map_err(err("GetService"))?;
            let mut n = 0u64;
            let mut fill = |want: u32| -> Result<(), String> {
                if want == 0 {
                    return Ok(());
                }
                let data = out.GetBuffer(want).map_err(err("GetBuffer"))? as *mut f32;
                for f in 0..want as usize {
                    for c in 0..format.channels {
                        *data.add(f * format.channels + c) = pattern::sample(n, c);
                    }
                    n += 1;
                }
                out.ReleaseBuffer(want, 0).map_err(err("ReleaseBuffer"))?;
                written.store(n, Ordering::Relaxed);
                Ok(())
            };
            real_time();
            // Half the buffer up front, then top it up to half every 5 ms.
            fill(size / 2)?;
            client.Start().map_err(err("Start"))?;
            let mut stats = RenderStats {
                buffer_frames: size,
                longest_gap: Duration::ZERO,
                least_padding: u32::MAX,
                dry: 0,
            };
            let mut last = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                let woke = Instant::now();
                let gap = woke - last;
                last = woke;
                let padding = client
                    .GetCurrentPadding()
                    .map_err(err("GetCurrentPadding"))?;
                if gap > RENDER_GAP_LOG {
                    log.push(Event::RenderGap {
                        ms: gap.as_secs_f64() * 1e3,
                        qpc: qpc_100ns(),
                        padding,
                    });
                }
                stats.longest_gap = stats.longest_gap.max(gap);
                stats.least_padding = stats.least_padding.min(padding);
                if padding == 0 {
                    stats.dry += 1;
                    log.push(Event::RenderDry { qpc: qpc_100ns() });
                }
                fill((size / 2).saturating_sub(padding))?;
            }
            client.Stop().map_err(err("Stop"))?;
            Ok(stats)
        }
    }

    /// `play`: the pattern to the render endpoint (`--render-device`) for
    /// `--seconds`, on a render thread as `roundtrip` plays it; then what
    /// that thread saw.
    fn play(args: &Args) -> Result<i32, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU64::new(0));
        let (render_log, render_logger) = start_logger(48_000, None);
        let renderer = {
            let (name, stop, written) = (args.render_device.clone(), stop.clone(), written.clone());
            std::thread::spawn(move || render(name, stop, written, render_log))
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(args.seconds) && !renderer.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
        }
        stop.store(true, Ordering::Relaxed);
        let rendered = renderer
            .join()
            .map_err(|_| "render thread panicked".to_string());
        finish(render_logger, "render");
        let stats = rendered??;
        outln!("rendered frames       {}", written.load(Ordering::Relaxed));
        outln!(
            "render buffer         {} frames; longest pass {:.2} ms; least padding {} frames; ran dry {} times",
            stats.buffer_frames,
            stats.longest_gap.as_secs_f64() * 1e3,
            stats.least_padding,
            stats.dry
        );
        Ok(i32::from(stats.dry > 0))
    }

    unsafe fn roundtrip(
        args: &Args,
        client: &IAudioClient,
        format: &Format,
    ) -> Result<i32, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU64::new(0));
        let (render_log, render_logger) = start_logger(format.rate, None);
        let renderer = {
            let (name, stop, written) = (args.render_device.clone(), stop.clone(), written.clone());
            std::thread::spawn(move || render(name, stop, written, render_log))
        };
        let (mut log, capture_logger) = start_logger(format.rate, None);
        let mut check = Check::new();
        let mut samples = vec![0f32; format.channels];
        let mut silent_packets = 0u64;
        let mut last_report = Instant::now();
        let float = format.sample == SampleType::Float32;
        let result = capture_loop(
            client,
            format,
            args.seconds,
            &mut log,
            |log, position, _qpc, flags, n, bytes| {
                if flags & FLAG_SILENT != 0 {
                    silent_packets += 1;
                }
                for f in 0..n {
                    for (c, s) in samples.iter_mut().enumerate() {
                        *s = if bytes.is_empty() || flags & FLAG_SILENT != 0 {
                            0.0
                        } else if float {
                            sample_at(bytes, f * format.block_align + 4 * c, SampleType::Float32)
                                as f32
                        } else {
                            // 24 valid bits in 32, or 16: exact in f32 at 2^-23 steps.
                            sample_at(
                                bytes,
                                f * format.block_align + (format.block_align / format.channels) * c,
                                format.sample,
                            ) as f32
                        };
                    }
                    check.frame(position + f as u64, &samples);
                }
                if last_report.elapsed() >= Duration::from_secs(10) {
                    last_report = Instant::now();
                    log.push(Event::Progress {
                        frames: check.frames,
                        checked: check.checked,
                        round_trip: check.round_trip,
                        wrong: check.wrong,
                        zero_runs: check.zero_run_count,
                        gaps: check.gaps,
                    });
                }
            },
        );
        stop.store(true, Ordering::Relaxed);
        let rendered = renderer
            .join()
            .map_err(|_| "render thread panicked".to_string());
        finish(capture_logger, "capture");
        finish(render_logger, "render");
        let stats = result?;
        let render_stats = rendered??;
        check.finish();
        outln!("rendered frames       {}", written.load(Ordering::Relaxed));
        outln!(
            "render buffer         {} frames; longest pass {:.2} ms; least padding {} frames; ran dry {} times",
            render_stats.buffer_frames,
            render_stats.longest_gap.as_secs_f64() * 1e3,
            render_stats.least_padding,
            render_stats.dry
        );
        outln!("captured frames       {}", check.frames);
        outln!("leading zero frames   {}", check.leading_zeros);
        outln!(
            "before settled        {} frames (until {} matching frames in a row)",
            check.before_settled,
            pattern::SETTLE_FRAMES
        );
        outln!("checked frames        {}", check.checked);
        outln!("round trip            {:?} frames", check.round_trip);
        outln!(
            "round trip changes    {} {:?}",
            check.round_trip_change_count,
            check.round_trip_changes
        );
        outln!(
            "wrong frames          {} (first at {:?})",
            check.wrong,
            check.first_wrong
        );
        outln!(
            "wrong frame runs      {}{}",
            check.wrong_runs.len(),
            if check.wrong_runs.len() == pattern::MAX_WRONG_RUNS {
                " (the first ones only)"
            } else {
                ""
            }
        );
        let buffer = u64::from(stats.buffer_frames);
        for run in &check.wrong_runs {
            outln!(
                "  wrong run           [{}, {}) {} frames: {}",
                run.start,
                run.end,
                run.frames(),
                run.summary(Some(buffer))
            );
            outln!(
                "    verdict           {}",
                jumps::verdict(run, &stats.jumps, buffer, format.rate)
            );
        }
        outln!("zero runs             {}", check.zero_run_count);
        for z in check.zero_runs.iter().take(20) {
            outln!(
                "  zero run            at {} for {} frames",
                z.position,
                z.frames
            );
        }
        outln!("position gaps         {}", check.gaps);
        print_loop_stats(&stats, format.rate);
        outln!("SILENT packets        {silent_packets}");
        let exact = check.round_trip.is_some()
            && check.wrong == 0
            && check.round_trip_change_count == 0
            && check.gaps == 0;
        let pass = exact && check.zero_run_count == 0;
        outln!(
            "RESULT                {}",
            if pass {
                "PASS (sample-exact, constant round trip, no zero runs)"
            } else if exact {
                "EXACT WITH ZERO RUNS (pass for the owner-killed test only)"
            } else {
                "FAIL"
            }
        );
        Ok(if pass { 0 } else { 1 })
    }

    unsafe fn rate(args: &Args, client: &IAudioClient, format: &Format) -> Result<i32, String> {
        let mut rate = Rate::new(args.window);
        let csv = match &args.csv {
            Some(p) => Some(Csv(std::io::BufWriter::new(
                std::fs::File::create(p).map_err(|e| format!("{}: {e}", p.display()))?,
            ))),
            None => None,
        };
        let want_csv = csv.is_some();
        let nominal = f64::from(format.rate);
        let mut shown = 0;
        // IAudioClock::GetPosition with its QPC time, sampled once per
        // packet: the stream position as the engine reports it, in units of
        // GetFrequency per second, logged beside the packet's own.
        let clock: IAudioClock = client
            .GetService()
            .map_err(err("GetService(IAudioClock)"))?;
        let frequency = clock.GetFrequency().map_err(err("GetFrequency"))?;
        outln!("clock frequency       {frequency}");
        let mut clock_rate = Rate::new(args.window);
        let mut clock_shown = 0;
        // The CSV is written by the logger thread, not the capture thread.
        let (mut log, logger) = start_logger(format.rate, csv);
        let stats = capture_loop(
            client,
            format,
            args.seconds,
            &mut log,
            |log, position, qpc, _flags, _n, _bytes| {
                rate.packet(qpc, position);
                let (mut clock_position, mut clock_qpc) = (0u64, 0u64);
                if clock
                    .GetPosition(&mut clock_position, Some(&mut clock_qpc))
                    .is_ok()
                    && frequency > 0
                {
                    let frames = (u128::from(clock_position) * u128::from(format.rate)
                        / u128::from(frequency)) as u64;
                    clock_rate.packet(clock_qpc, frames);
                }
                if want_csv {
                    log.push(Event::Csv {
                        qpc,
                        position,
                        clock_qpc,
                        clock_position,
                    });
                }
                for w in &clock_rate.windows[clock_shown..] {
                    log.push(Event::Window {
                        clock: true,
                        window: *w,
                        ppm: w.ppm(nominal),
                    });
                }
                clock_shown = clock_rate.windows.len();
                for w in &rate.windows[shown..] {
                    log.push(Event::Window {
                        clock: false,
                        window: *w,
                        ppm: w.ppm(nominal),
                    });
                }
                shown = rate.windows.len();
            },
        );
        finish(logger, "capture");
        let stats = stats?;
        rate.finish();
        clock_rate.finish();
        print_loop_stats(&stats, format.rate);
        Ok(0)
    }
}

#[cfg(test)]
mod check_wav_tests {
    use super::*;

    /// A recording of the pattern from frame `from`, after `zeros` frames
    /// of silence, `frames` long, `channels` wide.
    fn recording(zeros: usize, from: u64, frames: u64, channels: usize) -> wav::Wav {
        let mut samples = vec![0.0; zeros * channels];
        for n in from..from + frames {
            for c in 0..channels {
                samples.push(pattern::sample(n, c));
            }
        }
        wav::Wav {
            channels,
            rate: 48_000,
            samples,
        }
    }

    #[test]
    fn a_whole_recording_is_exact_at_one_offset() {
        let check = check_recording(&recording(960, 123_456, 48_000, 2));
        assert_eq!(check.leading_zeros, 960);
        assert_eq!(
            check.round_trip,
            Some(RECORDING_BASE as i64 + 960 - 123_456)
        );
        assert_eq!((check.wrong, check.round_trip_change_count), (0, 0));
        assert_eq!(check.zero_run_count, 0);
        assert!(check.checked > 40_000, "{}", check.checked);
    }

    #[test]
    fn a_recording_mostly_silence_does_not_pass() {
        // 60 s of silence, then 5 s of exact pattern (the player started
        // with the recording, its first 60 s lost).
        let check = check_recording(&recording(60 * 48_000, 60 * 48_000, 5 * 48_000, 2));
        assert_eq!(check.wrong, 0);
        assert_eq!(verdict(&check), (false, true));
        // 30 s of pattern after 20 ms of silence passes.
        let check = check_recording(&recording(960, 960, 30 * 48_000, 2));
        assert_eq!(verdict(&check), (true, true));
    }

    #[test]
    fn a_changed_sample_or_a_dropped_frame_is_caught() {
        let mut changed = recording(0, 0, 48_000, 2);
        changed.samples[2 * 30_000 + 1] += 1.0 / 8_388_608.0;
        let check = check_recording(&changed);
        assert_eq!(check.wrong, 1);

        let mut dropped = recording(0, 0, 48_000, 2);
        dropped.samples.drain(2 * 30_000..2 * 30_001);
        let check = check_recording(&dropped);
        assert!(check.round_trip_change_count > 0 || check.wrong > 0);
    }
}
