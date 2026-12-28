// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Linux's interface to hardware timestamps: what a card can do
//! (`ETHTOOL_GET_TS_INFO`), its stamping setting (`SIOCGHWTSTAMP`,
//! `SIOCSHWTSTAMP`), a socket's stamps (`SO_TIMESTAMPING`, departures
//! read back from its error queue), and the card's clock (`/dev/ptpN`:
//! read against the local clock with `PTP_SYS_OFFSET_PRECISE` or
//! `PTP_SYS_OFFSET_EXTENDED`, steered with `clock_adjtime`).
//!
//! Written from the kernel's documentation
//! (Documentation/networking/timestamping.rst, Documentation/driver-api/ptp.rst)
//! and its uapi headers.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use super::{Capabilities, CardSetting, CrossStamp, StampClock};
use crate::net::local_now_ns;

const ETHTOOL_GET_TS_INFO: u32 = 0x41;
const SOF_RX_HARDWARE: u32 = super::SOF_RX_HARDWARE;
const SOF_TX_HARDWARE: u32 = super::SOF_TX_HARDWARE;
const SOF_RAW_HARDWARE: u32 = super::SOF_RAW_HARDWARE;
const SOF_TX_SOFTWARE: u32 = super::SOF_TX_SOFTWARE;
const SOF_RX_SOFTWARE: u32 = super::SOF_RX_SOFTWARE;
const SOF_SOFTWARE: u32 = super::SOF_SOFTWARE;
const SOF_OPT_ID: u32 = 1 << 7;
const SOF_OPT_TSONLY: u32 = 1 << 11;
/// The kernel's stamp of a departure too, when the card stamps it: two
/// messages, the software one first.
const SOF_OPT_TX_SWHW: u32 = 1 << 14;
/// `SCM_TSTAMP_SND`: the stamp of a departure (not of its scheduling).
const SCM_TSTAMP_SND: u32 = 0;

/// `struct ethtool_ts_info`.
#[repr(C)]
#[derive(Default)]
struct EthtoolTsInfo {
    cmd: u32,
    so_timestamping: u32,
    phc_index: i32,
    tx_types: u32,
    tx_reserved: [u32; 3],
    rx_filters: u32,
    rx_reserved: [u32; 3],
}

/// `struct ifreq` with its union as the pointer these requests use.
#[repr(C)]
struct IfReq {
    name: [libc::c_char; libc::IFNAMSIZ],
    data: *mut libc::c_void,
    _rest: [u8; 16],
}

/// The name of the interface holding `address`.
pub(crate) fn interface_name(address: Ipv4Addr) -> Option<String> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(
            |interface| matches!(interface.addr, if_addrs::IfAddr::V4(ref v4) if v4.ip == address),
        )
        .map(|interface| interface.name)
}

