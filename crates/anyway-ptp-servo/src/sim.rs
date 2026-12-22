// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A simulator of one follower clock steered by a servo: an oscillator
//! model, a network between leader and follower, timestamp noise, and
//! events (a temperature step, a path change, a leader time step, an
//! outage). It knows the true error at every tick, which a bench cannot
//! see without a second reference.
//!
//! Every random draw comes from a seeded generator (xoshiro256**) and every
//! function from [`crate::math`], so a run gives the same bits on every
//! system: `RESULTS.md` is checked against it in CI.
//!
//! The model per tick of `dt` seconds (the Sync interval):
//!
//! * oscillator frequency error `y = y0 + aging t + w + temp(t)` (ppb),
//!   with `w` a random walk of variance `3 (1e9 σ_rwfm(1 s))² dt` per tick
//!   and `temp` an exponential approach to a step;
//! * phase `theta += (y + adjustment) dt + white FM`, the white FM of
//!   variance `(1e9 σ_wfm(1 s))² dt` ns²;
//! * a Sync leaves at the tick and takes `base + asymmetry/2 + PDV`; its
//!   Delay_Req leaves half an interval later and takes
//!   `base - asymmetry/2 + PDV`; either may be lost; stamps carry Gaussian noise and, for
//!   software receive stamps, a late tail;
//! * in PPS mode (ts2phc's case) the sample is the true error plus jitter.

use crate::math::{exp, ln, sqrt};
use crate::{DelayFilter, Exchange, Sample, Servo, ServoState, StampSource, StepPolicy};

/// A seeded generator (xoshiro256**, seeded through splitmix64).
#[derive(Clone, Debug)]
pub struct Rng {
    s: [u64; 4],
}

impl Rng {
    /// A generator from a seed.
    pub fn new(seed: u64) -> Self {
        let mut z = seed;
        let mut next = || {
            z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        };
        Rng {
            s: [next(), next(), next(), next()],
        }
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    /// Uniform in [0, 1).
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// Standard normal (Marsaglia's polar method).
    pub fn gauss(&mut self) -> f64 {
        loop {
            let u = 2.0 * self.uniform() - 1.0;
            let v = 2.0 * self.uniform() - 1.0;
            let s = u * u + v * v;
            if s > 0.0 && s < 1.0 {
                return u * sqrt(-2.0 * ln(s) / s);
            }
        }
    }

    /// Exponential with the given mean.
    pub fn exponential(&mut self, mean: f64) -> f64 {
        -mean * ln(1.0 - self.uniform())
    }

    /// True with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && self.uniform() < p
    }
}

/// A temperature step: the frequency moves by `delta_ppb`, approached
/// exponentially with time constant `tau_s`, from `at_s`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TempStep {
    /// When it starts, seconds from the start of the run.
    pub at_s: f64,
    /// How far the frequency moves, ppb.
    pub delta_ppb: f64,
    /// The thermal time constant, seconds.
    pub tau_s: f64,
}

/// The follower's oscillator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Oscillator {
    /// What it is, for tables.
    pub name: &'static str,
    /// Frequency error at the start, ppb.
    pub y0_ppb: f64,
    /// White frequency noise, as Allan deviation at 1 s.
    pub wfm_adev_1s: f64,
    /// Random-walk frequency noise, as Allan deviation at 1 s.
    pub rwfm_adev_1s: f64,
    /// Linear frequency drift (aging), ppb per second.
    pub aging_ppb_per_s: f64,
    /// A temperature step, if any.
    pub temp_step: Option<TempStep>,
}

impl Oscillator {
    /// A plain crystal of the kind on a NIC or a single-board computer
    /// (model values, not a datasheet): 15 ppm off, σ_y(1 s) 3e-10 white
    /// FM, 1e-10 random-walk FM (temperature wander), no aging term.
    pub fn crystal() -> Self {
        Oscillator {
            name: "crystal",
            y0_ppb: 15_000.0,
            wfm_adev_1s: 3e-10,
            rwfm_adev_1s: 1e-10,
            aging_ppb_per_s: 0.0,
            temp_step: None,
        }
    }

