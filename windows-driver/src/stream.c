// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 2: the RT packet stream of either
// endpoint (ACX streaming page), and the copy loop.
//
// One periodic 1 ms high-resolution KMDF timer per running stream. Its
// callback (a DPC) only wakes the card's copy thread (card.c), which runs
// every running stream's tick at PASSIVE_LEVEL and real-time priority. A
// tick reads QPC, steps the card clock and converts QPC to a card frame on
// the clock's line, and moves the stream position to "card frame now minus
// the frame the run started at". Frames come from the clock, not from
// counting ticks, so a late tick adds latency, never rate error (design §2).
// The frames moved over are copied between the packet buffer and the rings
// by the Rust core: render into the output ring, capture from the input
// ring, each at its card frame (stream position + start frame). With no
// owner attached, render is discarded and capture is silence. One tick
// copies at most PARADISO_MAX_TICK_FRAMES; frames due beyond that are
// passed over (render unread, capture zeroed) and counted.
// Each packet boundary crossed is reported with AcxRtStreamNotifyPacketComplete,
// stamped with the QPC of the boundary itself (the clock's line inverted),
// not the QPC of the tick.
//
// Locking: the ACX callbacks run at PASSIVE_LEVEL (their reference pages).
// A stream's fields are guarded by its spin lock; the card's (clock,
// attachment) by the card lock, always taken after a stream's. A tick takes
// both to decide what to copy and to publish the new position, but copies
// with neither held: the stream's TickRundown keeps its buffer, and the
// copy thread's own completion of detached ATTACHes keeps the region,
// alive meanwhile. ACX is called back (packet complete) with no lock held.

#include "paradiso.h"

// KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM, as the EVT_ACX_STREAM_SET_RENDER_PACKET
// page gives it.
#define PARADISO_EOS_FLAG 0x200u

static const GUID ParadisoModeRaw = {STATIC_AUDIO_SIGNALPROCESSINGMODE_RAW};
static const GUID ParadisoModeDefaultStream = {STATIC_AUDIO_SIGNALPROCESSINGMODE_DEFAULT};

static EVT_ACX_STREAM_PREPARE_HARDWARE ParadisoEvtStreamPrepareHardware;
static EVT_ACX_STREAM_RELEASE_HARDWARE ParadisoEvtStreamReleaseHardware;
static EVT_ACX_STREAM_RUN ParadisoEvtStreamRun;
static EVT_ACX_STREAM_PAUSE ParadisoEvtStreamPause;
static EVT_ACX_STREAM_GET_HW_LATENCY ParadisoEvtStreamGetHwLatency;
static EVT_ACX_STREAM_ALLOCATE_RTPACKETS ParadisoEvtStreamAllocateRtPackets;
static EVT_ACX_STREAM_FREE_RTPACKETS ParadisoEvtStreamFreeRtPackets;
static EVT_ACX_STREAM_SET_RENDER_PACKET ParadisoEvtStreamSetRenderPacket;
static EVT_ACX_STREAM_GET_CURRENT_PACKET ParadisoEvtStreamGetCurrentPacket;
static EVT_ACX_STREAM_GET_CAPTURE_PACKET ParadisoEvtStreamGetCapturePacket;
static EVT_ACX_STREAM_GET_PRESENTATION_POSITION ParadisoEvtStreamGetPresentationPosition;
static EVT_WDF_TIMER ParadisoEvtStreamTimer;
static EVT_WDF_OBJECT_CONTEXT_DESTROY ParadisoEvtStreamDestroy;
static EVT_WDF_OBJECT_CONTEXT_CLEANUP ParadisoEvtTimerCleanup;

static ULONG
ParadisoBlockAlignOf(_In_ PARADISO_FORMAT Format, _In_ ULONG Channels)
{
    return Format == ParadisoFormatPcm16 ? Channels * 2u : Channels * 4u;
}

// Upper bound on a packet: PARADISO_MAX_PACKET_MS of the largest format.
// Larger requests are refused rather than allocated.
static ULONG
ParadisoMaxPacketBytes(_In_ ULONG Channels)
{
    // At most 9,600 * 256 * 4 bytes.
    return (PARADISO_SAMPLE_RATE / 1000u) * PARADISO_MAX_PACKET_MS * Channels * 4u;
}

