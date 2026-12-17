// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Each side's PTP clock: started following only unless `--allow-serve`,
//! never preferred as a grandmaster, and read for the report.

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use paradiso::net::{local_now_ns, LinkKind};
use paradiso::ordinary_clock::{NotServing, Role};
use paradiso::ptp_service::{PtpConfig, PtpService};

use crate::figures::{EventFigures, PtpFigures};

/// The PTP domain both sides use: AES67's default, and Dante's.
pub const DOMAIN: u8 = 0;

/// Starts a PTP clock on an interface; `allow_serve` is whether it may
/// serve as a clock of last resort. The tool's own uses the library's real
/// PTP ports; its tests use the library's loopback test hook.
pub type PtpStarter = Arc<dyn Fn(Ipv4Addr, bool) -> io::Result<PtpService> + Send + Sync>;

/// What a clock is asked to do: follow only, unless serving is allowed,
/// and then only as a clock of last resort (priority 255/255, which any
/// configured clock outranks), on a wired link. Never preferred.
pub fn config(allow_serve: bool) -> PtpConfig {
    if allow_serve {
        PtpConfig::serve_if_alone(DOMAIN)
    } else {
        PtpConfig::follow(DOMAIN)
    }
}

/// The real thing: PTP's own group and ports (which need privilege on
/// Linux; see the README).
pub fn real_starter() -> PtpStarter {
    Arc::new(|interface, allow_serve| PtpService::start_with(interface, config(allow_serve)))
}

/// For tests: the library's loopback test hook (loopback only, high
/// ports, a group of the test's own, multicast time to live 0). The link
/// is said to be wired, as loopback cannot say, so that a clock of last
/// resort may serve.
#[cfg(feature = "test-hooks")]
pub fn test_starter(network: paradiso::ptp_service::TestNetwork) -> PtpStarter {
    Arc::new(move |interface, allow_serve| {
        PtpService::start_for_test(interface, config(allow_serve), network)
    })
}

/// A running clock, and when it was started and first locked.
pub struct Clock {
    pub service: Arc<PtpService>,
    started_ns: i64,
    locked_ns: Mutex<Option<i64>>,
    /// Where the events were last read to: the library's cursor, and the
    /// last sequence number seen.
    events: Mutex<(u64, u64)>,
    /// The library's count of sleeps acted on when this clock started
    /// (it counts the process's record, so sleeps before it may show).
    resumes_at_start: u64,
}

impl Clock {
    pub fn start(
        starter: &PtpStarter,
        interface: Ipv4Addr,
        allow_serve: bool,
    ) -> io::Result<Clock> {
        let started_ns = local_now_ns();
        let service = starter(interface, allow_serve)?;
        let resumes_at_start = service.status().resumes;
        Ok(Clock {
            service: Arc::new(service),
            started_ns,
            locked_ns: Mutex::new(None),
            events: Mutex::new((0, 0)),
            resumes_at_start,
        })
    }

    /// Whether the machine slept since this clock started, by the
    /// library's own count (`ClockStatus::resumes`), whoever reads the
    /// events.
    pub fn slept(&self) -> bool {
        self.service.status().resumes > self.resumes_at_start
    }

    /// Whether the clock has a time to give; the first time it is seen
    /// to, that is its time to lock (to the polling's resolution).
    pub fn locked(&self) -> bool {
        let locked = self.service.clock().is_some();
        let mut at = self.locked_ns.lock().unwrap_or_else(|p| p.into_inner());
        if locked && at.is_none() {
            *at = Some(local_now_ns());
        }
        locked
    }

    /// The PTP time now, if locked.
    pub fn now(&self) -> Option<i64> {
        self.service
            .clock()
            .map(|model| model.ptp_ns(local_now_ns()))
    }

    /// What the clock did since this was last asked (since it started,
    /// the first time).
    pub fn events(&self) -> EventFigures {
        let mut at = self.events.lock().unwrap_or_else(|p| p.into_inner());
        let (cursor, last) = &mut *at;
        let mut figures = EventFigures::default();
        figures.take(&self.service.events(cursor), last);
        figures
    }

