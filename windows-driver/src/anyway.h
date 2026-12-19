// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 2: the data path.
//
// Shared declarations for the ACX (KMDF) driver: one render and one capture
// endpoint at 48 kHz, 2..256 channels each (from the registry), three
// formats; a control device through which one owner program attaches the
// shared region (ioctl.h); the card clock and the rings in the Rust core
// (layout.h, windows-driver/core). Render goes to the output ring and
// capture comes from the input ring; with no owner attached, render is
// discarded and capture is silence.
//
// Written from Microsoft Learn reference pages only (see ../README.md,
// "References"). The sources are kept valid as both C and C++: every
// conversion from a void pointer is explicit.

#ifndef ANYWAY_H
#define ANYWAY_H

#include <ntddk.h>
// ks.h and mmreg.h use CDECL (in DEFINE_GUIDEX), which only minwindef.h
// defines; windef.h brings it in and skips winnt.h because ntddk.h has
// defined NT_INCLUDED (both checked in the EWDK 10.0.28000 headers).
#include <windef.h>
#include <wdf.h>
#include <ks.h>
// mmreg.h before ksmedia.h: ksmedia.h defines KSDATAFORMAT_WAVEFORMATEXTENSIBLE
// and the IEEE float subtype only if _INC_MMREG is defined, and its PCM
// subtype uses WAVE_FORMAT_PCM from mmreg.h. NOBITMAP (mmreg.h's own switch)
// leaves out its bitmap-header types, which need wingdi.h.
#define NOBITMAP
#include <mmreg.h>
#include <ksmedia.h>
#include <acx.h> // needs ACX_VERSION_MAJOR / ACX_VERSION_MINOR defined (AnywayCard.vcxproj)

#include "layout.h"
#include "ioctl.h"

// Pool tag "Prds", as it reads in a pool dump.
#define ANYWAY_POOL_TAG 'sdrP'

#define ANYWAY_SAMPLE_RATE 48000u

// Channel counts when the registry gives none or a bad one.
#define ANYWAY_DEFAULT_CHANNELS 2u

// The input lead and output lag published in the region, in frames, when
// the registry gives none (each 0..PK_MAX_TIMING_FRAMES). With a 1 ms tick
// that can run late, the output lag must cover a tick plus its lateness.
#define ANYWAY_DEFAULT_INPUT_LEAD 144u
#define ANYWAY_DEFAULT_OUTPUT_LAG 144u

// The stream timer period, in milliseconds (a KMDF high-resolution timer).
#define ANYWAY_TICK_MS 1

// The FIFO the streams report (frames): see AnywayEvtStreamGetHwLatency.
#define ANYWAY_FIFO_FRAMES 960u

// A timer-driven (one-packet) stream's cyclic buffer, as a multiple of the
// packet size the stack asks for (see AnywayEvtStreamAllocateRtPackets).
#define ANYWAY_TIMER_BUFFER_FACTOR 2u

// The most stream frames one tick copies. After a late tick the copy
// thread copies only the newest ANYWAY_MAX_TICK_FRAMES of what is due
// and passes over the rest (render: not read; capture: zeros), counting
// them in SkippedFrames, so the work of one tick stays bounded (review
// I-1). 20 ms: more than the late ticks gate 2 saw on a loaded VM.
#define ANYWAY_MAX_TICK_FRAMES 960u

// The largest packet the driver allocates: 200 ms. The shared-mode engine
// asked for 2,560 frames (53 ms) in gate 2; exclusive-mode clients ask for
// their buffer. Bounds the stream buffer and so the work after a late tick.
#define ANYWAY_MAX_PACKET_MS 200u

// The copy thread's priority: real-time range (LOW_REALTIME_PRIORITY is
// 16). The stream timers (DPCs) only wake it; it runs every tick's copy at
// PASSIVE_LEVEL with no spin lock held (design note §6, Gate 2, "DPC
// time": "move the copy to a real-time system thread").
#define ANYWAY_WORKER_PRIORITY (LOW_REALTIME_PRIORITY + 10)

// The idle timer, which keeps the card clock stepped and its time
// published while no stream runs: about a quarter of the clock's 16,384-
// frame period (design note §2).
#define ANYWAY_IDLE_MS 80

