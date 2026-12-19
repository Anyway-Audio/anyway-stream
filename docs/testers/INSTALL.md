<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Installing the test builds

Written 2026-12-18 for outside testers. Not yet followed from start to end
by anyone on a clean machine. A step marked "(not yet checked on a clean
machine)" comes from the repository's own notes but has not been run that
way; tell us what happened when you run it.

This page covers four things you can install and try:

1. the `anyway` command (Linux, macOS; Windows from source);
2. the sound card for macOS (a Core Audio plug-in);
3. the sound card for Linux (a PipeWire card, built into the command);
4. the sound card for Windows (a kernel driver, test-signed only).

Then it says what to send back, and where.

## 1. Who this is for

You have a computer, a wired network, and ideally an AES67 device, and you
are willing to try software that is not finished. A report that something
worked is as useful as one that it did not.

The library and the `anyway` command are in beta. **The sound cards are
beta at best: expect problems.** The Windows card is a kernel driver that is
test-signed only, so it needs changes to Windows' security settings. Use a
spare machine or a virtual machine for it (section 5).

Anyway Stream is for a trusted local network only, as AES67 is. Do not run
it on a public or untrusted network ([README](../../README.md), "Trust and
the network").

### What has worked

Each of these was run on one machine, on the maintainer's bench:

- Linux: one x86-64 laptop with a USB network adapter, Fedora 44 and 45,
  kernel 7.3, PipeWire 1.6. A Raspberry Pi 5 (Debian 13) has received
  streams (receive only).
- macOS: one Apple silicon Mac, macOS 27.2.1 and 27.3.
- Against hardware: one device from one maker, in AES67 mode. Following
  its PTP clock, finding its stream, receiving it with nothing lost
  (eight hours on Linux), and the device playing a stream sent from Linux.
- The Mac card: a stream sent from the card's outputs and received back
  onto its inputs came back bit for bit, for ten minutes and for an hour.
- The Linux card: `anyway send --card` and `anyway receive --card` on that
  one laptop, timed by a real PTP clock, with nothing lost or resampled.
- The Windows card: loaded in a test-signed Hyper-V virtual machine with
  memory integrity and Driver Verifier on: playback and capture for 10
  minutes each, 20 disable and enable cycles, and a sample-exact round
  trip through a test owner.

### What is known not to work, or has never been tried

From the [README](../../README.md), the [CHANGELOG](../../CHANGELOG.md),
[docs/linux-sound-card.md](../linux-sound-card.md),
[macos-driver/docs/sound-card.md](../../macos-driver/docs/sound-card.md)
and [windows-driver/README.md](../../windows-driver/README.md):

- Never tried: Intel Macs, Linux distributions other than Fedora (and
  Debian on the Pi), RAVENNA devices, any other maker's AES67 gear,
  PTP-aware switches, and versions older than those above.
- Windows is planned, not yet supported. On a real network the command
  has run on Windows only on the maintainer's bench, as the Windows card's
  host, sending and receiving.
- Encrypted (SRTP) streams cannot be played: `discover` marks them `!` and
  `receive` refuses them.
- Sending, and following PTP, need a wired link. On Wi-Fi a stream can only
  be received, timed from its own packets (`--stream-clock`).
- Receiving one stream on two networks (ST 2022-7) is not in the command.
- Machine sleep and an unplugged network adapter are handled in the code,
  but tested by simulation only.

The Mac card:

- 48 kHz only. A received stream at another rate is silent, and says so.
- For single-user Macs only. Its shared memory is open to every local user
  account: any of them can hear what is played to it, write its inputs and
  take it over.
- On the Wi-Fi network tried, the PTP lock was too noisy for the card to
  follow, and its sends stayed silent.
- A stream timed by its own packets goes silent when PTP takes the card.
- `uninstall.sh` leaves the card's shared memory object until the Mac
  restarts.
- Tried with the maintainers' test programs only; GarageBand has only
  shown the card's inputs.

The Linux card:

- A first version, tried on one machine. It needs the `pipewire` build
  feature and PipeWire 0.3.50 or later.
- `receive --card` cannot be used with `--play` or `--device`.
- At 44.1 kHz in a 48 kHz PipeWire graph, the cards lose or add a cycle of
  audio every few seconds (counted on the status line). See "Rates other
  than 48 kHz" in [docs/linux-sound-card.md](../linux-sound-card.md).
- More than one card at once, and more than two channels, are untried.

The Windows card:

- Test-signed only. It is not signed by Microsoft; that is planned.
- A stream sent from the Windows card is stamped late: the stamp lags by
  about 12 ms (576 frames at 48 kHz). **Receivers of that stream need a
  link offset of at least 25 ms** (`--link-offset-ms 25` on an `anyway`
  receiver, or the same setting on the receiving device). At the default of
  10 ms every packet arrives too late, and the stream connects but stays
  silent.
- `anyway card --receive` on Windows drops short runs of input on a
  physical network interface, with or without PTP. Each run comes after a
  stall of the card's thread: the status line shows "fell behind" and a
  "pass gap" over 5 ms. The cause is still being found.
- x64 only. Windows 10 version 2004 (build 19041) or later; tried on
  Windows 11 only.

## 2. The `anyway` command

You need Rust 1.88 or later (the workspace's `rust-version`) from
[rustup](https://rustup.rs), and:

- Fedora: `sudo dnf install gcc alsa-lib-devel git`
- Debian, Ubuntu, Raspberry Pi OS: `sudo apt install build-essential libasound2-dev git`
  (from [docs/first-hour.md](../first-hour.md); not tried by the maintainer)
- macOS: Xcode's command line tools: `xcode-select --install`
- Windows: Rust with the MSVC toolchain, as CI uses (not yet checked on a
  clean machine)

### From crates.io (the last release)

The crate is `anyway-cli`; the program it installs is `anyway`. While the
project is in pre-release, name the version, or `cargo install` skips it.
Find the newest with `cargo search anyway-cli` (0.1.0-beta.3 when this page
was written):

    cargo install anyway-cli@0.1.0-beta.3

The program is `~/.cargo/bin/anyway`. Check it: `anyway --version`.

### From source (today's builds)

Use this for the sound cards, and for anything newer than the last release:

    git clone https://github.com/Anyway-Audio/anyway-stream
    cd anyway-stream
    cargo build --release -p anyway-cli

The program is `target/release/anyway` (`target\release\anyway.exe` on
Windows). Note the commit for your report: `git rev-parse --short HEAD`.

If your checkout has no `windows-driver/` folder, check out the branch
`windows-card-host`, which holds the Windows card and the command's
Windows support for it:

    git checkout windows-card-host

**Build the command and a sound card from the same checkout.** The card and
the command share a memory layout with a version number. A command built
for another layout says so and does not use the card.

### Linux only: permission and the firewall

PTP uses UDP ports 319 and 320, which Linux keeps for root, and `send` wants
real-time scheduling. Give the program both, in one line:

    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway

(or `~/.cargo/bin/anyway` if you installed from crates.io). **Run it again
after every build or install**: a new binary does not keep it.

If the machine has a firewall (Fedora does), allow PTP and IGMP:

    sudo firewall-cmd --add-port=319-320/udp
    sudo firewall-cmd --add-protocol=igmp

Without IGMP the stream stops after about a minute. A stricter zone needs
more ports: see "Nothing is found" in
[TROUBLESHOOTING.md](../TROUBLESHOOTING.md#nothing-is-found). These rules
last until the firewall reloads or the machine restarts.

macOS needs neither step for the command.

### A first run

    anyway interfaces
    anyway ptp --interface ADDRESS --no-serve --seconds 120
    anyway discover --interface ADDRESS

`ADDRESS` is your wired interface's address from `anyway interfaces`.
`--no-serve` keeps the command from offering PTP time to your network.
[docs/first-hour.md](../first-hour.md) goes on from here, and
[docs/HELP-WANTED.md](../HELP-WANTED.md) lists the checks we most want.

## 3. The macOS card

The card is a Core Audio plug-in, "Anyway Card", 2 in and 2 out at 48 kHz
by default. Every program sees it. `anyway card` puts streams on it.

**Signing.** `build.sh` signs the plug-in ad hoc (`codesign --sign -`) on
your own Mac. It is **not Developer ID signed and not notarized** today.
Signed and notarized builds are planned. There is no download: you build it
yourself. How macOS treats an ad-hoc signed plug-in built on another Mac
than the bench is not yet checked on a clean machine; tell us what you saw.

**Read the scripts before you run them as root.** `install.sh` runs from a
folder you can write, and root runs whatever is there. Run it only from a
checkout you trust, on a Mac whose user accounts you trust.

### Install

From the top of the checkout (section 2), with the command built from the
same checkout:

1. Build the plug-in. This runs `cargo build` in `macos-driver/`, puts the
   bundle in `macos-driver/build/Anyway.driver`, refuses a build that
   carries test hooks, signs it ad hoc and prints its SHA-256:

       macos-driver/build.sh

2. Stop `anyway card` and quit programs using the card, if any.
3. Install it. Give the full path:

       sudo "$PWD/macos-driver/install.sh"

   What it does, in order:
   - Checks the bundle before it touches anything: no symbolic links,
     `codesign --verify` passes, no test hooks, and nobody else can write
     the checkout. Any failure stops it with nothing changed.
   - Says what it will do, and waits 10 seconds. Ctrl-C then stops it with
     nothing changed.
   - Copies the bundle to a root-owned staging folder, checks that copy
     again, and saves the driver it replaces (if any, and if different) as
     `/Library/Audio/Plug-Ins/Anyway.driver.previous`.
   - Puts the new driver in `/Library/Audio/Plug-Ins/HAL/Anyway.driver`,
     removes an older `Paradiso.driver` if there is one, and restarts Core
     Audio. **All sound on the Mac stops for a moment.**
   - Prints the command that puts the saved driver back, if one was saved:
     `sudo /bin/sh /Library/Audio/Plug-Ins/Anyway.driver.put-back.sh`.

   If it fails part-way, it leaves either the old driver or the new one in
   place, and says which, with the command to run.
4. Check it: "Anyway Card" is listed in System Settings > Sound, and in
   `system_profiler SPAudioDataType`. Exactly one helper process should
   run, with a new start time:

       ps -axo pid,lstart,command | grep '[C]ore Audio Driver (Anyway.driver)'

### Use

    target/release/anyway --interface ADDRESS card --send "My Mac@1-2"
    target/release/anyway --interface ADDRESS card --receive "NAME@1-2"

Every flag is in [docs/COMMAND.md](../COMMAND.md), "`anyway card`". The
card's own notes: [macos-driver/docs/sound-card.md](../../macos-driver/docs/sound-card.md).

**Run the card's shared-input test from Terminal.app at the Mac's own
console, not over ssh.** That is any test where a program records from the
card's inputs. Recording from a sound card's inputs needs macOS's
Microphone privacy permission (System Settings > Privacy & Security >
Microphone), which is given to the app you run the test from, such as
Terminal. A program started over ssh gets silence from the inputs instead;
we saw this on our own bench. Over ssh the recording is silent, and the
test looks failed when the card is not.

### Uninstall

    sudo "$PWD/macos-driver/uninstall.sh"

It removes `/Library/Audio/Plug-Ins/HAL/Anyway.driver` (and an older
`Paradiso.driver`, and any half-made copies an install left), then restarts
Core Audio. It needs no build. It leaves the saved copy
`/Library/Audio/Plug-Ins/Anyway.driver.previous` and its put-back file in
place, and prints the command that removes them:

    sudo /bin/rm -rf /Library/Audio/Plug-Ins/Anyway.driver.previous /Library/Audio/Plug-Ins/Anyway.driver.put-back.sh

The card's shared memory object stays until the Mac restarts. After an
uninstall, the `ps` line above should print nothing. If `killall
coreaudiod` left the old helper running (the same pid and start time), run
`sudo killall -9 coreaudiod`.

## 4. The Linux card (PipeWire)

The command makes the card itself while it runs. Nothing is installed in
the system. From [docs/linux-sound-card.md](../linux-sound-card.md):

1. Install PipeWire's development files and libclang (Fedora names; the
   `clang-devel` package itself has not been tried by the maintainer):

       sudo dnf install pipewire-devel clang-devel

   PipeWire 0.3.50 or later is needed; the build stops with a plain message
   on an older one. Ubuntu 22.04's 0.3.48 is reported to be too old.
2. Build the command with the `pipewire` feature, from the checkout:

       cargo build --release -p anyway-cli --features pipewire

   or from crates.io:

       cargo install anyway-cli@0.1.0-beta.3 --features pipewire

3. Run `setcap` again on the new binary (section 2).
4. A card programs play to, sent as a stream:

       target/release/anyway send --card --interface ADDRESS

   A card named "Anyway" appears as an output in every program.
   `--card "Studio"` names it.
5. A card programs record a stream from:

       target/release/anyway receive "NAME" --card --interface ADDRESS

   It appears as an input called "Anyway in".

Stop the command with Ctrl-C. Whether the card then leaves PipeWire's list
at once is not yet checked on a clean machine.

## 5. The Windows card (test-signed)

A kernel-mode ACX driver that shows Windows a sound card, "Anyway Card":
one output and one input, 48 kHz. `anyway card`, run from an elevated
prompt, owns it and puts streams on it. The code and scripts are in
`windows-driver/` (if your checkout has no `windows-driver/` folder,
check out the branch `windows-card-host`). Every step below is
from [windows-driver/README.md](../../windows-driver/README.md) or from
Microsoft's own pages, cited in each step.

**It is test-signed only.** Windows loads a test-signed driver only with
test signing turned on, which weakens the machine's protection against
unsigned kernel code. **Use a spare machine, or a Hyper-V virtual machine
(Generation 2) with Secure Boot off.** The maintainer's tests ran in such a
VM. Microsoft signing is planned; until then this is the only way.
Hyper-V needs Windows 10 or 11 Pro or Enterprise: it cannot be installed on
Windows 10 Home or Windows 11 Home
([Install Hyper-V](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/get-started/install-hyper-v)).

**The risks, plainly:**

- The card is a kernel driver, and it is beta. A fault in a kernel driver
  can stop the whole machine with a blue screen, and anything not saved is
  lost. Save your work, and close other programs, before you install or
  use it.
- To install it you trust your own test certificate in the machine's
  Trusted Root and Trusted Publishers stores. While test signing is on,
  anything signed with that certificate's key can load as a driver on that
  machine. Keep the key on the build machine only, share it with no one,
  and remove the certificate from both machines when you are done ("Undo
  the security changes", step 4).
- While Test Mode is on, some games' anti-cheat software may refuse to run
  (reported by users; not from Microsoft's documentation).

There is no download: you build and sign the driver yourself. That needs
the Enterprise WDK (EWDK) ISO from Microsoft, whose licence you accept.

### Turn on test signing

From Microsoft's
[Loading Test Signed Code](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option):

On a physical machine, **first read about BitLocker**. Microsoft lists
"Changes to the boot manager" and firmware changes among the events that
make a BitLocker-protected machine ask for its recovery key at the next
start
([BitLocker recovery overview](https://learn.microsoft.com/en-us/windows/security/operating-system-security/data-protection/bitlocker/recovery-overview)).
Before you change any boot setting or Secure Boot:

1. Check whether BitLocker is on, and save your recovery key somewhere
   that is not this machine (printed, on another device, or in your
   Microsoft account). In an elevated Command Prompt
   ([BitLocker operations guide](https://learn.microsoft.com/en-us/windows/security/operating-system-security/data-protection/bitlocker/operations-guide)):

       manage-bde -status
       manage-bde -protectors -get C:

   The "Numerical Password" listed is the recovery password. Microsoft
   also says planned changes can be made without a recovery prompt by
   suspending BitLocker first (same page, "Suspend and resume"); it
   resumes by itself at the next restart.
2. Back up the boot store, so the boot settings can be put back exactly
   ([BCDEdit Command-Line Options](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/bcdedit-command-line-options)):

       bcdedit /export C:\bcd-backup

   `bcdedit /import C:\bcd-backup` restores it; it deletes the entries in
   the store first.

Then:

1. **Secure Boot must be off.** If `bcdedit` says "The value is protected by
   Secure Boot policy and cannot be modified or deleted", restart into the
   firmware settings and turn Secure Boot off. Microsoft adds: "BitLocker
   may also affect your ability to modify this setting." For a Hyper-V VM,
   on the host, with the VM off (elevated PowerShell;
   [Set-VMFirmware](https://learn.microsoft.com/en-us/powershell/module/hyper-v/set-vmfirmware)):

       Set-VMFirmware -VMName <vm> -EnableSecureBoot Off

2. In an elevated Command Prompt on the test machine:

       bcdedit /set testsigning on

3. Restart. "Test Mode" then shows in the lower right corner of the
   desktop. That is expected.

**Memory integrity** (Windows Security > Device security > Core isolation
details > Memory integrity) can stay on in a Hyper-V VM: the driver was
built for it and ran with it on in the maintainer's VM. That was checked in
a VM only. On a physical machine with Secure Boot off, whether memory
integrity runs at all is not checked (the driver README marks it
unverified). With memory integrity on, a driver
must be test-signed; an unsigned one is not supported (Microsoft, same
page). Microsoft says some drivers are incompatible with memory integrity
and may be blocked
([Enable memory integrity](https://learn.microsoft.com/en-us/windows/security/hardware-security/enable-virtualization-based-protection-of-code-integrity)).
If the card does not load, look in Event Viewer under
`Applications and Service Logs\Microsoft\Windows\CodeIntegrity\Operational`
for event 3087
([Memory integrity enablement](https://learn.microsoft.com/en-us/windows-hardware/design/device-experiences/oem-hvci-enablement)),
and send us what it says. That would be a bug in the driver.

### Build and sign (on the build machine)

From [windows-driver/README.md](../../windows-driver/README.md), "Build" and
"Test signing and install". You need stable Rust with the
`x86_64-pc-windows-msvc` target, and the EWDK ISO mounted.

1. Open the EWDK build prompt: run `LaunchBuildEnv.cmd` from the ISO's root.
2. In it, from the checkout:

       windows-driver\build.cmd

   The package (`AnywayCard.sys`, `AnywayCard.inf`, an unsigned
   `AnywayCard.cat`) is left in `windows-driver\build\Release\package`.
3. Make a test certificate, once (elevated PowerShell):

       $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=Anyway Test" `
           -CertStoreLocation Cert:\LocalMachine\My -KeyAlgorithm RSA -KeyLength 3072 `
           -NotAfter (Get-Date).AddYears(2)
       Export-Certificate -Cert $cert -FilePath AnywayTest.cer

4. Sign the driver, make the catalog again over the signed driver, sign the
   catalog (in the EWDK prompt):

       cd windows-driver\build\Release\package
       signtool sign /v /fd sha256 /sm /s My /n "Anyway Test" AnywayCard.sys
       "%WDKBinRoot%x86\inf2cat.exe" /driver:. /os:10_X64
       signtool sign /v /fd sha256 /sm /s My /n "Anyway Test" AnywayCard.cat

5. Build the command for Windows from the same checkout:
   `cargo build --release -p anyway-cli` (section 2).

### Install (on the test machine)

1. Copy `AnywayTest.cer`, the package folder, and `devcon.exe` (from
   `%WDKToolRoot%x64\devcon.exe` on the EWDK) to the test machine.
2. Trust the certificate (elevated PowerShell):

       Import-Certificate -FilePath AnywayTest.cer -CertStoreLocation Cert:\LocalMachine\Root
       Import-Certificate -FilePath AnywayTest.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher

   If the second line fails with "Access is denied", the machine has no
   TrustedPublisher store yet; this makes it and adds the certificate:

       $st = [System.Security.Cryptography.X509Certificates.X509Store]::new('TrustedPublisher','LocalMachine')
       $st.Open('ReadWrite'); $st.Add([System.Security.Cryptography.X509Certificates.X509Certificate2]::new('AnywayTest.cer')); $st.Close()

3. Install the device and its driver (elevated, in the package folder).
   `pnputil /add-driver` alone is not enough: the device must be made too.

       devcon install AnywayCard.inf Root\AnywayCard

4. Check: Device Manager shows "Anyway Card" under "Sound, video and game
   controllers", and Settings > System > Sound lists an Anyway output and
   input.

### Use

From an elevated prompt (only SYSTEM and Administrators may open the card):

    anyway --interface ADDRESS card --send "My PC@1-2"
    anyway --interface ADDRESS card --receive "NAME@1-2"

Remember the known issues in section 1: receivers of a stream from this
card need a link offset of at least 25 ms, and `--receive` can drop short
runs of input after a stall. Copy the status lines that say "fell behind"
or show a "pass gap" into your report.

A program that records from the card in a session that is not a logged-on
desktop (PowerShell Direct, WinRM, a service) got only silence in the
maintainer's tests. Run recording programs from the desktop.

The Windows firewall rules the command needs are not yet checked on a clean
machine.

### Uninstall the driver

From [windows-driver/README.md](../../windows-driver/README.md), section 7.
Stop `anyway card` and any program using the card first. Elevated:

    devcon remove Root\AnywayCard
    pnputil /enum-drivers
    pnputil /delete-driver oem<NN>.inf /uninstall

`pnputil /enum-drivers` lists the driver packages; find the one whose
original name is `AnywayCard.inf` and use its `oem<NN>.inf` name.

### Undo the security changes

Do these on the test machine once you are done with the card. On a
physical machine, have the BitLocker recovery key at hand again first:
these are boot and firmware changes too.

1. Turn test signing off, then restart; the "Test Mode" watermark goes
   ([Loading Test Signed Code](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option)):

       bcdedit /set testsigning off

2. Turn Secure Boot back on: in the firmware settings on a physical
   machine, or on the Hyper-V host with the VM off:

       Set-VMFirmware -VMName <vm> -EnableSecureBoot On

3. If you turned memory integrity off, turn it back on in Windows Security >
   Device security > Core isolation details > Memory integrity, and restart.
4. Remove the test certificate. On the test machine (elevated PowerShell),
   from both stores it was imported into:

       Get-ChildItem Cert:\LocalMachine\Root, Cert:\LocalMachine\TrustedPublisher |
           Where-Object Subject -eq 'CN=Anyway Test' | Remove-Item

   On the build machine, the certificate and its private key (elevated
   PowerShell; `-DeleteKey` deletes the key with it):

       Get-ChildItem Cert:\LocalMachine\My |
           Where-Object Subject -eq 'CN=Anyway Test' | Remove-Item -DeleteKey

   Then check that nothing is left:

       Get-ChildItem Cert:\LocalMachine\Root, Cert:\LocalMachine\TrustedPublisher, Cert:\LocalMachine\My |
           Where-Object Subject -eq 'CN=Anyway Test'

   (`Remove-Item` and `-DeleteKey` on the `Cert:` drive:
   [about_Certificate_Provider](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.security/about/about_certificate_provider).
   Not yet checked on a clean machine.) Delete `AnywayTest.cer` too.
5. If you exported the boot store, keep the file until the machine starts
   normally, then delete it.

## 6. How to report

Open an issue at
<https://github.com/Anyway-Audio/anyway-stream/issues/new/choose>. Use the
**Bug report** form when something does not work as the docs say, and the
**Hardware report** form for any run against gear or a setup we have not
tried, whether it worked or not. Security problems go privately, never in an
issue: see [SECURITY.md](../../SECURITY.md).

Send:

1. The version: `anyway --version`, and the commit if you built from source
   (`git rev-parse --short HEAD`), and which branch.
2. The system: the operating system and its version; on Linux the
   distribution, `uname -r` and the PipeWire version (`pipewire --version`);
   the machine (Apple silicon or Intel, x86-64 or ARM); the network adapter;
   wired or Wi-Fi. For a VM, say so and name the host.
3. The gear: each device's maker, model, firmware and AES67 mode, which one
   is the PTP grandmaster, and the switch.
4. The exact command line, and its output: the first lines, any `warning:`
   or `error:` line, the last status lines, and the closing lines (`Done:`,
   then `Counted:` or `Played:`). For `anyway card`, a few status lines from
   before and after anything went wrong.
5. For a sound card, also:
   - macOS: what `install.sh` and `uninstall.sh` printed, and the `ps` line
     from section 3.
   - Windows: what `devcon` and `pnputil` printed; whether "Test Mode"
     showed; the output of this (elevated PowerShell):

         Get-CimInstance -ClassName Win32_DeviceGuard -Namespace root\Microsoft\Windows\DeviceGuard |
             Select-Object VirtualizationBasedSecurityStatus, SecurityServicesRunning

     and any CodeIntegrity event about `AnywayCard.sys`.
   - Linux: whether the card showed in your desktop's sound settings.
6. What you expected, and what happened: audio clean or not, by ear or
   recorded.

**Before you paste:** the output holds network addresses, multicast groups,
host, stream and device names, and PTP clock identities. Replace what you do
not want public, the same way each time: addresses with `192.0.2.x`, clock
identities with `xx-xx-xx-FF-FE-xx-xx-xx`, names with `Device A`. Say that
you did ([docs/HELP-WANTED.md](../HELP-WANTED.md), "What not to paste").
