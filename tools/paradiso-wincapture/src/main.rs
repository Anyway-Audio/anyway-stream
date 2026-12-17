// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-wincapture`: the stage 1 capture gate for the Paradiso Windows
//! sound card. Opens the Paradiso capture endpoint in WASAPI shared mode,
//! reads it for the given time, and reports the 1 kHz tone's frequency (left
//! channel) and the stream's rate, both against QPC, and every discontinuity,
//! including any splice of the frame ramp on the right channel (see
//! `analysis.rs` for the method). Exit status 0 = pass, 1 = fail, 2 = could
//! not measure.

// Off Windows only the analysis and its tests are used.
#![cfg_attr(not(windows), allow(dead_code))]

mod analysis;

use clap::Parser;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Seconds to capture (the gate is 600).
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
    use super::{print_report, Args};
    use std::time::{Duration, Instant};
    use windows::core::GUID;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        eCapture, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
        STGM_READ,
    };

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    /// Shared-mode buffer: one second, so a slow poll never loses data.
    const BUFFER_100NS: i64 = 10_000_000;

    #[derive(Clone, Copy, Debug)]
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

    pub fn run(args: &Args) -> Result<i32, String> {
        let e = |what: &str| {
            let what = what.to_string();
            move |err: windows::core::Error| format!("{what}: {err}")
        };
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(e("CoInitializeEx"))?;
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(e("MMDeviceEnumerator"))?;
            let devices = enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
                .map_err(e("EnumAudioEndpoints"))?;
            let count = devices.GetCount().map_err(e("GetCount"))?;
            let mut chosen = None;
            for i in 0..count {
                let device = devices.Item(i).map_err(e("Item"))?;
                let name = friendly_name(&device).unwrap_or_default();
                if args.list {
                    println!("{name}");
                } else if chosen.is_none() && name.contains(&args.device) {
                    println!("endpoint              {name}");
                    chosen = Some(device);
                }
            }
            if args.list {
                return Ok(0);
            }
            let device = chosen.ok_or_else(|| {
                format!("no active capture endpoint named like \"{}\"", args.device)
            })?;

            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(e("Activate"))?;
            let mix = client.GetMixFormat().map_err(e("GetMixFormat"))?;
            let format = format_of(mix);
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_100NS, 0, mix, None);
            CoTaskMemFree(Some(mix as *const _));
            let format = format?;
            init.map_err(e("Initialize"))?;
            println!(
                "mix format            {:?}, {} Hz, {} channels",
                format.sample, format.rate, format.channels
            );
            if format.channels < 2 {
                return Err("the mix format has one channel; the card sends two".into());
            }
            let capture: IAudioCaptureClient = client.GetService().map_err(e("GetService"))?;

            let mut analyser = Analyser::new(Settings {
                rate_hz: f64::from(format.rate),
                tone_hz: args.tone_hz,
                tolerance: args.tolerance,
                ramp_tolerance: args.ramp_tolerance,
                max_leading_silence: args.max_leading_silence_ms * u64::from(format.rate) / 1000,
            });
            let mut left = Vec::new();
            let mut right = Vec::new();

            client.Start().map_err(e("Start"))?;
            let start = Instant::now();
            let duration = Duration::from_secs(args.seconds);
            while start.elapsed() < duration {
                std::thread::sleep(Duration::from_millis(10));
                while capture
                    .GetNextPacketSize()
                    .map_err(e("GetNextPacketSize"))?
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
                        .map_err(e("GetBuffer"))?;
                    let n = frames as usize;
                    left.clear();
                    right.clear();
                    if !data.is_null() && n > 0 {
                        let bytes = std::slice::from_raw_parts(data, n * format.block_align);
                        let width = format.block_align / format.channels;
                        for f in 0..n {
                            let at = f * format.block_align;
                            left.push(sample_at(bytes, at, format.sample));
                            let r = at + width;
                            right.push(sample_at(bytes, r, format.sample));
                        }
                    }
                    analyser.packet(position, qpc, flags, &left, &right);
                    capture.ReleaseBuffer(frames).map_err(e("ReleaseBuffer"))?;
                }
            }
            client.Stop().map_err(e("Stop"))?;

            let report = analyser.finish();
            Ok(print_report(&report, args, f64::from(format.rate)))
        }
    }
}
