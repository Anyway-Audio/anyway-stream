# The Anyway Card for Windows (stage 2)

> **Stage 2: the data path, gate-tested in the VM.** Every file here was
> written on Linux from Microsoft's documentation only, and builds with the
> EWDK (10.0.28000, `/W4 /WX`). Stage 1 (loaded and gate-tested 2026-12-16)
> gave the endpoints; stage 2 adds the control device, the shared region
> (layout version 3, shared with the Mac card), and the kernel copy loop
> with the Rust core (`core/`). Gate results are in the coordination notes'
> gate reports. "Unverified" lists what is still open, and the "References"
> table gives the page each API was taken from.

A kernel-mode ACX 1.1 (KMDF) driver that shows Windows a sound card named
"Anyway Card": one render endpoint and one capture endpoint, 48 kHz, 2 to 256
channels each (from the registry), in three sample formats. One program,
the owner (stage 3: `anyway card`; until then the test owner
`tools/anyway-card-win`), attaches the card's shared region through a
control device: what applications play to the render endpoint goes to the
region's output ring, what the owner writes to the input ring is what
applications record, and the owner steers the card clock. With no owner,
render is discarded and capture is silence. The design is in the
coordination notes (`windows-card-design.md`).

This directory is not a Cargo crate and is not part of the Rust workspace;
`core/` is a crate with a workspace of its own (a `no_std` static library
linked into the driver).

| | |
|---|---|
| Device name shown to users | Anyway Card |
| Manufacturer / provider | Anyway Audio |
| Hardware ID | `Root\AnywayCard` (root-enumerated; no bus, no hardware) |
| Driver file / service | `AnywayCard.sys` / `AnywayCard` |
| Device class | MEDIA `{4d36e96c-e325-11ce-bfc1-08002be10318}` |
| Endpoints | render circuit `AnywayRender`, capture circuit `AnywayCapture`; bridge pins are line connectors |
| Rate, channels | 48,000 Hz; render = the region's outputs, capture = its inputs, each 2..256 (registry, below); speaker positions for 2, 4, 6 and 8 channels, none ("direct out") otherwise |
| Control device | `\\.\AnywayCard` (`\DosDevices\AnywayCard`); SYSTEM, Administrators and the engine service's SID only |
| Formats | IEEE float 32; PCM 24 valid bits in 32; PCM 16 (WAVEFORMATEXTENSIBLE), for the RAW and DEFAULT modes |
| Streams | one per endpoint; event-driven (2 packets) or timer-driven (1 packet) |
| Minimum OS | Windows 10 version 2004 (build 19041) x64; the gates run on Windows 11 x64 |
| Architectures | x64 only |

## Files

| File | What it is |
|---|---|
| `src/anyway.h` | Shared types: the card, device, circuit and stream contexts, constants, the SDDL |
| `src/layout.h` | The shared region's layout (version 3) and the Rust core's C functions, mirrored from the layout crate; `core/`'s tests check every number |
| `src/ioctl.h` | The control device's ABI (version 1); `tools/anyway-card-win` mirrors it and its tests check every number |
| `src/driver.c` | `DriverEntry`, device add, prepare/release hardware, device cleanup |
| `src/card.c` | The card: the clock, the registry configuration, the idle timer |
| `src/control.c` | The control device and its I/O controls: QUERY, ATTACH, DETACH |
| `src/circuit.c` | The two circuits, their pins and formats |
| `src/stream.c` | RT packet stream callbacks, packet buffers, the 1 ms timer and the copy loop |
| `core/` | `anyway-card-kcore`: the layout crate's clock and rings, and the attachment slot's state machine, `no_std`, as a static library with a C surface (`pk_*`) |
| `core/check-panic-free.sh` | Fails if the release core still has a panic path |
| `AnywayCard.inf` | Installs `Root\AnywayCard` |
| `AnywayCard.vcxproj` | The msbuild project (WDK `WindowsKernelModeDriver10.0` toolset), linking the core |
| `build.cmd` | Builds the core with cargo, then the driver, inside the EWDK, and gathers the driver package |

## How it works

- **Clock.** The layout crate's `CardClock` (Rust, `core/`), on QPC: it
  starts at frame 0 when the device starts and runs, never restarting, until
  it stops (design §2). Every user steps it under the card's spin lock
  first: each stream tick, the idle timer (every 80 ms while the device is
  started, so the clock and its published time move with no stream), and
  QUERY. With an owner attached, each step reads the owner's clock target
  from the region, which the core validates (stale, out-of-range or
  non-finite targets are ignored; the rate stays within ±1,000 ppm and
  slews at most `SLEW_PPM` per period), and publishes the card time.
- **Streams.** Each running stream has a periodic 1 ms KMDF high-resolution
  timer. Its callback, a DPC, only sets an event: the work is done by the
  card's copy thread, a system thread (`PsCreateSystemThread`) at
  real-time priority (`LOW_REALTIME_PRIORITY + 10`, `KeSetPriorityThread`)
  that runs from device start to device stop at PASSIVE_LEVEL. Each pass
  ticks every running stream: it steps the clock and moves the stream
  position to "card frame now − card frame at which this run started". A
  late tick adds latency, never rate error. One tick copies at most
  `ANYWAY_MAX_TICK_FRAMES` (960 frames, 20 ms); frames due beyond that
  after a very late tick are passed over (render: not read; capture:
  zeroed) and counted in QUERY's `SkippedFrames`. A packet is at most
  200 ms (`ANYWAY_MAX_PACKET_MS`); larger requests are refused. So the
  work of one tick is bounded and the copy itself runs at PASSIVE_LEVEL
  (review I-1; Learn, "Guidelines for Writing DPC Routines"). What still
  runs at DISPATCH_LEVEL: the timer DPC (the event signal, then its own
  counters under the card spin lock, a wait its measured time leaves out),
  and the tick's two short sections under the stream and card spin locks
  (clock step, owner target, publish, packet bookkeeping).
- **FIFO.** Each stream reports a 960-frame FIFO (`EvtAcxStreamGetHwLatency`)
  and a timer-driven stream gets a cyclic buffer twice the size asked: the
  audio engine then keeps that much written ahead of the position, which is
  slack against a late engine, and the bigger buffer keeps it from lapping
  a reader whose tick is late ("Unverified", item 11).
- **Copy loop.** The frames a tick moves over are copied between the packet
  buffer and the region by the Rust core, with no spin lock held (the tick
  decides what to copy under the stream and card locks, copies, then takes
  them again to publish the position and report packets), at their card frame (start frame
  + position), in the stream's format and channel count: render into the
  output ring, capture from the input ring (frames the owner did not write
  in time read as exact zeros and are counted as missing). Samples are
  converted from and to the rings' float32 (PCM: round half away from zero,
  clamped; NaN and ±Inf from the owner become 0). With no owner the same
  path discards render and writes silence.
- **The region and the owner.** The owner allocates the region (exactly
  `PK_REGION_BYTES`, page aligned) and sends it as the output buffer of
  ATTACH (`METHOD_OUT_DIRECT`), which the driver keeps pending: the I/O
  manager has locked the pages, and the driver maps them into system space
  no-execute. The pending request is the claim: a second ATTACH fails with
  `STATUS_DEVICE_BUSY`. ATTACH claims the card under the lock first, then
  writes the region's header without its mark, then keeps the request
  (`WdfRequestMarkCancelableEx`) and only then stores the mark, so a
  refused ATTACH never leaves a region that reads as a card; an ATTACH
  that spans a device restart (`StartSerial` changed) is refused, and so is
  one sent from kernel mode (`WdfRequestGetRequestorMode`). The owner's
  success rule is in `src/ioctl.h` (the mark, then a QUERY naming its
  instance and process). The attachment ends when the request completes:
  DETACH, the handle's cleanup, cancellation (also when the owner's thread
  or process ends), or the device stopping (`STATUS_DEVICE_REMOVED`: attach
  again). Every path first clears the attachment under the card lock and
  hands the request to the copy thread, the region's only user outside
  that lock, which completes it (unlocking the pages) between two copies;
  until then a new ATTACH is refused as busy. Who holds the claim (free,
  claiming, attached, draining, and the handle it came through) is a small
  state machine in the Rust core (`core/src/slot.rs`, `pk_slot_*`), stepped
  under the card lock and tested on its own. The ATTACH's handle can be
  closed at any point: Windows sends the cleanup when the last handle is
  closed even with requests outstanding, so possibly before the request
  reaches the driver, between the claim and the keep, or after. The
  cleanup sets a "closed" flag in the file object's context and ends an
  attachment through it, in one hold of the card lock; the claim and the
  keep refuse a closed file with `STATUS_CANCELLED`, leaving the card free
  (review N-1, C-1; before, the request could stay pending and the card
  claimed until the sending thread ended). The kernel never reads back what it wrote to the
  region; every field the owner can write is read once and validated
  (design §4).
