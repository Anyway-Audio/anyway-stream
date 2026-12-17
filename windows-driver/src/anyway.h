// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 1: builds with the EWDK; not yet loaded.
//
// Shared declarations for the ACX (KMDF) driver: one render and one capture
// endpoint, 48 kHz stereo, three formats. Capture carries, from the card
// frame count, a 1 kHz tone on the left and a frame ramp on the right;
// render is discarded. There is no data path to
// user mode in this stage.
//
// Written from Microsoft Learn reference pages only (see ../README.md,
// "References"). The sources are kept valid as both C and C++: every
// conversion from a void pointer is explicit, so renaming the .c files to
// .cpp is enough if the ACX headers turn out to need C++.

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

// Pool tag "Prds", as it reads in a pool dump.
#define ANYWAY_POOL_TAG 'sdrP'

// The card's fixed shape in stage 1.
#define ANYWAY_SAMPLE_RATE 48000u
#define ANYWAY_CHANNELS 2u
#define ANYWAY_TONE_PERIOD 48u // frames in one period of 1 kHz at 48 kHz
// The right channel of the capture: a ramp of the card frame counter, one
// period per second, so that a dropped, repeated or skipped tick or packet
// breaks its fixed per-frame step (the 48-frame tone repeats too often to
// show whole-period splices). Peak 0.4978 (-6 dBFS, like the tone): the
// 24-bit value runs from -24000 * 174 to 23999 * 174 and steps by 174.
#define ANYWAY_RAMP_PERIOD 48000u
#define ANYWAY_RAMP_STEP_24 174u

// SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT, written out so the driver does
// not depend on which header defines KSAUDIO_SPEAKER_STEREO.
#define ANYWAY_CHANNEL_MASK_STEREO 0x3u

// The stream timer period, in milliseconds (a KMDF high-resolution timer).
#define ANYWAY_TICK_MS 1

// At most this many packet completions are reported from one timer tick
// (and never more than the stream's packet count, so no completion names a
// packet the ring has already overwritten). A later tick just moves on.
#define ANYWAY_MAX_NOTIFY_PER_TICK 2u

// The sample formats both endpoints offer, in the order they are added to the
// pin's format lists (the first is the default).
typedef enum _ANYWAY_FORMAT {
    AnywayFormatFloat32 = 0,   // IEEE float, 32 bits
    AnywayFormatPcm24In32 = 1, // PCM, 24 valid bits in a 32-bit container
    AnywayFormatPcm16 = 2,     // PCM, 16 bits
    AnywayFormatCount = 3
} ANYWAY_FORMAT;

// The card clock: QPC-nominal in stage 1 (no steering yet). Card frame f at
// QPC value q is floor((q - OriginQpc) * 48000 / QpcFrequency). It starts
// when the device object is created and never restarts while it exists.
typedef struct _ANYWAY_CLOCK {
    LONGLONG OriginQpc;
    LONGLONG QpcFrequency;
} ANYWAY_CLOCK, *PANYWAY_CLOCK;

typedef struct _ANYWAY_DEVICE_CONTEXT {
    ANYWAY_CLOCK Clock;
    ACXCIRCUIT Render;
    ACXCIRCUIT Capture;
} ANYWAY_DEVICE_CONTEXT, *PANYWAY_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(ANYWAY_DEVICE_CONTEXT, AnywayGetDeviceContext)

typedef struct _ANYWAY_CIRCUIT_CONTEXT {
    BOOLEAN IsCapture;
    ACXDATAFORMAT Formats[AnywayFormatCount];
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
    ULONG BlockAlign;          // bytes per frame
    ANYWAY_CLOCK Clock;      // a copy of the device's clock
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
    BOOLEAN EndOfStream;       // [lock] render: the client marked the last packet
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

// The tone tables (tone.c). The extern keeps them external if compiled as C++.
extern const ULONG AnywayToneFloatBits[ANYWAY_TONE_PERIOD];
extern const LONG AnywayTonePcm24In32[ANYWAY_TONE_PERIOD];
extern const SHORT AnywayTonePcm16[ANYWAY_TONE_PERIOD];

// clock.c
VOID AnywayClockInit(_Out_ PANYWAY_CLOCK Clock);
LONGLONG AnywayClockFrameAt(_In_ const ANYWAY_CLOCK *Clock, _In_ LONGLONG Qpc);
LONGLONG AnywayClockQpcAt(_In_ const ANYWAY_CLOCK *Clock, _In_ LONGLONG Frame);

// circuit.c
NTSTATUS AnywayCreateCircuits(_In_ WDFDEVICE Device);
VOID AnywayRemoveCircuits(_In_ WDFDEVICE Device);

// stream.c
EVT_ACX_CIRCUIT_CREATE_STREAM AnywayEvtCircuitCreateStream;

#endif // ANYWAY_H
