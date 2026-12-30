<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Network guide for operators

How to set up the network so that PTP and AES67 audio stay safe and steady. This page is for the person who runs the switches. It is about the network, not about Anyway Stream's code. For what the code does and bounds, see [trust-and-the-network.md](trust-and-the-network.md) and [robustness.md](robustness.md).

AES67 and PTP have no authentication and no encryption. Any host on the media network can claim to be the clock, send forged time, or send audio. The code detects and bounds much of this. It cannot prevent it. The network can. Most of this page is about making the network do that.

**Where the advice comes from.** The threat list is SMPTE ER 1009:2023 (sections cited below by number; it is not quoted here), plus AES67-2023 and IEEE 1588. Clause numbers are given so you can check them. Anything marked **UNVERIFIED** was not tested here or not read in a source we hold. Switch menus differ by maker, so the steps say what to achieve, not which button to press. We make no claim about any one maker's switches.

**The rule that stays.** The best clock leads. A clock that is truly better should win. These controls stop a clock that only claims to be better, and a host that should not be on the plant at all.

Addresses below are examples from the documentation range (192.0.2.0/24, RFC 5737). Use your own.

## The short list

1. Use switches that are PTP-aware: boundary clock or transparent clock.
2. Make every port that should never face a clock leader-only.
3. Turn on IGMP snooping, and make sure one querier exists.
4. Put PTP in the top queue (DSCP 46), media in the next (DSCP 34).
5. Keep PTP management messages off the media network.
6. Turn off every port that is not in use.
7. Allow-list the hosts that may plug in, and log access to the switches.
8. Turn Wi-Fi off on machines that carry media.
9. Keep the control network apart from the media network.
10. Block PTP at guest and site edges.
11. Site the GNSS antenna with care.
12. Use 802.1X where the switches and hosts support it.

## 1. PTP-aware switches

An ordinary switch forwards PTP like any multicast. Its queues add delay that changes from packet to packet, and that shows up as clock jitter. A PTP-aware switch does something about it:

- A **transparent clock** measures the time each PTP packet spends in the switch and adds it to the packet's correction field, so the receiver can take it out. IEEE 1588-2019 clause 10 (UNVERIFIED clause number for the 2019 edition; it is the clause for transparent clocks in the 2008 edition).
- A **boundary clock** ends the PTP path on each port and runs its own clock. It follows the clock upstream and serves the hosts downstream. It does not forward the leader's Sync messages.

Which to use:

- A boundary clock also limits the damage from a bad host: a forged Sync or Announce on one port reaches the switch, not the whole network. ER 1009 names boundary-clock switches as a main preventive control (5.2, 5.4, 5.5, 5.11, section 7).
- A transparent clock keeps one clock for the whole network, and forwards what any host sends. It gives better timing than an ordinary switch but no protection against a forger.
- AES67 runs on ordinary switches too. Many small networks do, and it works. Anyway Stream has so far been tried only through ordinary switches, so the behaviour behind boundary-clock switches is **UNVERIFIED** here (see [HELP-WANTED.md](HELP-WANTED.md)).

If a switch offers a PTP profile, pick the one that matches your devices. For AES67 that is normally the media profile (AES67-2023 and AES R16 describe the parameters). Check that the domain number on the switch matches the domain your clock serves.

## 2. Leader-only ports

A port set to lead only (timeTransmitterOnly in IEEE 1588g; what makers call it differs and is **UNVERIFIED** per maker) will serve time to the host behind it but never accept a clock from it. A host that sends Announce messages there cannot win the best-clock election on that switch.

- Set every port that faces a computer, a stage box or any device that should only follow, to leader-only.
- Leave open only the port or ports where the real grandmasters sit, and the uplinks between switches.
- This is the single most useful control against a rogue or mistaken clock (ER 1009 5.2 and 5.11).

A side effect: an accidental clock from a laptop running a PTP daemon cannot take over. That is the commonest case, and it needs no attacker.

If you use more than one grandmaster (a primary and a backup), leave all of their ports open. Pin the primary and the backup by priority on the clocks themselves.

## 3. IGMP snooping with a querier

AES67 media is usually multicast. Without IGMP snooping, a switch floods every stream to every port. That fills slow links and leaves a hidden hazard: an audio stream reaches hosts that never asked for it, and can crowd out PTP.

- Turn IGMP snooping on, for the VLAN that carries media.
- Make sure exactly one **querier** exists on that VLAN. Snooping forgets memberships when no querier is asking. The symptom is a stream that works for a few minutes and then stops. Put the querier on the main switch, with the lowest address among the candidates (the elected querier is the lowest address, per the IGMP rules in RFC 2236 and RFC 3376; UNVERIFIED on a given switch).
- AES67 asks receivers to support IGMPv2 and, preferably, IGMPv3 (AES67-2023 clause 10.2). Check that the switch does what your devices send. A querier that only speaks v2 with devices on v3 is a known source of trouble.
- Do not forward PTP's group (224.0.1.129), or the peer delay group (224.0.0.107) where `--ptp-delay-mechanism p2p` is used, as ordinary media. PTP and the reserved groups such as 224.0.0.x are not joined by IGMP and are often flooded to all ports by design. That is correct. Leader-only ports and edge blocks (sections 2 and 10) are how you limit them.

