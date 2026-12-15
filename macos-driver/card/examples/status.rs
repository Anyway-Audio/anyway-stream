// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Prints what the installed card is doing: its shared memory, as a
//! watcher sees it, and the plug-in's own status text through Core Audio.
//!     cargo run --example status
use paradiso_card::control::plugin_status;
use paradiso_card::Card;

fn main() {
    match Card::watch() {
        Ok(card) => {
            let s = card.status();
            let owner = s
                .owner
                .map_or("none".to_string(), |p| format!("process {p}"));
            println!(
                "channels: {} in, {} out (generation {})",
                s.inputs, s.outputs, s.generation
            );
            println!("owner: {owner}");
            println!(
                "heads: output {}, input {}; input frames missing {}",
                s.output_head, s.input_head, s.input_missing
            );
            println!("rate: {:+.1} ppm; frame now {:.0}", s.ppm, card.frame_now());
        }
        Err(e) => println!("{e}"),
    }
    match plugin_status() {
        Ok(text) => println!("plug-in says: {text}"),
        Err(e) => println!("plug-in status: {e}"),
    }
}
