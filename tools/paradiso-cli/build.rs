// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! With the `pipewire` feature on Linux: refuses, with a plain message,
//! a PipeWire older than the card needs. The card reads each buffer's
//! `requested` (what PipeWire's converter asks of a recording card),
//! which PipeWire's headers give from 0.3.50; with older headers the
//! build would otherwise fail deep in the `pipewire` crate. Where
//! pkg-config cannot say, the check is left to that build.

use std::process::Command;

/// The oldest PipeWire the card is built against.
const LEAST: (u32, u32, u32) = (0, 3, 50);

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    if !linux || std::env::var_os("CARGO_FEATURE_PIPEWIRE").is_none() {
        return;
    }
    // Cross-compiling, the host's pkg-config says nothing of the target's
    // PipeWire: leave the check to the build.
    if std::env::var("HOST").ok() != std::env::var("TARGET").ok() {
        return;
    }
    let pkg_config = std::env::var_os("PKG_CONFIG").unwrap_or_else(|| "pkg-config".into());
    let Ok(out) = Command::new(pkg_config)
        .args(["--modversion", "libpipewire-0.3"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let found = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let Some(version) = version(&found) else {
        return;
    };
    if version < LEAST {
        panic!(
            "the `pipewire` feature needs PipeWire {}.{}.{} or later (its development \
             headers); pkg-config finds {found}. Build without the feature, or with a newer \
             PipeWire.",
            LEAST.0, LEAST.1, LEAST.2
        );
    }
}

/// Major, minor and micro of a version such as "1.6.12" or "1.7.0-rc1"
/// (each part's leading digits); none when the first two cannot be read.
fn version(found: &str) -> Option<(u32, u32, u32)> {
    let mut parts = found.split('.').map(|part| {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    });
    let major = parts.next()??;
    let minor = parts.next()??;
    let micro = parts.next().flatten().unwrap_or(0);
    Some((major, minor, micro))
}