- **Control device.** A KMDF control device made at device add and deleted
  in the device's cleanup callback (Learn, "Using Control Device Objects").
  Its kernel name has a serial number (`\Device\AnywayCard<n>`), since an
  owner can still hold a handle to the previous one across a device
  restart; the symbolic link is always `\DosDevices\AnywayCard`.
- **Registry.** `HKLM\SYSTEM\CurrentControlSet\Services\AnywayCard\Parameters`:
  `Inputs` and `Outputs` (DWORD, 2..256, default 2), `InputLead` and
  `OutputLag` (DWORD frames, 0..4096, default 144 each), read at each device
  start. A missing or out-of-range value takes its default. A change takes
  effect at the next device restart (`pnputil /restart-device`), which ends
  the attachment; the owner attaches again and finds the new counts.
- **Packet notifications.** Each packet boundary crossed is reported with
  `AcxRtStreamNotifyPacketComplete`, stamped with the QPC at which the card
  clock reached the boundary (the clock inverted), not the QPC of the tick.
  The packet number passed is the running count (0, 1, 2, …), as in the
  reference page's example.
- **Presentation position** is the position at the last tick, stamped with
  the QPC of that frame, so position and time always agree.
- **Buffers.** `ExAllocatePool2(POOL_FLAG_NON_PAGED)` (no-execute, zeroed,
  page aligned at a page or more), described by an MDL from
  `IoAllocateMdl` + `MmBuildMdlForNonPagedPool`. Two packets share one
  allocation of two whole-page halves: packet 0 ends on the middle page
  boundary and packet 1 starts there. One packet (timer-driven) is the whole
  page-rounded buffer at offset 0; that needs a frame size that divides a
  page, so channel counts that are not a power of two stream with two
  packets only.
- **Lifetime.** Circuits are created and added in
  `EvtDevicePrepareHardware`, and removed in `EvtDeviceReleaseHardware`
  (the only callbacks those two calls are allowed in). Each stream's timer
  is started and stopped by the driver only under a per-stream dispatcher
  mutex (`KMUTEX`, which keeps IRQL at PASSIVE_LEVEL as `WdfTimerStop` with
  `Wait = TRUE` requires), from Run, Pause, ReleaseHardware and
  FreeRtPackets, all PASSIVE_LEVEL. The first stop after a start stops the
  timer and waits for any queued tick; later ones find it stopped. So stops
  never run concurrently (`WdfTimerStop` page, Caution), and FreeRtPackets
  frees packet memory only after a stop has returned and while Run can no
  longer start the timer on it (Run needs the buffer, cleared under the same
  mutex). On deletion WDF itself stops the timer ("Using Timers") and waits
  for its callback before the timer's cleanup callback, which runs before
  the stream's (`EVT_WDF_OBJECT_CONTEXT_CLEANUP`); the timer's cleanup only
  forgets the handle. Every stop, and the timer's cleanup, also takes the
  stream off the copy thread's list under the card lock and waits for its
  rundown reference (`ExWaitForRundownProtectionRelease`), which the copy
  thread holds while it ticks that stream, so no copy uses packet memory
  that a stop or FreeRtPackets is about to free. The timer finds its stream through its own context
  (`ANYWAY_TIMER_CONTEXT`), not `WdfTimerGetParentObject`, which returns
  NULL in the timer's cleanup while the stream is being deleted (gate 1, bug
  check 0x10D). Packet memory that ACX did not hand back through
  FreeRtPackets is freed in the stream's `EvtDestroyCallback`, not its
  cleanup. **This goes against Learn's ACX advice on purpose; do not move it
  back.** The `acx-streaming` page says "Don't use EvtDestroyCallback, which
  is called only after all references to the object are released, which is
  indeterminate" and "The disposal of the stream's resources can be done in
  the driver's stream context cleanup (not destroy)". Gate 1 did exactly
  that and got bug check 0x50 (PAGE_FAULT_IN_NONPAGED_AREA) in Acx01000,
  reading freed Verifier special pool, on the stream-delete path (NtClose →
  ACX's own stream cleanup, which runs after the driver's cleanup). That
  happened three times: at a stream stop and on two boots. The freed
  allocation was identified as the `ACX_RTPACKET` array by its size and page
  offset only (0x28 bytes, the fault 0x28 before a page end), not by
  Verifier's pool log. With the free in the destroy callback, which runs
  after the reference count reaches zero and so after ACX's cleanup, the
  fault did not recur in any later gate run. The normal free is still ACX's
  call to FreeRtPackets; the destroy callback only catches what is left, so
  its indeterminate timing delays a free but does not make it unsafe. It may
  run at up to DISPATCH_LEVEL and takes no mutex: it clears the packet fields
  under the spin lock and frees the memory. The order of FreeRtPackets, ReleaseHardware,
  Pause and cleanup does not matter ("This ordering isn't guaranteed", ACX
  streaming page).

### HVCI (memory integrity)

- Pool: only `ExAllocatePool2` with `POOL_FLAG_NON_PAGED` (non-executable).
  WDF object contexts are allocated by the framework.