NTSTATUS
ParadisoEvtCircuitCreateStream(_In_ WDFDEVICE Device,
                               _In_ ACXCIRCUIT Circuit,
                               _In_ ACXPIN Pin,
                               _In_ PACXSTREAM_INIT StreamInit,
                               _In_ ACXDATAFORMAT StreamFormat,
                               _In_ const GUID *SignalProcessingMode,
                               _In_ ACXOBJECTBAG VarArguments)
{
    NTSTATUS status;
    PPARADISO_CIRCUIT_CONTEXT circuitContext = ParadisoGetCircuitContext(Circuit);
    PPARADISO_STREAM_CONTEXT streamContext;
    ACX_STREAM_CALLBACKS streamCallbacks;
    ACX_RT_STREAM_CALLBACKS rtCallbacks;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_TIMER_CONFIG timerConfig;
    WDFTIMER timer;
    ACXSTREAM stream;
    ULONG format;

    UNREFERENCED_PARAMETER(Pin); // one streaming pin per circuit, MaxStreams = 1
    UNREFERENCED_PARAMETER(VarArguments);
    UNREFERENCED_PARAMETER(Device);

    // RtlEqualMemory, not IsEqualGUID: guiddef.h's IsEqualGUID takes
    // pointers in C and references in C++, and these files stay valid as both.
    if (SignalProcessingMode != NULL &&
        !RtlEqualMemory(SignalProcessingMode, &ParadisoModeRaw, sizeof(GUID)) &&
        !RtlEqualMemory(SignalProcessingMode, &ParadisoModeDefaultStream, sizeof(GUID))) {
        return STATUS_NOT_SUPPORTED;
    }

    // Only the three formats this circuit offered.
    for (format = 0; format < ParadisoFormatCount; format++) {
        if (circuitContext->Formats[format] != NULL &&
            AcxDataFormatIsEqual(StreamFormat, circuitContext->Formats[format])) {
            break;
        }
    }
    if (format == ParadisoFormatCount) {
        return STATUS_NOT_SUPPORTED;
    }
    if (AcxDataFormatGetBlockAlign(StreamFormat) !=
        ParadisoBlockAlignOf((PARADISO_FORMAT)format, circuitContext->Channels)) {
        return STATUS_NOT_SUPPORTED;
    }

    ACX_STREAM_CALLBACKS_INIT(&streamCallbacks);
    streamCallbacks.EvtAcxStreamPrepareHardware = ParadisoEvtStreamPrepareHardware;
    streamCallbacks.EvtAcxStreamReleaseHardware = ParadisoEvtStreamReleaseHardware;
    streamCallbacks.EvtAcxStreamRun = ParadisoEvtStreamRun;
    streamCallbacks.EvtAcxStreamPause = ParadisoEvtStreamPause;
    status = AcxStreamInitAssignAcxStreamCallbacks(StreamInit, &streamCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_RT_STREAM_CALLBACKS_INIT(&rtCallbacks);
    rtCallbacks.EvtAcxStreamGetHwLatency = ParadisoEvtStreamGetHwLatency;
    rtCallbacks.EvtAcxStreamAllocateRtPackets = ParadisoEvtStreamAllocateRtPackets;
    rtCallbacks.EvtAcxStreamFreeRtPackets = ParadisoEvtStreamFreeRtPackets;
    rtCallbacks.EvtAcxStreamGetCurrentPacket = ParadisoEvtStreamGetCurrentPacket;
    rtCallbacks.EvtAcxStreamGetPresentationPosition = ParadisoEvtStreamGetPresentationPosition;
    if (circuitContext->IsCapture) {
        rtCallbacks.EvtAcxStreamGetCapturePacket = ParadisoEvtStreamGetCapturePacket;
    } else {
        rtCallbacks.EvtAcxStreamSetRenderPacket = ParadisoEvtStreamSetRenderPacket;
    }
    status = AcxStreamInitAssignAcxRtStreamCallbacks(StreamInit, &rtCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // Packet completions are signalled (event-driven streaming).
    AcxStreamInitSetAcxRtStreamSupportsNotifications(StreamInit);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, PARADISO_STREAM_CONTEXT);
    attributes.EvtDestroyCallback = ParadisoEvtStreamDestroy;
    status = AcxRtStreamCreate(Device, Circuit, &attributes, &StreamInit, &stream);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    streamContext = ParadisoGetStreamContext(stream);
    RtlZeroMemory(streamContext, sizeof(*streamContext));
    streamContext->IsCapture = circuitContext->IsCapture;
    streamContext->Format = (PARADISO_FORMAT)format;
    streamContext->Channels = circuitContext->Channels;
    streamContext->BlockAlign =
        ParadisoBlockAlignOf((PARADISO_FORMAT)format, circuitContext->Channels);
    KeInitializeSpinLock(&streamContext->Lock);
    KeInitializeMutex(&streamContext->TimerMutex, 0);
    ExInitializeRundownProtection(&streamContext->TickRundown);

    // A periodic high-resolution timer: TolerableDelay must be 0, and
    // WdfTimerStart must be given a negative (relative) due time
    // (WDF_TIMER_CONFIG page).
    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, ParadisoEvtStreamTimer, (LONG)PARADISO_TICK_MS);
    timerConfig.AutomaticSerialization = FALSE;
    timerConfig.TolerableDelay = 0;
    timerConfig.UseHighResolutionTimer = WdfTrue;
    // The timer carries its stream in its own context (PARADISO_TIMER_CONTEXT):
    // its cleanup cannot reach the stream through its parent.
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, PARADISO_TIMER_CONTEXT);
    attributes.ParentObject = stream;
    attributes.EvtCleanupCallback = ParadisoEvtTimerCleanup;
    status = WdfTimerCreate(&timerConfig, &attributes, &timer);
    if (!NT_SUCCESS(status)) {
        streamContext->Timer = NULL;
        return status; // ACX deletes the stream it could not finish creating
    }
    // Set before anything can start the timer (Run needs streamContext->Timer).
    ParadisoGetTimerContext(timer)->StreamHandle = stream;
    ParadisoGetTimerContext(timer)->Stream = streamContext;
    streamContext->Timer = timer;

    ParadisoCardSetStreamState(streamContext->IsCapture, PARADISO_STREAM_STOPPED);
    return STATUS_SUCCESS;
}