    /// A TCXO (model values): 1.5 ppm off, σ_y(1 s) 1e-10 white FM, 1e-11
    /// random-walk FM, aging 3e-5 ppb/s (about 1 ppm a year).
    pub fn tcxo() -> Self {
        Oscillator {
            name: "TCXO",
            y0_ppb: 1_500.0,
            wfm_adev_1s: 1e-10,
            rwfm_adev_1s: 1e-11,
            aging_ppb_per_s: 3e-5,
            temp_step: None,
        }
    }

    /// The same with a temperature step.
    pub fn with_temp_step(mut self, step: TempStep) -> Self {
        self.temp_step = Some(step);
        self
    }
}

/// Packet delay variation added to the base delay, ns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pdv {
    /// None.
    None,
    /// Gaussian, clipped at zero.
    Gaussian {
        /// Standard deviation, ns.
        std_ns: f64,
    },
    /// Exponential (queueing behind other traffic).
    Exponential {
        /// Mean, ns.
        mean_ns: f64,
    },
    /// Exponential, plus bursts of a much longer exponential delay.
    Bursty {
        /// The usual mean, ns.
        mean_ns: f64,
        /// Probability that a packet falls in a burst.
        burst_p: f64,
        /// The mean in a burst, ns.
        burst_mean_ns: f64,
    },
}

impl Pdv {
    fn draw(&self, rng: &mut Rng) -> f64 {
        match *self {
            Pdv::None => 0.0,
            Pdv::Gaussian { std_ns } => (std_ns * rng.gauss()).max(0.0),
            Pdv::Exponential { mean_ns } => rng.exponential(mean_ns),
            Pdv::Bursty {
                mean_ns,
                burst_p,
                burst_mean_ns,
            } => {
                let base = rng.exponential(mean_ns);
                if rng.chance(burst_p) {
                    base + rng.exponential(burst_mean_ns)
                } else {
                    base
                }
            }
        }
    }
}

/// The path between leader and follower.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Network {
    /// Fixed one-way delay, ns.
    pub base_delay_ns: f64,
    /// Leader-to-follower minus follower-to-leader, ns (invisible to any
    /// servo: it biases the offset by half of it).
    pub asymmetry_ns: f64,
    /// Delay variation, leader to follower.
    pub pdv_down: Pdv,
    /// Delay variation, follower to leader.
    pub pdv_up: Pdv,
    /// Probability that a Sync (and so its sample) is lost.
    pub sync_loss: f64,
    /// Probability that a Delay_Req or its response is lost.
    pub delay_loss: f64,
}

impl Network {
    /// One switch, lightly loaded: 2 µs, exponential PDV of mean 50 ns.
    pub fn lan() -> Self {
        Network {
            base_delay_ns: 2_000.0,
            asymmetry_ns: 0.0,
            pdv_down: Pdv::Exponential { mean_ns: 50.0 },
            pdv_up: Pdv::Exponential { mean_ns: 50.0 },
            sync_loss: 0.0,
            delay_loss: 0.0,
        }
    }
}

/// Timestamp noise of one side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StampNoise {
    /// Gaussian standard deviation, ns.
    pub std_ns: f64,
    /// Mean of an exponential lateness of receive stamps, ns (interrupt
    /// and scheduling latency of software stamps).
    pub rx_late_mean_ns: f64,
}

impl StampNoise {
    /// A NIC's hardware stamps (model: 4 ns).
    pub fn hardware() -> Self {
        StampNoise {
            std_ns: 4.0,
            rx_late_mean_ns: 0.0,
        }
    }

    /// Kernel software stamps (model: 500 ns, receive late by 2 µs mean).
    pub fn software() -> Self {
        StampNoise {
            std_ns: 500.0,
            rx_late_mean_ns: 2_000.0,
        }
    }

    fn tx(&self, rng: &mut Rng) -> f64 {
        self.std_ns * rng.gauss()
    }

    fn rx(&self, rng: &mut Rng) -> f64 {
        let late = if self.rx_late_mean_ns > 0.0 {
            rng.exponential(self.rx_late_mean_ns)
        } else {
            0.0
        };
        self.std_ns * rng.gauss() + late
    }
}

