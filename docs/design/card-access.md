# The Anyway Card's memory: only the console user's engine

Status: built on branch fix/card-access (layout 3). Not yet installed or
checked inside Core Audio; see "Still to check on a Mac" at the end.

## What is hardened

The card's audio and clock live in POSIX shared memory that the plug-in
(inside Core Audio's driver helper, as `_coreaudiod`) and the engine (as
the user at the Mac's screen) both map. Up to layout 2 that memory had one
fixed name and mode 0666, so every local account could open it. From
layout 3:

- Only programs of the user at the Mac's screen (the console user) are
  given the memory's name. No other local account can read the output
  ring, write the input ring, take ownership, push the clock target, or
  make the memory before the plug-in does.
- When another user comes to the screen, the plug-in makes new memory
  under a new name and cuts the old memory off in the audio path, as
  soon as configd's notification or the next ticker wake (about 85 ms
  apart, each one looking) sees the change. The bound that holds however
  late those come is the lease: the audio path moves no audio to or from
  the memory once 30 s have passed since the last successful look that
  confirmed the user the name went to (a grant counts), so the old
  user's engine hears and feeds the card for at most 30 s after the
  switch if no look at all comes. The lease is a backstop for a ticker
  that never looks again, far longer than the longest gap seen between
  ticker wakes (12.3 s): the rightful user is held only if no look
  succeeds for 30 s. The ordinary cut-off is a look, within about 85 ms;
  a look that sees another uid closes at once. An unknown answer from
  configd is no news: it closes nothing, and only the lease bounds it.
  Until the next look the old engine can still touch the bounded
  clock target and ownership in its old memory, and nothing else. See
  "The lease" below.
- The plug-in creates its memory exclusively and checks what it made; the
  engine checks the owner, size, mark and version of what it maps.
- The clock target stays bounded on read (±1000 ppm, slewed at 20 ppm a
  period), and only the authorised engine can write it.
