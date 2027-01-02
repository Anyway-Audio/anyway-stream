<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Recording a show

    anyway record show "Stage left" "Stage right" foh.sdp   # these streams
    anyway record show --all                                # every stream announced

Every channel becomes a WAV file of its own in the folder `show`, named by
stream and channel (`Stage left ch01.wav`). Drag them all to the
beginning of an audio editor's timeline and they line up. Ctrl-C ends the
recording. If something is in the folder already, the recording goes into
`show/take-2`, then `take-3`: nothing is ever overwritten.

## What is saved unchanged, and what is not

Every sample of an L16, L20, L24 or 32-bit float stream is saved with exactly
the value it was sent with: whole numbers as 24-bit WAV, floats as 32-bit float
WAV, nothing rounded, clipped or resampled. Not saved as sent are packets that
never came (silence, listed) and, of an AES3 stream (AM824), everything but its
audio.

A float stream may carry samples that are not numbers (NaN or infinity). They
are kept too, and the command and `recording.txt` say so, because a player may
fall silent, make a loud noise or refuse such a file.

## What lines up, and how well

- **Streams on one PTP clock: to the sample.** Each sample is put where its
  timestamp says. All tracks begin at the same sample and are equally long.
- **Streams that name no PTP clock or another PTP domain, or when no PTP clock
  is found within 15 s: by when their packets come**, a millisecond or so. The
  command says which these are. Their samples then follow each other as they
  were sent, never stretched, so over hours such a stream drifts against the
  others as its own clock does (10 parts in a million are 36 ms an hour).

A stream sent on two networks (SMPTE ST 2022-7) is received on both; give the
second with `--secondary-interface`.

## When something is missing

A gap is silence of exactly the missing length, so nothing after it moves. A
stream that comes later, or goes and comes back, goes on in its place in time.
A stream that restarts is not taken before its new identity is sure, which
costs some tens of its packets. Every gap is:

- a line in `recording.txt` beside the tracks: time, stream, first sample,
  length and reason;
- a marker in that stream's files (written when the recording ends; up to
  10,000 a stream);
- counted in the status line and at the end.

**A sender that restarts with its timestamps off** (by 100 ms, say) is recorded
where its timestamps say: on a common clock they are the only word on where the
audio belongs. If they jumped by more than 2 ms (or a packet's length, if that is
more) against when the packets come, `recording.txt` and a marker say by how many
samples, where the new audio begins. Whether the timestamps or the network's
delay changed cannot be told from here, so nothing is moved. A stream without a
common clock that is off by more than 20 ms is put where its packets come instead.

A stream without a common clock that restarts is listened to for a second to find
its place; what it sent meanwhile is then recorded too. If it restarts **again**
within that second or so, what it sent between the two restarts is lost, and
listed as "not received".

The exit status says it to a script: 0, nothing is missing; 3, recorded, but
something is missing (see `recording.txt`); 1, it could not record.

## Power cuts and disks

- **A power cut or a crash** costs the last second or two: about once a second
  the files are brought safely onto the disk, and only then do their headers
  say so. The files play as they are; the markers are then missing, the list
  has the gaps.
- **A full disk** is said when there is room for less than 30, 10 and 2
  minutes. When it is full, the tracks go on as silence, listed, and recording
  goes on by itself once there is room again.
- **A slow disk** holds nothing up: 10 seconds of audio (at most 256 MB) are
  kept in memory. What does not fit any more becomes a listed gap.
- One channel at 48 kHz takes 518 MB an hour, 64 channels 33 GB; of a float
  stream 691 MB and 44 GB.
- A file for each channel is open all the while. A system that allows a program fewer (256 on
  macOS, often 1,024 on Linux) says "Too many open files" at the start: `ulimit -n 4096` in that
  terminal, or `--file-per-stream`.
- A file over 4 GB (8 hours of a channel at 48 kHz, 6 of a float one) becomes RF64, which most
  audio editors read. A disk formatted as FAT32 cannot hold files that large:
  use exFAT, NTFS, APFS or ext4.

## Measured, and not

64 channels at 48 kHz (8 streams of 8, one minute, on a PC with a 3.7 GHz
processor, sent and received on that one computer): 64 files, 9.2 MB/s to the
disk, no gap, 14 % of one processor core and 90 MB of memory. The size of a file
over 4 GB was tested with a file that is mostly a hole, not with eight hours of
audio.

Sent and received on one computer, over one path and over two that each lost a
third of the packets, compared bit for bit with the files: all 65,536 values of
L16, all 16,777,216 of L24, and 18 million floats: random patterns, both zeros,
subnormals, infinities and NaNs.

With a PTP leader (linuxptp), two senders and the recorder on a virtual network
of one computer, tones of two streams, one of them sent on two paths, were
recorded with their phases equal to the sample.

Not tried yet: a Raspberry Pi, a real power cut (a killed process is tested),
a memory card or USB disk, a real network with devices of other makers, macOS
and Windows (it is built for them).

It does not play back, show levels, or record a stream whose description
changes to another format or address while it runs: that stream is silence from
there on, and this is said.
