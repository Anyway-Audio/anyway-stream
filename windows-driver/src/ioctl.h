// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// The control device's I/O controls, ABI version 1 (design note §1.3).
//
// User mode opens \\.\ParadisoCard (Administrators, SYSTEM and the engine
// service's SID only) and sends:
//
//   QUERY   in: nothing              out: PARADISO_CARD_INFO, exactly
//   ATTACH  in: PARADISO_ATTACH_IN   out: the region, exactly PK_REGION_BYTES,
//                                         page aligned (METHOD_OUT_DIRECT);
//           kept pending while attached: it completes with STATUS_CANCELLED
//           (cancelled, handle closed, process exit), STATUS_SUCCESS
//           (DETACH) or STATUS_DEVICE_REMOVED (the device stopped or is
//           restarting: attach again). Another pending ATTACH fails it
//           at once with STATUS_DEVICE_BUSY. BUSY is also returned for a
//           short time after an attachment ends, until the driver has
//           completed that ATTACH request: an owner that detached (or a
//           new owner after the old one died) should wait for its own
//           ATTACH to complete, or retry, before taking BUSY to mean that
//           another owner holds the card.
//   DETACH  in: nothing              out: nothing; ends this handle's ATTACH.
//
// ATTACH succeeded when, and only when, all of these hold: DeviceIoControl
// returned ERROR_IO_PENDING; the region's mark appears (the driver stores
// it last, only after it has kept the request, so a refused ATTACH never
// shows one; until then the region reads as "not a card"); and a QUERY
// then names this attach (Instance equal to the region's instance,
// OwnerPid equal to the caller's process). If the request completes first,
// whatever its status, ATTACH was refused.
//
// The ATTACH request is the claim: send it from a thread that lives as
// long as the attachment (Windows cancels a thread's pending I/O when the
// thread exits, which ends the attachment) and do not duplicate the
// handle into another process: an attachment made through a handle that
// another process still holds open outlives its owner's exit until that
// handle closes (memory-safe: the pages stay locked; QUERY then names a
// dead owner).
//
// Every length must be exactly the size given (not merely enough), no
// structure carries a pointer, and reserved fields and flags must be zero.
// The Rust mirror is tools/paradiso-card-win/src/abi.rs; a Linux test there
// parses this file and checks the numbers.
//
// Include after ntddk.h (or windows.h + winioctl.h in user mode).

#ifndef PARADISO_IOCTL_H
#define PARADISO_IOCTL_H

#define PARADISO_ABI 1

// Device type in the vendor range (Learn, "Defining I/O Control Codes":
// values below 0x8000 are Microsoft's; function codes below 0x800 too).
#define PARADISO_DEVICE_TYPE 0x8A3D

// CTL_CODE(PARADISO_DEVICE_TYPE, function, method, access), written out
// so that the numbers are checkable without the Windows headers:
// (type << 16) | (access << 14) | (function << 2) | method.
// QUERY:  function 0x800, METHOD_BUFFERED (0),   FILE_READ_ACCESS (1)
// ATTACH: function 0x801, METHOD_OUT_DIRECT (2), FILE_READ_ACCESS | FILE_WRITE_ACCESS (3)
// DETACH: function 0x802, METHOD_BUFFERED (0),   FILE_READ_ACCESS | FILE_WRITE_ACCESS (3)
#define PARADISO_IOCTL_QUERY 0x8A3D6000
#define PARADISO_IOCTL_ATTACH 0x8A3DE006
#define PARADISO_IOCTL_DETACH 0x8A3DE008

// Bits of PARADISO_CARD_INFO.Formats: 1 << PK_FORMAT_*.
#define PARADISO_FORMATS_ALL 0x7

// Stream states in PARADISO_CARD_INFO.
#define PARADISO_STREAM_NONE 0    // no stream open
#define PARADISO_STREAM_STOPPED 1 // open, not running
#define PARADISO_STREAM_RUNNING 2

// PARADISO_CARD_INFO.Status bits.
#define PARADISO_STATUS_STARTED 0x1 // the device is started: ATTACH can succeed

#define PARADISO_CARD_INFO_BYTES 152
#define PARADISO_ATTACH_IN_BYTES 8

typedef struct _PARADISO_CARD_INFO {
    ULONG Abi;            // PARADISO_ABI
    ULONG LayoutVersion;  // PK_LAYOUT_VERSION
    ULONGLONG RegionBytes; // PK_REGION_BYTES
    ULONG Inputs;         // capture channels (the input ring's)
    ULONG Outputs;        // render channels (the output ring's)
    ULONG SampleRate;
    ULONG Formats;        // PARADISO_FORMATS_ALL
    ULONG RenderState;    // PARADISO_STREAM_*
    ULONG CaptureState;
    ULONG OwnerPid;       // 0: not attached
    ULONG Status;         // PARADISO_STATUS_*
    ULONGLONG QpcFrequency;
    ULONG InputLead;      // frames
    ULONG OutputLag;      // frames
    ULONGLONG Instance;   // of the current attach (0: none)
    ULONGLONG LateTicks;  // stream ticks more than one period late, since start
    ULONGLONG Ticks;      // stream ticks run, since start
    ULONGLONG MaxTickQpc; // longest stream tick on the copy thread (QPC ticks), since start
    ULONGLONG InputMissing; // of the current attach
    ULONGLONG Attaches;   // successful ATTACHes since start
    ULONGLONG CardFrame;  // the card's frame count at the time of the QUERY
    ULONGLONG MaxDpcQpc;  // longest stream timer callback, a DPC (QPC ticks), since start
    ULONGLONG SkippedFrames; // stream frames passed over uncopied (a tick capped), since start
    ULONGLONG DpcCalls;   // stream timer callbacks, since start
    ULONGLONG DpcSlow;    // of those, how many took more than 100 µs (Learn's DPC guideline)
} PARADISO_CARD_INFO;

typedef struct _PARADISO_ATTACH_IN {
    ULONG Abi;   // PARADISO_ABI
    ULONG Flags; // 0
} PARADISO_ATTACH_IN;

C_ASSERT(sizeof(PARADISO_CARD_INFO) == PARADISO_CARD_INFO_BYTES);
C_ASSERT(sizeof(PARADISO_ATTACH_IN) == PARADISO_ATTACH_IN_BYTES);

#endif // PARADISO_IOCTL_H