// At most this many packet completions are reported from one timer tick
// (and never more than the stream's packet count, so no completion names a
// packet the ring has already overwritten). A later tick just moves on.
#define ANYWAY_MAX_NOTIFY_PER_TICK 2u

// The engine service whose SID may open the control device, besides SYSTEM
// and Administrators (owner ruling 2026-12-17). The SID is the service SID
// of the service name "Anyway" (S-1-5-80- and the SHA-1 of the upper-case
// name in UTF-16LE, as `sc showsid Anyway` prints it). Change both if
// stage 3 names the service differently.
#define ANYWAY_CONTROL_SDDL                                                                      \
    L"D:P(A;;GA;;;SY)(A;;GA;;;BA)"                                                                 \
    L"(A;;GA;;;S-1-5-80-1286688981-638656879-63642092-3060158377-2601846415)"

// The sample formats both endpoints offer, in the order they are added to
// the pin's format lists (the first is the default). The values are the
// Rust core's PK_FORMAT_*.
typedef enum _ANYWAY_FORMAT {
    AnywayFormatFloat32 = PK_FORMAT_FLOAT32,     // IEEE float, 32 bits
    AnywayFormatPcm24In32 = PK_FORMAT_PCM24_IN_32, // PCM, 24 valid bits in a 32-bit container
    AnywayFormatPcm16 = PK_FORMAT_PCM16,         // PCM, 16 bits
    AnywayFormatCount = 3
} ANYWAY_FORMAT;

// The card: one per driver (the device is root-enumerated, Root\AnywayCard;
// a second device fails to start). Global, so that the control device, the
// FDO and the streams share it without one object's context outliving
// another's. Fields marked [lock] are touched only under Lock, a spin lock
// taken at DISPATCH_LEVEL; a stream's own lock, when also held, is taken
// first. Fields marked [passive] are set at PASSIVE_LEVEL by device add,
// prepare and release only.
typedef struct _ANYWAY_CARD {
    KSPIN_LOCK Lock;

    WDFDEVICE Fdo;           // [passive] the PnP device, NULL when none
    WDFDEVICE Control;       // [passive] the control device, NULL when none
    WDFTIMER IdleTimer;      // [passive] child of Fdo
    ULONG Inputs;            // [passive] capture channels, read at prepare
    ULONG Outputs;           // [passive] render channels
    ULONG InputLead;         // [passive]
    ULONG OutputLag;         // [passive]
    LONGLONG QpcFrequency;   // [passive] fixed at boot

    BOOLEAN Started;         // [lock] between prepare and release hardware
    PK_CLOCK Clock;          // [lock] the card clock (Rust CardClock)
    PK_CARD_TIME Time;       // [lock] its latest zero timestamp

    ULONG StartSerial;       // [lock] counts starts: an ATTACH spanning a restart is refused

    // The attachment ([lock]). Slot (the Rust core's state machine,
    // slot.rs; changed only through pk_slot_*) says who holds the claim:
    // FREE, CLAIMING while an ATTACH that has claimed the card writes the
    // header (other ATTACHes are refused), ATTACHED exactly while
    // AttachRequest is set, DRAINING from a detach until the copy thread
    // has completed the request. It also holds the file object the claim
    // or attachment came through. That handle's cleanup sets the file's
    // Closed flag (ANYWAY_FILE_CONTEXT) and ends an attachment through
    // it; a claim or keep on a closed file is refused (review N-1, C-1).
    // View is used under Lock (publishing the card time); CopyView, a copy
    // made at attach, only by the copy thread, outside Lock. A detach
    // leaves ATTACHED under Lock and hands the request to the copy thread
    // (CompleteRequest), which completes it, unlocking the pages, only
    // between two copies; DRAINING lasts until then and refuses new
    // ATTACHes, so CopyView is never rewritten while a copy uses it.
    PK_SLOT Slot;
    PK_VIEW View;
    PK_VIEW CopyView;        // [thread] written by ATTACH only while CLAIMING
    WDFREQUEST AttachRequest;
    ULONG OwnerPid;
    ULONGLONG Instance;
    WDFREQUEST CompleteRequest; // [lock] detached, for the copy thread to complete
    NTSTATUS CompleteStatus;    // [lock]

    // The copy thread (PASSIVE_LEVEL, ANYWAY_WORKER_PRIORITY), running
    // between AnywayCardStart and AnywayCardStop. WorkEvent wakes it
    // (stream timers, detaches, stop).
    KEVENT WorkEvent;
    PKTHREAD Worker;         // [passive] referenced object, NULL when none
    BOOLEAN WorkerStop;      // [lock]
    // The running streams it ticks, [0] render and [1] capture ([lock]).
    // A stream is registered by Run and unregistered (waiting for its
    // TickRundown) before its timer is stopped for good or its packets
    // are freed.
    struct _ANYWAY_STREAM_CONTEXT *Streams[2];
    ACXSTREAM StreamHandles[2];

    ULONG RenderState;       // [lock] ANYWAY_STREAM_*
    ULONG CaptureState;      // [lock]
    ULONGLONG LateTicks;     // [lock] since start
    ULONGLONG Ticks;         // [lock] since start
    ULONGLONG MaxTickQpc;    // [lock] since start: the copy thread's longest stream tick
    ULONGLONG MaxDpcQpc;     // [lock] since start: the longest stream timer DPC
    ULONGLONG DpcCalls;      // [lock] since start
    ULONGLONG DpcSlow;       // [lock] since start: DPCs over 100 µs
    ULONGLONG SkippedFrames; // [lock] since start
    ULONGLONG InputMissing;  // [lock] of the current attach
    ULONGLONG Attaches;      // [lock] since start
} ANYWAY_CARD;

