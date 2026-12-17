// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 1: builds with the EWDK; not yet loaded.
//
// The RT packet stream of either endpoint (ACX streaming page).
//
// One periodic 1 ms high-resolution KMDF timer per running stream. Each tick
// reads QPC, converts it to a card frame, and moves the stream position to
// "card frame now minus the frame the run started at". Frames come from the
// clock, not from counting ticks, so a late tick adds latency, never rate
// error (design §2). Capture fills the frames it moved over, chosen by card
// frame: the 1 kHz tone on the left, the frame ramp on the right; render
// reads nothing (the audio is discarded).
// Each packet boundary crossed is reported with AcxRtStreamNotifyPacketComplete,
// stamped with the QPC of the boundary itself (the clock inverted), not the
// QPC of the tick.
//
// Locking: the timer callback runs at DISPATCH_LEVEL; the ACX callbacks run
// at PASSIVE_LEVEL (their reference pages). Shared fields are guarded by a
// spin lock; ACX is called back (packet complete) only after it is released.

#include "anyway.h"

// KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM, as the EVT_ACX_STREAM_SET_RENDER_PACKET
// page gives it.
#define ANYWAY_EOS_FLAG 0x200u

// Upper bound on a packet: one second of the largest format. Larger requests
// are refused rather than allocated.
#define ANYWAY_MAX_PACKET_BYTES (ANYWAY_SAMPLE_RATE * ANYWAY_CHANNELS * 4u)

static const GUID AnywayModeRaw = {STATIC_AUDIO_SIGNALPROCESSINGMODE_RAW};
static const GUID AnywayModeDefaultStream = {STATIC_AUDIO_SIGNALPROCESSINGMODE_DEFAULT};

static EVT_ACX_STREAM_PREPARE_HARDWARE AnywayEvtStreamPrepareHardware;
static EVT_ACX_STREAM_RELEASE_HARDWARE AnywayEvtStreamReleaseHardware;
static EVT_ACX_STREAM_RUN AnywayEvtStreamRun;
static EVT_ACX_STREAM_PAUSE AnywayEvtStreamPause;
static EVT_ACX_STREAM_GET_HW_LATENCY AnywayEvtStreamGetHwLatency;
static EVT_ACX_STREAM_ALLOCATE_RTPACKETS AnywayEvtStreamAllocateRtPackets;
static EVT_ACX_STREAM_FREE_RTPACKETS AnywayEvtStreamFreeRtPackets;
static EVT_ACX_STREAM_SET_RENDER_PACKET AnywayEvtStreamSetRenderPacket;
static EVT_ACX_STREAM_GET_CURRENT_PACKET AnywayEvtStreamGetCurrentPacket;
static EVT_ACX_STREAM_GET_CAPTURE_PACKET AnywayEvtStreamGetCapturePacket;
static EVT_ACX_STREAM_GET_PRESENTATION_POSITION AnywayEvtStreamGetPresentationPosition;
static EVT_WDF_TIMER AnywayEvtStreamTimer;
static EVT_WDF_OBJECT_CONTEXT_DESTROY AnywayEvtStreamDestroy;
static EVT_WDF_OBJECT_CONTEXT_CLEANUP AnywayEvtTimerCleanup;

static ULONG
AnywayBlockAlignOf(_In_ ANYWAY_FORMAT Format)
{
    return Format == AnywayFormatPcm16 ? ANYWAY_CHANNELS * 2u : ANYWAY_CHANNELS * 4u;
}