    pub fn figures(&self) -> PtpFigures {
        let locked = self.locked();
        let status = self.service.status();
        let rx = self.service.receive_counts();
        let follower = &status.follower;
        let lock_ms = self
            .locked_ns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|at| ((at - self.started_ns).max(0) / 100_000_000 * 100) as u64);
        PtpFigures {
            locked,
            role: match status.role {
                Role::Master => "master",
                Role::Follower => "follower",
                _ => "listening",
            }
            .into(),
            grandmaster: status.grandmaster(),
            domain: self.service.domain(),
            path_delay_ns: follower.path_delay_ns,
            jitter_ns: follower.jitter_ns.max(0.0) as u64,
            drift_ppb: (follower.drift_ppm * 1e3).round() as i64,
            lock_ms,
            not_serving: status
                .not_serving
                .map(|why| not_serving_words(why, self.service.link()).into()),
            kernel_stamps: self.service.kernel_timestamps(),
            error: None,
            rx_received: rx.received,
            rx_off_link: rx.off_link_discarded,
            rx_unchecked: rx.arrivals_unchecked,
            rx_stale: rx.stale_read,
            rx_accepted: rx.accepted,
            rx_syncs: rx.syncs_heard,
            rx_follow_ups: rx.follow_ups_heard,
            rx_delay_resps: rx.delay_resps_heard,
            rx_own_announces: rx.own_announces,
            arrival_ifindex: rx.last_arrival_index,
            expected_ifindex: rx.expected_index,
            sync_count: follower.sync_count,
            lock_state: format!("{:?}", follower.state).to_lowercase(),
            has_master: follower.master.is_some(),
            has_announce: follower.announce.is_some(),
            rx_malformed: rx.malformed,
            rx_other_domain: rx.other_domain,
            rx_not_for_us: rx.not_for_us,
            rx_announces: rx.announces_heard,
            last_refusal: rx.last_refusal.map(|why| why.as_str().into()),
        }
    }
}

/// The line a listener logs once its PTP clock has started, or failed
/// to: the interface address, the index and name it resolved, and the
/// result of the bind and the join. The library opens both PTP ports and
/// joins the group on the interface's address in one step, so one result
/// stands for them: a service that started has bound and joined.
pub fn start_line(interface: Ipv4Addr, started: &io::Result<Clock>) -> String {
    match started {
        Ok(clock) => {
            let index = clock.service.interface_index();
            let name = paradiso::net::interfaces()
                .into_iter()
                .find(|(_, address)| *address == interface)
                .map(|(name, _)| name);
            format!(
                "PTP started on {interface}: interface index {}, name {}; bind of the PTP ports: \
                 ok; join of the PTP group on {interface}: ok{}.",
                index.map_or("not found".to_string(), |i| i.to_string()),
                name.as_deref().unwrap_or("not found"),
                if index.is_none() {
                    " (arrival-interface check not made: the interface was not found by its \
                     address)"
                } else {
                    ""
                }
            )
        }
        Err(error) => format!("PTP could not start on {interface}: bind or join failed: {error}."),
    }
}

/// What to say of a clock that could not start.
pub fn failed_figures(error: &io::Error) -> PtpFigures {
    PtpFigures {
        role: "listening".into(),
        error: Some(error.to_string()),
        ..PtpFigures::default()
    }
}

fn not_serving_words(why: NotServing, link: LinkKind) -> &'static str {
    match why {
        NotServing::FollowOnly => "--allow-serve not given",
        NotServing::Wireless => "the interface is on Wi-Fi",
        NotServing::UnknownLink if link == LinkKind::Absent => "no interface holds the address",
        NotServing::UnknownLink => "the interface is not known to be wired",
        NotServing::IdentityClash => "another clock uses this one's identity",
        NotServing::HeardBetterClock => "a better clock was heard lately",
        _ => "a reason this version does not name",
    }
}

/// The kind of link, as the report's word.
pub fn link_word(link: LinkKind) -> &'static str {
    match link {
        LinkKind::Wired => "wired",
        LinkKind::Wireless => "wireless",
        LinkKind::Absent => "absent",
        _ => "unknown",
    }
}

/// This system, as the report names it.
pub fn os_name() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso::ptp_service::Serve;

    #[test]
    fn a_clock_never_serves_unless_allowed_and_then_only_as_a_last_resort() {
        assert_eq!(config(false).serve, Serve::Never);
        assert_eq!(config(true).serve, Serve::IfAlone);
        assert_eq!(config(true).domain, DOMAIN);
        assert_eq!(config(true).identity, None);
    }
}