- The owner's region is mapped with `MmGetSystemAddressForMdlSafe(...,
  NormalPagePriority | MdlMappingNoExecute)`.
- The Rust core is built without `-C control-flow-guard`. It needs no CFG
  metadata: it makes no indirect call or jump and is never called
  indirectly (the C code calls each `pk_*` function directly), and the
  driver itself is still built with `/guard:cf`. `core/check-panic-free.sh`
  checks the msvc object for that in CI, and for no AVX register and no
  reference to `__CxxFrameHandler3` (which a driver cannot link; with
  `-C control-flow-guard` the static library pulled it in). The core uses SSE floating
  point, which x64 kernel code may use without saving state (Learn,
  "Floating-point support for 64-bit drivers"); the driver defines
  `_fltused`, the marker symbol MSVC-ABI compilers reference from objects
  that use floating point, since no C runtime is linked.
- No writable-and-executable sections, no code generation, no self-modifying
  code, no function pointers built at run time.
- The WDK's driver linker settings are kept (they set NX compatibility and
  page-aligned sections). Check with `dumpbin /headers AnywayCard.sys`:
  "NX compatible" must be listed under DLL characteristics.

## Build

Needs the Enterprise WDK (EWDK) ISO (accepting its licence is the owner's
step). On the Windows machine or in the VM:

1. Mount the EWDK ISO and run `LaunchBuildEnv.cmd` from its root (or call
   `BuildEnv\SetupBuildEnv.cmd amd64` from a script). This gives a command
   prompt with msbuild, the WDK headers and the tools.
2. In that prompt: `windows-driver\build.cmd` (Release) or
   `windows-driver\build.cmd debug`.
3. msbuild compiles and links, stamps the INF, packages the driver and runs
   Inf2Cat (`/os:10_x64`) itself. `build.cmd` then runs InfVerif `/w` on the
   stamped INF and copies the package (`AnywayCard.sys`, `AnywayCard.inf`,
   unsigned `AnywayCard.cat`) to `windows-driver\build\<Configuration>\package`.

First build, 2026-12-16, EWDK `br_release_svc_prod1.28000` (headers and
tools 10.0.28000.0, MSVC 14.51, KMDF 1.31): `Build succeeded. 0 Warning(s)
0 Error(s)` for Release and Debug; InfVerif `/w`: `INF is VALID`; Inf2Cat:
`Signability test complete`, no errors or warnings; ApiValidator: `Driver is
'Universal'`. `dumpbin /headers` shows "NX compatible" and "Control Flow
Guard". The Release `.sys` was 24,576 bytes then (42,496 bytes at fix
round 1 of stage 2) and imports only from
`ntoskrnl.exe`, `HAL.dll` and `WDFLDR.SYS` (ACX is bound through WDF's
class-extension loader via `acxstub.lib`).

What the first build changed (all settled by the EWDK headers and targets):

- **Includes** (`src/anyway.h`): `ntddk.h`, `windef.h`, `wdf.h`, `ks.h`,
  `mmreg.h` (with `NOBITMAP`), `ksmedia.h`, `acx.h`. `ks.h` and `mmreg.h`
  use `CDECL` in `DEFINE_GUIDEX`, which only `minwindef.h` defines;
  `windef.h` brings it in and skips `winnt.h` because `ntddk.h` defined
  `NT_INCLUDED`. `ksmedia.h` defines `KSDATAFORMAT_WAVEFORMATEXTENSIBLE` and
  `STATIC_KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` only after `mmreg.h`
  (`_INC_MMREG`), and its PCM subtype needs `WAVE_FORMAT_PCM` from there.
  `NOBITMAP` is `mmreg.h`'s own switch to leave out its bitmap-header types,
  which would need `wingdi.h`. No `INITGUID` is needed: every system GUID is
  built from its `STATIC_` form.
- **GUID comparison** (`src/stream.c`): `RtlEqualMemory` in place of
  `IsEqualGUID`, which `guiddef.h` defines on pointers in C and on
  references in C++.
- **Packaging** (`AnywayCard.vcxproj`): `<FilesToPackage
  Include="$(TargetPath)" />`. The WDK's `GetPackageFiles` adds only the
  stamped INF by itself, and its Inf2Cat then failed with 22.9.1
  (`AnywayCard.sys` missing from the package).
- **DrvCat off** (`DriverCatalog_Enable=false`): the WDK's DrvCat task (it
  adds a WdkVersion attribute to the catalog) cannot load
  `Microsoft.Kits.Logger` in this EWDK and fails the build. The catalog is
  remade after signing anyway ("Test signing", step 3).
- **`build.cmd`** takes the package from the WDK's own package folder
  (`x64\<Configuration>\AnywayCard`) instead of running Inf2Cat again
  (Inf2Cat is in `bin\10.0.28000.0\x86`, not on the EWDK's PATH), and runs
  InfVerif from `%WDKToolRoot%x64`.

Build facts the first build confirmed:

- `ACX_VERSION_MAJOR`/`ACX_VERSION_MINOR` must come from the project: the
  WDK's props and targets do not mention them. The include path
  `$(DDK_INC_PATH)\acx\km\1.1` and `$(DDK_LIB_PATH)\acx\km\1.1\acxstub.lib`
  are right (the EWDK has `Include\10.0.28000.0\km\acx\km\1.1\acx.h` and
  `Lib\10.0.28000.0\km\x64\acx\km\1.1\acxstub.lib`; 1.0 is beside them).
- `acx.h` compiles as C (it wraps itself in `WDF_EXTERN_C_START`), and no
  header warning needed disabling at `/W4 /WX`. The sources stay `.c`.
- Inf2Cat accepts `/os:10_x64` with the INF's `NTamd64.10.0...19041`
  decoration.

## Test signing and install (Hyper-V VM)

The VM is a Hyper-V Generation 2 VM with Secure Boot **off**, Test Mode on
and memory integrity (HVCI) on. Commands are run in an elevated prompt.
Names in angle brackets are placeholders. Tool paths below are those of the
EWDK 10.0.28000 build environment, checked on the build machine:
`signtool` is on its PATH (`%WDKBinRoot%x64`); Inf2Cat is not and is
`%WDKBinRoot%x86\inf2cat.exe`; `devcon.exe` and `devgen.exe` are in
`%WDKToolRoot%x64`. (`%WDKBinRoot%` is `D:\Program Files\Windows
Kits\10\bin\10.0.28000.0\` and `%WDKToolRoot%` is `D:\Program
Files\Windows Kits\10\Tools\10.0.28000.0\` with the ISO at D:.)

### 1. The VM, once

On the host (PowerShell, elevated):

    Set-VMFirmware -VMName <vm> -EnableSecureBoot Off

Also on the host, while the VM is off (the PM sets this):

    Set-VMProcessor -VMName <vm> -ExposeVirtualizationExtensions $true

Learn's requirements for memory integrity in a Hyper-V VM list only a
Generation 2 VM on a Windows 10 1607 / Server 2016 or later host ("Enable
memory integrity", "Requirements for running memory integrity in Hyper-V
virtual machines"); exposing the virtualization extensions is a precaution
that costs nothing. Do not run `Set-VMSecurity -VirtualizationBasedSecurityOptOut
$true`: that turns memory integrity off for the VM.

In the VM (elevated):

    bcdedit /set testsigning on

Then turn memory integrity on, either in Windows Security > Device security
> Core isolation details > Memory integrity, or with the registry settings
from Learn's "Enable memory integrity" page (without UEFI lock):

    reg add "HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard" /v "EnableVirtualizationBasedSecurity" /t REG_DWORD /d 1 /f
    reg add "HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard" /v "Locked" /t REG_DWORD /d 0 /f
    reg add "HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity" /v "Enabled" /t REG_DWORD /d 1 /f
    reg add "HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity" /v "Locked" /t REG_DWORD /d 0 /f

Learn's recommended set also writes `RequirePlatformSecurityFeatures` = 1
("Secure Boot"); it is left out here because this VM runs with Secure Boot
off. Restart the VM. "Test Mode" then shows on the desktop. If `bcdedit`
says the value is protected by Secure Boot policy, Secure Boot is still on.

**Check that memory integrity is running** (elevated PowerShell), and record
the output in the gate report:

    Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard |
        Select-Object VirtualizationBasedSecurityStatus, SecurityServicesConfigured, SecurityServicesRunning, CodeIntegrityPolicyEnforcementStatus

Pass: `VirtualizationBasedSecurityStatus` is 2 ("VBS is enabled and
running") and `SecurityServicesRunning` contains 2 ("memory integrity is
running"). `msinfo32` shows the same at the bottom of System Summary
("Virtualization-based security Services Running" lists Hypervisor enforced
Code Integrity). **UNVERIFIED**: whether VBS runs with Secure Boot off. If
the status is 1 ("enabled but not running"), stop: the gate cannot be run
as configured, and the PM decides (test signing needs Secure Boot off, the
gate needs memory integrity on). Check again after installing the driver
and at the end of the gate.

### 2. A test certificate, once (on the build machine)

PowerShell, elevated:

    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=Anyway Test" `
        -CertStoreLocation Cert:\LocalMachine\My -KeyAlgorithm RSA -KeyLength 3072 `
        -NotAfter (Get-Date).AddYears(2)
    Export-Certificate -Cert $cert -FilePath AnywayTest.cer

Alternative that leaves the build machine's certificate stores untouched
(used for gate 1): make the certificate with .NET's `CertificateRequest`
over an ephemeral `RSACng` key (code-signing EKU), export it as a PFX file
and a `.cer`, and sign with `signtool sign /fd sha256 /f AnywayTest.pfx /p
<password>` in place of `/sm /s My /n "Anyway Test"` below. Keep the
PFX outside the repository worktree, and never write its password into a
committed file or script: type it, or read it from somewhere outside the
repository.

Older alternative, from the EWDK prompt (`makecert` is on its PATH, in
`%WDKBinRoot%x64`): `makecert -r -pe -ss PrivateCertStore -n "CN=Anyway
Test" AnywayTest.cer` (then sign with `/s PrivateCertStore`).

### 3. Sign the package (in the EWDK prompt)

Sign the driver, make the catalog over the signed driver, sign the catalog:

    cd windows-driver\build\Release\package
    signtool sign /v /fd sha256 /sm /s My /n "Anyway Test" AnywayCard.sys
    "%WDKBinRoot%x86\inf2cat.exe" /driver:. /os:10_X64
    signtool sign /v /fd sha256 /sm /s My /n "Anyway Test" AnywayCard.cat

(The build already ran Inf2Cat once, over the unsigned `.sys`; run it again
after signing the `.sys`, as above.) No timestamp is needed for test signing.