// What one tick copies, taken under the locks and used after them.
typedef struct _PARADISO_TICK {
    PUCHAR Buffer;
    ULONG FirstPacketOffset;
    ULONG BlockAlign;
    ULONG Channels;
    PARADISO_FORMAT Format;
    BOOLEAN IsCapture;
    ULONGLONG BufferFrames;
    LONGLONG StartFrame;
    PPK_VIEW View; // the copy thread's view, or NULL with no owner
} PARADISO_TICK;

// Copies stream positions [From, To) between the packet buffer and the
// rings, in pieces that do not cross the buffer's end. On the copy thread,
// no lock held. Returns the input frames the ring did not hold.
static ULONGLONG
ParadisoCopy(_In_ const PARADISO_TICK *Tick, _In_ ULONGLONG From, _In_ ULONGLONG To)
{
    ULONGLONG position = From;
    ULONGLONG missing = 0;

    while (position < To) {
        ULONGLONG inBuffer = position % Tick->BufferFrames;
        ULONGLONG count = To - position;
        PUCHAR at = Tick->Buffer + Tick->FirstPacketOffset + inBuffer * Tick->BlockAlign;
        ULONGLONG cardFrame = (ULONGLONG)(Tick->StartFrame + (LONGLONG)position);

        if (count > Tick->BufferFrames - inBuffer) {
            count = Tick->BufferFrames - inBuffer;
        }
        if (Tick->IsCapture) {
            missing += pk_capture(Tick->View, cardFrame, at, (ULONG)count, (ULONG)Tick->Format,
                                  Tick->Channels);
        } else {
            pk_render(Tick->View, cardFrame, at, (ULONG)count, (ULONG)Tick->Format,
                      Tick->Channels);
        }
        position += count;
    }
    return missing;
}

// Capture positions [From, To) passed over by a capped tick: zeros, so
// the engine reads silence rather than what the buffer held a lap ago.
static VOID
ParadisoZero(_In_ const PARADISO_TICK *Tick, _In_ ULONGLONG From, _In_ ULONGLONG To)
{
    ULONGLONG position = From;

    while (position < To) {
        ULONGLONG inBuffer = position % Tick->BufferFrames;
        ULONGLONG count = To - position;

        if (count > Tick->BufferFrames - inBuffer) {
            count = Tick->BufferFrames - inBuffer;
        }
        RtlZeroMemory(Tick->Buffer + Tick->FirstPacketOffset + inBuffer * Tick->BlockAlign,
                      (SIZE_T)(count * Tick->BlockAlign));
        position += count;
    }
}

// The stream timer (DISPATCH_LEVEL): wakes the copy thread, nothing more.
static VOID
ParadisoEvtStreamTimer(_In_ WDFTIMER Timer)
{
    LONGLONG start = KeQueryPerformanceCounter(NULL).QuadPart;
    LONGLONG done;

    UNREFERENCED_PARAMETER(Timer);

    ParadisoCardWake();

    done = KeQueryPerformanceCounter(NULL).QuadPart - start;
    KeAcquireSpinLockAtDpcLevel(&ParadisoCard.Lock);
    ParadisoCard.DpcCalls++;
    // More than 100 µs: Learn, "Guidelines for Writing DPC Routines".
    if (done > ParadisoCard.QpcFrequency / 10000) {
        ParadisoCard.DpcSlow++;
    }
    if (done > 0 && (ULONGLONG)done > ParadisoCard.MaxDpcQpc) {
        ParadisoCard.MaxDpcQpc = (ULONGLONG)done;
    }
    KeReleaseSpinLockFromDpcLevel(&ParadisoCard.Lock);
}