extern ANYWAY_CARD AnywayCard;

// Whether an owner is attached (the card lock held).
#define ANYWAY_ATTACHED() (AnywayCard.Slot.State == PK_SLOT_ATTACHED)

// The context of each of the control device's file objects (one per
// open handle; WdfDeviceInitSetFileObjectConfig in control.c). Closed is
// set by EvtFileCleanup under the card lock and read under it by ATTACH:
// a request on a file whose cleanup has run is never kept (review C-1).
typedef struct _ANYWAY_FILE_CONTEXT {
    BOOLEAN Closed;          // [lock]
} ANYWAY_FILE_CONTEXT, *PANYWAY_FILE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_FILE_CONTEXT, AnywayGetFileContext)

typedef struct _ANYWAY_DEVICE_CONTEXT {
    ACXCIRCUIT Render;
    ACXCIRCUIT Capture;
} ANYWAY_DEVICE_CONTEXT, *PANYWAY_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_DEVICE_CONTEXT, AnywayGetDeviceContext)

typedef struct _ANYWAY_CIRCUIT_CONTEXT {
    BOOLEAN IsCapture;
    ULONG Channels;
    ACXDATAFORMAT Formats[AnywayFormatCount];
    // The KS descriptions the ACXDATAFORMAT objects were made from; kept
    // for the circuit's life whether or not ACX copies them.
    KSDATAFORMAT_WAVEFORMATEXTENSIBLE KsFormats[AnywayFormatCount];
} ANYWAY_CIRCUIT_CONTEXT, *PANYWAY_CIRCUIT_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_CIRCUIT_CONTEXT, AnywayGetCircuitContext)