`anyway doctor` has `igmp` and `multicast` checks. They show what one host can see. They do not show the switch's configuration. See [COMMAND.md](COMMAND.md#anyway-doctor).

## 4. QoS

AES67-2023 clause 6.2, table 1, sets the default marks:

| Traffic | Default DSCP |
|---|---|
| PTP (Announce, Sync, Follow_Up, Delay_Req, Delay_Resp, and the peer-delay messages) | 46 (EF) |
| Media (RTP and RTCP) | 34 (AF41) |
| Everything else, including PTP management and discovery | 0 (best effort) |

What to configure:

- Put DSCP 46 in the **top** queue (strict priority). PTP packets are few and small, so this costs the audio nothing, and it keeps the clock steady when the link is busy.
- Put DSCP 34 in the next queue, with enough bandwidth for all of the streams.
- Trust the marks at the ports that face media devices, and do not rewrite them. If a switch resets marks to 0, PTP loses its priority and jitter rises under load.
- If you must not trust marks from a port (a laptop, a guest), reset them at that port.
- Marks are a request. The standard notes that a network may ignore incoming marks and classify by UDP port or address instead (AES67-2023 clause 6.2, note 1; annex B has guidance for administrators).

Check: `anyway doctor dscp` reports the mark the leader's Syncs arrive with, and from a second machine running `doctor` whether marks survive the switch. A clean pass on a quiet network does not prove the queues are right under load. Load the network and watch the jitter and path delay in your monitoring. Anyway Stream's own events are sent with DSCP 46 ([st2110-30.md](st2110-30.md), clause 6.9). Where a PTP-aware switch handles PTP itself, check whether its own PTP traffic needs a mark too (**UNVERIFIED**; it varies).

## 5. Keep PTP management off the media network

PTP management messages can read data sets and, on some clocks, change them. A forged or looping management message can change a clock's priority or cause a storm (ER 1009 5.8, 5.9, 5.14, 5.15).

- Anyway Stream answers management read-only and by unicast, and rate-limits it. `--ptp-management off` turns the answers off ([COMMAND.md](COMMAND.md)). Clocks from other makers may allow writes. Check each one and turn off network management where it has a setting. Whether a given clock accepts a network write is **UNVERIFIED** until you test it.
- If a switch can filter by PTP message type, drop management messages (type 13) at ports facing media devices. Most switches cannot filter by message type.
- Do **not** block UDP port 320 as a whole. That is the general-message port. Announce and Follow_Up use it too, and blocking it breaks the clock.
- Do not allow the management address of a switch or a clock to be reachable from the media VLAN (see section 9).

A boundary-clock switch does not forward management messages meant for the hosts behind it. That is a design property of boundary clocks, but the exact behaviour is **UNVERIFIED** for any given switch.

## 6. Turn off spare ports

A free wall socket is a way onto the plant. Turn off every switch port that is not in use. It costs nothing, and it catches the commonest weak point.

- Shut the port in the switch, not only by pulling the cable.
- For ports you need but do not always use, put them in a quiet VLAN with no route to the media network, and move them when needed.
- After a show or a rebuild, check the list of active ports against the list of devices.

## 7. Allow-lists and access logging

- **Port security.** Where the switch supports it, limit each port to the MAC address of the device meant to be there, or a small number of addresses. Then a swapped device raises an alarm instead of joining. MAC addresses can be copied, so this raises the effort of an attack. It does not stop one.
- **Management access.** Allow the switch's web page and command line only from the operators' addresses, for example 192.0.2.10 and 192.0.2.11. Use a named account for each person, with a strong password or key. Turn off protocols you do not use (Telnet, plain HTTP, SNMP v1 and v2c with default community names).
- **Logging.** Send the switch's log to a machine that keeps it: logins, configuration changes, port up and down, and security events. Check that the switches' clocks are right, or the log's times mean nothing.
- **Change control.** Keep a copy of every switch's configuration. Do not change it on show day. A wrong change on a switch is a main cause of lost audio (ER 1009 5.17).
- **Alerts.** In Anyway Route, a leader change and a lost lock raise alerts. They show that something changed, not which switch setting caused it.

## 8. Wi-Fi off on media machines

A computer on the media network and on Wi-Fi at the same time is a bridge between your plant and the wireless network (ER 1009 6.2). Anyone who gets onto that Wi-Fi can reach the plant through it.

- Turn Wi-Fi off, or remove the card, on any machine that sends or receives media or serves PTP.
- If it must stay on, keep IP forwarding off, and keep the Wi-Fi in a different network from the media VLAN.
- PTP does not keep good time over Wi-Fi. Anyway Stream will not serve time on a Wi-Fi or unknown link. It refuses and says so. `anyway doctor interface` warns when a Wi-Fi interface is in use.

