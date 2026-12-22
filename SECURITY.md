# Security policy

## Reporting a vulnerability

Report it privately, through GitHub's private vulnerability reporting,
where the repository has it enabled: the **Report a vulnerability**
button on this repository's **Security** tab
(https://github.com/Anyway-Audio/anyway-stream/security/advisories/new).
Please do not open a public issue, pull request or discussion for it. If
the button is missing, open a public issue that says only that you have
something to report privately, with no detail.

Say what you found, the version or commit, how to reproduce it (a packet
capture or a few bytes is ideal), and what it lets an attacker do. Remove
your own network's addresses, host names and clock identities first.

## In scope

- Every parser fed by the network: RTP, SDP, SAP, PTP, RTSP, DNS and
  multicast DNS, in `anyway-stream` and in the crates it reads them with,
  `anyway-stream-proto` and `anyway-dns` (those two are in Anyway Base's
  repository, https://github.com/Anyway-Audio/anyway-base; a report here or
  there reaches the same maintainer).
- Anything reachable from the local network while an `anyway` command
  runs: a panic, a hang, unbounded memory or CPU, reading or writing
  outside a buffer, or a packet that makes Anyway Stream send what it should
  not (for example serving PTP time it does not have).
- The Mac sound card's install scripts and shared memory, and the Linux
  card, where they let another local account or process do more than it
  should.

Out of scope: what the protocols themselves allow anyone on the LAN to
do. AES67 assumes a trusted network: anyone on it can announce streams,
send audio and answer as a PTP master, and Anyway Stream cannot tell them from
a real device. Reports that Anyway Stream bounds such a case badly (a table
that grows without limit, a forged master taking the clock for longer
than the rules say) are in scope. One known limit, stated in
docs/robustness.md: Announces forged with the clockIdentity of a
grandmaster that was given one (`--clock-id`), or that has an allow-list,
stop it serving while they come, and the grandmaster allow-list does not
help. Any other changes its identity once and serves on. Another: machines
cloned with one machine ID (`/etc/machine-id`) share the key of their clock
identities, so whoever holds one clone can test guesses of the other
clones' network card addresses against the identities they announce.

## Supported versions

Anyway Stream is alpha. Only the latest published version of each crate, and
`main`, receive fixes; there are no backports.

## Checking a download

Every file of a release made after 0.1.0-beta.7 has a build attestation, which says that this
repository's release workflow built it: [docs/verifying-downloads.md](docs/verifying-downloads.md)
says how to check one, what the install script checks by itself, and what is still trusted. A
release file that fails that check is a security report.

## What to expect

Reports are read. This is a small volunteer project, with no guarantee
of a response time. A fix is made in the advisory's private fork, released as a new version of
each affected crate, and the advisory is published with it, crediting
you unless you ask not to be named. A published version with a security
fault may be yanked.