// One tick of a registered stream, on the copy thread (PASSIVE_LEVEL), with
// the stream's TickRundown held: its buffer stays allocated throughout.
VOID
ParadisoStreamTick(_In_ PPARADISO_STREAM_CONTEXT Context, _In_ ACXSTREAM Stream)
{
    ULONGLONG notifyPacket[PARADISO_MAX_NOTIFY_PER_TICK];
    LONGLONG notifyQpc[PARADISO_MAX_NOTIFY_PER_TICK];
    ULONG notifyCount = 0;
    ULONG i;
    KIRQL irql;
    PARADISO_TICK tick;
    BOOLEAN work = FALSE;
    ULONGLONG skipFrom = 0;
    ULONGLONG from = 0;
    ULONGLONG target = 0;
    ULONGLONG missing;
    LONGLONG now = KeQueryPerformanceCounter(NULL).QuadPart;
    LONGLONG done;

    RtlZeroMemory(&tick, sizeof(tick));

    // 1. Under both locks: step the clock, decide [from, target).
    KeAcquireSpinLock(&Context->Lock, &irql);
    KeAcquireSpinLockAtDpcLevel(&ParadisoCard.Lock);

    ParadisoCardAdvanceLocked(now);
    ParadisoCard.Ticks++;
    // A tick more than one period late (2 ms after the last one).
    if (Context->LastTickQpc != 0 &&
        now - Context->LastTickQpc > 2 * ParadisoCard.QpcFrequency * PARADISO_TICK_MS / 1000) {
        ParadisoCard.LateTicks++;
    }
    Context->LastTickQpc = now;

    if (Context->Running && Context->Buffer != NULL && Context->PacketFrames != 0) {
        LONGLONG elapsed = ParadisoCardFrameAtLocked(now) - Context->StartFrame;

        target = elapsed > 0 ? (ULONGLONG)elapsed : 0;
        if (target > Context->Position) {
            tick.BufferFrames = Context->PacketFrames * Context->PacketCount;
            from = Context->Position;
            // After a very late tick only the newest buffer's worth matters,
            // and of that only PARADISO_MAX_TICK_FRAMES is copied.
            if (target - from > tick.BufferFrames) {
                from = target - tick.BufferFrames;
            }
            skipFrom = from;
            if (target - from > PARADISO_MAX_TICK_FRAMES) {
                from = target - PARADISO_MAX_TICK_FRAMES;
            }
            ParadisoCard.SkippedFrames += (target - Context->Position) - (target - from);
            tick.Buffer = Context->Buffer;
            tick.FirstPacketOffset = Context->FirstPacketOffset;
            tick.BlockAlign = Context->BlockAlign;
            tick.Channels = Context->Channels;
            tick.Format = Context->Format;
            tick.IsCapture = Context->IsCapture;
            tick.StartFrame = Context->StartFrame;
            tick.View = ParadisoCard.Attached ? &ParadisoCard.CopyView : NULL;
            work = TRUE;
        }
    }

    KeReleaseSpinLockFromDpcLevel(&ParadisoCard.Lock);
    KeReleaseSpinLock(&Context->Lock, irql);

    if (!work) {
        return;
    }

    // 2. No lock held: the copy.
    if (tick.IsCapture && skipFrom < from) {
        ParadisoZero(&tick, skipFrom, from);
    }
    missing = ParadisoCopy(&tick, from, target);

    // 3. Under both locks again: publish the position, then notify. Only
    // this thread moves Position, and the stream cannot have been paused,
    // released or re-allocated meanwhile (each unregisters the stream and
    // waits for TickRundown first), so the run is the same one.
    KeAcquireSpinLock(&Context->Lock, &irql);
    KeAcquireSpinLockAtDpcLevel(&ParadisoCard.Lock);
    if (Context->Running && Context->Buffer == tick.Buffer && target > Context->Position) {
        ULONGLONG packetsNow;
        ULONGLONG maxNotify = Context->PacketCount < PARADISO_MAX_NOTIFY_PER_TICK
                                  ? Context->PacketCount
                                  : PARADISO_MAX_NOTIFY_PER_TICK;

        Context->Position = target;
        packetsNow = target / Context->PacketFrames;
        if (packetsNow - Context->PacketsDone > maxNotify) {
            Context->PacketsDone = packetsNow - maxNotify;
        }
        while (Context->PacketsDone < packetsNow && notifyCount < maxNotify) {
            LONGLONG packetStart =
                Context->StartFrame + (LONGLONG)(Context->PacketsDone * Context->PacketFrames);
            Context->LastPacketStartQpc = ParadisoCardQpcAtLocked(packetStart);
            notifyPacket[notifyCount] = Context->PacketsDone;
            notifyQpc[notifyCount] =
                ParadisoCardQpcAtLocked(packetStart + (LONGLONG)Context->PacketFrames);
            notifyCount++;
            Context->PacketsDone++;
        }
    }
    if (tick.View != NULL && ParadisoCard.Attached) {
        ParadisoCard.InputMissing += missing;
    }
    done = KeQueryPerformanceCounter(NULL).QuadPart - now;
    if (done > 0 && (ULONGLONG)done > ParadisoCard.MaxTickQpc) {
        ParadisoCard.MaxTickQpc = (ULONGLONG)done;
    }
    KeReleaseSpinLockFromDpcLevel(&ParadisoCard.Lock);
    KeReleaseSpinLock(&Context->Lock, irql);

    for (i = 0; i < notifyCount; i++) {
        (VOID)AcxRtStreamNotifyPacketComplete(Stream, notifyPacket[i], (ULONGLONG)notifyQpc[i]);
    }
}