/// Where the samples come from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// PTP over the network (Sync, Follow_Up, Delay_Req, Delay_Resp).
    Ptp {
        /// The follower's stamps.
        follower: StampNoise,
        /// The leader's stamps.
        leader: StampNoise,
        /// The delay filter's window (ptp4l: 10).
        delay_window: usize,
    },
    /// A pulse per second timestamped on the steered clock (ts2phc).
    Pps {
        /// Jitter of the pulse and its stamp, ns.
        jitter_ns: f64,
    },
    /// An NTP client/server exchange (RFC 5905 section 8): the request
    /// leaves at the tick, the server answers `turnaround_ns` after it
    /// arrives, and the sample is the exchange's own offset and delay
    /// (no delay filter: NTP's clock filter is upstream of the servo).
    Ntp {
        /// The client's stamps (kernel software stamps on a host).
        client: StampNoise,
        /// The server's stamps.
        server: StampNoise,
        /// Time in the server between its receive and transmit stamps, ns.
        turnaround_ns: f64,
    },
}

/// Something that happens during a run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// The path delay changes by `delta_ns` both ways (a new route).
    DelayStep {
        /// When, seconds.
        at_s: f64,
        /// By how much, ns.
        delta_ns: f64,
    },
    /// The leader's time jumps by `delta_ns` (a grandmaster change, a
    /// GNSS jump).
    LeaderStep {
        /// When, seconds.
        at_s: f64,
        /// By how much, ns.
        delta_ns: f64,
    },
    /// No packets (or pulses) between `from_s` and `to_s`: holdover.
    Outage {
        /// From, seconds.
        from_s: f64,
        /// To, seconds.
        to_s: f64,
    },
}

impl Event {
    /// When it starts.
    pub fn start_s(&self) -> f64 {
        match *self {
            Event::DelayStep { at_s, .. } | Event::LeaderStep { at_s, .. } => at_s,
            Event::Outage { from_s, .. } => from_s,
        }
    }
}

/// A whole run's description.
#[derive(Clone, Debug, PartialEq)]
pub struct Scenario {
    /// A short name.
    pub name: &'static str,
    /// What it shows.
    pub description: &'static str,
    /// How long, seconds.
    pub duration_s: f64,
    /// Sync (or pulse) interval, seconds.
    pub interval_s: f64,
    /// The stamp source the servo is told of.
    pub source: StampSource,
    /// The follower's oscillator.
    pub oscillator: Oscillator,
    /// The oscillator the Kalman servo is told it has (its datasheet):
    /// normally the same, different to show a wrong datasheet's cost.
    pub stated: Oscillator,
    /// The path.
    pub network: Network,
    /// Where samples come from.
    pub mode: Mode,
    /// Events.
    pub events: Vec<Event>,
    /// The step policy both servos are given.
    pub steps: StepPolicy,
    /// Local minus leader at the start, ns.
    pub initial_offset_ns: f64,
    /// Seconds after the start before steady-state figures count.
    pub warmup_s: f64,
}

/// What a run produced.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trace {
    /// The tick, seconds.
    pub dt_s: f64,
    /// True time error (local minus leader), ns, at every tick, before the
    /// tick's sample is acted on.
    pub tie_ns: Vec<f64>,
    /// The frequency set after every tick, ppb.
    pub freq_ppb: Vec<f64>,
    /// Steps the servo made: (seconds, ns).
    pub steps: Vec<(f64, f64)>,
    /// For each outage: (length s, error at its end ns, the servo's
    /// one-sigma prediction ns).
    pub holdovers: Vec<(f64, f64, Option<f64>)>,
    /// Samples given to the servo.
    pub samples: u64,
    /// Every sample with the servo's answer, as ptp4l would log it.
    pub log: Vec<SampleRecord>,
}

