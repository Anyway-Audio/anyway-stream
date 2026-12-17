// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 1: builds with the EWDK; not yet loaded.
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

#ifndef PARADISO_H
#define PARADISO_H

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
#include <acx.h> // needs ACX_VERSION_MAJOR / ACX_VERSION_MINOR defined (ParadisoCard.vcxproj)

// Pool tag "Prds", as it reads in a pool dump.
#define PARADISO_POOL_TAG 'sdrP'

// The card's fixed shape in stage 1.
#define PARADISO_SAMPLE_RATE 48000u
#define PARADISO_CHANNELS 2u
#define PARADISO_TONE_PERIOD 48u // frames in one period of 1 kHz at 48 kHz
// The right channel of the capture: a ramp of the card frame counter, one
// period per second, so that a dropped, repeated or skipped tick or packet
// breaks its fixed per-frame step (the 48-frame tone repeats too often to
// show whole-period splices). Peak 0.4978 (-6 dBFS, like the tone): the
// 24-bit value runs from -24000 * 174 to 23999 * 174 and steps by 174.
#define PARADISO_RAMP_PERIOD 48000u
#define PARADISO_RAMP_STEP_24 174u

// SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT, written out so the driver does
// not depend on which header defines KSAUDIO_SPEAKER_STEREO.
#define PARADISO_CHANNEL_MASK_STEREO 0x3u

// The stream timer period, in milliseconds (a KMDF high-resolution timer).
#define PARADISO_TICK_MS 1

// At most this many packet completions are reported from one timer tick
// (and never more than the stream's packet count, so no completion names a
// packet the ring has already overwritten). A later tick just moves on.
#define PARADISO_MAX_NOTIFY_PER_TICK 2u

// The sample formats both endpoints offer, in the order they are added to the
// pin's format lists (the first is the default).
typedef enum _PARADISO_FORMAT {
    ParadisoFormatFloat32 = 0,   // IEEE float, 32 bits
    ParadisoFormatPcm24In32 = 1, // PCM, 24 valid bits in a 32-bit container
    ParadisoFormatPcm16 = 2,     // PCM, 16 bits
    ParadisoFormatCount = 3
} PARADISO_FORMAT;

// The card clock: QPC-nominal in stage 1 (no steering yet). Card frame f at
// QPC value q is floor((q - OriginQpc) * 48000 / QpcFrequency). It starts
// when the device object is created and never restarts while it exists.
typedef struct _PARADISO_CLOCK {
    LONGLONG OriginQpc;
    LONGLONG QpcFrequency;
} PARADISO_CLOCK, *PPARADISO_CLOCK;

typedef struct _PARADISO_DEVICE_CONTEXT {
    PARADISO_CLOCK Clock;
    ACXCIRCUIT Render;
    ACXCIRCUIT Capture;
} PARADISO_DEVICE_CONTEXT, *PPARADISO_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(PARADISO_DEVICE_CONTEXT, ParadisoGetDeviceContext)

typedef struct _PARADISO_CIRCUIT_CONTEXT {
    BOOLEAN IsCapture;
    ACXDATAFORMAT Formats[ParadisoFormatCount];
} PARADISO_CIRCUIT_CONTEXT, *PPARADISO_CIRCUIT_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(PARADISO_CIRCUIT_CONTEXT, ParadisoGetCircuitContext)

// One stream. Fields marked [lock] are shared between the timer DPC and the
// PASSIVE_LEVEL ACX callbacks and are touched only under Lock. Fields marked
// [mutex] are touched only at PASSIVE_LEVEL with TimerMutex held: every
// WdfTimerStart / WdfTimerStop happens under it, so stops never run
// concurrently (WdfTimerStop page, Caution) and a stop that returns has seen
// every queued tick finish (Wait = TRUE).
typedef struct _PARADISO_STREAM_CONTEXT {
    BOOLEAN IsCapture;
    PARADISO_FORMAT Format;
    ULONG BlockAlign;          // bytes per frame
    PARADISO_CLOCK Clock;      // a copy of the device's clock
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
} PARADISO_STREAM_CONTEXT, *PPARADISO_STREAM_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(PARADISO_STREAM_CONTEXT, ParadisoGetStreamContext)

// The stream timer's own context: the stream it ticks for. The timer must not
// find its stream through WdfTimerGetParentObject in its cleanup callback:
// while the stream is being deleted that returns NULL (seen at first load,
// gate 1: bug check 0x10D, parameter 1 = 4, NULL handle). The stream context
// itself is still valid then: children are deleted before their parent
// (Framework Object Life Cycle) and their cleanups run first
// (EVT_WDF_OBJECT_CONTEXT_CLEANUP).
typedef struct _PARADISO_TIMER_CONTEXT {
    ACXSTREAM StreamHandle;            // for the tick's packet notifications
    PPARADISO_STREAM_CONTEXT Stream;
} PARADISO_TIMER_CONTEXT, *PPARADISO_TIMER_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(PARADISO_TIMER_CONTEXT, ParadisoGetTimerContext)

// The tone tables (tone.c). The extern keeps them external if compiled as C++.
extern const ULONG ParadisoToneFloatBits[PARADISO_TONE_PERIOD];
extern const LONG ParadisoTonePcm24In32[PARADISO_TONE_PERIOD];
extern const SHORT ParadisoTonePcm16[PARADISO_TONE_PERIOD];

// clock.c
VOID ParadisoClockInit(_Out_ PPARADISO_CLOCK Clock);
LONGLONG ParadisoClockFrameAt(_In_ const PARADISO_CLOCK *Clock, _In_ LONGLONG Qpc);
LONGLONG ParadisoClockQpcAt(_In_ const PARADISO_CLOCK *Clock, _In_ LONGLONG Frame);

// circuit.c
NTSTATUS ParadisoCreateCircuits(_In_ WDFDEVICE Device);
VOID ParadisoRemoveCircuits(_In_ WDFDEVICE Device);

// stream.c
EVT_ACX_CIRCUIT_CREATE_STREAM ParadisoEvtCircuitCreateStream;

#endif // PARADISO_H
