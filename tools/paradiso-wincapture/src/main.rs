// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-wincapture`: WASAPI gate tool for the Paradiso Windows sound
//! card, in three modes:
//!
//! - `tone` (stage 1): opens the capture endpoint in shared mode, reads it
//!   for the given time, and reports the 1 kHz tone's frequency (left
//!   channel) and the stream's rate, both against QPC, and every
//!   discontinuity, including any splice of the frame ramp on the right
//!   channel (see `analysis.rs` for the method);
//! - `roundtrip` (stage 2): plays a pattern to the render endpoint and
//!   checks, frame by frame, that it comes back exactly on the capture
//!   endpoint, at one constant round trip (`pattern.rs`), with a test owner
//!   (`paradiso-card-win loop`) looping the card's rings;
//! - `rate` (stage 2): the capture position against QPC
//!   (`IAudioCaptureClient::GetBuffer`'s position and QPC time), as a rate
//!   in ppm per window, for the steering gate.
//!
//! Exit status 0 = pass, 1 = fail, 2 = could not measure.

// Off Windows only the analysis and its tests are used.
#![cfg_attr(not(windows), allow(dead_code))]

mod analysis;
mod pattern;
mod rate;

use clap::Parser;

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Tone,
    Roundtrip,
    Rate,
}

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// What to measure.
    #[arg(long, value_enum, default_value_t = Mode::Tone)]
    mode: Mode,
    /// roundtrip: render endpoint whose friendly name contains this text.
    #[arg(long, default_value = "Paradiso")]
    render_device: String,
    /// rate: seconds per rate window.
    #[arg(long, default_value_t = 10.0)]
    window: f64,
    /// rate: also write every packet's QPC time (100 ns) and position here.
    #[arg(long)]
    csv: Option<std::path::PathBuf>,
    /// Open both endpoints in exclusive mode at float32 with this many
    /// channels (no channel mask) instead of shared mode at the mix format:
    /// for channel counts the shared-mode engine has not taken up.
    #[arg(long)]
    exclusive: Option<u16>,
    /// --exclusive: the buffer to ask for, in ms.
    #[arg(long, default_value_t = 100)]
    exclusive_buffer_ms: u32,
    /// Seconds to run (the gates are 600).
    #[arg(long, default_value_t = 600)]
    seconds: u64,
    /// Capture endpoint whose friendly name contains this text.
    #[arg(long, default_value = "Paradiso")]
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
    /// Write this channel count (float32, 48 kHz, no channel mask) as the
    /// shared-mode device format (PKEY_AudioEngine_DeviceFormat) of every
    /// active render and capture endpoint named like --device, and exit.
    /// Needs an administrator (IMMDevice::OpenPropertyStore, STGM_READWRITE).
    #[arg(long)]
    set_device_format: Option<u16>,
}

fn main() {
    let args = Args::parse();
    std::process::exit(run(&args));
}

#[cfg(not(windows))]
fn run(_args: &Args) -> i32 {
    eprintln!("paradiso-wincapture: WASAPI capture needs Windows");
    2
}

#[cfg(windows)]
fn run(args: &Args) -> i32 {
    match wasapi::run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("paradiso-wincapture: {e}");
            2
        }
    }
}