## 9. A separate control network

Controls (the routing page, AES70, NMOS, switch management) have little or no authentication today ([trust-and-the-network.md](trust-and-the-network.md)). Anyone who can reach them can change routing, and in Anyway Route's case change which engine is pinned as clock leader (ER 1009 5.14, 6.3).

- Put control traffic on its own VLAN and, where you can, its own switch ports or network. Keep it away from guest, office and Wi-Fi networks.
- On the control network, allow only the operators' machines. A firewall rule that lists them is enough: for example, accept the control ports from 192.0.2.0/28 and drop the rest.
- Media devices with two interfaces (one media, one control) are the cleanest layout. Check that the machine does not forward packets between the two.
- Do not route the control VLAN to the internet.

## 10. Block PTP at guest and site edges

PTP is local. At every edge where your plant meets another network, stop it.

- **Guest and visiting systems.** A broadcast truck, a visiting band's rack or an office network, plugged into yours, can bring a clock that wins the election (ER 1009 6.4). Place such systems behind a firewall or a router that does not forward PTP. Give each side its own grandmaster, or give the visitor a leader-only port.
- **Between sites.** Do not run PTP over a wide-area link. Each site has its own grandmaster, ideally each fed by GNSS. Block PTP's group (224.0.1.129) and UDP ports 319 and 320 at the site router.
- **Routers.** Most routers do not forward link-local or administratively scoped multicast. Check that yours does not. Anyway Stream's `--ptp-on-link-only` also ignores clocks off the interface's own subnet, as a second line of defence ([COMMAND.md](COMMAND.md)).

## 11. GNSS antenna siting

A clock that locks to GNSS (GPS and the like) can be jammed or spoofed (ER 1009 5.3). The antenna is the weak point.

- Put the antenna on the roof, in a clear sky view, high and away from public streets, balconies and windows where someone could place a transmitter nearby.
- Use a good cable with a lightning arrester and ground it by the building's rules.
- A multi-band, multi-constellation receiver is harder to fool than a single-band one. Buy one if the budget allows. It is a suggestion, never a requirement.
- If your network has two separate paths for audio (ST 2022-7), consider two antennas, so that one fault or one jammer does not take both clocks.
- Watch the satellite count and the position the receiver reports. A sudden drop in satellites, or a position that moves on a fixed antenna, is a warning sign. Anyway Clock does not yet check for this on its own (BACKLOG; not yet built).
- Keep a second time source in mind (a second grandmaster, or an NTP source) so that a bad GNSS fix is noticed.

## 12. 802.1X

IEEE 802.1X lets a switch let a device onto a port only after it proves who it is (ER 1009 section 8.2).

- Where your switches support it, use it on ports that face computers. Linux hosts can take part as supplicants, using wpa_supplicant on the wired interface (**UNVERIFIED** here; not tried with our hardware).
- Most AES67 devices today have no supplicant. Use MAC-based fallback or put those ports on a fixed VLAN, and use the allow-list of section 7 for them.
- It needs an authentication server (RADIUS). On a small network this may not be worth the effort. Sections 6 and 7 give most of the value with less.
- Anyway Stream's own pages need no change for it.

## Opening the routing page from a Flatpak browser

Browsers installed as Flatpak packages (for example Chrome from Fedora's Flatpak) cannot resolve `.local` names. The reason is that the sandbox cannot reach the host's multicast DNS (UNVERIFIED in detail). Opening the routing page (Anyway Route's page) by a `.local` name fails with a name error. The same page works in a browser installed the ordinary way.

Open the page by IP address instead:

- Use the engine's IP address and port, for example `http://192.0.2.20:PORT/`. Anyway Route's documentation gives the port.
- If you need a name, put it in your DNS server or the machine's hosts file (whether the Flatpak sandbox reads the host's hosts file is **UNVERIFIED**). Anyway Stream's description server accepts an IP address, `localhost` or a `.local` name as the `Host` header, as a guard against DNS rebinding ([COMMAND.md](COMMAND.md)). Whether another name is accepted by a given page is **UNVERIFIED**.
- A fixed address helps: reserve one for the engine on the control network.

The fault is in the browser's sandbox, not the engine.

## What is not covered

- Authentication of PTP messages (IEEE 1588-2019 annex P) is not built in Anyway Stream or Anyway Clock, and few devices have it. The controls above are the practical substitute.
- Any one maker's switch menus. Read your switch's manual for the names.
- Dante-specific and other-protocol networks.
- Encrypted audio. AES67 has none.

## Sources

- SMPTE ER 1009:2023, sections 5.2 to 5.18, 6.2 to 6.5, 7 and 8.2 (cited by number).
- AES67-2023 clauses 6.2 (QoS, table 1), 10.2 (multicast, IGMP) and annex B (network guidance).
- IEEE 1588 (transparent clocks, boundary clocks, management messages).
- IEEE 802.1X (port access control).
- RFC 2236, RFC 3376 (IGMP), RFC 5737 (example addresses).