### 4. Trust the certificate in the VM, once

Copy `AnywayTest.cer` into the VM. Elevated PowerShell:

    Import-Certificate -FilePath AnywayTest.cer -CertStoreLocation Cert:\LocalMachine\Root
    Import-Certificate -FilePath AnywayTest.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher

On the gate 1 VM (Windows 11 Enterprise evaluation, build 26300) the
machine's TrustedPublisher store did not exist: the second
`Import-Certificate` failed with "Access is denied" and `certutil -addstore
TrustedPublisher` with `0x80070002`. Opening the store for writing creates it:

    $st = [System.Security.Cryptography.X509Certificates.X509Store]::new('TrustedPublisher','LocalMachine')
    $st.Open('ReadWrite'); $st.Add([System.Security.Cryptography.X509Certificates.X509Certificate2]::new('AnywayTest.cer')); $st.Close()

### 5. Install

Copy the package folder into the VM, and `devcon.exe` with it (from
`%WDKToolRoot%x64\devcon.exe` on the EWDK; the VM has no EWDK). A
root-enumerated device must be created as well as the driver added, so
`pnputil /add-driver` alone is not enough:

    devcon install AnywayCard.inf Root\AnywayCard

Alternative, **UNVERIFIED** (`devgen.exe` is beside `devcon.exe`):
`devgen /add /bus ROOT /hardwareid Root\AnywayCard`,
then `pnputil /add-driver AnywayCard.inf /install`.

Check: Device Manager shows "Anyway Card" under "Sound, video and game
controllers"; Settings > System > Sound lists a Anyway output and input.

### 6. Driver Verifier

Standard checks plus the HVCI code-integrity check. Use the documented
rule-class form, which names each class, WDF Verification (34) included:

    verifier /ruleclasses 1 2 4 5 6 8 9 12 18 34 26 /driver AnywayCard.sys
    verifier /querysettings                       (check "Active Rule Classes")

That is the standard classes plus 26, code integrity
(`devtest/verifier-command-line`). Learn also says that after Windows 10
1803 "using /flags 0x209BB will no longer automatically enable WDF
verification. Use the /standard syntax." So do not build the setting from
`/flags`. After the restart, check that `/querysettings` lists 34 and 26
under "Active Rule Classes". Gate 1's rerun (2026-12-17) used exactly this
line. After the restart `/querysettings` listed active rule classes 1, 2,
4, 5, 6, 8, 9, 12, 18, 21, 26 and 34, with memory integrity still running.
Under it the 10 min render, the 10 min capture (`RESULT PASS`, tone
+0.05 ppm against QPC, 0 breaks), 20 disable/enable cycles (load 21 /
unload 20, pool 0/0) and the uninstall (no 0xC4) all passed with no
Verifier stop.

What gate 1 did, and what it missed: on the gate 1 VM (build 26300), `/querysettings` after `verifier /standard
/driver AnywayCard.sys` showed flags `0x001209bb` and active rule classes
1, 2, 4, 5, 6, 8, 9, 12, 18, 21, 34 and 37. Gate 1 then set `verifier
/flags 0x021209BB /driver AnywayCard.sys` (that value plus `0x02000000`).
After the restart, `/querysettings` showed active rule classes 1, 2, 4, 5,
6, 8, 9, 12, 18, 21 and 26, **without 34**. So gate 1's first run had no WDF
Verification; the rerun above added it. Special pool, pool tracking, IRQL checking, DDI compliance and
code integrity were on. Bit `0x00100000` and rule class 21 ("Extended
Verifier flags (internal)") are not in Learn's tables; they are only what
this build's `/querysettings` prints.

Restart the VM after each change. `verifier /query` shows the active flags and the pool counters (for the
leak check in the gate).

### 7. Disable, enable, uninstall

    devcon disable Root\AnywayCard
    devcon enable Root\AnywayCard

Disable only with no stream running: ACX fails query-remove while a stream
is in RUN ("ACX device enumeration"). If `devcon disable` says a restart is
needed, the removal was vetoed and the device was not disabled: that cycle
fails, it does not pass.
    devcon remove Root\AnywayCard
    pnputil /enum-drivers                       (find the oemNN.inf of AnywayCard)
    pnputil /delete-driver oem<NN>.inf /uninstall

To turn Verifier off afterwards: `verifier /reset` and restart.

## Stage 2: the owner and the gate tools

Two programs in `tools/` (Rust, in the workspace; `build-ewdk.cmd` in each
builds it inside the EWDK with the C runtime linked statically):

- `anyway-card-win` (run elevated, or as SYSTEM): `status` prints QUERY;
  `loop [--delay N]` copies the output ring into the input ring N frames
  later (default 2400), attaching again whenever the card ends the
  attachment; `steer --ppm 100,-100,1000,-1000 --hold S --settle S` loops
  while steering the card clock through the ratios, logging every zero
  timestamp the card publishes (`zero ... ppm`) and every target change;
  `fuzz --seconds N` is the hostile owner (random writes over the whole
  attached region, ended by cancel, DETACH, freeing the pages under the
  driver, or closing the handle; and malformed, repeated and cancelled
  I/O controls on other handles), which fails if any malformed request
  succeeds or the card stops answering.
- `anyway-wincapture --mode roundtrip` (in an interactive session) plays
  a pattern whose every sample is exact in float32 and in 24-bit PCM to
  the render endpoint and checks every captured frame against it: once the
  pattern has come back intact for 4,800 frames in a row, any frame that is
  not exactly the pattern at the same round trip is wrong; all-zero frames
  are counted as zero runs. `--mode rate --window S [--csv F]` prints the
  capture position's rate against QPC per window (least squares over the
  `GetBuffer` position and QPC time of every packet).

`anyway-wincapture --exclusive N` opens both endpoints in exclusive mode
at float32, N channels, instead of shared mode: the way to reach channel
counts the shared-mode engine has not taken up (see "Unverified", item
11), and a sample-exact 2-channel check of the card's data path where
shared mode cannot be used. The format carries the card's own channel
mask for N, ksmedia.h's `KSAUDIO_SPEAKER_*` (Learn, "Channel Mask"):
`STEREO` 0x3 at 2, `QUAD` 0x33 at 4, `5POINT1` 0x3F at 6,
`7POINT1_SURROUND` 0x63F at 8, and 0 at any other count, as the card's
formats (`AnywayChannelMask` in `src/circuit.c`; a unit test compares the
two). The card refuses a 2-channel format with mask 0
(`AUDCLNT_E_UNSUPPORTED_FORMAT`, 0x88890008). `--exclusive-buffer-ms`
sets the buffer it asks for (default 100). `rate` also logs
`IAudioClock::GetPosition` beside the packet positions.
`--set-device-format N` (elevated) writes N-channel float32 with the same
mask as both endpoints' shared-mode device format and exits (a 2-channel
device format with mask 0 broke shared mode until the device was
reinstalled).

