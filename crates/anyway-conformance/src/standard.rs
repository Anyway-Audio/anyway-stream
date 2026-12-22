// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The standards a setting can name, the levels, the products, and which
//! standard profiles which (design 1.2).

use core::fmt;

/// A level: the whole setting's, or one standard's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    /// Today's behaviour: every departure on by default, each declared.
    Anyway,
    /// Every default is the standard's; every departing flag is refused.
    Strict,
}

impl Level {
    /// The word in a spec: `anyway` or `strict`.
    pub const fn key(self) -> &'static str {
        match self {
            Level::Anyway => "anyway",
            Level::Strict => "strict",
        }
    }

    /// The level a word names, if it names one.
    pub fn from_key(s: &str) -> Option<Level> {
        match s {
            "anyway" => Some(Level::Anyway),
            "strict" => Some(Level::Strict),
            _ => None,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// A standard, by its override key (design 1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Standard {
    /// IEEE 1588-2019 with its amendments; default profiles I.3 and I.4.
    Ptp,
    /// AES67-2023, PTP on the 1588-2019 basis.
    Aes67,
    /// SMPTE ST 2059-2:2021.
    St2059_2,
    /// SMPTE ST 2110-10:2022.
    St2110_10,
    /// SMPTE ST 2110-30:2025.
    St2110_30,
    /// SMPTE ST 2110-31:2022.
    St2110_31,
    /// SMPTE ST 2022-7:2019.
    St2022_7,
    /// AES70-1, -2 and -3, 2024 editions.
    Aes70,
    /// AMWA IS-04, IS-05, BCP-002, BCP-003-01, IS-10.
    Nmos,
    /// RFC 6762 and RFC 6763.
    Mdns,
    /// RFC 2974.
    Sap,
    /// IEEE 802-2024 8.4 (local addresses): identity only.
    Ieee802,
    /// AES67-2018: rows exist; no strict mode yet.
    Aes67_2018,
    /// IEEE 1588-2008: rows exist; no strict mode yet.
    Ptp2008,
    /// AES70-2018: rows exist; no strict mode yet.
    Aes70_2018,
}

/// How many standards there are.
pub const STANDARD_COUNT: usize = 15;

impl Standard {
    /// Every standard, in the order a spec is printed in.
    pub const ALL: [Standard; STANDARD_COUNT] = [
        Standard::Ptp,
        Standard::Aes67,
        Standard::St2059_2,
        Standard::St2110_10,
        Standard::St2110_30,
        Standard::St2110_31,
        Standard::St2022_7,
        Standard::Aes70,
        Standard::Nmos,
        Standard::Mdns,
        Standard::Sap,
        Standard::Ieee802,
        Standard::Aes67_2018,
        Standard::Ptp2008,
        Standard::Aes70_2018,
    ];

    /// Its position in [`Standard::ALL`].
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The override key: `aes67`, `st2059-2`, `ptp-2008`, ...
    pub const fn key(self) -> &'static str {
        match self {
            Standard::Ptp => "ptp",
            Standard::Aes67 => "aes67",
            Standard::St2059_2 => "st2059-2",
            Standard::St2110_10 => "st2110-10",
            Standard::St2110_30 => "st2110-30",
            Standard::St2110_31 => "st2110-31",
            Standard::St2022_7 => "st2022-7",
            Standard::Aes70 => "aes70",
            Standard::Nmos => "nmos",
            Standard::Mdns => "mdns",
            Standard::Sap => "sap",
            Standard::Ieee802 => "ieee802",
            Standard::Aes67_2018 => "aes67-2018",
            Standard::Ptp2008 => "ptp-2008",
            Standard::Aes70_2018 => "aes70-2018",
        }
    }

    /// The standard a key names, if it names one.
    pub fn from_key(s: &str) -> Option<Standard> {
        Standard::ALL.into_iter().find(|st| st.key() == s)
    }

    /// The documents and editions the key stands for.
    pub const fn document(self) -> &'static str {
        match self {
            Standard::Ptp => "IEEE 1588-2019 (with a-2023, b-2022, c-2024, d-2023, e-2024)",
            Standard::Aes67 => "AES67-2023 (PTP on the IEEE 1588-2019 basis)",
            Standard::St2059_2 => "SMPTE ST 2059-2:2021",
            Standard::St2110_10 => "SMPTE ST 2110-10:2022",
            Standard::St2110_30 => "SMPTE ST 2110-30:2025",
            Standard::St2110_31 => "SMPTE ST 2110-31:2022",
            Standard::St2022_7 => "SMPTE ST 2022-7:2019",
            Standard::Aes70 => "AES70-1, AES70-2 and AES70-3, 2024 editions",
            Standard::Nmos => "AMWA IS-04 v1.3, IS-05 v1.1 and v1.2, BCP-002, BCP-003-01, IS-10",
            Standard::Mdns => "RFC 6762, RFC 6763",
            Standard::Sap => "RFC 2974",
            Standard::Ieee802 => "IEEE 802-2024 8.4",
            Standard::Aes67_2018 => "AES67-2018",
            Standard::Ptp2008 => "IEEE 1588-2008",
            Standard::Aes70_2018 => "AES70-2018",
        }
    }

    /// Whether `strict` may be set on this key yet. The older editions
    /// have registry rows but no strict mode in the first phases
    /// (design 1.2).
    pub const fn strict_offered(self) -> bool {
        !matches!(
            self,
            Standard::Aes67_2018 | Standard::Ptp2008 | Standard::Aes70_2018
        )
    }

    /// The standards this one references or profiles (design 1.2). Strict
    /// on this one makes those strict too, unless they have an override
    /// of their own.
    ///
    /// ST 2110-31 referencing ST 2110-10 is not in the design's list; it
    /// is added here because every ST 2110 part is built on ST 2110-10.
    pub const fn references(self) -> &'static [Standard] {
        match self {
            Standard::St2110_30 => &[Standard::Aes67, Standard::St2110_10],
            Standard::St2110_31 => &[Standard::St2110_10],
            Standard::St2110_10 => &[Standard::St2059_2],
            Standard::Aes67 | Standard::St2059_2 => &[Standard::Ptp],
            Standard::Aes67_2018 => &[Standard::Ptp2008],
            _ => &[],
        }
    }
}