/// One sample and the decision on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleRecord {
    /// Seconds from the start.
    pub t_s: f64,
    /// The measured offset, ns.
    pub offset_ns: f64,
    /// The path delay used, ns.
    pub delay_ns: Option<f64>,
    /// The servo's state.
    pub state: ServoState,
    /// The frequency set, ppb (positive = faster).
    pub freq_ppb: f64,
}

/// The standard model of a crystal follower with hardware stamps on a
/// LAN at 8 Syncs a second (the AES67 media profile's default
/// logSyncInterval of -3, AES67-2023 A.2.2), for building scenarios from.
pub fn base(name: &'static str, description: &'static str) -> Scenario {
    Scenario {
        name,
        description,
        duration_s: 3_600.0,
        interval_s: 0.125,
        source: StampSource::Hardware,
        oscillator: Oscillator::crystal(),
        stated: Oscillator::crystal(),
        network: Network::lan(),
        mode: Mode::Ptp {
            follower: StampNoise::hardware(),
            leader: StampNoise::hardware(),
            delay_window: 10,
        },
        events: Vec::new(),
        steps: StepPolicy {
            max_freq_ppb: 500_000.0,
            ..StepPolicy::default()
        },
        initial_offset_ns: 150_000.0,
        warmup_s: 300.0,
    }
}

/// The scenarios CI runs and `RESULTS.md` reports.
pub fn standard_scenarios() -> Vec<Scenario> {
    let mut v = Vec::new();

    let mut s = base(
        "hw-tcxo-lan",
        "TCXO, hardware stamps, one lightly loaded switch",
    );
    s.oscillator = Oscillator::tcxo();
    s.stated = Oscillator::tcxo();
    v.push(s);

    v.push(base(
        "hw-xo-lan",
        "crystal, hardware stamps, one lightly loaded switch",
    ));

    let mut s = base(
        "hw-xo-lan-told-tcxo",
        "as hw-xo-lan, but the Kalman servo is told the oscillator is the TCXO (a wrong datasheet)",
    );
    s.stated = Oscillator::tcxo();
    v.push(s);

    let mut s = base(
        "hw-xo-loaded",
        "crystal, hardware stamps, loaded switch without PTP support (PDV 2 µs mean, bursts), 1 % loss",
    );
    let pdv = Pdv::Bursty {
        mean_ns: 2_000.0,
        burst_p: 0.02,
        burst_mean_ns: 50_000.0,
    };
    s.network.pdv_down = pdv;
    s.network.pdv_up = pdv;
    s.network.sync_loss = 0.01;
    s.network.delay_loss = 0.01;
    v.push(s);

    let mut s = base(
        "sw-xo-lan",
        "crystal, software stamps, one lightly loaded switch",
    );
    s.source = StampSource::Software;
    s.mode = Mode::Ptp {
        follower: StampNoise::software(),
        leader: StampNoise::software(),
        delay_window: 10,
    };
    v.push(s);

    let mut s = base(
        "hw-xo-temp",
        "crystal, hardware stamps, +500 ppb temperature step (τ 120 s) at 1200 s",
    );
    s.oscillator = Oscillator::crystal().with_temp_step(TempStep {
        at_s: 1_200.0,
        delta_ppb: 500.0,
        tau_s: 120.0,
    });
    v.push(s);

    let mut s = base(
        "hw-xo-loss",
        "crystal, hardware stamps, 20 % of Syncs and Delay_Reqs lost",
    );
    s.network.sync_loss = 0.2;
    s.network.delay_loss = 0.2;
    v.push(s);

    let mut s = base(
        "hw-xo-delay-step",
        "crystal, hardware stamps, path delay +10 µs both ways at 1200 s",
    );
    s.events.push(Event::DelayStep {
        at_s: 1_200.0,
        delta_ns: 10_000.0,
    });
    v.push(s);

    let mut s = base(
        "hw-xo-leader-step",
        "crystal, hardware stamps, leader time +100 µs at 1200 s (no later steps, as ptp4l's default)",
    );
    s.events.push(Event::LeaderStep {
        at_s: 1_200.0,
        delta_ns: 100_000.0,
    });
    v.push(s);

    let mut s = base(
        "hw-xo-asym",
        "crystal, hardware stamps, 400 ns asymmetry (both servos see −200 ns they cannot remove)",
    );
    s.network.asymmetry_ns = 400.0;
    v.push(s);

    let mut s = base(
        "hw-tcxo-holdover",
        "TCXO, hardware stamps, no packets for 30 min from 1200 s",
    );
    s.oscillator = Oscillator::tcxo();
    s.stated = Oscillator::tcxo();
    s.events.push(Event::Outage {
        from_s: 1_200.0,
        to_s: 3_000.0,
    });
    v.push(s);

    let mut s = base(
        "pps-tcxo",
        "ts2phc's case: a 1 PPS on the steered clock, 10 ns jitter, TCXO",
    );
    s.oscillator = Oscillator::tcxo();
    s.stated = Oscillator::tcxo();
    s.interval_s = 1.0;
    s.mode = Mode::Pps { jitter_ns: 10.0 };
    v.push(s);

    v
}