// One stream. Fields marked [lock] are shared between the timer DPC and the
// PASSIVE_LEVEL ACX callbacks and are touched only under Lock. Fields marked
// [mutex] are touched only at PASSIVE_LEVEL with TimerMutex held: every
// WdfTimerStart / WdfTimerStop happens under it, so stops never run
// concurrently (WdfTimerStop page, Caution) and a stop that returns has seen
// every queued tick finish (Wait = TRUE).
typedef struct _ANYWAY_STREAM_CONTEXT {
    BOOLEAN IsCapture;
    ANYWAY_FORMAT Format;
    ULONG Channels;
    ULONG BlockAlign;          // bytes per frame
    KMUTEX TimerMutex;         // a dispatcher mutex: holding it keeps IRQL at PASSIVE_LEVEL
    WDFTIMER Timer;            // [mutex] NULL once the timer's own cleanup has run
    BOOLEAN TimerArmed;        // [mutex] started and not yet stopped with wait
    KSPIN_LOCK Lock;

    // Set by EvtAcxStreamAllocateRtPackets, cleared by EvtAcxStreamFreeRtPackets.
    PACX_RTPACKET Packets;     // the array handed to ACX
    PUCHAR Buffer;             // one page-aligned allocation holding every packet
    PMDL Mdl;                  // describes Buffer
    ULONG BufferBytes;         // whole pages
    ULONG PacketCount;         // 1 or 2
    ULONG PacketBytes;         // RtPacketSize
    ULONG FirstPacketOffset;   // offset of packet 0 in Buffer
    ULONGLONG PacketFrames;    // PacketBytes / BlockAlign

    BOOLEAN Running;           // [lock]
    LONGLONG StartFrame;       // [lock] card frame of stream position 0 for this run
    ULONGLONG Position;        // [lock] frames rendered or captured so far
    ULONGLONG PacketsDone;     // [lock] packets completed so far
    LONGLONG LastPacketStartQpc; // [lock] QPC at the start of the last completed packet
    LONGLONG LastTickQpc;      // [lock] QPC of the previous tick of this run (0: none)
    BOOLEAN EndOfStream;       // [lock] render: the client marked the last packet

    // Held by the copy thread while it ticks this stream (taken under the
    // card lock while the stream is registered), waited for when the
    // stream is unregistered: no copy uses Buffer once that wait returns.
    EX_RUNDOWN_REF TickRundown;
} ANYWAY_STREAM_CONTEXT, *PANYWAY_STREAM_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_STREAM_CONTEXT, AnywayGetStreamContext)

// The stream timer's own context: the stream it ticks for. The timer must not
// find its stream through WdfTimerGetParentObject in its cleanup callback:
// while the stream is being deleted that returns NULL (seen at first load,
// gate 1: bug check 0x10D, parameter 1 = 4, NULL handle). The stream context
// itself is still valid then: children are deleted before their parent
// (Framework Object Life Cycle) and their cleanups run first
// (EVT_WDF_OBJECT_CONTEXT_CLEANUP).
typedef struct _ANYWAY_TIMER_CONTEXT {
    ACXSTREAM StreamHandle;            // for the tick's packet notifications
    PANYWAY_STREAM_CONTEXT Stream;
} ANYWAY_TIMER_CONTEXT, *PANYWAY_TIMER_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_TIMER_CONTEXT, AnywayGetTimerContext)

// card.c
VOID AnywayCardInitialize(VOID);
NTSTATUS AnywayCardDeviceAdd(_In_ WDFDEVICE Fdo);
NTSTATUS AnywayCardStart(_In_ WDFDEVICE Fdo);
VOID AnywayCardStop(VOID);
VOID AnywayCardDeviceCleanup(_In_ WDFDEVICE Fdo);
_Requires_lock_held_(AnywayCard.Lock)
VOID AnywayCardAdvanceLocked(_In_ LONGLONG Now);
_Requires_lock_held_(AnywayCard.Lock)
LONGLONG AnywayCardFrameAtLocked(_In_ LONGLONG Qpc);
_Requires_lock_held_(AnywayCard.Lock)
LONGLONG AnywayCardQpcAtLocked(_In_ LONGLONG Frame);
LONGLONG AnywayCardFrameNow(_Out_opt_ PLONGLONG Qpc);
VOID AnywayCardSetStreamState(_In_ BOOLEAN IsCapture, _In_ ULONG State);
VOID AnywayCardRegisterStream(_In_ struct _ANYWAY_STREAM_CONTEXT *Context,
                                _In_ ACXSTREAM Stream);
VOID AnywayCardUnregisterStream(_In_ struct _ANYWAY_STREAM_CONTEXT *Context);
VOID AnywayCardWake(VOID);

// control.c
NTSTATUS AnywayControlCreate(_In_ WDFDRIVER Driver, _Out_ WDFDEVICE *Control);
BOOLEAN AnywayDetach(_In_ NTSTATUS Status, _In_opt_ WDFFILEOBJECT OnlyFile);

// circuit.c
NTSTATUS AnywayCreateCircuits(_In_ WDFDEVICE Device);
VOID AnywayRemoveCircuits(_In_ WDFDEVICE Device);

// stream.c
EVT_ACX_CIRCUIT_CREATE_STREAM AnywayEvtCircuitCreateStream;
VOID AnywayStreamTick(_In_ struct _ANYWAY_STREAM_CONTEXT *Context, _In_ ACXSTREAM Stream);

#endif // ANYWAY_H
