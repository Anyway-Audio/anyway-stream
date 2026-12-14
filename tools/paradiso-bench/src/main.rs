// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-bench`: two machines on one network test each other's PTP,
//! sending and receiving, and write one report.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use paradiso_bench::clock;
use paradiso_bench::control::DEFAULT_CONTROL_PORT;
use paradiso_bench::heard::{SapListener, SAP_WAIT};
use paradiso_bench::listen::{self, ListenConfig};
use paradiso_bench::plan::{PlanKind, PlanOptions, SOAK_DEFAULT_MINUTES};
use paradiso_bench::report::{self, Outcome, DEFAULT_REPORT};
use paradiso_bench::run::{self, RunConfig};
use paradiso_bench::subnet::PeerRule;
use paradiso_bench::wire::{MAX_SESSION_MINUTES, MAX_STREAM_SECONDS, MAX_TOKEN};

#[derive(Parser)]
#[command(
    name = "paradiso-bench",
    version,
    about = "Two machines on one network test each other's AES67 PTP, sending and receiving, \
             and write one report. The control channel is plain TCP: use it on a trusted LAN"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Plan {
    /// hello, ptp, then 30 s each way at 2 channels
    Quick,
    /// hello, ptp, then 10 min each way at 2 channels and 2 min at 8
    Standard,
    /// standard, then a long stream each way (--soak-minutes, default 60)
    Soak,
}

#[derive(Subcommand)]
enum Command {
    /// Wait for one peer at a time to run a plan against this machine
    Listen {
        /// This machine's address on the network to test (never 0.0.0.0)
        #[arg(long)]
        interface: Ipv4Addr,
        /// The control channel's TCP port
        #[arg(long, default_value_t = DEFAULT_CONTROL_PORT)]
        port: u16,
        /// A secret the runner must give (compared in constant time)
        #[arg(long, value_parser = parse_token)]
        token: Option<String>,
        /// Let this machine serve PTP as a clock of last resort (255/255)
        /// when no master is heard, on a wired link only. Without it, it
        /// only ever follows
        #[arg(long)]
        allow_serve: bool,
        /// End after one session; the exit status is 0 only if this
        /// side's own view of it passed (its clock locked, a stream each
        /// way ran to its end, every frame it checked exact)
        #[arg(long)]
        once: bool,
        /// End a session this many minutes after it connected, however
        /// busy: at most 60 (the default) without --token; with one, 25 h
        /// by default, at most 50 h
        #[arg(long, value_name = "MINUTES",
              value_parser = clap::value_parser!(u32).range(1..=MAX_SESSION_MINUTES as i64))]
        max_session: Option<u32>,
        /// Take a peer from any address, not only from --interface's own
        /// subnet
        #[arg(long)]
        allow_any_peer: bool,
    },
    /// Connect to a listener and run a plan; exit status 0 only if every
    /// step passed
    Run {
        /// This machine's address on the network to test
        #[arg(long)]
        interface: Ipv4Addr,
        /// The listener's address, with its port if not the default
        #[arg(long, value_parser = parse_peer)]
        peer: SocketAddrV4,
        #[arg(long, value_enum, default_value_t = Plan::Quick)]
        plan: Plan,
        /// Also write the report as key=value lines to this file (default
        /// paradiso-bench-report.txt). It holds addresses and clock
        /// identities: do not commit or publish it
        #[arg(long, value_name = "FILE", num_args = 0..=1, default_missing_value = DEFAULT_REPORT)]
        report: Option<PathBuf>,
        /// The listener's --token, if it has one
        #[arg(long, value_parser = parse_token)]
        token: Option<String>,
        /// Let this machine serve PTP as a clock of last resort (255/255)
        /// when no master is heard, on a wired link only
        #[arg(long)]
        allow_serve: bool,
        /// Run each stream of the quick and standard steps this long instead
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_STREAM_SECONDS as i64))]
        stream_seconds: Option<u32>,
        /// The soak's length each way (soak plan), at most 24 h. Over
        /// 15 min, both sides need --token
        #[arg(long, default_value_t = SOAK_DEFAULT_MINUTES,
              value_parser = clap::value_parser!(u32).range(1..=1440))]
        soak_minutes: u32,
        /// Reach a peer at any address, not only on --interface's own
        /// subnet
        #[arg(long)]
        allow_any_peer: bool,
    },
}