/// The system clock of a Raspberry Pi, as Stream's `phc_tools` models it
/// (measured on a Pi 5 against its PHC, 2026-12-21, to 128 s): white FM
/// 1e-9 and random-walk FM 3e-9 at 1 s, 15 ppm off. Beyond 128 s the
/// figures are an extrapolation: UNVERIFIED.
pub fn pi_system_clock() -> Oscillator {
    Oscillator {
        name: "Pi system clock",
        y0_ppb: 15_000.0,
        wfm_adev_1s: 1e-9,
        rwfm_adev_1s: 3e-9,
        aging_ppb_per_s: 0.0,
        temp_step: None,
    }
}

/// A host's system clock disciplined by NTP at a poll interval of
/// `poll_s` seconds over `network` (model values), for the NTP daemon's
/// question: does the servo hold at NTP's long intervals? Not part of
/// [`standard_scenarios`] (and so not of `RESULTS.md`).
pub fn ntp_scenario(
    name: &'static str,
    description: &'static str,
    poll_s: f64,
    network: Network,
) -> Scenario {
    let mut s = base(name, description);
    s.interval_s = poll_s;
    s.duration_s = 400.0 * poll_s;
    s.warmup_s = 60.0 * poll_s;
    s.source = StampSource::Software;
    s.oscillator = pi_system_clock();
    s.stated = pi_system_clock();
    s.network = network;
    s.mode = Mode::Ntp {
        client: StampNoise::software(),
        server: StampNoise::software(),
        turnaround_ns: 20_000.0,
    };
    s.initial_offset_ns = 5_000_000.0;
    s
}

/// An NTP server on the same LAN: 100 µs each way, exponential delay
/// variation of mean 20 µs.
pub fn ntp_lan() -> Network {
    Network {
        base_delay_ns: 100_000.0,
        asymmetry_ns: 0.0,
        pdv_down: Pdv::Exponential { mean_ns: 20_000.0 },
        pdv_up: Pdv::Exponential { mean_ns: 20_000.0 },
        sync_loss: 0.0,
        delay_loss: 0.0,
    }
}

/// An NTP server across the internet: 10 ms each way, 200 µs of
/// asymmetry, exponential delay variation of mean 1 ms with 2 % bursts of
/// mean 20 ms, 1 % of exchanges lost.
pub fn ntp_internet() -> Network {
    let pdv = Pdv::Bursty {
        mean_ns: 1_000_000.0,
        burst_p: 0.02,
        burst_mean_ns: 20_000_000.0,
    };
    Network {
        base_delay_ns: 10_000_000.0,
        asymmetry_ns: 200_000.0,
        pdv_down: pdv,
        pdv_up: pdv,
        sync_loss: 0.01,
        delay_loss: 0.0,
    }
}

