// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp audio`: the network card's clock follows the audio leader, for
//! programs that read it (PipeWire's AES67, Inferno). NTP keeps the time of
//! day. Linux with systemd.
//!
//! Without a word after it, it looks and changes nothing (`look`). `on`
//! installs a service that follows from every start, and `off` takes back
//! exactly what `on` wrote (`setup`). The service itself is `run`
//! (`service`), with a local socket that says whom it follows (`socket`).
//! What is said stands in `words`; how the clock stands is said by
//! `anyway ptp status`'s own judge.

/// Says a line on standard output. Where nobody takes it any more (`| head`),
/// the work goes on: a program that ends there would leave it half done.
#[cfg(target_os = "linux")]
macro_rules! tell {
    ($($words:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($words)*);
    }};
}

#[cfg(target_os = "linux")]
mod askers;
#[cfg(target_os = "linux")]
mod careful;
#[cfg(target_os = "linux")]
mod chrony;
#[cfg(target_os = "linux")]
mod look;
#[cfg(target_os = "linux")]
mod service;
#[cfg(target_os = "linux")]
mod setup;
#[cfg(target_os = "linux")]
mod socket;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(target_os = "linux")]
mod words;

use clap::{Args, Subcommand};

use crate::{InterfaceArg, Result};

/// `anyway ptp audio`.
#[derive(Args, Debug)]
pub struct AudioArgs {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand, Debug, Clone, Copy)]
enum Action {
    /// Set it up, after saying what that is and asking: a service that lets
    /// the card's clock follow the leader from every start. Needs root
    On {
        /// Do not ask
        #[arg(long)]
        yes: bool,
    },
    /// How it stands. Exit status 0 when the card's clock follows, 3 when
    /// not, 1 when it is not set up or its service does not run
    Status,
    /// Take back everything that `on` set up. Needs root
    Off,
    /// What the service runs
    #[command(hide = true)]
    Run,
}

/// Runs the command on the interface given, if one is, in PTP domain
/// `domain`. Gives the exit status.
#[cfg(target_os = "linux")]
pub fn run(args: &AudioArgs, interface: Option<&InterfaceArg>, domain: Option<u8>) -> Result<i32> {
    if domain.is_some_and(|domain| domain > 127) {
        return Err("--domain is 0 to 127 here".into());
    }
    let name = interface.map(InterfaceArg::name).transpose()?;
    match args.action {
        None => look::command(name, domain),
        Some(Action::On { yes }) => setup::on_command(name, domain, yes),
        Some(Action::Status) => setup::status_command(),
        Some(Action::Off) => setup::off_command(),
        Some(Action::Run) => {
            let name = name.ok_or("`anyway ptp audio run` needs --interface")?;
            service::run(&name, domain.unwrap_or(0))
        }
    }
}

/// It is for Linux: elsewhere no program can set a card's clock this way.
#[cfg(not(target_os = "linux"))]
pub fn run(
    _args: &AudioArgs,
    _interface: Option<&InterfaceArg>,
    _domain: Option<u8>,
) -> Result<i32> {
    Err("`anyway ptp audio` is for Linux: it sets the network card's clock (/dev/ptpN)".into())
}