- The card's settings, the channel counts (`pdCh`) and the channel names
  (`pdNm`), take changes only from programs of the console user, judged
  the same way (the HAL's pid); others get `'!hog'`
  (kAudioDevicePermissionsError).

Only the shared memory (and those two settings) is gated. The card is
still an ordinary Core Audio device: any user's program, a user in the
background under fast user switching too, can play into it like any
output, and, with microphone permission, record its input, through Core
Audio as with any other device. What is kept to the console user is the
engine's side: the rings, the ownership and the clock target.

Root can still read any process's memory and any shared memory object.
That is out of scope: an administrator is trusted with the Mac.

## Why not mode 0600, a group, XPC or a Mach service

- **0600** does not work: the plug-in creates the object as `_coreaudiod`,
  the engine runs as the user, and neither can give the other an object
  that only its own uid can open. macOS POSIX shared memory has no ACLs and
  no `fchown` to another user.
- **A group** (0660 with a dedicated group) needs a group made by the
  installer and kept in step with the Mac's accounts, and every member,
  not only the one at the screen, gets the audio.
- **An fd or memory entry over XPC or Mach** would let the plug-in check
  the peer's audit token. But a plug-in inside Core Audio's helper cannot
  register a service that a user's session can look up: the
  `AudioServerPlugIn_MachServices` key only lets it look up services
  others provide. The engine would have to run the service, which turns the
  trust around (the plug-in would have to trust the engine's process).
- So the name is the capability, handed out through a channel that does
  know who is asking: a device property, answered with the process id the
  HAL gives the plug-in.

## The design

### A secret name, new each time

Every time the plug-in makes the memory (at Initialize and at each
rotation) it picks a name: `/anyway-card.` and 16 characters of the
URL-safe base64 alphabet (`A-Z a-z 0-9 - _`), 96 random bits from
`arc4random_buf`. That is 29 bytes; macOS takes at most 31
(`PSHMNAMLEN` in `<sys/posix_shm.h>`).

- **It cannot be guessed:** 2^96 names, and an `shm_open` attempt costs a
  system call; at a million guesses a second the expected time is about
  10^15 years.
- **It cannot be taken first:** the plug-in creates with
  `O_CREAT | O_EXCL`, so a name somebody made already fails with `EEXIST`
  and the plug-in picks another (up to four tries). It never opens an
  object it did not make.
- **It cannot be listed:** macOS has no call that lists POSIX shared
  memory objects. A process's open or mapped objects are visible only to
  root or the same uid (`lsof`, `vmmap`), and the plug-in closes its
  descriptor once it has mapped the memory.
- **It is not written anywhere:** the plug-in's status (`pdSt`), its log
  lines and its error texts never hold it; neither do the card crate's
  errors. The type that holds it (`AccessName` in
  `macos-driver/layout/src/access.rs`) shows `AccessName(the card's
  memory name (withheld))` for `Debug` and `Display`, so a panic
  message or a crash report cannot carry it. Neither side passes it in
  process arguments or the environment.

### The mode, as fstat shows it

Checked on macOS 27.3 (`plugin/src/shm.rs`, test
`the_mode_is_the_one_asked_for_whatever_the_umask_and_fchmod_does_nothing`):
`shm_open(..., O_CREAT | O_EXCL, 0666)` under a umask of 022 gives mode
0666 (macOS does not apply the umask to shared memory), and `fchmod` on a
shared memory descriptor fails with `EINVAL` and changes nothing. So the
earlier plug-ins' `fchmod(fd, 0666)` never did anything, and this one does
not call it. The memory's real mode is 0666, owner `_coreaudiod`: any uid
that knows the name can open it. The secret name is the only barrier, and
the plug-in checks after creating that the object is its own, mode 0666
and the region's size; anything else is unlinked and another name tried.

### The gate: `pdAc`

The device has a read-only property `pdAc` (global scope, element 0),
listed in the custom property list (`cust`) with both its data and its
qualifier declared as property lists (`plst`). Each request carries a
nonce as its qualifier and gets back the name padded with that nonce (see
"One answer per request" below). Its answer depends on who asks:

- The caller is the `inClientProcessID` the HAL passes to GetPropertyData.
  Nothing a client sends counts: not the qualifier, not the data.
- The plug-in looks up that process's effective uid with `sysctl`
  (`kern.proc.pid`). If the lookup fails, or answers for another pid, it
  denies.
- It looks up the console user: `SCDynamicStoreCopyConsoleUser` (through
  configd, which Core Audio's sandbox profile lets it reach), else the
  owner of `/dev/console` (which that profile does not let it stat; see
  below). If neither answers, it denies.
- It answers with the name only when the caller's uid is the console
  user's and that is not 0 (the login window has the screen, or nobody
  does). pid 0 (the HAL asking for itself) is refused. Root is refused.
- Refused, the answer is an empty CFData, and a line goes to the system
  log (`Anyway Card: refused the card's memory to process N: why`): at
  most one a second in all, the next one saying how many were left out, so
  no account can flood the log.

The decision is a pure function (`may_access` in
`macos-driver/layout/src/access.rs`, `decide` in
`macos-driver/plugin/src/access.rs`) with unit tests.

### One answer per request: the nonce

The engine sends, with every `pdAc` request, 32 fresh bytes from the
system's random source (`getentropy`) as the qualifier, a CFData. The
plug-in answers with a CFData of the name's bytes XOR the nonce's first
bytes (the name is 29 bytes, under 31, so the nonce always covers it).
The nonce is made for one request and dropped after it, so this is a
one-time pad: the bytes that go back say nothing of the name to anyone
who does not hold that request's nonce.

- A request with no qualifier, a qualifier that is not a CFData, or a
  CFData that is not exactly 32 bytes is refused (an empty answer, one
  rate-limited log line).
- The engine unpads the answer with its own nonce and checks the result
  is a well-formed name (the prefix, the alphabet and the length) before
  it opens anything. A result that is not one means the answer was padded
  for another request's nonce: it asks again with a new nonce, up to three
  times in all, then fails with `AttachError::AnswerNotForUs` ("Core
  Audio answered ... with a value meant for another request (a Core Audio
  caching problem)") and says so once on stderr. So a cache in Core Audio
  shows up instead of passing unnoticed.
- The size question (GetPropertyDataSize) answers 8 (a CF reference) for
  everyone, with or without a qualifier, and needs no secret.

What the SDK header (`CoreAudio/AudioServerPlugIn.h`, macOS 27.3 SDK)
says, and what it does not:

- `AudioServerPlugInCustomPropertyInfo` has `mPropertyDataType` and
  `mQualifierDataType`, each one of `kAudioServerPlugInCustomPropertyDataTypeNone`,
  `...CFString` ('cfst') or `...CFPropertyList` ('plst'): "the data types
  the Host knows how to marshal between the server and the client. These
  are the only types supported for custom properties." A CFData is a
  property list, so the HAL marshals the nonce across; the plug-in sees a
  CFData of the same bytes, not the client's own object.
- GetPropertyDataSize and GetPropertyData both receive
  `inQualifierDataSize` and `inQualifierData`. HasProperty and
  IsPropertySettable take no qualifier; they only say the property exists
  and is read-only, which is no secret.
- The header says nothing about the HAL caching custom property values,
  for any key. The design does not rely on it either way: an answer
  cached under any key, with or without the qualifier, and served to
  another client gives that client padded bytes, worthless without the
  nonce of the request it was made for. The engine that served the cache
  would see garbage and report `AnswerNotForUs`.
- That the qualifier really reaches GetPropertyData unchanged inside Core
  Audio is not shown by the header; it is a hand check (below).

### Process ids and their reuse

The plug-in API gives the plug-in a `pid_t`, not an audit token. The
lookup is made synchronously inside the client's own request: the HAL
calls GetPropertyData while it serves that client, and the answer goes
back over that client's own connection to Core Audio. If the client died
and its pid was reused before the lookup, the plug-in checks the new
process, but the answer goes back to the dead client's connection, so the
new process does not receive it.

Where this is weak:

- The plug-in trusts Core Audio for the pid. If coreaudiod ever passed a
  pid other than the asking client's, the gate would check the wrong
  process. That fails closed when the wrong pid is 0, coreaudiod's own, a
  dead process, root or a process of another uid. It does not when the
  wrong pid belongs to a process of the console user: that process's uid
  passes, and the answer goes to whoever asked. (With the nonce, the
  asker still needs the nonce it sent to read the answer, and it sent
  one, so this does not help.)
- If the HAL cached a custom property's value and served one client what
  it fetched for another, that client would get only the padded bytes
  (see the nonce above), not the name. The header says the pid "will
  often be zero indicating that the Host is making the request"; such
  requests get an empty answer. Whether the HAL caches at all is not
  known; the hand check (below) stays either way.
- The gate also trusts coreaudiod to forget a client's pid when that
  process exits. If a client's channel to Core Audio outlived its process,
  a request on it could be answered for whichever process reuses the pid.
  This is not checked. The plug-in refuses a pid whose process is exiting
  (`P_WEXIT`) or a zombie (`SZOMB`), which narrows this but does not close
  it.
- Every process of the console user counts as the console user's engine,
  sandboxed or not. Processes of one uid are not kept apart here (they can
  read each other's memory anyway).

### Rotation when the console user changes

The plug-in remembers the uid it last gave the name to. Its ticker (a
plain thread that wakes about 12 times a second, woken by a strict
dispatch timer) acts on changes of the console user:

- configd tells the plug-in when its console-user key changes
  (`SCDynamicStoreSetNotificationKeys` on a dispatch queue of the
  plug-in's own; under Core Audio's sandbox profile the registration
  succeeds). The notification looks and rotates by itself, on configd's
  queue, whether a ticker runs or not; every notification is logged with
  the uid it found.
- While the name is out, the ticker looks at every wake (about 12 times a
  second; a lookup costs about 20 µs). Nothing counts wakes: when the
  system lets the ticker's timer slip, the looks come later but never
  rarer than the wakes. The ticker runs at the user-initiated QoS class
  and is woken by a dispatch timer made with `DISPATCH_TIMER_STRICT` (no
  leeway, not coalesced) on a queue of the user-interactive class; the
  owner's retime saw wakes 0.5 to 4.3 s apart before (and cardtest.3 up to
  12.3 s late with the timer), with only the QoS
  class and a timed park. A wait that lasts more than 500 ms (longer than
  was asked for) is logged, so throttling shows in the log; a look that
  takes more than 100 ms (configd slow to answer) is logged apart. The
  wait's own timeout (four of the timer's periods, about 341 ms) is only a
  fallback; when it, not the timer, ends a wait, that is logged too, at
  most once a second, so a dead strict timer leaves a trace even though
  341 ms is under the 500 ms line. After
  each wait the ticker takes every signal that piled up, so a slow look
  is followed by one look, not one for each signal.
- IO starting (`StartIO`) asks the ticker for a fresh look (a signal of
  its semaphore) and returns at once: it takes no lock and does not call
  configd. It extends nothing: a lease that has run out stays silent until
  the ticker's look renews it, so a user who has just logged in may lose
  the first moments of a stream. In the tests (configd stubbed) the
  worst of 20 starts on a run-out lease waited 0.29 ms for audio; on a
  Mac it is the ticker's wake plus one configd call (about 20 µs), or as
  long as configd takes to answer when it is slow. Every look whose answer changed is logged
  (uid and source, never a name).
- A `pdAc` request that finds a console user other than the one the name
  went to is refused and wakes the ticker; it does not rotate while a
  ticker runs (only if none does), but it can wait for the plug-in's lock
  while the ticker rotates (new memory, then at most 100 ms of draining). The card crate asks again
  for about 0.2 s, so the new user's engine attaches once the new memory
  is made.
- Another uid (the login window's 0 too) is a change at once. Unknown
  answers (configd busy, restarting or not answering) are no news,
  however long they last: they neither rotate nor close anything, and
  confirm nobody, so only the 30 s lease bounds them. (Until round 8 a
  second of them rotated the memory; the owner chose not cutting off the
  user at the screen.) With no ticker running, the next
  look waits for the next notification or `pdAc` request.

On a change:

1. New memory is made under a new name, and its header written at the
   current channel counts (a channel change waits for this).
2. The old header is revoked: its mark becomes `PRDSRVKD`, its instance
   changes, its owner and clock target go, and its channel counts read as
   being changed. An engine still mapping it sees "reconfigured" from its
   next ring call, and `Region::open` says `Revoked`.
3. The audio path's pointer is swapped to the new region. Each IO call and
   each step of the clock loads that pointer once, through a counted
   reference; from the next call no frame is written to, or read from, the
   old memory.
4. The old name is unlinked: nobody can open it again.
5. The plug-in waits (up to 100 ms) until no call still holds the old
   region, then unmaps it. If one still does, the old memory is kept on a
   list, revoked and unnamed and never used again, a line is logged (no
   name), and a later wake unmaps it once no call holds any region.
6. The card's clock carries on into the new region (same timeline, same
   seed); the new memory has no owner and no clock target.

Nothing written to the old memory is read after the swap, so an old
engine that keeps writing there reaches nobody. Until the swap, though,
it is still the card's memory: between the switch and the cut-off (one
look: configd's notification or the next wake, about 85 ms) the first
user's engine still hears what the new user's programs play to the
card, and its input still reaches them, for at most the lease.

### The lease

The owner's hand check on macOS 27.3 (Stream #159) saw the cut-off come
5.2 s and 12.7 s after a fast switch that followed a logout and login,
while the plug-in then polled once in 24 counted wakes: neither the
notification nor the poll acted in time. Looks alone cannot be bounded
in time, since the system decides when a thread of Core Audio's helper
runs, so the audio path is bounded instead.

The plug-in stores the host time of the last successful look that
confirmed the user the name went to: a ticker wake's, configd's
notification's, or a `pdAc` request's (a request's look never rotates,
but it renews the lease); giving the name counts as one. Nothing else
renews it. While the name is
out and that is 30 s old or older, `DoIOOperation` writes no mix to the
output ring and gives silence in place of the input ring. The check is
one atomic load and a read of the host clock: no lock on the audio
thread. The lapse is logged once per lapse, from the ticker, configd's
queue or a `pdAc` request (before the request's look renews it, so a
request cannot hide a lapse), never from the audio thread. The rightful
user's looks renew it about 12 times a second, so it holds them only if
no look succeeds for 30 s.

Why 30 s: at first the lease was 2 s, then 6 s once the owner's retime
saw the ticker's wakes come up to 4.3 s apart. The retest cardtest.3
then saw wakes up to 12.3 s late (asked for 85 ms) and the strict timer
often not firing; with a 6 s lease the rightful user went silent from
6 s until the next look. The card must never go silent for the person
using it, and user switching is rare in pro audio, so the lease covers
only the case with no news at all: 30 s. Unknown answers count as no
news. A sign that the user left, another uid, closes at once. There is
still a limit, so a dead ticker cannot leave a departed user connected
for good. And the lease itself closes on those signs, whoever looks: a
look that sees another uid (a `pdAc` request's too, which never
rotates) makes the published lease end at once, until a look confirms
the user again or the memory is rotated. Every look publishes the
lease, so the audio path closes without waiting for the ticker's next
wake (or for a ticker at all).

The IO cycle wakes the ticker: while the name is out and the last look
is over 100 ms old, `DoIOOperation` signals the ticker's semaphore, at
most once every 85 ms across all IO threads. This is the one exception
to the audio-path rule, written into `io.rs`'s notes: no lock, no wait,
no allocation, at most one kernel call. So while audio runs, a timer
that does not fire cannot keep the ticker from looking.

Counting: `DoIOOperation` counts its calls and the ones the lease held,
and StartIO and StopIO count themselves (atomics only). Each look takes
the counts; when some calls were held, or the look came 500 ms or more
after the one before, it logs them ("... looked N ms after the look
before; in the last M ms the audio path made K IO calls, H held, and IO
had S starts and T stops"), at most one line a second, the counts
gathering meanwhile.

What the lease guarantees: once the lease has run out, no audio passes
between the card and the memory, either way, until a look confirms the
user the name went to. So the old user's engine hears and feeds the card
for at most 30 s after the switch (plus one IO cycle already under way)
when no look at all comes; a look, every wake, cuts it off within about
85 ms.
It fails closed: the lease holds whether a ticker runs or not.

What the old engine can still touch until the next look (which rotates
the memory, revokes the old header and unlinks its name), and nothing
more:

- The clock target in its old memory. The card's clock still reads it
  there, bounded to ±1000 ppm and slewed at 20 ppm a period, so the old
  engine can pull the card's rate within those bounds; it cannot stop or
  jump the clock.
- Ownership of its old memory: it can claim or keep the owner's slot
  there (and the target with it). Ownership moves no audio past the
  lease.

With IO stopped nothing moves anyway; then the bound is the look itself
(every ticker wake, every notification, every request).

No ticker: if the ticker thread could not start or ended on a panic, the
plug-in starts it again (at once after a panic, else at the next `pdAc`
request or configd notification, at most one attempt a second) and logs
each attempt. Until a look succeeds the card is silent once the lease has
run out, and its status says why ("silent: no look has confirmed the
user at the screen in the last 30 s", adding "and no ticker thread runs
to look" while none does). A request's or a notification's successful
look renews the lease meanwhile.

A ticker that wakes 30 s or more apart, with no IO to wake it, would hold
the rightful user's audio too until its next look: that is the price of
the bound, and the log shows the late wake, the lapse and the held
calls.

Core Audio restarting under a running engine (round 8): each start
makes new memory under a new name, so before round 8 nothing marked the
old memory dead, the engine went on using it and the card was silent
until the engine restarted; and each restart left about 17 MB of shared
memory until the Mac restarted. Now the one-page object that holds the old
fixed name also records the current memory's name, written before the
name is given out (`anyway_card_layout::held`). At Initialize the plug-in
reads that record, withdraws the memory it names (if it is the plug-in's
user's and a region's size) and removes its name, then makes the new
memory. The engine sees `Reconfigured` and `reattach` asks for the new
name. `uninstall.sh` removes no shared memory: running an interpreter
from a root script to free 17 MB is more risk than it is worth, so it
says that a restart of the Mac frees the memory the plug-in left.
`anyway-card forget-memory` (run by hand, as `_coreaudiod` or root)
removes it from the library; it touches only `_coreaudiod`'s objects and
only a name the plug-in makes.

A null answer from configd is no news (then the owner of /dev/console is
asked; if that fails too, nothing changes until the 30 s lease runs out).
It cannot be read as "nobody at the screen": Apple's SCDConsoleUser.c
sets kSCStatusNoKey for every failed lookup, configd not answering
included, so one hiccup would close the card and rotate its memory. The
login window answers uid 0, another user, which closes at once.

If the plug-in cannot write its record (another account made
`/anyway-card` first, as after an uninstall, or the sandbox refuses the
write), it logs why and that after a Core Audio restart, Route must be
restarted: nothing withdraws the old memory, so the engine stays on it.

"Login Window..." in the user menu stops the card at once: the login
window (uid 0) is another user at the screen. Locking the screen does not:
the console user stays the same.

Not done: no lease limit while only one user is logged in. The plug-in
has no source for the number of sessions today (it reads only configd's
console-user key); counting sessions (utmpx, or configd's session list)
and starting the count at the first sign of a second one is more than a
few lines and needs its own tests. With 30 s and the IO cycle waking the
ticker, the user at the screen is held only by a ticker that never looks
for 30 s.

Not done: a grace period for IO starting on a run-out lease. A single
user reaches a run-out lease only after 30 s with no look at all; a
start within 30 s of the last look loses nothing (test
`sound_starting_after_a_long_silence_loses_nothing`), and past it
StartIO's signal brings the ticker's look in well under 100 ms (test
`after_a_run_out_lease_io_waits_only_for_the_tickers_look`).

If the new memory cannot be shared (an `shm_open` or `mmap` failure), the
card carries on with private memory, which no engine can attach to, and
tries to share again: after 1 s, then twice as long after each failure,
up to a minute, on the ticker (or at a `pdAc` request if no ticker runs).
Once shared, the new memory takes the private memory's place as in a
rotation. If nobody had been given
the name when the console changed, there is nothing to withdraw and the
memory stays.

Memory left under the old fixed name `/anyway-card` by an earlier plug-in
is revoked (when it is `_coreaudiod`'s and a card region's size) and
unlinked at Initialize, so an old engine still mapping it is told the
card changed. Then the plug-in makes the name again, one page (16 KiB)
long and mode 0600, and keeps it: older engines open that name without
checking its owner, so no other account may make it for them to map. It
checks what it made (its own, mode 0600, one page; macOS gives the mode
asked for and `fchmod` does nothing), and removes anything else. No card
memory is ever shared under that name.

The size is chosen for putting an older plug-in back. That plug-in
(before layout 3) opens the name read-write, reuses an object of the
region's size, sizes an empty one in place (which would keep mode 0600,
so its engines could not open it), and unlinks an object of any other
size and makes its own at 0666. One page is neither, so it does the last
(in-process test
`an_old_plugin_put_back_makes_its_own_open_memory_over_the_held_name`,
against a copy of that code).

If another account made `/anyway-card` first (any mode), the plug-in
cannot remove it, logs that it cannot hold the name, and carries on: this
plug-in and its engines never use that name, so only older engines are
affected, as they were before.

### The engine's checks

`anyway_card::Card::watch` and `Card::own` read `pdAc` through Core
Audio with a new nonce, unpad and check the name, then open it and map it only if it belongs to `_coreaudiod`
(its uid looked up with `getpwnam_r`, not assumed), is the region's size
and has this layout's mark and version. An empty answer is
`AttachError::NotConsoleUser`; memory withdrawn while attaching is asked
for again. `Card::reattach` asks for the name again each time.

### The clock target

The plug-in reads the owner's target from the memory at each step and
never trusts it: the clock clamps the rate to ±1000 ppm (`MAX_PPM`) and
moves it at most 20 ppm a period (`SLEW_PPM`, about 59 ppm a second), and
ignores NaN and stale targets (`layout/src/clock.rs`, tests
`clamps_wild_ratio` and `bad_targets_hold_the_rate_or_ramp_to_the_clamp`).
The bound is kept at ±1000 ppm: crystals and PTP leaders the card follows
are within ±100 ppm, but the bench and its docs use up to ±1000, and at
that bound the worst a writer can do is a pitch change under 2 cents,
reached over 17 s. With the gate, only the console user's engine can write
the target at all.

## Versions

The layout is now 3 (`LAYOUT_VERSION`), and `pdVr` says `layout 3-3`.

- **An older engine with this plug-in** finds only the one-page 0600 object
  under the old fixed name, which it cannot open, and says it cannot reach
  the card's memory (permission denied). An older engine that was
  attached when the plug-in was replaced is told the card changed (the old
  memory is revoked), and then says the same.
- **This engine with an older plug-in** asks for `pdAc`, is told there is
  no such property, and returns `AttachError::Version { found, expected:
  3 }`, `found` being the older plug-in's highest layout from `pdVr` (0
  if it does not say).

## With nobody at the screen

A Mac with nobody signed in at its screen (headless, or at the login
window) has no console user, so nobody is given the card's memory and
nobody may change its channel counts or names: not over ssh, and not
root. The card stays an ordinary Core Audio device. This is on purpose
(the gate has no other notion of who should own the card); a setting for
a headless Mac would need its own design.

## Still to check on a Mac

These cannot be shown without installing the plug-in:

- That the HAL passes the asking client's real pid to GetPropertyData for a
  custom property, and passes the qualifier (the nonce) through. If it
  dropped the qualifier, every request would be refused and the card would
  not attach at all (it fails closed, and shows at once). If it served a
  cached answer, the engine reports `AnswerNotForUs`.
- That the driver helper's sandbox is the one in
  `/System/Library/Sandbox/Profiles/com.apple.audio.coreaudiod.sb`. Under
  that profile (run with `sandbox-exec`, with exec of a probe added),
  `arc4random_buf`, `SCDynamicStoreCopyConsoleUser`, `sysctl
  kern.proc.pid` and an exclusive `shm_open` worked, and `stat
  /dev/console` was refused (`Operation not permitted`).
- That a program of another account gets `'!hog'` setting `pdCh` or
  `pdNm`, and the console user's `anyway-card channels` still works.
- That configd's console-user notification is delivered inside Core
  Audio's helper. Registration succeeds under the profile; delivery is
  unproven. Without it the cut-off waits for the next ticker wake (about
  85 ms if the timer keeps time), and the audio path is held at most 30 s
  after the switch by the lease.
- That a second account cannot attach, and that fast user switching cuts
  the first user's engine off within a wake of the switch: time it, and
  read the log (configd's notification is logged with its uid; a late
  wake and a lapse of the lease are logged too). Repeat the owner's
  sequence: log out, log in, fast switch away; the old engine must hear
  nothing more than 30 s after the switch (within a wake, about 85 ms,
  when the ticker keeps time), and the rightful user must not be held
  while looks succeed.

### Entry points that still wait

StartIO, StopIO, the IO calls, GetZeroTimeStamp, AddDeviceClient and
RemoveDeviceClient take no lock and do not call configd. These still
wait, none of them on the playing path:

- Reading `pdAc`: the plug-in's lock (held by a look, and by a rotation
  for up to its 100 ms drain plus making new memory) and a configd call.
  It is the gate: it must look, and the name it gives is the memory's,
  under the lock.
- Setting `pdCh` or `pdNm`: a configd call (the gate for the settings).
  A refusal is now logged under a lock of its own, so it no longer waits
  for the plug-in's lock.
- PerformDeviceConfigurationChange: the plug-in's lock, so a rotation
  cannot make memory at the old channel counts meanwhile. Core Audio calls
  it with IO stopped.
- Initialize: the plug-in's lock, and the connection to configd for its
  notification; once, at start.
- The other property calls (Has, IsSettable, GetSize, Get of anything but
  `pdAc`) take only the status, names and channel locks, never the
  plug-in's lock or configd.