/// Runs a scenario with a servo, from a seed.
pub fn run(sc: &Scenario, servo: &mut dyn Servo, seed: u64) -> Trace {
    let mut rng = Rng::new(seed);
    let dt = sc.interval_s;
    let dt_ns = (dt * 1e9) as i64;
    let ticks = (sc.duration_s / dt) as usize;
    servo.set_interval(dt);

    let osc = sc.oscillator;
    let q1 = sqrt((1e9 * osc.wfm_adev_1s) * (1e9 * osc.wfm_adev_1s) * dt);
    let q2 = sqrt(3.0 * (1e9 * osc.rwfm_adev_1s) * (1e9 * osc.rwfm_adev_1s) * dt);

    let mut theta = sc.initial_offset_ns;
    let mut walk = 0.0;
    let mut adj = servo.freq_ppb();
    let mut leader_offset = 0.0;
    let mut base_delay = sc.network.base_delay_ns;
    let mut filter = match sc.mode {
        Mode::Ptp { delay_window, .. } => DelayFilter::new(delay_window),
        Mode::Pps { .. } | Mode::Ntp { .. } => DelayFilter::new(1),
    };
    let mut fired = vec![false; sc.events.len()];
    let mut outage_open: Option<f64> = None;

    let mut trace = Trace {
        dt_s: dt,
        tie_ns: Vec::with_capacity(ticks),
        freq_ppb: Vec::with_capacity(ticks),
        ..Trace::default()
    };

    for k in 0..ticks {
        let t = k as f64 * dt;
        let t_ns = k as i64 * dt_ns;
        let mut in_outage = false;
        for (i, ev) in sc.events.iter().enumerate() {
            match *ev {
                Event::DelayStep { at_s, delta_ns } if !fired[i] && t >= at_s => {
                    base_delay += delta_ns;
                    fired[i] = true;
                }
                Event::LeaderStep { at_s, delta_ns } if !fired[i] && t >= at_s => {
                    leader_offset += delta_ns;
                    fired[i] = true;
                }
                Event::Outage { from_s, to_s } if t >= from_s && t < to_s => in_outage = true,
                _ => {}
            }
        }
        let err = theta - leader_offset;
        trace.tie_ns.push(err);

        if in_outage {
            if outage_open.is_none() {
                outage_open = Some(t);
                // Samples stopped: what a caller does on its timeout.
                adj = servo.enter_holdover();
            }
        } else {
            if let Some(from) = outage_open.take() {
                let len = t - from;
                trace.holdovers.push((len, err, servo.uncertainty(len)));
            }
            let sample = match sc.mode {
                Mode::Pps { jitter_ns } => Some(Sample {
                    local_ns: t_ns + theta as i64,
                    offset_ns: err + jitter_ns * rng.gauss(),
                    delay_ns: None,
                    source: sc.source,
                }),
                Mode::Ntp {
                    client,
                    server,
                    turnaround_ns,
                } => {
                    let net = sc.network;
                    if rng.chance(net.sync_loss) || rng.chance(net.delay_loss) {
                        None
                    } else {
                        let down =
                            base_delay + net.asymmetry_ns / 2.0 + net.pdv_down.draw(&mut rng);
                        let up = base_delay - net.asymmetry_ns / 2.0 + net.pdv_up.draw(&mut rng);
                        // T1 and T4 on the local clock, T2 and T3 on the
                        // leader's, all in true time from the tick.
                        let t1 = theta + client.tx(&mut rng);
                        let t2 = down + leader_offset + server.rx(&mut rng);
                        let t3 = down + turnaround_ns + leader_offset + server.tx(&mut rng);
                        let t4 = down + turnaround_ns + up + theta + client.rx(&mut rng);
                        // Local minus leader: the negative of RFC 5905's theta.
                        let offset = ((t1 - t2) + (t4 - t3)) / 2.0;
                        let delay = (t4 - t1) - (t3 - t2);
                        Some(Sample {
                            local_ns: t_ns + theta as i64,
                            offset_ns: offset,
                            delay_ns: Some(delay),
                            source: sc.source,
                        })
                    }
                }
                Mode::Ptp {
                    follower, leader, ..
                } => {
                    let net = sc.network;
                    let sync_lost = rng.chance(net.sync_loss);
                    let delay_lost = rng.chance(net.delay_loss);
                    let down = base_delay + net.asymmetry_ns / 2.0 + net.pdv_down.draw(&mut rng);
                    let up = base_delay - net.asymmetry_ns / 2.0 + net.pdv_up.draw(&mut rng);
                    let half = dt_ns / 2;
                    let t1 = t_ns + round(leader_offset + leader.tx(&mut rng));
                    let t2 = t_ns + round(down + theta + follower.rx(&mut rng));
                    let t3 = t_ns + half + round(theta + follower.tx(&mut rng));
                    let t4 = t_ns + half + round(up + leader_offset + leader.rx(&mut rng));
                    if !delay_lost {
                        filter.push(
                            Exchange {
                                t1,
                                t2,
                                t3,
                                t4,
                                sync_correction_ns: 0.0,
                                delay_correction_ns: 0.0,
                            }
                            .raw_delay_ns(),
                        );
                    }
                    if sync_lost {
                        None
                    } else {
                        // Whole nanoseconds, as ptp4l computes them (and
                        // prints them: so a simulated run written as a log
                        // replays exactly).
                        filter.sample(t1, t2, 0.0, sc.source).map(|mut s| {
                            s.offset_ns = round(s.offset_ns) as f64;
                            s.delay_ns = s.delay_ns.map(|d| round(d) as f64);
                            s
                        })
                    }
                }
            };
            if let Some(s) = sample {
                trace.samples += 1;
                let d = servo.sample(&s);
                trace.log.push(SampleRecord {
                    t_s: t,
                    offset_ns: s.offset_ns,
                    delay_ns: s.delay_ns,
                    state: d.state,
                    freq_ppb: d.freq_ppb,
                });
                if d.state == ServoState::Jump {
                    theta += d.step_ns;
                    trace.steps.push((t, d.step_ns));
                }
                adj = d.freq_ppb;
            }
        }
        trace.freq_ppb.push(adj);

        // The oscillator over the next tick.
        let mut y = osc.y0_ppb + osc.aging_ppb_per_s * t + walk;
        if let Some(ts) = osc.temp_step {
            if t >= ts.at_s {
                y += ts.delta_ppb * (1.0 - exp(-(t - ts.at_s) / ts.tau_s));
            }
        }
        theta += (y + adj) * dt + q1 * rng.gauss();
        walk += q2 * rng.gauss();
    }
    trace
}