// The one place the driver stops the timer. Called at PASSIVE_LEVEL from
// Pause, ReleaseHardware and FreeRtPackets, in whatever order ACX calls them ("This ordering isn't
// guaranteed", ACX streaming page). Under TimerMutex only the first caller
// after a start finds TimerArmed set and stops; the others wait on the mutex
// until that stop has returned, so when any caller returns no tick is queued
// or running (WdfTimerStop, Wait = TRUE: "does not return until all queued
// calls to the driver's DPCs, including the driver's EvtTimerFunc callback
// functions, have executed"). A dispatcher mutex leaves IRQL at PASSIVE_LEVEL,
// which WdfTimerStop with Wait = TRUE requires.
static VOID
ParadisoLockTimer(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    (VOID)KeWaitForSingleObject(&Context->TimerMutex, Executive, KernelMode, FALSE, NULL);
}

static VOID
ParadisoUnlockTimer(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    (VOID)KeReleaseMutex(&Context->TimerMutex, FALSE);
}

// Caller holds TimerMutex. Also takes the stream off the copy thread's
// list and waits until no tick of it runs.
static VOID
ParadisoStopTimerLocked(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    if (Context->TimerArmed && Context->Timer != NULL) {
        (VOID)WdfTimerStop(Context->Timer, TRUE);
    }
    Context->TimerArmed = FALSE;
    ParadisoCardUnregisterStream(Context);
}

static VOID
ParadisoStopTimer(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    ParadisoLockTimer(Context);
    ParadisoStopTimerLocked(Context);
    ParadisoUnlockTimer(Context);
}

// The timer's own cleanup, called at PASSIVE_LEVEL for a WDFTIMER and before
// its parent stream's cleanup (EVT_WDF_OBJECT_CONTEXT_CLEANUP page: "the
// framework calls the EvtCleanupCallback routines of child objects before
// calling those of their parent objects"). The framework has already stopped
// the timer ("The framework stops the timer and deletes the timer object when
// the parent is deleted", Using Timers) and "waits until all instances of the
// timer's EvtTimerFunc event callback function have returned" before this
// callback (cleanup page). So there is nothing to stop: it only forgets the
// handle, so no later caller can pass a deleted timer to WdfTimerStop.
static VOID
ParadisoEvtTimerCleanup(_In_ WDFOBJECT Object)
{
    // Not WdfTimerGetParentObject: it returns NULL here while the stream is
    // being deleted (gate 1, bug check 0x10D/4). The stream context is still
    // valid: a child's cleanup runs before its parent's.
    PPARADISO_STREAM_CONTEXT context = ParadisoGetTimerContext((WDFTIMER)Object)->Stream;

    ParadisoLockTimer(context);
    context->TimerArmed = FALSE;
    context->Timer = NULL;
    ParadisoCardUnregisterStream(context);
    ParadisoUnlockTimer(context);
}

static NTSTATUS
ParadisoEvtStreamPrepareHardware(_In_ ACXSTREAM Stream)
{
    UNREFERENCED_PARAMETER(Stream);
    return STATUS_SUCCESS; // nothing to reserve: there is no hardware
}

static NTSTATUS
ParadisoEvtStreamReleaseHardware(_In_ ACXSTREAM Stream)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    KIRQL irql;

    ParadisoStopTimer(context);

    // The packet number starts again from zero after release hardware
    // (EVT_ACX_STREAM_GET_CAPTURE_PACKET page).
    KeAcquireSpinLock(&context->Lock, &irql);
    context->Running = FALSE;
    context->Position = 0;
    context->PacketsDone = 0;
    context->LastPacketStartQpc = 0;
    context->EndOfStream = FALSE;
    KeReleaseSpinLock(&context->Lock, irql);
    return STATUS_SUCCESS;
}

static NTSTATUS
ParadisoEvtStreamRun(_In_ ACXSTREAM Stream)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    KIRQL irql;

    ParadisoLockTimer(context);
    if (context->Timer == NULL || context->Buffer == NULL) {
        ParadisoUnlockTimer(context);
        return STATUS_INVALID_DEVICE_STATE;
    }

    // Position continues from where a pause froze it: the run is re-based on
    // the card frame now (design §2, "Stream position vs card frame").
    KeAcquireSpinLock(&context->Lock, &irql);
    context->StartFrame = ParadisoCardFrameNow(NULL) - (LONGLONG)context->Position;
    context->LastTickQpc = 0;
    context->Running = TRUE;
    KeReleaseSpinLock(&context->Lock, irql);
    ParadisoCardSetStreamState(context->IsCapture, PARADISO_STREAM_RUNNING);
    ParadisoCardRegisterStream(context, Stream);

    // Negative due time = relative; required for a high-resolution timer.
    // Started under TimerMutex, so no stop can run between the flag and the start.
    context->TimerArmed = TRUE;
    (VOID)WdfTimerStart(context->Timer, WDF_REL_TIMEOUT_IN_MS(PARADISO_TICK_MS));
    ParadisoUnlockTimer(context);
    return STATUS_SUCCESS;
}

static NTSTATUS
ParadisoEvtStreamPause(_In_ ACXSTREAM Stream)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    KIRQL irql;

    ParadisoStopTimer(context);

    KeAcquireSpinLock(&context->Lock, &irql);
    context->Running = FALSE;
    KeReleaseSpinLock(&context->Lock, irql);
    ParadisoCardSetStreamState(context->IsCapture, PARADISO_STREAM_STOPPED);
    return STATUS_SUCCESS;
}