**Running the tools for a timed gate.** Both tools' streaming threads
(the owner's copy loop, the capture and render threads) run at MMCSS
"Pro Audio" priority and do no I/O: their lines go through a lock-free
queue to a logger thread at normal priority, which writes them. A queue
that fills up drops lines and says how many at the end; it never makes a
streaming thread wait. Send the output to a file with the tools' own
`--log FILE` (ordinary cached writes), or with `cmd.exe` redirection:

    cmd /c "anyway-card-win loop --seconds 720 > owner.txt 2> owner.err"
    anyway-wincapture --mode roundtrip --exclusive 64 --seconds 660 --log app.txt

Do **not** launch them with PowerShell's `Start-Process
-RedirectStandardOutput`/`-RedirectStandardError`: a WPR FileIO trace on
the bench host showed PowerShell creating those files with
`FILE_WRITE_THROUGH` (Learn, `CreateFileW`, "Caching Behavior": the data
"is flushed to disk without delay", and NTFS also flushes the metadata
changes, which every appended line makes). Every line is then a
synchronous disk write in the writing thread, and before the logger
thread existed, single lines written that way from the streaming
threads took up to 935 ms (measured on the bench host), long enough for
the owner to miss input frames and for the capture thread to fall a
whole buffer behind. With the logger thread a
slow write delays only the log, but cached writes remain the way to run
a gate. Note WPR start and stop times in the results: they are disk-load
events.

`roundtrip` reports, beside the counts: every capture **position jump**
(a packet whose `GetBuffer` device position is not where the previous one
ended), with its size and whether WASAPI set
`AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` on that packet (on the bench host
it did not, flags 0x0, so the position is what shows a jump); each **run
of wrong frames** with what it holds, for example "whole pattern frames
+10240 frames from the expected ones (exactly one buffer (10240 frames)
later)", judged on every frame of the run, with a verdict; and capture
and render passes longer than 40 ms and 30 ms. The verdict is
"consistent with a late client" only when every frame of the run is a
whole pattern frame exactly one buffer later, the run starts in the
packet of a position jump or less than one buffer after it, the client
was away for at least one buffer before that packet, and the jump plus
one buffer equals the time away. "Away" is the larger of the pass's
wake-to-wake gap and the time since the previous `ReleaseBuffer`, so a
stall between two packets of one pass counts. Anything else is
"UNEXPLAINED, possible driver fault" (a driver that moved its position by
a buffer gives the same data signature with no stall before it); if more
jumps happened than the 1,024 kept, a run with no listed jump is "not
classified".

The model and its tolerance are empirical, not from Microsoft's
documentation: that a client away for G frames finds WASAPI resumed one
buffer behind the device (a jump of G minus one buffer) rests on one
bench run (709.17 ms away, a 10,240-frame buffer, a jump of +23,631
against +23,800 predicted) and fits the 64-channel run roughly. The
match is allowed one packet plus 10 ms of frames: the time away is
measured on the client's side, to within one 10 ms poll, and the device
position WASAPI resumes at is known to within one packet. With large
packets (in exclusive mode up to half a buffer) the window is wide (about
5,600 frames at a 10,240-frame buffer), so a driver jump near the
prediction would pass.

The stage 2 gate (design note, "Gate 2") with these tools. Run in the
Hyper-V VM with Driver Verifier and HVCI on; the figures are kept outside
the repository.

- [x] Sample-exact both ways: `loop` running, then `roundtrip --seconds
      600`: `RESULT PASS` (0 wrong frames, one round trip, no zero runs).
      Passed with the 960-frame FIFO and the doubled timer-driven buffer;
      the runs before those changes did not (item 11).
- [x] Owner killed: as above, kill the owner (`Stop-Process -Force`, which
      is `TerminateProcess`) mid-run and start a new one: one zero run, 0
      wrong frames, the round trip unchanged; the new owner's `attached`
      line gives its attach time.
- [x] Steering: `steer --hold 120` with `rate --csv` running; fit the
      packet positions against QPC over each settled hold: within 1 ppm of
      each target. The `zero` lines show no step larger than `SLEW_PPM`
      (20 ppm) per period. WPR's `Audio` profile recorded no audio engine
      glitch meanwhile. Holds of 90 s were too short for 1 ppm at the
      packet timing noise seen in the VM, and `IAudioClock` positions are
      far noisier than the packets', so they do not settle the gate.
- [x] Hostile owner: `fuzz --seconds 1800` with a capture stream running:
      `RESULT PASS`, no bug check, no Verifier stop.
- [ ] DPC time at 64 channels: `Inputs` = `Outputs` = 64, `loop` and
      `roundtrip --exclusive 64` (render and capture) running, QUERY after
      a fresh start. Since fix round 1 the timer callback only wakes the
      copy thread and QUERY reports the callback's longest time, how many
      callbacks ran and how many took over 100 µs, all the driver's own QPC
      measure: WPR's DPC events do not show the high-resolution timer
      callbacks, so WPR cannot isolate them. In the VM a small share of
      callbacks still exceed 100 µs (not explained; see the private gate
      figures); open until measured on real hardware.
- [x] Channel change: `loop` running, change `Inputs`/`Outputs`, `pnputil
      /restart-device`: the owner logs the attachment ended (device
      removed) and attaches again with the new counts.
- [ ] Linux: the CI job "Card layout and the Windows card's core".
      Passes locally; pending until the job itself is green.

## Stage 1 gate checklist

From the design note, "Gate 1". All in the Hyper-V Gen 2 VM, Test Mode on,
Secure Boot off, memory integrity on and checked (step 1), Driver Verifier
on the driver with the standard flags plus `0x02000000` (step 6). Each item
is a measured pass/fail written up in a report next to the design note.

- [ ] Builds from the EWDK command line (`build.cmd`, no errors, no warnings).
- [ ] `dumpbin /headers AnywayCard.sys` shows "NX compatible".
- [ ] Memory integrity is running before install and at the end
      (`Win32_DeviceGuard`: `VirtualizationBasedSecurityStatus` 2,
      `SecurityServicesRunning` contains 2; step 1).
- [ ] Loads; both endpoints appear in Sound settings (output and input, "Anyway").
- [ ] 10 min of playback to the render endpoint with no Verifier stop.
- [ ] A 10 min capture from the capture endpoint (1 kHz on left; frame ramp
      on right), measured with `anyway-wincapture` (below), capture
      endpoint volume at 100 % and its default format 48000 Hz, 24-bit or
      float: `RESULT PASS`, that is tone within ±100 ppm (0.01 %) of 1 kHz
      against QPC, 0 sine breaks, 0 ramp breaks, and 0 discontinuities of
      every other kind it counts; no ramp-level warning.
- [ ] Disable/enable the device 20 times with no stream running (no cycle
      may report "restart needed"), then uninstall: no Verifier stop, and no
      leaked pool. Before uninstalling, record `verifier /query` (the
      AnywayCard pool counters should be back to the idle values); a
      driver unloaded with outstanding allocations under Verifier pool
      tracking stops with bug check 0xC4 (a leak subcode), which fails the
      item.

### Measuring the capture: `anyway-wincapture`

`tools/anyway-wincapture` (Rust, in the workspace) opens the capture
endpoint whose name contains "Anyway" in WASAPI shared mode, reads it for
a set time, and reports:

- the stream's rate against QPC: the least-squares slope of the WASAPI
  device position over the QPC time stamps `IAudioCaptureClient::GetBuffer`
  returns, in Hz and ppm;
- the tone's frequency against QPC: cycles per frame from interpolated
  zero crossings, times that rate;
- discontinuities: `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` on any packet
  after the first (the first is shown apart), `SILENT` and
  `TIMESTAMP_ERROR` packets, device-position gaps between packets, and
  sample-level breaks of the left sine (each sample must satisfy x[n] =
  2 cos(w) x[n-1] − x[n-2] within 1e-3 of the peak; this holds for any
  amplitude and phase), and breaks of the right ramp (every step must be
  one frame's step, 174/2²³, or the once-a-second fall, within 4 LSB of
  24 bits, so a jump of a single frame is seen). The sine alone cannot see
  a splice of whole 48-frame periods (a tick, or a 480-frame packet); the
  ramp can;
- the ramp's peak-to-peak level against nominal, with a warning when it is
  off by more than 1 % (the shared-mode engine applies the capture
  endpoint's volume, which must be 100 %);
- leading all-zero frames it skipped before checking (an engine may deliver
  preroll silence without the SILENT flag; at most `--max-leading-silence-ms`,
  default 500 ms), and the tone's peak.

It exits 0 on PASS, 1 on FAIL, 2 if it could not measure. Build it on the
build machine from the EWDK prompt, with cargo on PATH:

    tools\anyway-wincapture\build-ewdk.cmd

(the EWDK prompt has no Windows SDK in `LIB`; the script adds the EWDK's own
`um` and `ucrt` import libraries). Copy `target\release\anyway-wincapture.exe`
into the VM and run:

    anyway-wincapture --list                 (the active capture endpoints)
    anyway-wincapture --seconds 600          (the gate: 10 min)

In shared mode the client gets the engine's mix format; the tool prints it.
If the endpoint's default format in Sound settings is not 48000 Hz, the
engine resamples and the result does not measure the card: set it to
48000 Hz, 24-bit (a 16-bit default would make Windows stream PCM16, whose
ramp is coarser than one step and fails the ramp check; that is a setup
error, not a card fault). Set the capture endpoint's volume (Sound settings
> the Anyway input > Volume) to 100 %. Options: `--device <text>`,
`--tone-hz`, `--max-ppm`, `--tolerance`, `--ramp-tolerance`,
`--max-leading-silence-ms`.

**Run it in an interactive session.** At gate 1 the tool run from a
non-interactive session 0 (PowerShell Direct, WinRM, a service) got every
packet flagged `SILENT` with peak 0, although the card's buffer held the
signal (seen in a live kernel dump) and microphone access was "Allow".
That is an observation; its cause was not established. Run from a logged-on user's
desktop session (for example a scheduled task with an interactive
principal) it measures the card. It needs no Visual C++ runtime: the build
links the C runtime statically.

Also worth recording at this stage (not gates): which formats Windows picks
in shared mode for each endpoint, whether event-driven (2 packets) or
timer-driven (1 packet) streams are created, how Windows names the two
endpoints, and the capture signal with each of the three formats forced in
exclusive mode.

## Unverified

Settled by the first build (2026-12-16; "Build" has the detail): the ACX
build settings (earlier item 2), every macro and function assumed from the
headers (earlier item 9: all exist and compile with the types used), the
include order, `acx.h` as C, Inf2Cat's `/os:10_x64`, the EOS flag value
(`KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM` is `0x00000200` in `ks.h`), and the
INF's KS category and proxy GUIDs (each matches its `DEFINE_GUIDSTRUCT` in
`ks.h`/`ksmedia.h`). Every callback is declared with its `EVT_ACX_*` /
`EVT_WDF_*` role type before its definition, so the compiler checked each
signature against the headers. InfVerif `/w` accepts the INF, which checks
its syntax and rules, not whether ACX finds the endpoints.

What remains can only be settled by loading the driver, most likely first:

Settled by gate 1 (2026-12-16): items 1 and 3 (both endpoints appear,
"Line (Anyway)" for output and input, so the INF interface registration
and the explicit bridge pins as written are accepted), item 4 for shared
mode (a timer-driven capture stream got one page-rounded packet of 0x5000
bytes and measured correctly), item 8 (wrong in two places, fixed: see
below) and item 10 (`devcon install` works). The remaining items are kept
below with what gate 1 did not show.

1. *(Settled by gate 1.)* **INF interface registration.** That an ACX driver registers its
   endpoints through INF `AddInterface` lines whose reference strings are the
   circuit names (`AnywayRender`, `AnywayCapture`), with
   `KSCATEGORY_AUDIO` + `RENDER`/`CAPTURE` + `REALTIME`. Learn says only that
   the circuit name "must match the INF string that identifies the audio
   interface"; the INF shape is taken from the port class audio pages.
   Whether ACX needs anything else in the INF (for example a class-extension
   entry in the `.Wdf` section) is not stated on the pages read.
2. *(Settled by the first build: the ACX include and library paths.)*
3. *(Settled by gate 1.)* **Pins.** Streaming pin `Category = KSCATEGORY_AUDIO`,
   `Communication = AcxPinCommunicationSink`, `Type` Sink (render) / Source
   (capture); bridge pin `Category = KSNODETYPE_LINE_CONNECTOR`,
   `Communication = AcxPinCommunicationNone`. Pins are added in data-flow
   order (capture: bridge first). The ACX pages say ACX makes the missing
   bridge pin itself if the driver adds none; if the explicit bridge pins are
   refused, delete them and let ACX make them. Two Learn sentences point the
   other way and are the first things to try if the endpoints do not appear:
   `acx-streaming`, "For a Render circuit, the Source Pin is used to control
   the render behavior … For a Capture circuit, the Sink Pin…", and
   `acx-summary-of-objects`, "By default ACX connects the elements starting
   from the circuit's ACX request sink pin and ending with the circuit's
   device bridge pin for both render and capture devices" (which reads as
   streaming pin first for capture as well).
4. **Timer-driven packet size.** For `PacketCount = 1` the packet is reported
   as the page-rounded size (larger than asked), following the ACX streaming
   page's 21.333 ms example. ACX may want `RtPacketSize` equal to the request.
   *(Gate 1: accepted in shared mode; exclusive mode not tried.)*
5. **Packet numbering.** `AcxRtStreamNotifyPacketComplete`,
   `EvtAcxStreamGetCurrentPacket` and `EvtAcxStreamGetCapturePacket` are given
   the running packet count, not the count modulo the packet count.
   `EvtAcxStreamGetCapturePacket` returns `STATUS_DEVICE_NOT_READY` before
   the first packet completes; the page defines no status for that case.
   *(Gate 1 saw only timer-driven streams; event-driven (2-packet)
   streaming, where these numbers matter most, was not exercised.)*
6. **DEFAULT mode list.** A second format list for
   `AUDIO_SIGNALPROCESSINGMODE_DEFAULT` holds the same three ACXDATAFORMAT
   objects as the RAW list. Whether one format object may be in two lists is
   not stated.
7. *(Closed: `EVT_WDF_DEVICE_RELEASE_HARDWARE` says "The framework always
   calls the driver's EvtDeviceReleaseHardware callback function if the
   driver's EvtDevicePrepareHardware callback function has been called, even
   if EvtDevicePrepareHardware returned a failure code".)*
8. *(Settled by gate 1, after two fixes.)* **Stream teardown and the
   timer.** At first load the timer's cleanup called
   `WdfTimerGetParentObject`, which returned NULL while the stream was
   being deleted: bug check 0x10D (WDF_VIOLATION, parameter 1 = 4, NULL
   handle) on the first stream close. The timer now carries its stream in
   its own context. Then the stream's cleanup freed the packet array, and
   ACX's own stream cleanup, which runs after the driver's, read it: bug
   check 0x50 in Acx01000 on the freed `ACX_RTPACKET` array (Verifier
   special pool). That free now happens in the stream's
   `EvtDestroyCallback`. With both fixes, streams open, run and close
   under Verifier with no stop and no pool left behind.
9. *(Settled by the first build: every macro and function exists and
   compiles with the types used.)*
10. **Install tool**: `devcon install` works (gate 1); `devgen` +
    `pnputil` is untested.

11. **Stage 2 open items.** (a) The FIFO the streams report
    (`ANYWAY_FIFO_FRAMES`, 960 frames) and the timer-driven buffer of
    twice the size asked (`ANYWAY_TIMER_BUFFER_FACTOR`): that the audio
    engine keeps the FIFO written ahead of the position is inferred from
    the `KSRTAUDIO_HWLATENCY` page and from gate 2, not stated by Learn. In
    gate 2 (a loaded VM) a render stream with no FIFO read frames the
    engine had not written yet (twice in 2 minutes); with 480 frames once
    in 10 minutes; with 960 frames and the buffer as asked (2,560 frames)
    the engine lapped the reader instead; with 960 frames and twice the
    buffer, 10 minutes were sample-exact. The margin on other machines is
    not known. (b) The control device is created from
    `EvtDriverDeviceAdd` of an ACX driver; ACX's documentation does not mention control devices, and
    gate 2 is the only evidence that the two coexist. (c) The service SID
    in the SDDL is that of a service named `Anyway`, which stage 3 has
    not created yet. (d) Channel counts come from the driver's service
    `Parameters` key, not the device's hardware key the design note names:
    the service key is readable with `WdfDriverOpenParametersRegistryKey`
    before the device has an interface. (e) Above 8 channels the channel
    mask is 0. After a channel change the endpoints keep the device format
    the audio engine stored for them (`PKEY_AudioEngine_DeviceFormat`,
    2-channel float), so shared mode refuses to open them
    (`AUDCLNT_E_UNSUPPORTED_FORMAT`). Learn says the user picks that
    format in Mmsys.cpl ("Device Formats"), the INF can set a default
    (`PKEY_AudioEngine_OEMFormat`, a fixed value, so no help when the count
    is a runtime setting), and an administrator may write the endpoint's
    property store (`IMMDevice::OpenPropertyStore`, `STGM_READWRITE`).
    `anyway-wincapture --set-device-format N` does the last, with the
    card's channel mask for N (a 2-channel format with mask 0 made shared
    mode fail with 0x88890008 until the device was reinstalled). Observed in
    the VM (fix round 1): after a channel change, exclusive mode failed on
    both endpoints (`Initialize` 0x80070032) until the VM was rebooted;
    neither `pnputil /restart-device`, restarting the audio services nor
    re-creating the endpoint devices was enough. With the device format
    written as 64-channel float and a reboot, 64-channel exclusive render
    and capture both opened and a 64-channel exclusive round trip was
    sample-exact (so the stage 2 render failure is not a driver limit).
    That did not reproduce later from a fresh 2-channel start (channel
    change, format written, two reboots, endpoint re-creation: still
    0x80070032), so the condition that makes exclusive mode work after a
    channel change is not known. Shared mode at 64
    channels then reports a 64-channel mix format, but `Initialize` fails
    with `E_INVALIDARG` (0x80070057); not explained. (f) WPR DPC events (kernel `DPC` keyword)
    did not show the stream timer's callback as a routine of its own (stage 2); since
    fix round 1 the callback only signals the copy thread, and QUERY
    reports the callback's and the copy thread's longest times separately,
    each the driver's own QPC measure (in a VM these include any preemption
    of the virtual processor). (g) Owners must not take `ERROR_IO_PENDING`
    from ATTACH as proof of success: the framework can return it for a
    request the driver then refuses. Since fix round 1 the driver stores
    the region's mark only once it has kept the request, and `ioctl.h`
    gives the full rule (the mark, then a QUERY naming the attach), which
    `anyway-card-win` follows.

## References

Every API, structure and callback used, with the Microsoft Learn page it was
taken from (read 2026-12-16). The `ddi` pages are under
`https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/`; concept
pages under `https://learn.microsoft.com/en-us/windows-hardware/drivers/`.

### ACX concepts

| Topic | Page |
|---|---|
| ACX overview | `audio/acx-audio-class-extensions-overview` |
| ACX objects, element order | `audio/acx-summary-of-objects` |
| ACX 1.1, KMDF 1.31, Windows 10 2004 | `audio/acx-version-overview` |
| Startup order, rebalance, AcxDeviceRemoveCircuit deletes | `audio/acx-device-enumeration` |
| Streaming: packets, states, notifications, close, cleanup | `audio/acx-streaming` |
| Object lifetime | `audio/acx-wdf-driver-lifetime-management` |

### ACX functions, structures, callbacks

| Used | Page (under `ddi/`) |
|---|---|
| `AcxDriverInitialize`, `ACX_DRIVER_CONFIG_INIT` | `acxdriver/nf-acxdriver-acxdriverinitialize` |
| `AcxDeviceInitInitialize`, `ACX_DEVICEINIT_CONFIG_INIT` | `acxdevice/nf-acxdevice-acxdeviceinitinitialize` |
| `AcxDeviceInitialize`, `ACX_DEVICE_CONFIG_INIT` | `acxdevice/nf-acxdevice-acxdeviceinitialize` |
| `AcxDeviceAddCircuit` (prepare hardware only) | `acxdevice/nf-acxdevice-acxdeviceaddcircuit` |
| `AcxDeviceRemoveCircuit` (release hardware only) | `acxdevice/nf-acxdevice-acxdeviceremovecircuit` |
| `AcxCircuitInitAllocate` | `acxcircuit/nf-acxcircuit-acxcircuitinitallocate` |
| `AcxCircuitInitFree` (when `AcxCircuitCreate` is not called or fails) | `acxcircuit/nf-acxcircuit-acxcircuitinitfree` |
| `AcxCircuitInitSetComponentId` | `acxcircuit/nf-acxcircuit-acxcircuitinitsetcomponentid` |
| `AcxCircuitInitAssignName` (must match INF) | `acxcircuit/nf-acxcircuit-acxcircuitinitassignname` |
| `AcxCircuitInitSetCircuitType`, `ACX_CIRCUIT_TYPE` | `acxcircuit/nf-acxcircuit-acxcircuitinitsetcircuittype` |
| `AcxCircuitInitAssignAcxCreateStreamCallback` | `acxcircuit/nf-acxcircuit-acxcircuitinitassignacxcreatestreamcallback` |
| `AcxCircuitCreate` | `acxcircuit/nf-acxcircuit-acxcircuitcreate` |
| `EVT_ACX_CIRCUIT_CREATE_STREAM` | `acxcircuit/nc-acxcircuit-evt_acx_circuit_create_stream` |
| `AcxCircuitAddPins` | `acxcircuit/nf-acxcircuit-acxcircuitaddpins` |
| Header index (names of the above) | `acxcircuit/` |
| `ACX_PIN_CONFIG` | `acxpin/ns-acxpin-acx_pin_config` |
| `ACX_PIN_CONFIG_INIT` | `acxpin/nf-acxpin-acx_pin_config_init` |
| `ACX_PIN_TYPE` | `acxpin/ne-acxpin-acx_pin_type` |
| `ACX_PIN_COMMUNICATION` | `acxpin/ne-acxpin-acx_pin_communication` |
| `ACX_PIN_QUALIFIER` (left at default) | `acxpin/ne-acxpin-acx_pin_qualifier` |
| `AcxPinCreate` | `acxpin/nf-acxpin-acxpincreate` |
| `AcxPinGetRawDataFormatList` | `acxpin/nf-acxpin-acxpingetrawdataformatlist` |
| `AcxPinAssignModeDataFormatList` | `acxpin/nf-acxpin-acxpinassignmodedataformatlist` |
| `ACX_DATAFORMAT_CONFIG` | `acxdataformat/ns-acxdataformat-acx_dataformat_config` |
| `ACX_DATAFORMAT_CONFIG_INIT_KS` | `acxdataformat/nf-acxdataformat-acx_dataformat_config_init_ks` |
| `AcxDataFormatCreate` | `acxdataformat/nf-acxdataformat-acxdataformatcreate` |
| `ACX_DATAFORMAT_LIST_CONFIG_INIT` | `acxdataformat/nf-acxdataformat-acx_dataformat_list_config_init` |
| `AcxDataFormatListCreate` | `acxdataformat/nf-acxdataformat-acxdataformatlistcreate` |
| `AcxDataFormatListAddDataFormat` (first added = default) | `acxdataformat/nf-acxdataformat-acxdataformatlistadddataformat` |
| `AcxDataFormatIsEqual` | `acxdataformat/nf-acxdataformat-acxdataformatisequal` |
| `AcxDataFormatGetBlockAlign` | `acxdataformat/nf-acxdataformat-acxdataformatgetblockalign` |
| `ACX_STREAM_CALLBACKS`, `ACX_STREAM_CALLBACKS_INIT` | `acxstreams/ns-acxstreams-acx_stream_callbacks` |
| `ACX_RT_STREAM_CALLBACKS`, `ACX_RT_STREAM_CALLBACKS_INIT` | `acxstreams/ns-acxstreams-acx_rt_stream_callbacks` |
| `AcxStreamInitAssignAcxStreamCallbacks` (as used in that page's example) | `acxstreams/nf-acxstreams-acxrtstreamcreate` |
| `AcxStreamInitAssignAcxRtStreamCallbacks` | `acxstreams/nf-acxstreams-acxstreaminitassignacxrtstreamcallbacks` |
| `AcxStreamInitSetAcxRtStreamSupportsNotifications` | `acxstreams/nf-acxstreams-acxstreaminitsetacxrtstreamsupportsnotifications` |
| `AcxRtStreamCreate` | `acxstreams/nf-acxstreams-acxrtstreamcreate` |
| `AcxRtStreamNotifyPacketComplete` (≤ DISPATCH_LEVEL) | `acxstreams/nf-acxstreams-acxrtstreamnotifypacketcomplete` |
| `EVT_ACX_STREAM_PREPARE_HARDWARE` / `RELEASE_HARDWARE` | `acxstreams/nc-acxstreams-evt_acx_stream_release_hardware` |
| `EVT_ACX_STREAM_RUN` / `PAUSE`, state table | `acxstreams/nc-acxstreams-evt_acx_stream_run` |
| `EVT_ACX_STREAM_ALLOCATE_RTPACKETS` | `acxstreams/nc-acxstreams-evt_acx_stream_allocate_rtpackets` |
| `EVT_ACX_STREAM_FREE_RTPACKETS` | `acxstreams/nc-acxstreams-evt_acx_stream_free_rtpackets` |
| `ACX_RTPACKET` (MDL buffers only, page aligned) | `acxstreams/ns-acxstreams-acx_rtpacket` |
| `ACX_RTPACKET_INIT` | `acxstreams/nf-acxstreams-acx_rtpacket_init` |
| `EVT_ACX_STREAM_GET_HW_LATENCY` | `acxstreams/nc-acxstreams-evt_acx_stream_get_hw_latency` |
| `EVT_ACX_STREAM_SET_RENDER_PACKET` (status codes, EOS flag 0x200) | `acxstreams/nc-acxstreams-evt_acx_stream_set_render_packet` |
| `EVT_ACX_STREAM_GET_CURRENT_PACKET` | `acxstreams/nc-acxstreams-evt_acx_stream_get_current_packet` |
| `EVT_ACX_STREAM_GET_CAPTURE_PACKET` (resets on release hardware) | `acxstreams/nc-acxstreams-evt_acx_stream_get_capture_packet` |
| `EVT_ACX_STREAM_GET_PRESENTATION_POSITION` | `acxstreams/nc-acxstreams-evt_acx_stream_get_presentation_position` |

### WDF, kernel, KS

| Used | Page |
|---|---|
| `WDF_TIMER_CONFIG` (`UseHighResolutionTimer`, `TolerableDelay` = 0, negative due time) | `ddi/wdftimer/ns-wdftimer-_wdf_timer_config` |
| `WdfTimerCreate` (parent chain to a device) | `ddi/wdftimer/nf-wdftimer-wdftimercreate` |
| `WdfTimerStop` (Wait = TRUE at PASSIVE_LEVEL, not from the callback) | `ddi/wdftimer/nf-wdftimer-wdftimerstop` |
| `ExAllocatePool2` (`POOL_FLAG_NON_PAGED`, zeroed, page aligned ≥ a page) | `ddi/wdm/nf-wdm-exallocatepool2` |
| `KSDATAFORMAT` | `ddi/ks/ns-ks-ksdataformat` |
| `KSDATAFORMAT_WAVEFORMATEXTENSIBLE` | `ddi/ksmedia/ns-ksmedia-ksdataformat_waveformatextensible` |
| INF: `KmdfService`, `KmdfLibraryVersion = $KMDFVERSION$` | `wdf/specifying-wdf-directives-in-inf-files` |
| INF: `Include`/`Needs` ks.inf, wdmaudio.inf | `audio/installing-a-port-class-audio-adapter`, `audio/installing-core-system-components-for-an-audio-adapter` |
| INF: `AddInterface`, `FriendlyName`, `CLSID`, KSCATEGORY GUIDs | `audio/installing-device-interfaces-for-an-audio-adapter` |
| INF: `AddService` | `audio/installing-an-audio-adapter-service-in-windows` |
| `KSCATEGORY_REALTIME` GUID | `install/kscategory-realtime` |
| HVCI requirements, Verifier flag `0x02000000` | `driversecurity/implement-hvci-compatible-code` |
| Floating point in x64 drivers (SSE, used by the Rust core; `_fltused` defined in `card.c`) | `kernel/floating-point-support-for-64-bit-drivers` |
| High-resolution timers | `kernel/high-resolution-timers` |
| Test signing (`bcdedit /set testsigning on`) | `install/the-testsigning-boot-configuration-option` |
| `Set-VMFirmware -EnableSecureBoot Off` | `https://learn.microsoft.com/en-us/powershell/module/hyper-v/set-vmfirmware` |

### Stage 2: control device, shared region, gate (read 2026-12-17)

| Used | Page |
|---|---|
| Control device next to a PnP device, created at device add, deleted after the PnP device's cleanup | `wdf/using-control-device-objects` |
| `WdfControlDeviceInitAllocate` SDDL: full SID strings accepted (service SID) | `kernel/sddl-for-device-objects` |
| `WdfRequestMarkCancelableEx` (never calls the cancel routine itself; `STATUS_CANCELLED` when already cancelled) | `ddi/wdfrequest/nf-wdfrequest-wdfrequestmarkcancelableex` |
| `WdfRequestUnmarkCancelable` (`STATUS_CANCELLED`: the cancel routine owns the request) | `ddi/wdfrequest/nf-wdfrequest-wdfrequestunmarkcancelable` |
| `MmGetSystemAddressForMdlSafe` with `MdlMappingNoExecute` | `ddi/wdm/nf-wdm-mmgetsystemaddressformdlsafe` |
| `KSRTAUDIO_HWLATENCY` (`FifoSize`, `ChipsetDelay`, `CodecDelay`) | `ddi/ksmedia/ns-ksmedia-ksrtaudio_hwlatency` |
| DPC duration guideline ("no more than 100 microseconds") | `kernel/guidelines-for-writing-dpc-routines` |
| Channel masks: `KSAUDIO_SPEAKER_STEREO`, `_QUAD`, `_5POINT1`, `_7POINT1_SURROUND` (0x63F, side speakers) | `audio/channel-mask`, `audio/exposing-multichannel-nodes` |
| `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` ("not correlated with the previous packet's device position") | `win32/api/audioclient/ne-audioclient-_audclnt_bufferflags` |
| `FILE_FLAG_WRITE_THROUGH` flushes data and NTFS metadata without delay | `win32/api/fileapi/nf-fileapi-createfilew` ("Caching Behavior") |

Used as in the WDK headers without a page opened in this pass:
`WdfDriverOpenParametersRegistryKey`, `WdfRegistryQueryULong`,
`WdfRegistryClose`, `WdfControlFinishInitializing`,
`WdfDeviceInitAssignName`, `WdfDeviceCreateSymbolicLink`,
`WdfDeviceInitSetFileObjectConfig` (`EvtFileCleanup`),
`WdfIoQueueCreate`, `WdfRequestRetrieveInputBuffer`,
`WdfRequestRetrieveOutputBuffer`, `WdfRequestRetrieveOutputWdmMdl`,
`WdfRequestGetFileObject`, `WdfRequestWdmGetIrp`,
`IoGetRequestorProcessId` (declared by hand: it is in `ntifs.h`),
`RtlUnicodeStringPrintf`, `InterlockedIncrement`, `C_ASSERT`. The test
tools' WASAPI calls (`IAudioClient::Initialize` shared and exclusive,
`IsFormatSupported`, `IAudioCaptureClient::GetBuffer`, `IAudioClock`) are
used as documented in the Windows SDK's `audioclient.h`.

Used as in the WDK headers without a page opened in this pass:
`WdfDriverCreate`, `WDF_DRIVER_CONFIG_INIT`, `WdfDeviceCreate`,
`WdfDeviceInitSetPnpPowerEventCallbacks`, `WDF_PNPPOWER_EVENT_CALLBACKS_INIT`,
`EVT_WDF_DEVICE_PREPARE_HARDWARE`, `EVT_WDF_DEVICE_RELEASE_HARDWARE`,
`WDF_OBJECT_ATTRIBUTES_INIT(_CONTEXT_TYPE)`, `WDF_DECLARE_CONTEXT_TYPE_WITH_NAME`,
`WdfObjectDelete`, `WDF_TIMER_CONFIG_INIT_PERIODIC`, `WdfTimerStart`,
`WdfTimerGetParentObject`, `WDF_REL_TIMEOUT_IN_MS`,
`WDF_MEMORY_DESCRIPTOR_INIT_MDL`, `KeQueryPerformanceCounter`,
`KeInitializeSpinLock`, `KeAcquireSpinLock`/`KeReleaseSpinLock`,
`KeAcquireSpinLockAtDpcLevel`/`KeReleaseSpinLockFromDpcLevel`,
`IoAllocateMdl`, `MmBuildMdlForNonPagedPool`, `IoFreeMdl`,
`ExFreePoolWithTag`, `ROUND_TO_PAGES`, `BYTE_OFFSET`, `RtlZeroMemory`,
`IsEqualGUID`, `DECLARE_CONST_UNICODE_STRING`. These are long-standing
WDF/WDM calls; check them first only if the compiler complains.

No code was taken from Windows-driver-samples or any other sample.