fn round(x: f64) -> i64 {
    if x >= 0.0 {
        (x + 0.5) as i64
    } else {
        (x - 0.5) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generator_is_repeatable_and_roughly_normal() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        assert_eq!(a.next_u64(), b.next_u64());
        let n = 100_000;
        let (mut s1, mut s2) = (0.0, 0.0);
        for _ in 0..n {
            let g = a.gauss();
            s1 += g;
            s2 += g * g;
        }
        let mean = s1 / n as f64;
        let var = s2 / n as f64 - mean * mean;
        assert!(
            mean.abs() < 0.02 && (var - 1.0).abs() < 0.02,
            "{mean} {var}"
        );
    }

    #[test]
    fn a_free_running_crystal_drifts_at_its_frequency() {
        struct Nothing;
        impl Servo for Nothing {
            fn sample(&mut self, _: &Sample) -> crate::Decision {
                crate::Decision {
                    state: ServoState::Unlocked,
                    freq_ppb: 0.0,
                    step_ns: 0.0,
                }
            }
            fn set_interval(&mut self, _: f64) {}
            fn reset(&mut self) {}
            fn freq_ppb(&self) -> f64 {
                0.0
            }
            fn estimate(&self) -> Option<crate::Estimate> {
                None
            }
            fn uncertainty(&self, _: f64) -> Option<f64> {
                None
            }
            fn kind(&self) -> crate::ServoKind {
                crate::ServoKind::Pi
            }
        }
        let mut sc = base("t", "t");
        sc.duration_s = 10.0;
        sc.initial_offset_ns = 0.0;
        let tr = run(&sc, &mut Nothing, 1);
        let last = *tr.tie_ns.last().unwrap();
        // 15 ppm for 10 s less one tick: about 149 µs.
        assert!((last - 15_000.0 * (10.0 - 0.125)).abs() < 100.0, "{last}");
    }
}
