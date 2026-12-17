// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso-card-win`: the stage 2 test owner for the Paradiso Windows
//! sound card. It opens the card's control device (`\\.\ParadisoCard`,
//! Administrators or SYSTEM only), attaches the shared region with the
//! pending ATTACH request, and then:
//!
//! - `status`: prints the card's QUERY answer;
//! - `loop`: copies the output ring into the input ring `--delay` frames
//!   later, so what a program plays to the render endpoint comes back,
//!   sample for sample, on the capture endpoint; it attaches again whenever
//!   the card ends the attachment (device restart, channel change);
//! - `steer`: `loop`, while publishing the clock target at the given ratios
//!   in turn and logging each zero timestamp the card publishes;
//! - `fuzz`: a hostile owner: random bytes over the whole region, and
//!   malformed, repeated and cancelled I/O controls on other handles.
//!
//! Exit status 0 = ran to the end, 1 = a check failed, 2 = could not run.

#![cfg_attr(not(windows), allow(dead_code))]

mod abi;
mod plan;
#[cfg(windows)]
mod win;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(version, about)]
pub struct Args {
    #[command(subcommand)]
    pub mode: Mode,
}

#[derive(Subcommand, Debug)]
pub enum Mode {
    /// Print the card's state (QUERY).
    Status,
    /// Loop the output ring back into the input ring.
    Loop(LoopArgs),
    /// Loop, and steer the card clock through a list of ratios.
    Steer(SteerArgs),
    /// Hostile owner: random region writes and malformed I/O controls.
    Fuzz(FuzzArgs),
}

#[derive(clap::Args, Debug, Clone)]
pub struct LoopArgs {
    /// Frames between an output frame and the input frame it is copied to.
    #[arg(long, default_value_t = 2400)]
    pub delay: u64,
    /// Seconds to run (0: until killed).
    #[arg(long, default_value_t = 0)]
    pub seconds: u64,
}

#[derive(clap::Args, Debug, Clone)]
pub struct SteerArgs {
    #[command(flatten)]
    pub looping: LoopArgs,
    /// Ratios to steer to, in ppm from nominal, in turn (comma separated;
    /// at most ±1000).
    #[arg(
        long,
        value_delimiter = ',',
        allow_hyphen_values = true,
        default_value = "100,-100,1000,-1000"
    )]
    pub ppm: Vec<f64>,
    /// Seconds to hold each ratio.
    #[arg(long, default_value_t = 60)]
    pub hold: u64,
    /// Seconds at nominal before the first ratio and after the last.
    #[arg(long, default_value_t = 20)]
    pub settle: u64,
}

#[derive(clap::Args, Debug, Clone)]
pub struct FuzzArgs {
    /// Seconds to run.
    #[arg(long, default_value_t = 1800)]
    pub seconds: u64,
    /// Random seed (0: from the clock).
    #[arg(long, default_value_t = 0)]
    pub seed: u64,
}

fn main() {
    let args = Args::parse();
    std::process::exit(run(&args));
}

#[cfg(not(windows))]
fn run(_args: &Args) -> i32 {
    eprintln!("paradiso-card-win: the control device needs Windows");
    2
}

#[cfg(windows)]
fn run(args: &Args) -> i32 {
    let result = match &args.mode {
        Mode::Status => win::status(),
        Mode::Loop(a) => win::owner(a, None),
        Mode::Steer(a) => match plan::Schedule::new(&a.ppm, a.hold, a.settle) {
            Ok(s) => win::owner(&a.looping, Some(s)),
            Err(e) => Err(e),
        },
        Mode::Fuzz(a) => win::fuzz(a),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("paradiso-card-win: {e}");
            2
        }
    }
}