NTSTATUS
AnywayEvtCircuitCreateStream(_In_ WDFDEVICE Device,
                               _In_ ACXCIRCUIT Circuit,
                               _In_ ACXPIN Pin,
                               _In_ PACXSTREAM_INIT StreamInit,
                               _In_ ACXDATAFORMAT StreamFormat,
                               _In_ const GUID *SignalProcessingMode,
                               _In_ ACXOBJECTBAG VarArguments)
{
    NTSTATUS status;
    PANYWAY_CIRCUIT_CONTEXT circuitContext = AnywayGetCircuitContext(Circuit);
    PANYWAY_DEVICE_CONTEXT deviceContext = AnywayGetDeviceContext(Device);
    PANYWAY_STREAM_CONTEXT streamContext;
    ACX_STREAM_CALLBACKS streamCallbacks;
    ACX_RT_STREAM_CALLBACKS rtCallbacks;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_TIMER_CONFIG timerConfig;
    WDFTIMER timer;
    ACXSTREAM stream;
    ULONG format;

    UNREFERENCED_PARAMETER(Pin); // one streaming pin per circuit, MaxStreams = 1
    UNREFERENCED_PARAMETER(VarArguments);

    // RtlEqualMemory, not IsEqualGUID: guiddef.h's IsEqualGUID takes
    // pointers in C and references in C++, and these files stay valid as both.
    if (SignalProcessingMode != NULL &&
        !RtlEqualMemory(SignalProcessingMode, &AnywayModeRaw, sizeof(GUID)) &&
        !RtlEqualMemory(SignalProcessingMode, &AnywayModeDefaultStream, sizeof(GUID))) {
        return STATUS_NOT_SUPPORTED;
    }

    // Only the three formats this circuit offered.
    for (format = 0; format < AnywayFormatCount; format++) {
        if (circuitContext->Formats[format] != NULL &&
            AcxDataFormatIsEqual(StreamFormat, circuitContext->Formats[format])) {
            break;
        }
    }
    if (format == AnywayFormatCount) {
        return STATUS_NOT_SUPPORTED;
    }
    if (AcxDataFormatGetBlockAlign(StreamFormat) != AnywayBlockAlignOf((ANYWAY_FORMAT)format)) {
        return STATUS_NOT_SUPPORTED;
    }

    ACX_STREAM_CALLBACKS_INIT(&streamCallbacks);
    streamCallbacks.EvtAcxStreamPrepareHardware = AnywayEvtStreamPrepareHardware;
    streamCallbacks.EvtAcxStreamReleaseHardware = AnywayEvtStreamReleaseHardware;
    streamCallbacks.EvtAcxStreamRun = AnywayEvtStreamRun;
    streamCallbacks.EvtAcxStreamPause = AnywayEvtStreamPause;
    status = AcxStreamInitAssignAcxStreamCallbacks(StreamInit, &streamCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_RT_STREAM_CALLBACKS_INIT(&rtCallbacks);
    rtCallbacks.EvtAcxStreamGetHwLatency = AnywayEvtStreamGetHwLatency;
    rtCallbacks.EvtAcxStreamAllocateRtPackets = AnywayEvtStreamAllocateRtPackets;
    rtCallbacks.EvtAcxStreamFreeRtPackets = AnywayEvtStreamFreeRtPackets;
    rtCallbacks.EvtAcxStreamGetCurrentPacket = AnywayEvtStreamGetCurrentPacket;
    rtCallbacks.EvtAcxStreamGetPresentationPosition = AnywayEvtStreamGetPresentationPosition;
    if (circuitContext->IsCapture) {
        rtCallbacks.EvtAcxStreamGetCapturePacket = AnywayEvtStreamGetCapturePacket;
    } else {
        rtCallbacks.EvtAcxStreamSetRenderPacket = AnywayEvtStreamSetRenderPacket;
    }
    status = AcxStreamInitAssignAcxRtStreamCallbacks(StreamInit, &rtCallbacks);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // Packet completions are signalled (event-driven streaming).
    AcxStreamInitSetAcxRtStreamSupportsNotifications(StreamInit);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, ANYWAY_STREAM_CONTEXT);
    attributes.EvtDestroyCallback = AnywayEvtStreamDestroy;
    status = AcxRtStreamCreate(Device, Circuit, &attributes, &StreamInit, &stream);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    streamContext = AnywayGetStreamContext(stream);
    RtlZeroMemory(streamContext, sizeof(*streamContext));
    streamContext->IsCapture = circuitContext->IsCapture;
    streamContext->Format = (ANYWAY_FORMAT)format;
    streamContext->BlockAlign = AnywayBlockAlignOf((ANYWAY_FORMAT)format);
    streamContext->Clock = deviceContext->Clock;
    KeInitializeSpinLock(&streamContext->Lock);
    KeInitializeMutex(&streamContext->TimerMutex, 0);

    // A periodic high-resolution timer: TolerableDelay must be 0, and
    // WdfTimerStart must be given a negative (relative) due time
    // (WDF_TIMER_CONFIG page).
    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, AnywayEvtStreamTimer, (LONG)ANYWAY_TICK_MS);
    timerConfig.AutomaticSerialization = FALSE;
    timerConfig.TolerableDelay = 0;
    timerConfig.UseHighResolutionTimer = WdfTrue;
    // The timer carries its stream in its own context (ANYWAY_TIMER_CONTEXT):
    // its cleanup cannot reach the stream through its parent.
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, ANYWAY_TIMER_CONTEXT);
    attributes.ParentObject = stream;
    attributes.EvtCleanupCallback = AnywayEvtTimerCleanup;
    status = WdfTimerCreate(&timerConfig, &attributes, &timer);
    if (!NT_SUCCESS(status)) {
        streamContext->Timer = NULL;
        return status; // ACX deletes the stream it could not finish creating
    }
    // Set before anything can start the timer (Run needs streamContext->Timer).
    AnywayGetTimerContext(timer)->StreamHandle = stream;
    AnywayGetTimerContext(timer)->Stream = streamContext;
    streamContext->Timer = timer;

    return STATUS_SUCCESS;
}