fn parse_token(text: &str) -> Result<String, String> {
    if text.is_empty() || text.len() > MAX_TOKEN {
        return Err(format!("a token is 1 to {MAX_TOKEN} characters"));
    }
    if !text.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("a token is printable ASCII with no spaces".into());
    }
    Ok(text.to_string())
}

fn parse_peer(text: &str) -> Result<SocketAddrV4, String> {
    text.parse::<SocketAddrV4>()
        .or_else(|_| {
            text.parse::<Ipv4Addr>()
                .map(|ip| SocketAddrV4::new(ip, DEFAULT_CONTROL_PORT))
        })
        .map_err(|_| "an IPv4 address, or address:port".to_string())
}

fn main() {
    let cli = Cli::parse();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || {
            if stop.swap(true, Ordering::Relaxed) {
                // A second Ctrl-C: leave now.
                std::process::exit(130);
            }
            eprintln!("Stopping (Ctrl-C again to leave at once)...");
        });
    }
    let say: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|line| eprintln!("{line}"));
    let fail = |error: String| -> ! {
        eprintln!("error: {error}");
        std::process::exit(2);
    };
    // SAP, listened to from the start (listening only), so that no stream
    // is sent to a group heard announced.
    let sap = |interface: Ipv4Addr| {
        SapListener::start(interface).unwrap_or_else(|error| {
            fail(format!(
                "could not listen to SAP announcements on {interface}: {error}"
            ))
        })
    };
    let code = match cli.command {
        Command::Listen {
            interface,
            port,
            token,
            allow_serve,
            once,
            max_session,
            allow_any_peer,
        } => {
            let max_session =
                listen::session_limit(max_session, token.is_some()).unwrap_or_else(|e| fail(e));
            let peers =
                PeerRule::for_interface(interface, allow_any_peer).unwrap_or_else(|e| fail(e));
            let sap = sap(interface);
            let config = ListenConfig {
                interface,
                port,
                token,
                allow_serve,
                starter: clock::real_starter(),
                stop,
                once,
                max_session,
                pause: listen::PAUSE,
                peers,
                heard: sap.heard.clone(),
                say,
                #[cfg(feature = "test-hooks")]
                faults: Default::default(),
            };
            match listen::listen(&config) {
                Ok(Some(end)) if once => i32::from(!end.passed()),
                Ok(_) => 0,
                Err(error) => {
                    eprintln!("error: {error}");
                    2
                }
            }
        }
        Command::Run {
            interface,
            peer,
            plan,
            report,
            token,
            allow_serve,
            stream_seconds,
            soak_minutes,
            allow_any_peer,
        } => {
            let peers =
                PeerRule::for_interface(interface, allow_any_peer).unwrap_or_else(|e| fail(e));
            let sap = sap(interface);
            let config = RunConfig {
                interface,
                peer,
                plan: match plan {
                    Plan::Quick => PlanKind::Quick,
                    Plan::Standard => PlanKind::Standard,
                    Plan::Soak => PlanKind::Soak,
                },
                options: PlanOptions {
                    stream_seconds,
                    soak_minutes,
                },
                token,
                allow_serve,
                starter: clock::real_starter(),
                stop,
                peers,
                heard: sap.heard.clone(),
                sap_wait: SAP_WAIT,
                say,
                #[cfg(feature = "test-hooks")]
                faults: Default::default(),
            };
            let result = run::run(&config);
            print!("{}", result.text());
            let mut code = i32::from(result.outcome() != Outcome::Pass);
            if let Some(path) = report {
                match report::write_private(&path, &result.machine()) {
                    Ok(()) => eprintln!(
                        "Report written to {} (it holds addresses and clock identities: do \
                         not commit or publish it).",
                        path.display()
                    ),
                    Err(error) => {
                        eprintln!("error: could not write {}: {error}", path.display());
                        code = 2;
                    }
                }
            }
            code
        }
    };
    std::process::exit(code);
}
