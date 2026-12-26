// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! For `scripts/unicast-ptp-lab.sh`: a clock that serves by address in a
//! network namespace. `anyway ptp --ptp-unicast-serve` serves on a link
//! known to be wired only, which the virtual links of a namespace are not,
//! so this takes them for one, as the tests do. PTP domain 110.
//!
//! Usage: unicast_server INTERFACE-ADDRESS PRIORITY1 [CLIENT-ADDRESS...]
//! With MULTICAST_ONLY=1 in the environment it serves the groups alone.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use anyway_stream::net::{local_now_ns, system_tai_ns, LinkKind};
use anyway_stream::proto::ptp;
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
use anyway_stream::ptp_unicast::UnicastClients;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let interface: Ipv4Addr = args.next().ok_or("no interface address")?.parse()?;
    let priority1: u8 = args.next().ok_or("no priority1")?.parse()?;
    let clients: Vec<IpAddr> = args.map(|a| a.parse()).collect::<Result<_, _>>()?;
    let mut config = PtpConfig::prefer(110, priority1);
    if std::env::var_os("MULTICAST_ONLY").is_none() {
        config.unicast.serve = true;
        config.unicast.clients = UnicastClients::new(&clients)?;
    }
    let network = TestNetwork {
        group: ptp::MULTICAST,
        event_port: ptp::EVENT_PORT,
        general_port: ptp::GENERAL_PORT,
        link: Some(LinkKind::Wired),
    };
    let service = PtpService::start_for_test(interface, config, network)?;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let status = service.status();
        let off = service
            .clock()
            .map(|model| model.ptp_ns(local_now_ns()) - system_tai_ns());
        println!(
            "{:?} locked={} minus_system_tai_ns={off:?}; {}",
            status.role,
            status.locked(),
            service.unicast_serving().unwrap_or_default()
        );
    }
}
