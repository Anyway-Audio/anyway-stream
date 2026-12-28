// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! For tests: a network card that is not there, put under a whole
//! [`PtpService`](crate::ptp_service::PtpService) on an interface without a
//! clock of its own (a veth pair). It stamps as a Raspberry Pi 5's card does:
//! under a filter of "PTP version 2" it passes over PTP 2.1, and under "all"
//! it stamps everything. Its stamps are the kernel's, on a clock of its own.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::keep::{self, Keep};
use super::service::{set_up, CardControl, Hardware};
use super::*;
use crate::net::local_now_ns;

/// The card's clock is this far ahead of the local one.
const AHEAD_NS: i64 = 1_000_000_000_000_000;

static CARD: Mutex<Option<Arc<Pretend>>> = Mutex::new(None);

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// The card.
#[derive(Debug)]
pub struct Pretend {
    offers_all: bool,
    setting: Mutex<CardSetting>,
    unreadable: AtomicBool,
}

/// Every service started from now on, on any interface, has this card, set
/// as `setting`; `offers_all`: it can stamp every packet.
pub fn put_in(setting: CardSetting, offers_all: bool) -> Arc<Pretend> {
    let card = Arc::new(Pretend {
        offers_all,
        setting: Mutex::new(setting),
        unreadable: AtomicBool::new(false),
    });
    *recover(&CARD) = Some(card.clone());
    card
}

pub(super) fn card() -> Option<Arc<Pretend>> {
    recover(&CARD).clone()
}

impl Pretend {
    /// How it is set now.
    pub fn setting(&self) -> CardSetting {
        *recover(&self.setting)
    }

    /// Its clock can be read, or not, from now on.
    pub fn set_unreadable(&self, unreadable: bool) {
        self.unreadable.store(unreadable, Ordering::Relaxed);
    }

    pub(super) fn now(&self) -> i64 {
        local_now_ns() + AHEAD_NS
    }

    /// Its stamp of an arriving `message`, if it gives one.
    pub(super) fn arrival(&self, message: &[u8], local_ns: i64) -> Option<i64> {
        let filter = self.setting().rx_filter;
        let version = *message.get(1)?;
        let named = filter_stamps(filter, message[0] & 0x0f) && version == 0x02;
        (named || filter == FILTER_ALL).then_some(local_ns + AHEAD_NS)
    }

    pub(super) fn start(
        self: Arc<Self>,
        event: &UdpSocket,
        request: HardwareTimestamps,
        serving: bool,
        steer: bool,
    ) -> Result<Hardware, Refusal> {
        const CLOCK: u32 = 9_999;
        let all = if self.offers_all { 1 << FILTER_ALL } else { 0 };
        let caps = Capabilities {
            so_timestamping: SOF_TX_HARDWARE | SOF_RX_HARDWARE | SOF_RAW_HARDWARE,
            phc_index: Some(CLOCK),
            tx_types: 1 << TX_OFF | 1 << TX_ON,
            rx_filters: 1 << FILTER_NONE | 1 << FILTER_PTP_V2_EVENT | all,
        };
        let control = Arc::new(Card(self.clone()));
        let clock = Box::new(Card(self.clone()));
        let mut hardware = set_up(
            caps,
            Keep::on(keep::OURS.clone(), "pretend", CLOCK, control, keep::users),
            request,
            serving,
            steer,
            |_| Ok(clock as Box<dyn StampClock>),
            || linux::enable_timestamping(event, false),
        )?;
        hardware.pretend = Some(self);
        Ok(hardware)
    }
}

/// The card, as the service uses it.
struct Card(Arc<Pretend>);

impl CardControl for Card {
    fn setting(&self) -> std::io::Result<CardSetting> {
        Ok(self.0.setting())
    }
    fn set(&self, setting: CardSetting) -> std::io::Result<CardSetting> {
        *recover(&self.0.setting) = setting;
        Ok(setting)
    }
}

impl StampClock for Card {
    fn cross_stamp(&self) -> std::io::Result<CrossStamp> {
        if self.0.unreadable.load(Ordering::Relaxed) {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let local_ns = local_now_ns();
        Ok(CrossStamp {
            phc_ns: local_ns + AHEAD_NS,
            local_ns,
            window_ns: 0,
        })
    }
    fn frequency_ppb(&self) -> std::io::Result<f64> {
        Ok(0.0)
    }
    fn set_frequency_ppb(&self, _ppb: f64) -> std::io::Result<()> {
        Ok(())
    }
    fn step_ns(&self, _by_ns: i64) -> std::io::Result<()> {
        Ok(())
    }
    fn max_frequency_ppb(&self) -> f64 {
        0.0
    }
}
