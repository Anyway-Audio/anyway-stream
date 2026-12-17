<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
-->

# Severity of defects

Every defect that is reported or found gets one of three levels. The level
decides what it blocks. This page is a policy: nothing in CI reads it.

Status: written for the 1.0 gates. The wording of S1 is the proposal of
D17 (the maintainer has ruled D17's beta length, not this wording), so it
stays a proposal until it is confirmed. It is the scale the maintainer uses
for triage from now on. Whether issues carry a label for it is listed
under "Not set up yet" below.

## The levels

**S1.** Paradiso does one of these and does not say so:

- It loses audio silently: samples are dropped, replaced by silence,
  repeated or played at the wrong time, and the counts and messages show
  nothing wrong.
- It harms the network: it serves a clock when it should only follow, or
  joins or sends to a multicast group it should not.
- It reports wrong counts: lost, late, reordered, duplicate, resync or
  sent figures that differ from what happened.

**S2.** Paradiso fails loudly, or needs a restart to recover:

- It stops with an error, a panic or a hang that it reports.
- A stream or the clock does not come back after the cause is gone (a link
  back up, a wake from sleep, a sender restart) until the program is run
  again.

**S3.** Everything else: wrong or unclear wording, a missing option, a
slow start, a cosmetic fault in the output, a document that is wrong.

A defect that fits two levels takes the higher. A security hole is handled
as [SECURITY.md](../SECURITY.md) says, privately, and is treated as S1
whatever its other level.

"Silently" is the test that separates S1 from S2. The same loss of audio
is S2 if the program says so at once and says what happened, and S1 if it
does not.

## Triage

1. Whoever finds or reads the report gives it a level and writes the
   reason in one line.
2. Anything that might be S1 is reproduced first, and kept at S1 until a
   reproduction or the code shows it is not.
3. The level is changed in the open, with the reason, never quietly.
4. An S1 or S2 report that cannot be reproduced stays open and says what
   was tried.
5. A report from outside gets an answer that names its level.

## What each level blocks

| Level | A release (beta, release candidate or 1.0) |
|---|---|
| S1 | Always blocks. Nothing waives it. |
| S2 | Blocks, unless it is waived in writing beside its gate in the release record, with the reason and who waived it. |
| S3 | Never blocks. It goes in the CHANGELOG's "Known issues" when a user should know. |

Proposed, for 1.0: the last beta before 1.0 is out for two weeks with no
S1 fix in it, so a beta that carries an S1 fix is not that beta.

## Not set up yet

- Labels `S1`, `S2` and `S3` on the issue tracker. They do not exist
  today; the rating is written in the issue's first comment instead. (The
  bug-report form has a "How bad it is, in your view" field; the
  maintainer's rating replaces the reporter's.)
- A check that no S1 issue is open on the release commit. Today the
  maintainer reads the tracker.