static NTSTATUS
ParadisoEvtStreamGetHwLatency(_In_ ACXSTREAM Stream, _Out_ ULONG *FifoSize, _Out_ ULONG *Delay)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);

    // A FIFO of PARADISO_FIFO_FRAMES: the amount of data the engine should
    // keep written beyond the position (KSRTAUDIO_HWLATENCY: "the device
    // reads data from memory and holds the data in the FIFO"). The timer
    // reads at the position itself, so this is slack against a late audio
    // engine: without it, gate 2 saw a timer-driven render stream read
    // frames the engine had not written yet (stale data, a frame shift).
    // A timer-driven buffer is made larger to match (see
    // ParadisoEvtStreamAllocateRtPackets). The delay is one timer tick, the
    // time a frame can wait before the timer moves the position past it.
    // In 100 ns.
    *FifoSize = context->BlockAlign * PARADISO_FIFO_FRAMES;
    *Delay = PARADISO_TICK_MS * 10000u;
    return STATUS_SUCCESS;
}

// Releases whatever EvtAcxStreamAllocateRtPackets allocated. Safe on a
// partly built set. The caller has made sure the timer no longer runs.
static VOID
ParadisoFreePacketMemory(_In_opt_ PACX_RTPACKET Packets, _In_opt_ PMDL Mdl, _In_opt_ PUCHAR Buffer)
{
    if (Mdl != NULL) {
        IoFreeMdl(Mdl);
    }
    if (Buffer != NULL) {
        ExFreePoolWithTag(Buffer, PARADISO_POOL_TAG);
    }
    if (Packets != NULL) {
        ExFreePoolWithTag(Packets, PARADISO_POOL_TAG);
    }
}

