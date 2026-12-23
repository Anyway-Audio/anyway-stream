# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""How each PTP program is started, as a follower and as a leader.

Every program is a black box: the flags and settings here come from its own
manual page, --help or shipped example configuration, never its source.
Each keeps its own defaults but for what the comparison fixes for all
(domain, message rates, delay mechanism, software timestamps, UDP/IPv4) and
what is needed to run at all; those are marked "needed".
"""
import os

# log2 of the message intervals, as the standard states them.
PROFILES = {
    # IEEE 1588 default profile rates.
    "default": dict(announce=1, sync=0, dreq=0, timeout=3),
    # AES67's media profile: 8 Syncs a second.
    "media": dict(announce=1, sync=-3, dreq=0, timeout=3),
}

# "ptp4l-twin" is ptp4l once more, set up the same: how much two runs of one
# program differ by chance is the comparison's own noise.
FOLLOWERS = ["anyway", "ptp4l", "ptp4l-twin", "ptp4l-linreg", "ptpd", "statime", "ppsi"]
LEADERS = ["anyway", "ptp4l", "ptpd", "statime", "ppsi"]
# sfptpd refuses a veth ("does not match eligible physical interface
# criteria"): it is for mode (b), on real cards, only.
HARDWARE_ONLY = ["sfptpd"]


class Tools:
    """Where the binaries are: DIR holds what `prepare.sh` puts there."""

    def __init__(self, directory, anyway):
        self.dir = directory
        self.anyway = anyway

    def path(self, name):
        if name == "anyway":
            return self.anyway
        # Another build of ours beside it, as "anyway-main".
        if name.startswith("anyway-"):
            return os.path.join(self.dir, name)
        if name.startswith("ptp4l"):
            return os.path.join(self.dir, "ptp4l")
        return os.path.join(self.dir, name)

    def has(self, name):
        return os.access(self.path(name), os.X_OK)


def _write(directory, name, text):
    path = os.path.join(directory, name)
    with open(path, "w") as f:
        f.write(text)
    return path


def command(tools, impl, role, node, profile, directory):
    """(argv, extra environment) to run `impl` as "follower" (never leads),
    "leader" (priority1 `node["p1"]`, may lead) on this node."""
    p = dict(PROFILES[profile["rates"]], **profile)
    domain, mech = p["domain"], p.get("mech", "e2e")
    ip, p1 = node["ip"], node.get("p1", 128)
    follow = role == "follower"
    exe = tools.path(impl)
    env = {}
    if impl == "anyway" or impl.startswith("anyway-"):
        argv = [exe, "--interface", ip, "--domain", str(domain),
                "--ptp-hardware-timestamps", "off"]
        if p["rates"] == "default":
            argv += ["--ptp-profile", "1588-" + mech]
        elif mech == "p2p":
            argv += ["--ptp-delay-mechanism", "p2p"]
        if follow:
            # needed: the test leaders are free-running (untraceable), and
            # other nodes' clock programs are visible in /proc.
            argv += ["ptp", "sys", "--untraceable", "--untraceable-limit-ms", "0", "--max-step-ms", "0",
                     "--alongside", "--utc-offset", "0"]
        else:
            argv += ["--grandmaster", "--priority1", str(p1), "ptp", "--measure"]
        return argv, env
    if impl.startswith("ptp4l"):
        text = ["[global]", f"domainNumber {domain}", f"logAnnounceInterval {p['announce']}",
                f"logSyncInterval {p['sync']}", f"logMinDelayReqInterval {p['dreq']}",
                f"logMinPdelayReqInterval 0", f"announceReceiptTimeout {p['timeout']}",
                f"priority1 {p1}", f"delay_mechanism {mech.upper()}",
                "time_stamping software", "network_transport UDPv4",
                "summary_interval 0", f"uds_address {directory}/uds",
                f"uds_ro_address {directory}/uds-ro"]
        if follow:
            text += ["clientOnly 1",
                     # the step policy anyway has by default (its manual's
                     # --step-limit-ms 128); ptp4l's own default never steps
                     # after the first update.
                     "step_threshold 0.128"]
        else:
            text += ["free_running 1"]  # a leader keeps its own time
        if impl == "ptp4l-linreg":
            text += ["clock_servo linreg"]
        text += ["[eth0]", ""]
        return [exe, "-f", _write(directory, "ptp4l.conf", "\n".join(text)), "-m", "-q"], env
    if impl == "statime":
        # needed: identity, as it takes none from a locally administered MAC
        text = f"""identity = "{node['mac'].replace(':', '')[:6]}fffe{node['mac'].replace(':', '')[6:]}"
domain = {domain}
priority1 = {p1}
slave-only = {"true" if follow else "false"}
loglevel = "warn"
[[port]]
interface = "eth0"
network-mode = "ipv4"
hardware-clock = "none"
announce-interval = {p['announce']}
sync-interval = {p['sync']}
announce-receipt-timeout = {p['timeout']}
delay-mechanism = "{mech.upper()}"
delay-interval = {p['dreq']}
"""
        return [exe, "-c", _write(directory, "statime.toml", text)], env
    if impl == "ptpd":
        text = f"""ptpengine:interface=eth0
ptpengine:preset={"slaveonly" if follow else "masterslave"}
ptpengine:domain={domain}
ptpengine:ip_mode=multicast
ptpengine:use_libpcap=n
ptpengine:delay_mechanism={mech.upper()}
ptpengine:log_announce_interval={p['announce']}
ptpengine:announce_receipt_timeout={p['timeout']}
ptpengine:log_sync_interval={p['sync']}
ptpengine:log_delayreq_interval={p['dreq']}
ptpengine:log_delayreq_interval_initial={p['dreq']}
ptpengine:log_peer_delayreq_interval=0
ptpengine:priority1={p1}
clock:no_adjust={"n" if follow else "y"}
clock:step_startup=y
clock:drift_handling=reset
global:foreground=Y
global:verbose_foreground=Y
global:lock_directory={directory}
global:log_statistics=n
"""
        env["LD_LIBRARY_PATH"] = os.path.join(tools.dir, "ptpd-libs")
        return [exe, "-c", _write(directory, "ptpd.conf", text)], env
    if impl == "sfptpd":
        text = f"""[general]
sync_module ptp ptp1
state_path {directory}/state
control_path {directory}/control.sock
run_dir {directory}
message_log stderr
stats_log stdout
non_solarflare_nics on
lock off
clock_control slew-and-step
persistent_clock_correction off
epoch_guard correct-clock
[ptp]
interface eth0
[ptp1]
ptp_mode {"slave" if follow else "master"}
ptp_domain {domain}
ptp_delay_mechanism {"end-to-end" if mech == "e2e" else "peer-to-peer"}
ptp_delayreq_interval {p['dreq']}
ptp_sync_pkt_interval {p['sync']}
ptp_bmc_priority1 {p1}
ptp_announce_interval {p['announce']}
ptp_announce_timeout {p['timeout']}
"""
        os.makedirs(os.path.join(directory, "state"), exist_ok=True)
        return [exe, "--no-daemon", "-f", _write(directory, "sfptpd.conf", text)], env
    if impl == "ppsi":
        text = f"""clock-class 248
clock-accuracy 254
domain-number {domain}
priority1 {p1}
sync-interval {p['sync']}
announce-interval {p['announce']}
port eth
iface eth0
proto udp
mechanism {mech}
"""
        argv = [exe, "-f", _write(directory, "ppsi.conf", text)]
        # -g: follow only; -t: leave the clock alone
        return argv + (["-g"] if follow else ["-t"]), env
    raise ValueError(impl)