// The right channel's ramp value for ramp index 0..ANYWAY_RAMP_PERIOD-1, as
// a signed 24-bit sample: (index - period/2) * step. It rises by exactly
// ANYWAY_RAMP_STEP_24 per card frame and falls back once a period.
static LONG
AnywayRamp24(_In_ ULONG RampIndex)
{
    return ((LONG)RampIndex - (LONG)(ANYWAY_RAMP_PERIOD / 2u)) * (LONG)ANYWAY_RAMP_STEP_24;
}

// The IEEE 754 single-precision bit pattern of Value / 2^23, for |Value| <
// 2^24, with integer operations only (the driver does no floating point).
// Such values are exact in a float's 24-bit significand.
static ULONG
AnywayFloatBitsOf24(_In_ LONG Value)
{
    ULONG sign = Value < 0 ? 0x80000000u : 0u;
    ULONG magnitude = (ULONG)(Value < 0 ? -Value : Value);
    LONG top = 23; // bit index of the leading one

    if (magnitude == 0) {
        return 0;
    }
    while ((magnitude & (1u << top)) == 0) {
        top--;
    }
    // value = 1.f * 2^(top - 23); exponent field = 127 + top - 23.
    return sign | ((ULONG)(127 + top - 23) << 23) | ((magnitude << (23 - top)) & 0x007FFFFFu);
}

// Writes the capture signal for stream positions [From, To) into the packet buffer.
// Called with the lock held, at DISPATCH_LEVEL. Integer stores only.
static VOID
AnywayFillCapture(_In_ PANYWAY_STREAM_CONTEXT Context,
                    _In_ ULONGLONG From,
                    _In_ ULONGLONG To)
{
    ULONGLONG position;

    for (position = From; position < To; position++) {
        ULONGLONG inBuffer = position % (Context->PacketFrames * Context->PacketCount);
        PUCHAR frame = Context->Buffer + Context->FirstPacketOffset + inBuffer * Context->BlockAlign;
        LONGLONG cardFrame = Context->StartFrame + (LONGLONG)position;
        ULONG phase = (ULONG)(((cardFrame % (LONGLONG)ANYWAY_TONE_PERIOD) +
                               (LONGLONG)ANYWAY_TONE_PERIOD) %
                              (LONGLONG)ANYWAY_TONE_PERIOD);
        ULONG rampIndex = (ULONG)(((cardFrame % (LONGLONG)ANYWAY_RAMP_PERIOD) +
                                   (LONGLONG)ANYWAY_RAMP_PERIOD) %
                                  (LONGLONG)ANYWAY_RAMP_PERIOD);
        LONG ramp24 = AnywayRamp24(rampIndex);

        // Left: the 1 kHz tone. Right: the frame ramp.
        switch (Context->Format) {
        case AnywayFormatFloat32:
            ((ULONG *)frame)[0] = AnywayToneFloatBits[phase];
            ((ULONG *)frame)[1] = AnywayFloatBitsOf24(ramp24);
            break;
        case AnywayFormatPcm24In32:
            ((LONG *)frame)[0] = AnywayTonePcm24In32[phase];
            ((LONG *)frame)[1] = ramp24 * 256; // 24 valid bits in the top three bytes
            break;
        default:
            ((SHORT *)frame)[0] = AnywayTonePcm16[phase];
            ((SHORT *)frame)[1] = (SHORT)(ramp24 / 256); // 16-bit: coarser than one step
            break;
        }
    }
}