// Packet layout. PacketCount = 2 (event driven): one allocation of two
// whole-page halves; packet 0 ends exactly at the middle page boundary and
// packet 1 starts there, so the two are contiguous, and the second
// ACX_RTPACKET carries no memory of its own (WdfMemoryDescriptorTypeInvalid)
// with its offset just after packet 0 (EVT_ACX_STREAM_ALLOCATE_RTPACKETS
// page). PacketCount = 1 (timer driven): one page-aligned buffer of
// PARADISO_TIMER_BUFFER_FACTOR times the size asked, in whole pages,
// at offset 0, which ACX maps twice back to back (ACX streaming page);
// the packet is the whole buffer.
//
// The memory is POOL_FLAG_NON_PAGED (no-execute) and zeroed by ExAllocatePool2,
// so the user-mode mapping of whole pages shows no stale kernel data.
static NTSTATUS
ParadisoEvtStreamAllocateRtPackets(_In_ ACXSTREAM Stream,
                                   _In_ ULONG PacketCount,
                                   _In_ ULONG PacketSize,
                                   _Out_ PACX_RTPACKET *Packets)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    PACX_RTPACKET packets = NULL;
    PUCHAR buffer = NULL;
    PMDL mdl = NULL;
    ULONG halfBytes;
    ULONG bufferBytes;
    ULONG packetBytes;
    ULONG firstOffset;
    ULONG i;
    KIRQL irql;

    *Packets = NULL;

    if (context->Packets != NULL) {
        return STATUS_INVALID_DEVICE_STATE; // already allocated for this stream
    }
    if (PacketCount < 1 || PacketCount > 2 || PacketSize == 0 ||
        PacketSize > ParadisoMaxPacketBytes(context->Channels) ||
        PacketSize % context->BlockAlign != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    halfBytes = (ULONG)ROUND_TO_PAGES(PacketSize); // cannot overflow: PacketSize is capped
    if (PacketCount == 1) {
        // PARADISO_TIMER_BUFFER_FACTOR times the size asked, page rounded:
        // the engine keeps the reported FIFO written ahead of the position
        // and the timer can read up to a late tick behind it, so the
        // cyclic buffer needs room for both (gate 2: with the size asked,
        // 2,560 frames, and a 960-frame FIFO the engine lapped the reader).
        bufferBytes = (ULONG)ROUND_TO_PAGES((ULONGLONG)PacketSize * PARADISO_TIMER_BUFFER_FACTOR);
        packetBytes = bufferBytes;
        firstOffset = 0;
        // The buffer is used as one cyclic packet, so it must hold whole
        // frames: true when the frame size divides a page (any power-of-two
        // channel count). Other counts are refused here; they can still
        // stream with two packets.
        if (packetBytes % context->BlockAlign != 0) {
            return STATUS_INVALID_PARAMETER;
        }
    } else {
        bufferBytes = 2 * halfBytes;
        packetBytes = PacketSize;
        firstOffset = halfBytes - PacketSize;
    }

    packets = (PACX_RTPACKET)ExAllocatePool2(POOL_FLAG_NON_PAGED,
                                             sizeof(ACX_RTPACKET) * PacketCount,
                                             PARADISO_POOL_TAG);
    if (packets == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    // PAGE_SIZE or more from ExAllocatePool2 is page aligned (its page).
    buffer = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, bufferBytes, PARADISO_POOL_TAG);
    if (buffer == NULL || BYTE_OFFSET(buffer) != 0) {
        ParadisoFreePacketMemory(packets, NULL, buffer);
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    mdl = IoAllocateMdl(buffer, bufferBytes, FALSE, FALSE, NULL);
    if (mdl == NULL) {
        ParadisoFreePacketMemory(packets, NULL, buffer);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    MmBuildMdlForNonPagedPool(mdl);

    for (i = 0; i < PacketCount; i++) {
        ACX_RTPACKET_INIT(&packets[i]);
        packets[i].RtPacketSize = packetBytes;
    }
    WDF_MEMORY_DESCRIPTOR_INIT_MDL(&packets[0].RtPacketBuffer, mdl, bufferBytes);
    packets[0].RtPacketOffset = firstOffset;
    if (PacketCount == 2) {
        packets[1].RtPacketBuffer.Type = WdfMemoryDescriptorTypeInvalid;
        packets[1].RtPacketOffset = firstOffset + packetBytes; // == halfBytes
    }

    // Under the lock, and with the position and packet count restarted: a
    // re-allocation with a different packet size must not leave PacketsDone
    // ahead of Position / PacketFrames ("This ordering isn't guaranteed",
    // ACX streaming page).
    KeAcquireSpinLock(&context->Lock, &irql);
    context->Position = 0;
    context->PacketsDone = 0;
    context->LastPacketStartQpc = 0;
    context->Packets = packets;
    context->Buffer = buffer;
    context->Mdl = mdl;
    context->BufferBytes = bufferBytes;
    context->PacketCount = PacketCount;
    context->PacketBytes = packetBytes;
    context->FirstPacketOffset = firstOffset;
    context->PacketFrames = packetBytes / context->BlockAlign;
    KeReleaseSpinLock(&context->Lock, irql);

    *Packets = packets;
    return STATUS_SUCCESS;
}

// Stops the timer (waiting for any tick to finish), clears the stream's
// packet fields, then frees the memory. The stop and the clear happen under
// TimerMutex, and Run starts the timer only under it and only while Buffer is
// set, so once the mutex is released the timer is stopped, no tick is queued
// or running, and none can be started on this memory: the free is safe in
// any order ACX calls FreeRtPackets, ReleaseHardware, Pause and cleanup.
// Clears the stream's packet fields under the spin lock and frees the memory.
// A tick that runs after the clear finds Buffer NULL under the same lock and
// touches nothing. Callable at IRQL <= DISPATCH_LEVEL.
static VOID
ParadisoClearAndFreePackets(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    PACX_RTPACKET packets;
    PMDL mdl;
    PUCHAR buffer;
    KIRQL irql;

    KeAcquireSpinLock(&Context->Lock, &irql);
    packets = Context->Packets;
    mdl = Context->Mdl;
    buffer = Context->Buffer;
    Context->Running = FALSE;
    Context->Packets = NULL;
    Context->Mdl = NULL;
    Context->Buffer = NULL;
    Context->BufferBytes = 0;
    Context->PacketCount = 0;
    Context->PacketBytes = 0;
    Context->FirstPacketOffset = 0;
    Context->PacketFrames = 0;
    KeReleaseSpinLock(&Context->Lock, irql);

    ParadisoFreePacketMemory(packets, mdl, buffer);
}

// FreeRtPackets (PASSIVE_LEVEL): stop the timer and clear the packets under
// TimerMutex, so the timer is stopped, no tick is running and Run cannot
// restart it on this memory before it is freed.
static VOID
ParadisoReleasePackets(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    ParadisoLockTimer(Context);
    ParadisoStopTimerLocked(Context);
    ParadisoClearAndFreePackets(Context);
    ParadisoUnlockTimer(Context);
}

static VOID
ParadisoEvtStreamFreeRtPackets(_In_ ACXSTREAM Stream,
                               _In_ PACX_RTPACKET Packets,
                               _In_ ULONG PacketCount)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);

    UNREFERENCED_PARAMETER(PacketCount);

    // Free only what this stream handed out; anything else is not ours.
    if (Packets == NULL || Packets != context->Packets) {
        return;
    }
    ParadisoReleasePackets(context);
}