/// Prints the report and returns the exit status.
fn print_report(report: &analysis::Report, args: &Args, rate_hz: f64) -> i32 {
    let opt =
        |v: Option<f64>, digits: usize| v.map_or("n/a".to_string(), |x| format!("{x:.digits$}"));
    println!("packets               {}", report.packets);
    println!("frames                {}", report.frames);
    println!("QPC seconds           {:.3}", report.qpc_seconds);
    println!("stream rate           {rate_hz} Hz nominal");
    println!(
        "measured rate (QPC)   {} Hz",
        opt(report.measured_rate_hz, 4)
    );
    println!(
        "rate error            {} ppm",
        opt(report.rate_error_ppm, 2)
    );
    println!("tone (QPC)            {} Hz", opt(report.tone_hz, 6));
    println!(
        "tone error            {} ppm (limit {} ppm)",
        opt(report.tone_error_ppm, 2),
        args.max_ppm
    );
    println!("peak                  {:.6}", report.peak);
    println!(
        "first-packet DISCONTINUITY flag  {}",
        report.first_packet_discontinuity
    );
    println!("DISCONTINUITY flags   {}", report.flagged_discontinuities);
    println!("SILENT packets        {}", report.silent_packets);
    println!("TIMESTAMP_ERROR       {}", report.timestamp_errors);
    println!(
        "position gaps         {} ({} frames)",
        report.position_gaps, report.position_gap_frames
    );
    println!(
        "leading silence       {} frames skipped before the checks",
        report.leading_silence_frames
    );
    println!("sine breaks (left)    {}", report.sine_breaks);
    println!("ramp breaks (right)   {}", report.ramp_breaks);
    println!(
        "ramp wraps            {} ({} frames checked)",
        report.ramp_wraps, report.ramp_frames
    );
    match report.ramp_level_error_percent() {
        Some(e) => {
            println!(
                "ramp peak-to-peak     {:.6} ({e:+.3} % against nominal)",
                report.ramp_max - report.ramp_min
            );
            if e.abs() > 1.0 {
                println!(
                    "WARNING               the ramp level is off by more than 1 %: set the capture endpoint's volume to 100 %"
                );
            }
        }
        None => println!("ramp peak-to-peak     n/a (less than one ramp period captured)"),
    }
    let pass = report.passes(args.tone_hz, args.max_ppm);
    println!(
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
    use super::pattern::{self, Check};
    use super::rate::Rate;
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

    /// Float32, 48 kHz, `channels` channels, no channel mask.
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
            dwChannelMask: 0,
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
                    format!(
                        "{} channels, {} Hz, {} bits",
                        std::ptr::addr_of!(f.nChannels).read_unaligned(),
                        std::ptr::addr_of!(f.nSamplesPerSec).read_unaligned(),
                        std::ptr::addr_of!(f.wBitsPerSample).read_unaligned()
                    )
                } else {
                    format!("type {}", inner.vt.0)
                };
                let direction = if flow == eRender { "render" } else { "capture" };
                println!("device format set     {direction} {n}: now {read}");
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
                println!("{n}");
            } else if chosen.is_none() && n.contains(name) {
                println!("endpoint              {n}");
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
            println!(
                "exclusive format      {:?}, {} Hz, {} channels",
                format.sample, format.rate, format.channels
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
        println!(
            "mix format            {:?}, {} Hz, {} channels, mask {mask:#x}",
            format.sample, format.rate, format.channels
        );
        init.map_err(err("Initialize"))?;
        Ok(Some((client, format)))
    }

    /// Reads every capture packet for `seconds`, handing each to `packet`
    /// as (position, QPC time in 100 ns, flags, frames, bytes).
    unsafe fn capture_loop(
        client: &IAudioClient,
        format: &Format,
        seconds: u64,
        mut packet: impl FnMut(u64, u64, u32, usize, &[u8]),
    ) -> Result<(), String> {
        let capture: IAudioCaptureClient = client.GetService().map_err(err("GetService"))?;
        real_time();
        client.Start().map_err(err("Start"))?;
        let start = Instant::now();
        let duration = Duration::from_secs(seconds);
        while start.elapsed() < duration {
            std::thread::sleep(Duration::from_millis(10));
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
                let bytes: &[u8] = if data.is_null() || n == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(data, n * format.block_align)
                };
                packet(position, qpc, flags, n, bytes);
                capture
                    .ReleaseBuffer(frames)
                    .map_err(err("ReleaseBuffer"))?;
            }
        }
        client.Stop().map_err(err("Stop"))?;
        Ok(())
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
            let Some((client, format)) = open(eCapture, &args.device, args.list)? else {
                return Ok(0);
            };
            match args.mode {
                Mode::Tone => tone(args, &client, &format),
                Mode::Roundtrip => roundtrip(args, &client, &format),
                Mode::Rate => rate(args, &client, &format),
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
        let mut left = Vec::new();
        let mut right = Vec::new();
        let width = format.block_align / format.channels;
        capture_loop(
            client,
            format,
            args.seconds,
            |position, qpc, flags, n, bytes| {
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
        )?;
        let report = analyser.finish();
        Ok(print_report(&report, args, f64::from(format.rate)))
    }

    /// Plays the pattern to the render endpoint until `stop`.
    fn render(name: String, stop: Arc<AtomicBool>, written: Arc<AtomicU64>) -> Result<(), String> {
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
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                let padding = client
                    .GetCurrentPadding()
                    .map_err(err("GetCurrentPadding"))?;
                if padding == 0 {
                    eprintln!("render: the buffer ran dry");
                }
                fill((size / 2).saturating_sub(padding))?;
            }
            client.Stop().map_err(err("Stop"))?;
            Ok(())
        }
    }

    unsafe fn roundtrip(
        args: &Args,
        client: &IAudioClient,
        format: &Format,
    ) -> Result<i32, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU64::new(0));
        let renderer = {
            let (name, stop, written) = (args.render_device.clone(), stop.clone(), written.clone());
            std::thread::spawn(move || render(name, stop, written))
        };
        let mut check = Check::default();
        let mut samples = vec![0f32; format.channels];
        let mut silent_packets = 0u64;
        let mut last_report = Instant::now();
        let float = format.sample == SampleType::Float32;
        let result = capture_loop(
            client,
            format,
            args.seconds,
            |position, _qpc, flags, n, bytes| {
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
                    println!(
                    "progress              {} frames, {} checked, round trip {:?}, wrong {}, zero runs {}, gaps {}",
                    check.frames, check.checked, check.round_trip, check.wrong, check.zero_runs.len(), check.gaps
                );
                }
            },
        );
        stop.store(true, Ordering::Relaxed);
        let rendered = renderer
            .join()
            .map_err(|_| "render thread panicked".to_string())?;
        result?;
        rendered?;
        check.finish();
        println!("rendered frames       {}", written.load(Ordering::Relaxed));
        println!("captured frames       {}", check.frames);
        println!("leading zero frames   {}", check.leading_zeros);
        println!(
            "before settled        {} frames (until {} matching frames in a row)",
            check.before_settled,
            pattern::SETTLE_FRAMES
        );
        println!("checked frames        {}", check.checked);
        println!("round trip            {:?} frames", check.round_trip);
        println!("round trip changes    {:?}", check.round_trip_changes);
        println!(
            "wrong frames          {} (first at {:?})",
            check.wrong, check.first_wrong
        );
        println!("zero runs             {}", check.zero_runs.len());
        for z in check.zero_runs.iter().take(20) {
            println!(
                "  zero run            at {} for {} frames",
                z.position, z.frames
            );
        }
        println!("position gaps         {}", check.gaps);
        println!("SILENT packets        {silent_packets}");
        let exact = check.round_trip.is_some()
            && check.wrong == 0
            && check.round_trip_changes.is_empty()
            && check.gaps == 0;
        let pass = exact && check.zero_runs.is_empty();
        println!(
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
        let mut csv = match &args.csv {
            Some(p) => Some(std::io::BufWriter::new(
                std::fs::File::create(p).map_err(|e| format!("{}: {e}", p.display()))?,
            )),
            None => None,
        };
        let nominal = f64::from(format.rate);
        let mut shown = 0;
        // IAudioClock::GetPosition with its QPC time, sampled once per
        // packet: the stream position as the engine reports it, in units of
        // GetFrequency per second, logged beside the packet's own.
        let clock: IAudioClock = client
            .GetService()
            .map_err(err("GetService(IAudioClock)"))?;
        let frequency = clock.GetFrequency().map_err(err("GetFrequency"))?;
        println!("clock frequency       {frequency}");
        let mut clock_rate = Rate::new(args.window);
        let mut clock_shown = 0;
        capture_loop(
            client,
            format,
            args.seconds,
            |position, qpc, _flags, _n, _bytes| {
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
                if let Some(w) = csv.as_mut() {
                    let _ = writeln!(w, "{qpc},{position},{clock_qpc},{clock_position}");
                }
                for w in &clock_rate.windows[clock_shown..] {
                    println!(
                        "clock window          qpc100ns {} samples {} rate {:.4} Hz ppm {:+.3}",
                        w.start_100ns,
                        w.packets,
                        w.rate,
                        w.ppm(nominal)
                    );
                }
                clock_shown = clock_rate.windows.len();
                for w in &rate.windows[shown..] {
                    println!(
                        "window                qpc100ns {} packets {} rate {:.4} Hz ppm {:+.3}",
                        w.start_100ns,
                        w.packets,
                        w.rate,
                        w.ppm(nominal)
                    );
                }
                shown = rate.windows.len();
            },
        )?;
        rate.finish();
        clock_rate.finish();
        if let Some(mut w) = csv {
            w.flush().map_err(|e| e.to_string())?;
        }
        Ok(0)
    }
}