impl fmt::Display for Standard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// A product, as the registry's "products" column names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Product {
    /// Anyway Stream: the `anyway` command and its library.
    Stream,
    /// Anyway Clock, the grandmaster appliance.
    Clock,
    /// Anyway Control, the AES70 libraries and face.
    Control,
    /// Anyway Route, the engine and its page.
    Route,
    /// Route's phone app (packet-timed only; never PTP).
    Phone,
}

impl Product {
    /// Every product.
    pub const ALL: [Product; 5] = [
        Product::Stream,
        Product::Clock,
        Product::Control,
        Product::Route,
        Product::Phone,
    ];

    /// Its name, as a word.
    pub const fn name(self) -> &'static str {
        match self {
            Product::Stream => "stream",
            Product::Clock => "clock",
            Product::Control => "control",
            Product::Route => "route",
            Product::Phone => "phone",
        }
    }
}

impl fmt::Display for Product {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A set of products.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Products(u8);

impl Products {
    /// No product.
    pub const NONE: Products = Products(0);
    /// Stream only.
    pub const STREAM: Products = Products(1 << Product::Stream as u8);
    /// Clock only.
    pub const CLOCK: Products = Products(1 << Product::Clock as u8);
    /// Control only.
    pub const CONTROL: Products = Products(1 << Product::Control as u8);
    /// Route only.
    pub const ROUTE: Products = Products(1 << Product::Route as u8);
    /// The phone only.
    pub const PHONE: Products = Products(1 << Product::Phone as u8);
    /// Every product.
    pub const ALL: Products = Products(0b1_1111);

    /// The union of two sets.
    pub const fn with(self, other: Products) -> Products {
        Products(self.0 | other.0)
    }

    /// Whether the set holds `p`.
    pub const fn contains(self, p: Product) -> bool {
        self.0 & (1 << p as u8) != 0
    }

    /// Whether the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}
