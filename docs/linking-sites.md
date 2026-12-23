<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Linking two sites

How to carry audio between two places over a VPN or the internet. The design behind it, and what comes next, is in [design/wan-links.md](design/wan-links.md).

| You have | Use |
|---|---|
| A VPN between the sites (Tailscale, WireGuard, a router's own), Anyway Stream at both | [`anyway link`](#1-anyway-link-over-a-vpn) |
| No VPN, but one end can open a UDP port | [An SRT or RIST gateway pair](#2-a-gateway-pair-srt-or-rist), encrypted by the gateways |
| No VPN, and neither end can open a port | Set up a VPN. There is no relay of ours, and nothing here connects two such ends |

**What this is not.** AES67 is made for a local network with one clock. A link carries AES67's audio (RTP with L16 or L24) between sites; it is not AES67 conformance over the internet, and we don't claim that. Each site keeps its own clock. PTP, announcements and control never cross.

**Never send a plain stream across the internet.** It is not encrypted, and what the way loses is gone. `anyway send --dest` to a public address warns about it.

## 1. `anyway link`, over a VPN

One end listens, the other calls. Audio goes either way, or both, over one UDP port.

At site B, naming the address site A has on the VPN:

```sh
anyway link listen --from SITE-A-VPN-ADDRESS --name "Site B" --input --play
```

At site A, naming site B's:

```sh
anyway link call SITE-B-VPN-ADDRESS --name "Site A" --input --play
```

Then, at each end, a line a second:

```
Site B | 240 ms | Good | round trip 41 ms | lost 12, repaired 12, dropouts 0 | margin 171 ms | following the other end, +3.1 ppm | sent 60000 (9 again), dropouts there 0
```

The first number is the delay. The margin is what the latest packet of the last second or two left of it: at zero, audio goes missing. `held up here N ms` appears when this machine, and not the line, kept the link waiting. The word is `Good`, `Repairing` (packets were lost and came back in time) or `Dropouts`. `anyway link status`, in another window, says more: the last hour at both ends, and what is wrong and what to do about it. Every flag is in [COMMAND.md](COMMAND.md#anyway-link).

### The delay

For ten seconds the link measures the line, and is silent. Then it picks a delay and holds it, because people patch around a known delay.

| `--delay` | For | On a home line (round trip 40 ms) |
|---|---|---|
| `short` | Talking. Expect some dropouts | about 100 ms |
| `normal` (default) | Programme, contributions | about 240 ms |
| `safe` | Transmitters, cellular lines | about 490 ms |
| a number, 20 to 2000 | You know what you want. It never changes | |

What a sound card needs comes on top. The delay grows only when it must: slowly while nothing is late yet, or in one step when audio already comes too late. It doesn't shrink; start the link again for a fresh measurement.

### Which addresses

A link does not encrypt its audio. So it refuses every address that isn't private or a VPN's, to call and to be called from:

| Allowed | |
|---|---|
| 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 | Private networks |
| 100.64.0.0/10 | Tailscale. Also internet providers' carrier-grade NAT, which is one more reason for `--from` |
| fd00::/8 | Unique local IPv6 (Tailscale, WireGuard) |
| 169.254.0.0/16, fe80::/10 | One cable or one Wi-Fi network |
| 127.0.0.0/8, ::1 | This machine |

Addresses only: names are not looked up. A link-local IPv6 address (`fe80::`) needs its network's number in `--bind`: `[ADDR%N]:PORT`.

**A private address is not a private path.** The link can check the address. It can't see what lies between the two ends. In these cases the address passes the rule, and strangers can still hear the audio or reach the port:

| The path | What goes wrong | Do |
|---|---|---|
| A tunnel without encryption (GRE, IPIP, plain L2TP or VXLAN, a VPN with its cipher off) | Everyone on the way can listen in and forge | Use Tailscale, WireGuard, or another tunnel that encrypts |
| A routed private network (offices joined by a provider's lines, a campus, a hotel or venue network) | Its operators, and whoever shares it, can do the same | Run a VPN over it |
| **A router that forwards a public port to the listening end and rewrites the source to its own address** | All of the internet then seems to come from the router. **`--from ROUTER-ADDRESS` would let everyone in** | Never forward a port to a link. Never give a router's address to `--from` |
| A provider's carrier-grade NAT (100.64.0.0/10) | An address in it can be another customer of that provider | Give `--from` the other end's Tailscale address (`tailscale ip` there), and check with `tailscale status` that it is yours |

If you aren't sure that the path is encrypted end to end, treat it as public and use a VPN over it.

### Who may call

The listening end answers only the addresses given with `--from`. Anyone else gets no answer at all, and can't make it send, take memory or flood a third party. On Linux their packets are dropped before the link sees them, so a flood of them doesn't touch the audio unless it fills the line itself. On macOS and Windows the link has to look at each one, and a heavy flood can cost dropouts.

**A forged address gets past `--from`.** The address on a packet is only what its sender wrote. Someone on the same local network, or anywhere that lets forged addresses through, can write an allowed one. Without seeing the answers they can't start a link or put audio into it. They can:

- flood the port: a heavy flood costs dropouts, and `anyway link status` says that something floods it;
- get in the way of a call being made.

Tailscale and WireGuard check the address of every packet against the key it came with, so there only the other end itself can use its address.

What else is left: whoever can read the packets on the way, or send and receive as an allowed address, can listen in and can forge. Inside an encrypting VPN that is the other end, or the VPN's owner. On a shared local network it may be more people, so use a VPN there too.

### Two clocks

Each end follows the other's rate, so the delay stays constant, but the two sites are not in step to the sample. With `--ptp --interface ADDR` at both ends, and a grandmaster at each that says its time is traceable (a GNSS receiver at both sites), audio plays at its timestamp plus a fixed delay. If either end loses that, the link goes on by the other's rate without a break.

### When it doesn't work

| It says | Do |
|---|---|
| `No answer...` | Start the other end, and check that both run the same release. Check `--from` there, and that its firewall lets UDP 5010 in on the VPN |
| `Not enough bandwidth. Needs 2.7 Mbit/s; 49 % arrived...` | The line is too small for the stream. It stopped so as not to fill the line, and tries again by itself: after 30 s, then more slowly. Use one channel, `--encoding L16` or `--packet-time 4000` |
| `The other end sends nothing until its PTP clock has a time` | It was started with `--ptp`: check the PTP leader at that site, or leave the flag out |
| `Dropout: the latest packet came N ms past the delay; this end's threads were held up M ms at most` | If M is large, this machine is too busy. If it is small, the line held packets up: give a longer `--delay`, or look at the Wi-Fi |
| `Nothing heard for N s` | The line is down. It comes back by itself |
| `audio comes too late for this delay` | Give a longer `--delay`, or a preset |

Stereo L24 needs 2.7 Mbit/s each way in 1 ms packets, 2.4 in 4 ms ones; 8 channels, 9.6. A VPN adds its own headers.

## 2. A gateway pair (SRT or RIST)

A gateway program at each site carries the stream between them, repairs loss and encrypts. Anyway Stream sends to the gateway at its own site and receives from the other. Both recipes were run as written; see [What was checked](#what-was-checked).

In all of these, `GATEWAY-A` is the address of site A's gateway machine on its own network, `SITE-B` the address site A reaches site B at (its public address, with the UDP port forwarded to its gateway, or its VPN address), and `RECEIVER-B` the machine that plays at site B.

**Send at site A**, to the gateway there, and write the description:

```sh
anyway send --dest GATEWAY-A --name "Site A" --input --sdp-out a.sdp
```

Add `--free-run` if site A has no PTP clock.

**Take one line out of the description**, then bring the file to site B. The line says that the stream comes from site A's sender, and at site B it comes from the gateway, so a receiver would refuse it:

```sh
sed '/^a=source-filter/d' a.sdp > b.sdp
```

**Receive at site B:**

```sh
anyway receive --sdp b.sdp --stream-clock --play
```

### SRT

`srt-live-transmit` comes with SRT. Site B listens on UDP 9000, site A calls. The passphrase (10 to 79 characters) must be the same; the latency is in ms: take about four round trips. SRT's own default is 120.

At site B first, then at site A:

```sh
srt-live-transmit -q "srt://:9000?mode=listener&latency=200&passphrase=change-this-phrase&pbkeylen=16" "udp://RECEIVER-B:5004"
srt-live-transmit -q "udp://:5004" "srt://SITE-B:9000?mode=caller&latency=200&passphrase=change-this-phrase&pbkeylen=16"
```

### RIST

With an FFmpeg that has RIST (`ffmpeg -protocols` lists `rist`), which uses librist and its Main profile. Site B listens on UDP 5004. The two `300` are the size of one packet: 12 bytes, and 144 for each channel of L24 at 48 kHz in 1 ms. For 8 channels it is 1164. Both must match the stream, or its packets are cut in the wrong places.

At site B first, then at site A:

```sh
ffmpeg -fflags nobuffer -flush_packets 1 -rist_profile main -buffer_size 300 -encryption 128 -secret "change-this-phrase" -f data -raw_packet_size 300 -i "rist://@:5004" -map 0 -c copy -f data "udp://RECEIVER-B:5004?pkt_size=300"
ffmpeg -fflags nobuffer -flush_packets 1 -f data -raw_packet_size 300 -i "udp://:5004" -map 0 -c copy -rist_profile main -buffer_size 300 -encryption 128 -secret "change-this-phrase" -pkt_size 300 -f data "rist://SITE-B:5004"
```

GStreamer's `ristsink` and `ristsrc` (1.28.10) carried the stream too, but repaired nothing in our runs. We don't recommend them for this.

### Other AES67 receivers at site B

A gateway carries site A's packets with site A's timestamps. Another maker's receiver plays those only if both sites have common time (GNSS at both), and only if it allows a link offset longer than the gateway's delay. Many don't offer that (UNVERIFIED for each maker). `anyway receive --stream-clock` needs neither.

## 3. A plain stream over a VPN

Without repair, for a line that loses nothing:

```sh
anyway send --dest SITE-B-VPN-ADDRESS --name "Site A" --input --sdp-out a.sdp
anyway receive --sdp a.sdp --stream-clock --play
```

`--ttl HOPS` on `send` says how many routers the packets may pass.

## What was checked

On 2026-12-22, on one Linux machine, in network namespaces with a router between them (netem). No run here crossed the real internet, and both ends shared one crystal. Loss patterns were chosen, not recorded.

| What | Path | Result |
|---|---|---|
| Plain stream, 60 s | 20 ms each way, 0.5 % lost in bursts of 5 | 345 of about 60,000 packets lost |
| SRT pair as above, 200 ms, 60 s | The same | 0 lost |
| SRT pair, 400 ms, 60 s | 40 ms each way, 1 % in bursts of 10 | 0 lost |
| RIST pair as above, 300 ms, 60 s | 20 ms each way, 0.5 % in bursts of 5 | 0 lost |
| RIST pair, 400 ms, 60 s | 40 ms each way, 1 % in bursts of 10 | 3 lost |
| RIST pair with different phrases | | Nothing passed |
| `--ttl` 1, 32, 64, and none, read off the wire | | 1, 32, 64, and the system's 64 |

`anyway link` has its own tests: [design/wan-links.md](design/wan-links.md#what-was-tested).

### Your own line, for an hour

`scripts/link-run.sh`, in a clone of the repository, runs a link for an hour with a tone each way, records what comes, and compares it with what was sent. On Linux or macOS at both ends. **Build both from the same commit**: two ends with different versions of the link's messages don't hear each other. Then start the listening end first:

```sh
git rev-parse --short HEAD                        # the same at both ends
cargo build --release -p anyway-cli && cargo build --release -p anyway-stream --example tone_check
scripts/link-run.sh listen SITE-A-VPN-ADDRESS     # at site B
scripts/link-run.sh call SITE-B-VPN-ADDRESS       # at site A
```

Each leaves a folder in `~/link-runs`, with `summary.txt`. It takes 1 GB of disk at each end, and about 1.4 GB of data each way with a VPN's headers. We would like to hear the results ([HELP-WANTED.md](HELP-WANTED.md)); the folder holds your VPN's addresses, so send the summary's figures and not the folder.
