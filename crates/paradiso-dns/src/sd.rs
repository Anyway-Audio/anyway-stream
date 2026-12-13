// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the browser and the responder share: the multicast DNS port and
//! group, interfaces, service types (RFC 6763 §4.1.2, §7.1) and packets
//! to send.

use alloc::string::String;
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddr};

use crate::message::Error;
use crate::name::Name;

/// The multicast DNS port (RFC 6762 §3).
pub const MDNS_PORT: u16 = 5353;

/// The multicast DNS IPv4 group, 224.0.0.251 (RFC 6762 §3).
pub const MDNS_GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// A network interface, as the operating system numbers it (the
/// `ifindex` of `if_nametoindex`). The browser only tells interfaces
/// apart by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IfIndex(pub u32);

/// A kind of service: `_oca._tcp` in `local`, perhaps narrowed to a
/// subtype (RFC 6763 §4.1.2, §7.1).
///
/// Two compare equal without regard to ASCII case, as DNS names do
/// (RFC 6763 §7.1 says this of subtypes too).
#[derive(Debug, Clone)]
pub struct ServiceType {
    service: Name,
    subtype: Option<String>,
    domain: Name,
    /// `<service>.<domain>`: the parent of every instance's name.
    parent: Name,
    /// The name browsed: the parent, or `<subtype>._sub.<parent>`.
    browse: Name,
}

impl ServiceType {
    /// A service type: `service` is the two labels of RFC 6763 §4.1.2,
    /// each starting with `_` (`_oca._tcp`), and `domain` is where to
    /// look (`local`, the only domain multicast DNS serves). Lenient for
    /// the browser, which may look for anything: the second label need not
    /// be `_tcp` or `_udp` here, though the responder publishes only those
    /// (RFC 6763 §7; `ResponderError::BadServiceType`). Fails with
    /// [`Error::BadLabel`] if `service` is not two such labels or the
    /// domain is empty, or [`Error::NameTooLong`] if the two together
    /// pass 255 bytes.
    pub fn new(service: &str, domain: &str) -> Result<Self, Error> {
        let service = Name::new(service)?;
        let domain = Name::new(domain)?;
        let two_labels = service.label_count() == 2
            && service.labels().all(|label| label.first() == Some(&b'_'));
        if !two_labels || domain.is_root() {
            return Err(Error::BadLabel);
        }
        let parent = Name::from_labels(service.labels().chain(domain.labels()))?;
        Ok(ServiceType {
            service,
            subtype: None,
            domain,
            browse: parent.clone(),
            parent,
        })
    }

    /// The same type narrowed to the instances that also advertise
    /// `subtype` (RFC 6763 §7.1): browsing then asks for
    /// `<subtype>._sub.<service>.<domain>`. The subtype is one label of
    /// 1 to 63 bytes, taken as it is (dots included).
    pub fn with_subtype(mut self, subtype: &str) -> Result<Self, Error> {
        self.browse = Name::from_labels(
            [subtype.as_bytes(), &b"_sub"[..]]
                .into_iter()
                .chain(self.parent.labels()),
        )?;
        self.subtype = Some(subtype.into());
        Ok(self)
    }

    /// The service's two labels, such as `_oca._tcp`.
    pub fn service(&self) -> &Name {
        &self.service
    }

    /// The subtype, if the type is narrowed to one.
    pub fn subtype(&self) -> Option<&str> {
        self.subtype.as_deref()
    }

    /// The domain, such as `local`.
    pub fn domain(&self) -> &Name {
        &self.domain
    }

    /// The name PTR records are asked for: `_oca._tcp.local`, or
    /// `_mixer._sub._oca._tcp.local` for a subtype.
    pub fn browse_name(&self) -> &Name {
        &self.browse
    }

    /// The name every instance of the service is directly under:
    /// `_oca._tcp.local`, with or without a subtype.
    pub fn instance_parent(&self) -> &Name {
        &self.parent
    }
}

impl PartialEq for ServiceType {
    fn eq(&self, other: &Self) -> bool {
        self.service == other.service
            && self.domain == other.domain
            && match (&self.subtype, &other.subtype) {
                (None, None) => true,
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            }
    }
}

impl Eq for ServiceType {}

/// A packet to send on `interface`, to `to`, from port 5353 with an IP
/// TTL of 255 (RFC 6762 §5.2, §11).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Transmit {
    /// The interface to send it on.
    pub interface: IfIndex,
    /// Where to send it.
    pub to: SocketAddr,
    /// The message.
    pub bytes: Vec<u8>,
}

impl Transmit {
    /// A packet of `bytes` to `to` on `interface`.
    pub fn new(interface: IfIndex, to: SocketAddr, bytes: Vec<u8>) -> Self {
        Transmit {
            interface,
            to,
            bytes,
        }
    }
}