fn request(name: &str, kind: libc::c_ulong, data: *mut libc::c_void) -> io::Result<()> {
    let name = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let bytes = name.as_bytes_with_nul();
    if bytes.len() > libc::IFNAMSIZ {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut ifreq = IfReq {
        name: [0; libc::IFNAMSIZ],
        data,
        _rest: [0; 16],
    };
    for (to, &from) in ifreq.name.iter_mut().zip(bytes) {
        *to = from as libc::c_char;
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // SAFETY: an interface request on a socket this process owns, with a
    // pointer to a structure of the kind the request reads and writes,
    // alive for the call.
    let result = unsafe { libc::ioctl(socket.as_raw_fd(), kind as _, &mut ifreq) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// What the card of interface `name` can do (`ethtool -T`).
pub(crate) fn capabilities(name: &str) -> io::Result<Capabilities> {
    let mut info = EthtoolTsInfo {
        cmd: ETHTOOL_GET_TS_INFO,
        ..EthtoolTsInfo::default()
    };
    request(
        name,
        libc::SIOCETHTOOL as _,
        &mut info as *mut _ as *mut libc::c_void,
    )?;
    Ok(Capabilities {
        so_timestamping: info.so_timestamping,
        phc_index: u32::try_from(info.phc_index).ok(),
        tx_types: info.tx_types,
        rx_filters: info.rx_filters,
    })
}

/// `struct ethtool_drvinfo`.
#[repr(C)]
struct EthtoolDrvInfo {
    cmd: u32,
    driver: [u8; 32],
    /// Version, firmware, bus, option ROM, reserved, and five counts.
    _rest: [u8; 4 * 32 + 12 + 5 * 4],
}

/// The driver of interface `name`, as it names itself (`ethtool -i`).
pub(crate) fn driver(name: &str) -> io::Result<String> {
    const ETHTOOL_GDRVINFO: u32 = 3;
    let mut info = EthtoolDrvInfo {
        cmd: ETHTOOL_GDRVINFO,
        driver: [0; 32],
        _rest: [0; 160],
    };
    request(
        name,
        libc::SIOCETHTOOL as _,
        &mut info as *mut _ as *mut libc::c_void,
    )?;
    let length = info.driver.iter().position(|&b| b == 0).unwrap_or(32);
    if length == 0 {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(String::from_utf8_lossy(&info.driver[..length]).into_owned())
}

/// The system's number for `socket`, as `/proc/net/udp` lists it.
pub(crate) fn socket_number(socket: &UdpSocket) -> Option<u64> {
    let link = std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd())).ok()?;
    let number = link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
    number.parse().ok()
}

/// Takes `name` for as long as the socket given lives, in this network
/// namespace (a Unix socket's abstract name: no file, and gone with the
/// process, however it ends): an error while another program has it.
pub(crate) fn system_wide_name(name: &str) -> io::Result<std::os::unix::net::UnixDatagram> {
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
    std::os::unix::net::UnixDatagram::bind_addr(&address)
}

/// The name of the interface the system numbers `index`.
pub(crate) fn interface_of(index: u32) -> Option<String> {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: `name` has the room the call asks for; it writes a string that
    // ends with 0 there, or gives null.
    unsafe {
        let found = libc::if_indextoname(index, name.as_mut_ptr());
        (!found.is_null()).then(|| {
            std::ffi::CStr::from_ptr(name.as_ptr())
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// The card's stamping setting now (no privilege needed).
pub(crate) fn card_setting(name: &str) -> io::Result<CardSetting> {
    let mut config = libc::hwtstamp_config {
        flags: 0,
        tx_type: 0,
        rx_filter: 0,
    };
    request(
        name,
        libc::SIOCGHWTSTAMP as _,
        &mut config as *mut _ as *mut libc::c_void,
    )?;
    Ok(CardSetting {
        tx_type: config.tx_type as u32,
        rx_filter: config.rx_filter as u32,
    })
}

/// Sets it (`CAP_NET_ADMIN`); returns what the driver gave.
pub(crate) fn set_card(name: &str, setting: CardSetting) -> io::Result<CardSetting> {
    let mut config = libc::hwtstamp_config {
        flags: 0,
        tx_type: setting.tx_type as libc::c_int,
        rx_filter: setting.rx_filter as libc::c_int,
    };
    request(
        name,
        libc::SIOCSHWTSTAMP as _,
        &mut config as *mut _ as *mut libc::c_void,
    )?;
    Ok(CardSetting {
        tx_type: config.tx_type as u32,
        rx_filter: config.rx_filter as u32,
    })
}

/// Asks for stamps on `socket`: from the card (`hardware`), with the
/// kernel's software stamps of departures beside them, or from the kernel
/// in software alone; departures numbered (`OPT_ID`) and returned without
/// their payload (`OPT_TSONLY`).
pub(crate) fn enable_timestamping(socket: &UdpSocket, hardware: bool) -> io::Result<()> {
    asked_in_turn(hardware, |flags| set_timestamping(socket, flags))
}

/// Asks for the kernel's stamps on `socket`, each departure's returned with
/// the packet itself, so that many may be on their way at once
/// ([`tx_packet`]). Where the system keeps packets from programs without
/// privilege (`net.core.tstamp_allow_data` 0), it is refused or gives none.
pub(crate) fn enable_timestamping_with_packets(socket: &UdpSocket) -> io::Result<()> {
    set_timestamping(
        socket,
        SOF_OPT_ID | SOF_RX_SOFTWARE | SOF_TX_SOFTWARE | SOF_SOFTWARE,
    )
}

/// A departure's stamp with the packet it is of ([`tx_packet`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxPacket {
    /// Where it went.
    pub to: Ipv4Addr,
    /// The sequenceId of the PTP message in it.
    pub sequence: u16,
    /// The kernel's stamp, on the wall clock.
    pub wall_ns: i64,
}

/// The next departure's stamp waiting on `socket`'s error queue, of an IPv4
/// datagram that holds a PTP message of `length` octets; others are read and
/// passed over. `None` when there is no more. Nothing is waited for.
pub(crate) fn tx_packet(socket: &UdpSocket, length: usize) -> io::Result<Option<TxPacket>> {
    let mut data = [0u8; 256];
    while let Some((stamp, size)) = read_error_queue_with(socket, &mut data)? {
        // Whatever the link puts before it, it ends with the IPv4 header
        // (20 octets, of a socket without options), UDP's 8 and the message.
        let start = size.min(data.len()).checked_sub(length + 28);
        let (Some(start), Some(wall_ns)) = (start, stamp.software_ns) else {
            continue;
        };
        let packet = &data[start..];
        if packet[0] != 0x45 || packet[9] != libc::IPPROTO_UDP as u8 {
            continue;
        }
        return Ok(Some(TxPacket {
            to: Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]),
            sequence: u16::from_be_bytes([packet[28 + 30], packet[28 + 31]]),
            wall_ns,
        }));
    }
    Ok(None)
}

/// Asks with `set` for the stamps wanted: for the card's, first with the
/// kernel's beside them, and where that is refused (the option is Linux
/// 4.13's) for the card's alone.
fn asked_in_turn(hardware: bool, mut set: impl FnMut(u32) -> io::Result<()>) -> io::Result<()> {
    let always = SOF_OPT_ID | SOF_OPT_TSONLY;
    if !hardware {
        return set(always | SOF_RX_SOFTWARE | SOF_TX_SOFTWARE | SOF_SOFTWARE);
    }
    let card = always | SOF_RX_HARDWARE | SOF_TX_HARDWARE | SOF_RAW_HARDWARE;
    set(card | SOF_TX_SOFTWARE | SOF_SOFTWARE | SOF_OPT_TX_SWHW).or_else(|_| set(card))
}

fn set_timestamping(socket: &UdpSocket, flags: u32) -> io::Result<()> {
    let value = flags as libc::c_int;
    // SAFETY: sets one integer option on a socket this process owns.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPING,
            &value as *const _ as *const libc::c_void,
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The three stamps of an `SCM_TIMESTAMPING` control message, ns (0 where
/// not given): software (wall clock), unused, hardware (card's clock).
///
/// # Safety
/// `header` must point at a control message header within a control
/// buffer, as `CMSG_FIRSTHDR` and `CMSG_NXTHDR` give it.
pub(crate) unsafe fn timestamping(header: *const libc::cmsghdr) -> Option<[i64; 3]> {
    if (*header).cmsg_level != libc::SOL_SOCKET || (*header).cmsg_type != libc::SCM_TIMESTAMPING {
        return None;
    }
    let size = std::mem::size_of::<[libc::timespec; 3]>();
    #[allow(clippy::unnecessary_cast)]
    if ((*header).cmsg_len as usize) < libc::CMSG_LEN(size as _) as usize {
        return None;
    }
    let stamps = std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const [libc::timespec; 3]);
    let ns = |t: libc::timespec| {
        #[allow(clippy::unnecessary_cast)]
        (t.tv_sec as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(t.tv_nsec as i64)
    };
    Some([ns(stamps[0]), ns(stamps[1]), ns(stamps[2])])
}

/// A departure's stamp, read back from a socket's error queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxStamp {
    /// The kernel's number for the datagram (`OPT_ID`).
    pub key: u32,
    /// From the card, on its clock.
    pub hardware_ns: Option<i64>,
    /// From the kernel in software, on the wall clock.
    pub software_ns: Option<i64>,
}

/// Reads one departure's stamp from `socket`'s error queue, waiting up to
/// `timeout` for it; `None` when none came.
pub(crate) fn tx_stamp(socket: &UdpSocket, timeout: Duration) -> io::Result<Option<TxStamp>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(stamp) = read_error_queue(socket)? {
            return Ok(Some(stamp));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            // An error queue that is not empty is said as POLLERR, asked
            // for or not; POLLPRI too, since Linux 4.x with OPT_TSONLY.
            events: libc::POLLPRI,
            revents: 0,
        };
        let ms = left.as_millis().clamp(1, 1000) as libc::c_int;
        // SAFETY: polls one descriptor this process owns.
        unsafe { libc::poll(&mut poll, 1, ms) };
    }
}

fn read_error_queue(socket: &UdpSocket) -> io::Result<Option<TxStamp>> {
    let read = read_error_queue_with(socket, &mut [0u8; 64])?;
    Ok(read.map(|(stamp, _)| stamp))
}

/// The next stamp on the error queue, with the octets of its packet put in
/// `data`.
fn read_error_queue_with(
    socket: &UdpSocket,
    data: &mut [u8],
) -> io::Result<Option<(TxStamp, usize)>> {
    loop {
        let mut control = [0u64; 32];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        // SAFETY: an all-zero msghdr is valid; the pointers set below
        // outlive the call, and the kernel writes within the given lengths.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: as above.
        let length = unsafe {
            libc::recvmsg(
                socket.as_raw_fd(),
                &mut message,
                libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
            )
        };
        if length < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::WouldBlock => Ok(None),
                io::ErrorKind::Interrupted => continue,
                _ => Err(error),
            };
        }
        let mut stamps = None;
        let mut key = None;
        // SAFETY: walks the control messages the kernel just wrote, with
        // the libc macros made for that, reading each payload as the type
        // its level and type say, after checking its length.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if let Some(found) = timestamping(header) {
                    stamps = Some(found);
                }
                let (level, kind) = ((*header).cmsg_level, (*header).cmsg_type);
                let whole = libc::CMSG_LEN(std::mem::size_of::<libc::sock_extended_err>() as _);
                #[allow(clippy::unnecessary_cast)]
                if level == libc::IPPROTO_IP
                    && kind == libc::IP_RECVERR
                    && (*header).cmsg_len as usize >= whole as usize
                {
                    let error = std::ptr::read_unaligned(
                        libc::CMSG_DATA(header) as *const libc::sock_extended_err
                    );
                    if error.ee_errno == libc::ENOMSG as u32
                        && error.ee_origin == libc::SO_EE_ORIGIN_TIMESTAMPING
                        && error.ee_info == SCM_TSTAMP_SND
                    {
                        key = Some(error.ee_data);
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        // Anything else on the queue (an ICMP error) is read and passed over.
        if let (Some([software, _, hardware]), Some(key)) = (stamps, key) {
            let stamp = TxStamp {
                key,
                hardware_ns: (hardware != 0).then_some(hardware),
                software_ns: (software != 0).then_some(software),
            };
            return Ok(Some((stamp, length as usize)));
        }
    }
}

/// A card's PTP hardware clock, `/dev/ptpN`.
#[derive(Debug)]
pub(crate) struct Phc {
    file: File,
    clock: libc::clockid_t,
    max_adj_ppb: f64,
    /// Whether it latches the local clock with its own
    /// (`PTP_SYS_OFFSET_PRECISE` works).
    precise: std::sync::atomic::AtomicBool,
    /// Whether `PTP_SYS_OFFSET_EXTENDED` reads the local clock
    /// (`CLOCK_MONOTONIC_RAW`, Linux 6.12 on) rather than the wall clock.
    extended_raw: std::sync::atomic::AtomicBool,
}

impl Phc {
    /// Opens `/dev/ptp<index>`, for reading only, or to steer it too.
    pub(crate) fn open(index: u32, steer: bool) -> io::Result<Phc> {
        let file = OpenOptions::new()
            .read(true)
            .write(steer)
            .open(format!("/dev/ptp{index}"))?;
        let fd = file.as_raw_fd();
        // FD_TO_CLOCKID (Documentation/driver-api/ptp.rst).
        let clock = ((!fd) << 3) | 3;
        // SAFETY: an all-zero ptp_clock_caps is valid; the kernel fills it.
        let mut caps: libc::ptp_clock_caps = unsafe { std::mem::zeroed() };
        // SAFETY: reads the clock's capabilities into `caps`.
        let result = unsafe { libc::ioctl(fd, libc::PTP_CLOCK_GETCAPS as _, &mut caps) };
        let max_adj_ppb = if result == 0 && caps.max_adj > 0 {
            f64::from(caps.max_adj)
        } else {
            100_000.0
        };
        let phc = Phc {
            file,
            clock,
            max_adj_ppb,
            precise: std::sync::atomic::AtomicBool::new(true),
            extended_raw: std::sync::atomic::AtomicBool::new(true),
        };
        // Read once, so that an unreadable clock is found now.
        phc.cross_stamp()?;
        Ok(phc)
    }

    /// The clock's open file, for other ioctls on it (the external
    /// timestamps and system clock readings of `phc_tools`).
    pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }

    fn precise(&self) -> io::Result<CrossStamp> {
        // SAFETY: an all-zero ptp_sys_offset_precise is valid.
        let mut offset: libc::ptp_sys_offset_precise = unsafe { std::mem::zeroed() };
        // SAFETY: the kernel fills `offset`.
        let result = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::PTP_SYS_OFFSET_PRECISE as _,
                &mut offset,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(CrossStamp {
            phc_ns: time_ns(offset.device),
            local_ns: time_ns(offset.sys_monoraw),
            window_ns: 0,
        })
    }

    fn extended(&self, raw: bool) -> io::Result<CrossStamp> {
        const SAMPLES: usize = 5;
        // SAFETY: an all-zero ptp_sys_offset_extended is valid.
        let mut offset: libc::ptp_sys_offset_extended = unsafe { std::mem::zeroed() };
        offset.n_samples = SAMPLES as _;
        if raw {
            offset.clockid = libc::CLOCK_MONOTONIC_RAW as _;
        }
        let before = local_now_ns();
        let wall = (!raw).then(crate::net::read_clocks);
        // SAFETY: the kernel fills `offset` for the samples asked.
        let result = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::PTP_SYS_OFFSET_EXTENDED as _,
                &mut offset,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let after = local_now_ns();
        let best = offset.ts[..SAMPLES]
            .iter()
            .map(|[before, phc, after]| (time_ns(*before), time_ns(*phc), time_ns(*after)))
            .min_by_key(|(before, _, after)| after - before)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let (sys_before, phc_ns, sys_after) = best;
        let middle = sys_before + (sys_after - sys_before) / 2;
        let local_ns = match wall {
            // A kernel too old to read the local clock reads the wall
            // clock and may say nothing: a reading that is not within the
            // call is not of the local clock.
            None if (before - 1_000_000..=after + 1_000_000).contains(&middle) => middle,
            None => return Err(io::Error::from(io::ErrorKind::Unsupported)),
            Some(reading) => crate::net::wall_stamp_to_local(middle, &reading)
                .or_else(|| {
                    // The wall reading came just before the call: its
                    // middle is a little after.
                    let ahead = middle - reading.wall_ns;
                    (0..1_000_000_000)
                        .contains(&ahead)
                        .then(|| reading.local_ns() + ahead)
                })
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?,
        };
        Ok(CrossStamp {
            phc_ns,
            local_ns,
            window_ns: sys_after - sys_before,
        })
    }
}

fn time_ns(time: libc::ptp_clock_time) -> i64 {
    time.sec
        .saturating_mul(1_000_000_000)
        .saturating_add(i64::from(time.nsec))
}

impl StampClock for Phc {
    fn cross_stamp(&self) -> io::Result<CrossStamp> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.precise.load(Relaxed) {
            match self.precise() {
                Ok(stamp) => return Ok(stamp),
                Err(_) => self.precise.store(false, Relaxed),
            }
        }
        if self.extended_raw.load(Relaxed) {
            match self.extended(true) {
                Ok(stamp) => return Ok(stamp),
                Err(_) => self.extended_raw.store(false, Relaxed),
            }
        }
        self.extended(false)
    }

    fn frequency_ppb(&self) -> io::Result<f64> {
        // SAFETY: an all-zero timex asks for nothing (modes 0).
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        // SAFETY: reads the clock's state into `timex`.
        if unsafe { libc::clock_adjtime(self.clock, &mut timex) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Scaled ppm: ppm with a 16-bit fraction.
        #[allow(clippy::unnecessary_cast)]
        Ok(timex.freq as f64 / 65.536)
    }

    fn set_frequency_ppb(&self, ppb: f64) -> io::Result<()> {
        // SAFETY: as above.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        timex.modes = libc::ADJ_FREQUENCY;
        let ppb = ppb.clamp(-self.max_adj_ppb, self.max_adj_ppb);
        timex.freq = (ppb * 65.536).round() as _;
        // SAFETY: sets the clock's frequency.
        if unsafe { libc::clock_adjtime(self.clock, &mut timex) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn step_ns(&self, by_ns: i64) -> io::Result<()> {
        // SAFETY: as above.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        timex.modes = libc::ADJ_SETOFFSET | libc::ADJ_NANO;
        timex.time.tv_sec = by_ns.div_euclid(1_000_000_000) as _;
        // With ADJ_NANO the field holds nanoseconds, 0 to 1e9.
        timex.time.tv_usec = by_ns.rem_euclid(1_000_000_000) as _;
        // SAFETY: steps the clock.
        if unsafe { libc::clock_adjtime(self.clock, &mut timex) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn max_frequency_ppb(&self) -> f64 {
        self.max_adj_ppb
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_states_no_hardware_clock() {
        let caps = capabilities("lo").expect("loopback answers ETHTOOL_GET_TS_INFO");
        assert_eq!(caps.phc_index, None);
        assert!(!caps.hardware());
        assert_eq!(
            super::super::plan(caps, card_setting("lo").ok(), true),
            Err(super::super::Refusal::NotOffered)
        );
        assert!(capabilities("no-such-if0").is_err());
        assert!(capabilities("a-name-far-too-long-for-linux").is_err());
    }

    #[test]
    fn an_interface_is_named_by_its_number() {
        let number = crate::net::interface_index_and_netmask(Ipv4Addr::LOCALHOST)
            .expect("loopback has a number")
            .0;
        assert_eq!(interface_of(number).as_deref(), Some("lo"));
        assert_eq!(interface_of(0), None, "no interface has it");
    }

    /// A kernel before 4.13 refuses the option for both stamps: the card's
    /// are asked for alone, as before there was that option.
    #[test]
    fn an_old_kernel_is_asked_for_the_cards_stamps_alone() {
        let mut asked = Vec::new();
        let old = |flags: u32| {
            asked.push(flags);
            if flags & SOF_OPT_TX_SWHW != 0 {
                Err(io::Error::from_raw_os_error(libc::EINVAL))
            } else {
                Ok(())
            }
        };
        asked_in_turn(true, old).unwrap();
        assert_eq!(asked.len(), 2);
        assert_eq!(
            asked[1],
            SOF_RX_HARDWARE | SOF_TX_HARDWARE | SOF_RAW_HARDWARE | SOF_OPT_ID | SOF_OPT_TSONLY
        );
        // This one takes both.
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        enable_timestamping(&socket, true).unwrap();
    }

    /// Departures stamped by the kernel in software on loopback, read back
    /// from the error queue by key: the path a card's stamps take.
    #[test]
    fn departures_come_back_from_the_error_queue_by_key() {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        enable_timestamping(&sender, false).unwrap();
        let to = receiver.local_addr().unwrap();
        let mut keys = crate::timestamping::TxKeys::default();
        for sequence in 0..3u16 {
            let before = crate::net::read_clocks();
            sender.send_to(&[0, 2, 0, 0], to).unwrap();
            let key = keys.sent(0, sequence, true);
            let stamp = tx_stamp(&sender, Duration::from_millis(100))
                .unwrap()
                .expect("loopback stamps departures in software");
            assert_eq!(stamp.key, key);
            assert_eq!(keys.stamped(stamp.key), Some((0, sequence)));
            assert_eq!(stamp.hardware_ns, None);
            let software = stamp.software_ns.unwrap();
            assert!(software >= before.wall_ns, "{software} {}", before.wall_ns);
        }
        // Nothing more on the queue.
        assert_eq!(tx_stamp(&sender, Duration::from_millis(5)).unwrap(), None);
    }

    /// Over a veth pair (CI makes one: `ANYWAY_STREAM_VETH_TESTS` is
    /// `ADDRESS_A,ADDRESS_B`, the two ends' addresses): a virtual card
    /// offers software stamps only, no clock; a departure out of one end
    /// is stamped by its driver and read back by key, and the arrival at
    /// the other end carries the kernel's software stamp in
    /// `SCM_TIMESTAMPING`.
    #[test]
    #[ignore = "needs a veth pair: set ANYWAY_STREAM_VETH_TESTS"]
    fn a_veth_pair_stamps_in_software_both_ways() {
        let Ok(pair) = std::env::var("ANYWAY_STREAM_VETH_TESTS") else {
            eprintln!("ANYWAY_STREAM_VETH_TESTS not set: skipped");
            return;
        };
        let (a, b) = pair.split_once(',').expect("ADDRESS_A,ADDRESS_B");
        let (a, b): (Ipv4Addr, Ipv4Addr) = (a.parse().unwrap(), b.parse().unwrap());
        for address in [a, b] {
            let name = interface_name(address).expect("an interface holds it");
            let caps = capabilities(&name).unwrap();
            assert_eq!(caps.phc_index, None, "{name}");
            assert!(!caps.hardware(), "{name}");
            assert_eq!(
                super::super::plan(caps, None, true),
                Err(super::super::Refusal::NotOffered)
            );
        }
        let group = Ipv4Addr::new(239, 255, 77, 77);
        let receiver = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        receiver.join_multicast_v4(&group, &b).unwrap();
        enable_timestamping(&receiver, false).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();
        let sender = UdpSocket::bind((a, 0)).unwrap();
        socket2::SockRef::from(&sender)
            .set_multicast_if_v4(&a)
            .unwrap();
        sender.set_multicast_loop_v4(false).unwrap();
        enable_timestamping(&sender, false).unwrap();
        let before = crate::net::read_clocks();
        sender.send_to(&[0, 2, 0, 0], (group, port)).unwrap();
        let stamp = tx_stamp(&sender, Duration::from_millis(500))
            .unwrap()
            .expect("the veth driver stamps departures");
        assert_eq!(stamp.key, 0);
        assert_eq!(stamp.hardware_ns, None);
        let sent_at = stamp.software_ns.unwrap();
        assert!(sent_at >= before.wall_ns);
        let mut buf = [0u8; 16];
        let received = crate::net::recv_timestamped(&receiver, &mut buf).unwrap();
        assert!(received.kernel_stamped);
        assert_eq!(received.hardware_ns, None);
        assert!(received.arrival_ns >= before.local_before_ns);
    }
}