static VOID
AnywayEvtStreamTimer(_In_ WDFTIMER Timer)
{
    PANYWAY_TIMER_CONTEXT timerContext = AnywayGetTimerContext(Timer);
    ACXSTREAM stream = timerContext->StreamHandle;
    PANYWAY_STREAM_CONTEXT context = timerContext->Stream;
    ULONGLONG notifyPacket[ANYWAY_MAX_NOTIFY_PER_TICK];
    LONGLONG notifyQpc[ANYWAY_MAX_NOTIFY_PER_TICK];
    ULONG notifyCount = 0;
    ULONG i;
    LONGLONG now = KeQueryPerformanceCounter(NULL).QuadPart;

    KeAcquireSpinLockAtDpcLevel(&context->Lock);

    if (context->Running && context->Buffer != NULL && context->PacketFrames != 0) {
        LONGLONG elapsed = AnywayClockFrameAt(&context->Clock, now) - context->StartFrame;
        ULONGLONG target = elapsed > 0 ? (ULONGLONG)elapsed : 0;

        if (target > context->Position) {
            ULONGLONG bufferFrames = context->PacketFrames * context->PacketCount;
            ULONGLONG from = context->Position;
            ULONGLONG packetsNow;
            ULONGLONG maxNotify = context->PacketCount < ANYWAY_MAX_NOTIFY_PER_TICK
                                      ? context->PacketCount
                                      : ANYWAY_MAX_NOTIFY_PER_TICK;

            // After a very late tick only the newest buffer's worth matters.
            if (target - from > bufferFrames) {
                from = target - bufferFrames;
            }
            if (context->IsCapture) {
                AnywayFillCapture(context, from, target);
            }
            context->Position = target;

            packetsNow = target / context->PacketFrames;
            if (packetsNow - context->PacketsDone > maxNotify) {
                context->PacketsDone = packetsNow - maxNotify;
            }
            while (context->PacketsDone < packetsNow && notifyCount < maxNotify) {
                LONGLONG packetStart =
                    context->StartFrame + (LONGLONG)(context->PacketsDone * context->PacketFrames);
                context->LastPacketStartQpc = AnywayClockQpcAt(&context->Clock, packetStart);
                notifyPacket[notifyCount] = context->PacketsDone;
                notifyQpc[notifyCount] = AnywayClockQpcAt(
                    &context->Clock, packetStart + (LONGLONG)context->PacketFrames);
                notifyCount++;
                context->PacketsDone++;
            }
        }
    }

    KeReleaseSpinLockFromDpcLevel(&context->Lock);

    // Allowed at DISPATCH_LEVEL (AcxRtStreamNotifyPacketComplete page).
    for (i = 0; i < notifyCount; i++) {
        (VOID)AcxRtStreamNotifyPacketComplete(stream, notifyPacket[i], (ULONGLONG)notifyQpc[i]);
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
AnywayLockTimer(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    (VOID)KeWaitForSingleObject(&Context->TimerMutex, Executive, KernelMode, FALSE, NULL);
}

static VOID
AnywayUnlockTimer(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    (VOID)KeReleaseMutex(&Context->TimerMutex, FALSE);
}

// Caller holds TimerMutex.
static VOID
AnywayStopTimerLocked(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    if (Context->TimerArmed && Context->Timer != NULL) {
        (VOID)WdfTimerStop(Context->Timer, TRUE);
    }
    Context->TimerArmed = FALSE;
}

static VOID
AnywayStopTimer(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    AnywayLockTimer(Context);
    AnywayStopTimerLocked(Context);
    AnywayUnlockTimer(Context);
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
AnywayEvtTimerCleanup(_In_ WDFOBJECT Object)
{
    // Not WdfTimerGetParentObject: it returns NULL here while the stream is
    // being deleted (gate 1, bug check 0x10D/4). The stream context is still
    // valid: a child's cleanup runs before its parent's.
    PANYWAY_STREAM_CONTEXT context = AnywayGetTimerContext((WDFTIMER)Object)->Stream;

    AnywayLockTimer(context);
    context->TimerArmed = FALSE;
    context->Timer = NULL;
    AnywayUnlockTimer(context);
}

static NTSTATUS
AnywayEvtStreamPrepareHardware(_In_ ACXSTREAM Stream)
{
    UNREFERENCED_PARAMETER(Stream);
    return STATUS_SUCCESS; // nothing to reserve: there is no hardware
}

static NTSTATUS
AnywayEvtStreamReleaseHardware(_In_ ACXSTREAM Stream)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    KIRQL irql;

    AnywayStopTimer(context);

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
AnywayEvtStreamRun(_In_ ACXSTREAM Stream)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    KIRQL irql;
    LONGLONG now;

    AnywayLockTimer(context);
    if (context->Timer == NULL || context->Buffer == NULL) {
        AnywayUnlockTimer(context);
        return STATUS_INVALID_DEVICE_STATE;
    }

    // Position continues from where a pause froze it: the run is re-based on
    // the card frame now (design §2, "Stream position vs card frame").
    KeAcquireSpinLock(&context->Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    context->StartFrame = AnywayClockFrameAt(&context->Clock, now) - (LONGLONG)context->Position;
    context->Running = TRUE;
    KeReleaseSpinLock(&context->Lock, irql);

    // Negative due time = relative; required for a high-resolution timer.
    // Started under TimerMutex, so no stop can run between the flag and the start.
    context->TimerArmed = TRUE;
    (VOID)WdfTimerStart(context->Timer, WDF_REL_TIMEOUT_IN_MS(ANYWAY_TICK_MS));
    AnywayUnlockTimer(context);
    return STATUS_SUCCESS;
}

static NTSTATUS
AnywayEvtStreamPause(_In_ ACXSTREAM Stream)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    KIRQL irql;

    AnywayStopTimer(context);

    KeAcquireSpinLock(&context->Lock, &irql);
    context->Running = FALSE;
    KeReleaseSpinLock(&context->Lock, irql);
    return STATUS_SUCCESS;
}

static NTSTATUS
AnywayEvtStreamGetHwLatency(_In_ ACXSTREAM Stream, _Out_ ULONG *FifoSize, _Out_ ULONG *Delay)
{
    UNREFERENCED_PARAMETER(Stream);

    // No FIFO; the delay is one timer tick, the time a frame can wait before
    // the timer moves the position past it. In 100 ns units.
    *FifoSize = 0;
    *Delay = ANYWAY_TICK_MS * 10000u;
    return STATUS_SUCCESS;
}

// Releases whatever EvtAcxStreamAllocateRtPackets allocated. Safe on a
// partly built set. The caller has made sure the timer no longer runs.
static VOID
AnywayFreePacketMemory(_In_opt_ PACX_RTPACKET Packets, _In_opt_ PMDL Mdl, _In_opt_ PUCHAR Buffer)
{
    if (Mdl != NULL) {
        IoFreeMdl(Mdl);
    }
    if (Buffer != NULL) {
        ExFreePoolWithTag(Buffer, ANYWAY_POOL_TAG);
    }
    if (Packets != NULL) {
        ExFreePoolWithTag(Packets, ANYWAY_POOL_TAG);
    }
}

// Packet layout. PacketCount = 2 (event driven): one allocation of two
// whole-page halves; packet 0 ends exactly at the middle page boundary and
// packet 1 starts there, so the two are contiguous, and the second
// ACX_RTPACKET carries no memory of its own (WdfMemoryDescriptorTypeInvalid)
// with its offset just after packet 0 (EVT_ACX_STREAM_ALLOCATE_RTPACKETS
// page). PacketCount = 1 (timer driven): one page-aligned, page-sized
// buffer at offset 0, which ACX maps twice back to back (ACX streaming page);
// the packet is the whole buffer.
//
// The memory is POOL_FLAG_NON_PAGED (no-execute) and zeroed by ExAllocatePool2,
// so the user-mode mapping of whole pages shows no stale kernel data.
static NTSTATUS
AnywayEvtStreamAllocateRtPackets(_In_ ACXSTREAM Stream,
                                   _In_ ULONG PacketCount,
                                   _In_ ULONG PacketSize,
                                   _Out_ PACX_RTPACKET *Packets)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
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
        PacketSize > ANYWAY_MAX_PACKET_BYTES || PacketSize % context->BlockAlign != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    halfBytes = (ULONG)ROUND_TO_PAGES(PacketSize); // cannot overflow: PacketSize is capped
    if (PacketCount == 1) {
        bufferBytes = halfBytes;
        packetBytes = halfBytes;
        firstOffset = 0;
        // Every offered format's frame (4 or 8 bytes) divides a page, so the
        // rounded-up packet is still a whole number of frames.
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
                                             ANYWAY_POOL_TAG);
    if (packets == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    // PAGE_SIZE or more from ExAllocatePool2 is page aligned (its page).
    buffer = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, bufferBytes, ANYWAY_POOL_TAG);
    if (buffer == NULL || BYTE_OFFSET(buffer) != 0) {
        AnywayFreePacketMemory(packets, NULL, buffer);
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    mdl = IoAllocateMdl(buffer, bufferBytes, FALSE, FALSE, NULL);
    if (mdl == NULL) {
        AnywayFreePacketMemory(packets, NULL, buffer);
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
AnywayClearAndFreePackets(_In_ PANYWAY_STREAM_CONTEXT Context)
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

    AnywayFreePacketMemory(packets, mdl, buffer);
}

// FreeRtPackets (PASSIVE_LEVEL): stop the timer and clear the packets under
// TimerMutex, so the timer is stopped, no tick is running and Run cannot
// restart it on this memory before it is freed.
static VOID
AnywayReleasePackets(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    AnywayLockTimer(Context);
    AnywayStopTimerLocked(Context);
    AnywayClearAndFreePackets(Context);
    AnywayUnlockTimer(Context);
}

static VOID
AnywayEvtStreamFreeRtPackets(_In_ ACXSTREAM Stream,
                               _In_ PACX_RTPACKET Packets,
                               _In_ ULONG PacketCount)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);

    UNREFERENCED_PARAMETER(PacketCount);

    // Free only what this stream handed out; anything else is not ours.
    if (Packets == NULL || Packets != context->Packets) {
        return;
    }
    AnywayReleasePackets(context);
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
AnywayEvtStreamDestroy(_In_ WDFOBJECT Object)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext((ACXSTREAM)Object);

    AnywayClearAndFreePackets(context);
}

static NTSTATUS
AnywayEvtStreamSetRenderPacket(_In_ ACXSTREAM Stream,
                                 _In_ ULONG Packet,
                                 _In_ ULONG Flags,
                                 _In_ ULONG EosPacketLength)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    NTSTATUS status = STATUS_SUCCESS;
    KIRQL irql;
    ULONGLONG current;

    if ((Flags & ~ANYWAY_EOS_FLAG) != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    KeAcquireSpinLock(&context->Lock, &irql);
    if (context->EndOfStream) {
        status = STATUS_INVALID_DEVICE_STATE;
    } else if (context->PacketFrames == 0) {
        status = STATUS_INVALID_DEVICE_STATE;
    } else {
        // The packet being played now (stage 1 reads nothing from it). While
        // paused, the current packet itself may still be written (preroll).
        // Bounds as in the EVT_ACX_STREAM_SET_RENDER_PACKET page: at most one
        // packet ahead of the one playing.
        current = context->Position / context->PacketFrames;
        if ((ULONGLONG)Packet < current || (context->Running && (ULONGLONG)Packet == current)) {
            status = STATUS_DATA_LATE_ERROR;
        } else if ((ULONGLONG)Packet > current + 1) {
            status = STATUS_DATA_OVERRUN;
        } else if ((Flags & ANYWAY_EOS_FLAG) != 0) {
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
AnywayEvtStreamGetCurrentPacket(_In_ ACXSTREAM Stream, _Out_ PULONG CurrentPacket)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    KIRQL irql;

    KeAcquireSpinLock(&context->Lock, &irql);
    *CurrentPacket = context->PacketFrames != 0
                         ? (ULONG)(context->Position / context->PacketFrames)
                         : 0;
    KeReleaseSpinLock(&context->Lock, irql);
    return STATUS_SUCCESS;
}

static NTSTATUS
AnywayEvtStreamGetCapturePacket(_In_ ACXSTREAM Stream,
                                  _Out_ PULONG LastCapturePacket,
                                  _Out_ PULONGLONG QPCPacketStart,
                                  _Out_ PBOOLEAN MoreData)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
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
AnywayEvtStreamGetPresentationPosition(_In_ ACXSTREAM Stream,
                                         _Out_ PULONGLONG PositionInBlocks,
                                         _Out_ PULONGLONG QPCPosition)
{
    PANYWAY_STREAM_CONTEXT context = AnywayGetStreamContext(Stream);
    KIRQL irql;
    LONGLONG qpc;

    KeAcquireSpinLock(&context->Lock, &irql);
    *PositionInBlocks = context->Position;
    if (context->Running) {
        qpc = AnywayClockQpcAt(&context->Clock,
                                 context->StartFrame + (LONGLONG)context->Position);
    } else {
        qpc = KeQueryPerformanceCounter(NULL).QuadPart;
    }
    KeReleaseSpinLock(&context->Lock, irql);
    *QPCPosition = (ULONGLONG)qpc;
    return STATUS_SUCCESS;
}