// The last resort for packet memory ACX did not hand back through
// EvtAcxStreamFreeRtPackets. This goes against Learn's ACX advice on
// purpose; do not move it back to the cleanup callback. acx-streaming says
// "Don't use EvtDestroyCallback, which is called only after all references
// to the object are released, which is indeterminate" and "The disposal of
// the stream's resources can be done in the driver's stream context cleanup
// (not destroy)". Gate 1 did that and got bug check 0x50 in Acx01000
// (three times, on the NtClose stream-delete path, under Verifier special
// pool): ACX's own cleanup of the stream runs after the driver's and still
// read the freed memory. That memory was identified as the ACX_RTPACKET
// array by its size and page offset only (0x28 bytes; the fault was 0x28
// before a page end). The normal free is ACX's FreeRtPackets call; a late
// free here is a delay, not a hazard.
// EvtDestroyCallback runs only "after the object's reference count has been
// decremented to zero" (Framework Object Life Cycle), so after every cleanup,
// and the context is still valid in it. By then the timer child is deleted
// (its EvtTimerFunc waited for), so no tick can touch the memory. No mutex:
// the destroy callback may run at up to DISPATCH_LEVEL
// (EVT_WDF_OBJECT_CONTEXT_DESTROY); the clear and free are spin-lock only.
static VOID
ParadisoEvtStreamDestroy(_In_ WDFOBJECT Object)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext((ACXSTREAM)Object);

    ParadisoClearAndFreePackets(context);
    ParadisoCardSetStreamState(context->IsCapture, PARADISO_STREAM_NONE);
}

static NTSTATUS
ParadisoEvtStreamSetRenderPacket(_In_ ACXSTREAM Stream,
                                 _In_ ULONG Packet,
                                 _In_ ULONG Flags,
                                 _In_ ULONG EosPacketLength)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    NTSTATUS status = STATUS_SUCCESS;
    KIRQL irql;
    ULONGLONG current;

    if ((Flags & ~PARADISO_EOS_FLAG) != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    KeAcquireSpinLock(&context->Lock, &irql);
    if (context->EndOfStream) {
        status = STATUS_INVALID_DEVICE_STATE;
    } else if (context->PacketFrames == 0) {
        status = STATUS_INVALID_DEVICE_STATE;
    } else {
        // The packet being played now (the timer reads it as it goes). While
        // paused, the current packet itself may still be written (preroll).
        // Bounds as in the EVT_ACX_STREAM_SET_RENDER_PACKET page: at most one
        // packet ahead of the one playing.
        current = context->Position / context->PacketFrames;
        if ((ULONGLONG)Packet < current || (context->Running && (ULONGLONG)Packet == current)) {
            status = STATUS_DATA_LATE_ERROR;
        } else if ((ULONGLONG)Packet > current + 1) {
            status = STATUS_DATA_OVERRUN;
        } else if ((Flags & PARADISO_EOS_FLAG) != 0) {
            if (EosPacketLength > context->PacketBytes) {
                status = STATUS_INVALID_PARAMETER;
            } else {
                context->EndOfStream = TRUE;
            }
        }
    }
    KeReleaseSpinLock(&context->Lock, irql);
    return status;
}

static NTSTATUS
ParadisoEvtStreamGetCurrentPacket(_In_ ACXSTREAM Stream, _Out_ PULONG CurrentPacket)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    KIRQL irql;

    KeAcquireSpinLock(&context->Lock, &irql);
    *CurrentPacket = context->PacketFrames != 0
                         ? (ULONG)(context->Position / context->PacketFrames)
                         : 0;
    KeReleaseSpinLock(&context->Lock, irql);
    return STATUS_SUCCESS;
}

static NTSTATUS
ParadisoEvtStreamGetCapturePacket(_In_ ACXSTREAM Stream,
                                  _Out_ PULONG LastCapturePacket,
                                  _Out_ PULONGLONG QPCPacketStart,
                                  _Out_ PBOOLEAN MoreData)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    NTSTATUS status = STATUS_SUCCESS;
    KIRQL irql;

    *LastCapturePacket = 0;
    *QPCPacketStart = 0;
    *MoreData = FALSE; // capture runs in real time

    KeAcquireSpinLock(&context->Lock, &irql);
    if (context->PacketsDone == 0) {
        status = STATUS_DEVICE_NOT_READY; // no packet completed yet
    } else {
        *LastCapturePacket = (ULONG)(context->PacketsDone - 1);
        *QPCPacketStart = (ULONGLONG)context->LastPacketStartQpc;
    }
    KeReleaseSpinLock(&context->Lock, irql);
    return status;
}

// The position as of the last tick, stamped with the QPC at which the card
// clock reached it, so position and time always agree. While paused the
// position is frozen and the stamp is now.
static NTSTATUS
ParadisoEvtStreamGetPresentationPosition(_In_ ACXSTREAM Stream,
                                         _Out_ PULONGLONG PositionInBlocks,
                                         _Out_ PULONGLONG QPCPosition)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(Stream);
    KIRQL irql;
    LONGLONG qpc;

    KeAcquireSpinLock(&context->Lock, &irql);
    *PositionInBlocks = context->Position;
    if (context->Running) {
        KeAcquireSpinLockAtDpcLevel(&ParadisoCard.Lock);
        qpc = ParadisoCardQpcAtLocked(context->StartFrame + (LONGLONG)context->Position);
        KeReleaseSpinLockFromDpcLevel(&ParadisoCard.Lock);
    } else {
        qpc = KeQueryPerformanceCounter(NULL).QuadPart;
    }
    KeReleaseSpinLock(&context->Lock, irql);
    *QPCPosition = (ULONGLONG)qpc;
    return STATUS_SUCCESS;
}
