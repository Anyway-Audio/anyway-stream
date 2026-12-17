// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 1: builds with the EWDK; not yet loaded.
//
// The RT packet stream of either endpoint (ACX streaming page).
//
// One periodic 1 ms high-resolution KMDF timer per running stream. Each tick
// reads QPC, converts it to a card frame, and moves the stream position to
// "card frame now minus the frame the run started at". Frames come from the
// clock, not from counting ticks, so a late tick adds latency, never rate
// error (design §2). Capture fills the frames it moved over with the 1 kHz
// tone, chosen by card frame; render reads nothing (the audio is discarded).
// Each packet boundary crossed is reported with AcxRtStreamNotifyPacketComplete,
// stamped with the QPC of the boundary itself (the clock inverted), not the
// QPC of the tick.
//
// Locking: the timer callback runs at DISPATCH_LEVEL; the ACX callbacks run
// at PASSIVE_LEVEL (their reference pages). Shared fields are guarded by a
// spin lock; ACX is called back (packet complete) only after it is released.

#include "paradiso.h"

// KSSTREAM_HEADER_OPTIONSF_ENDOFSTREAM, as the EVT_ACX_STREAM_SET_RENDER_PACKET
// page gives it.
#define PARADISO_EOS_FLAG 0x200u

// Upper bound on a packet: one second of the largest format. Larger requests
// are refused rather than allocated.
#define PARADISO_MAX_PACKET_BYTES (PARADISO_SAMPLE_RATE * PARADISO_CHANNELS * 4u)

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
static EVT_WDF_OBJECT_CONTEXT_CLEANUP ParadisoEvtStreamCleanup;

static ULONG
ParadisoBlockAlignOf(_In_ PARADISO_FORMAT Format)
{
    return Format == ParadisoFormatPcm16 ? PARADISO_CHANNELS * 2u : PARADISO_CHANNELS * 4u;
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
    PPARADISO_DEVICE_CONTEXT deviceContext = ParadisoGetDeviceContext(Device);
    PPARADISO_STREAM_CONTEXT streamContext;
    ACX_STREAM_CALLBACKS streamCallbacks;
    ACX_RT_STREAM_CALLBACKS rtCallbacks;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_TIMER_CONFIG timerConfig;
    ACXSTREAM stream;
    ULONG format;

    UNREFERENCED_PARAMETER(Pin); // one streaming pin per circuit, MaxStreams = 1
    UNREFERENCED_PARAMETER(VarArguments);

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
    if (AcxDataFormatGetBlockAlign(StreamFormat) != ParadisoBlockAlignOf((PARADISO_FORMAT)format)) {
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
    attributes.EvtCleanupCallback = ParadisoEvtStreamCleanup;
    status = AcxRtStreamCreate(Device, Circuit, &attributes, &StreamInit, &stream);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    streamContext = ParadisoGetStreamContext(stream);
    RtlZeroMemory(streamContext, sizeof(*streamContext));
    streamContext->IsCapture = circuitContext->IsCapture;
    streamContext->Format = (PARADISO_FORMAT)format;
    streamContext->BlockAlign = ParadisoBlockAlignOf((PARADISO_FORMAT)format);
    streamContext->Clock = deviceContext->Clock;
    KeInitializeSpinLock(&streamContext->Lock);

    // A periodic high-resolution timer: TolerableDelay must be 0, and
    // WdfTimerStart must be given a negative (relative) due time
    // (WDF_TIMER_CONFIG page).
    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, ParadisoEvtStreamTimer, (LONG)PARADISO_TICK_MS);
    timerConfig.AutomaticSerialization = FALSE;
    timerConfig.TolerableDelay = 0;
    timerConfig.UseHighResolutionTimer = WdfTrue;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = stream;
    status = WdfTimerCreate(&timerConfig, &attributes, &streamContext->Timer);
    if (!NT_SUCCESS(status)) {
        streamContext->Timer = NULL;
        return status; // ACX deletes the stream it could not finish creating
    }

    return STATUS_SUCCESS;
}

// Writes the tone for stream positions [From, To) into the packet buffer.
// Called with the lock held, at DISPATCH_LEVEL. Integer stores only.
static VOID
ParadisoFillCapture(_In_ PPARADISO_STREAM_CONTEXT Context,
                    _In_ ULONGLONG From,
                    _In_ ULONGLONG To)
{
    ULONGLONG position;

    for (position = From; position < To; position++) {
        ULONGLONG inBuffer = position % (Context->PacketFrames * Context->PacketCount);
        PUCHAR frame = Context->Buffer + Context->FirstPacketOffset + inBuffer * Context->BlockAlign;
        LONGLONG cardFrame = Context->StartFrame + (LONGLONG)position;
        ULONG phase = (ULONG)(((cardFrame % (LONGLONG)PARADISO_TONE_PERIOD) +
                               (LONGLONG)PARADISO_TONE_PERIOD) %
                              (LONGLONG)PARADISO_TONE_PERIOD);
        ULONG channel;

        for (channel = 0; channel < PARADISO_CHANNELS; channel++) {
            switch (Context->Format) {
            case ParadisoFormatFloat32:
                ((ULONG *)frame)[channel] = ParadisoToneFloatBits[phase];
                break;
            case ParadisoFormatPcm24In32:
                ((LONG *)frame)[channel] = ParadisoTonePcm24In32[phase];
                break;
            default:
                ((SHORT *)frame)[channel] = ParadisoTonePcm16[phase];
                break;
            }
        }
    }
}

static VOID
ParadisoEvtStreamTimer(_In_ WDFTIMER Timer)
{
    ACXSTREAM stream = (ACXSTREAM)WdfTimerGetParentObject(Timer);
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext(stream);
    ULONGLONG notifyPacket[PARADISO_MAX_NOTIFY_PER_TICK];
    LONGLONG notifyQpc[PARADISO_MAX_NOTIFY_PER_TICK];
    ULONG notifyCount = 0;
    ULONG i;
    LONGLONG now = KeQueryPerformanceCounter(NULL).QuadPart;

    KeAcquireSpinLockAtDpcLevel(&context->Lock);

    if (context->Running && context->Buffer != NULL && context->PacketFrames != 0) {
        LONGLONG elapsed = ParadisoClockFrameAt(&context->Clock, now) - context->StartFrame;
        ULONGLONG target = elapsed > 0 ? (ULONGLONG)elapsed : 0;

        if (target > context->Position) {
            ULONGLONG bufferFrames = context->PacketFrames * context->PacketCount;
            ULONGLONG from = context->Position;
            ULONGLONG packetsNow;

            // After a very late tick only the newest buffer's worth matters.
            if (target - from > bufferFrames) {
                from = target - bufferFrames;
            }
            if (context->IsCapture) {
                ParadisoFillCapture(context, from, target);
            }
            context->Position = target;

            packetsNow = target / context->PacketFrames;
            if (packetsNow - context->PacketsDone > PARADISO_MAX_NOTIFY_PER_TICK) {
                context->PacketsDone = packetsNow - PARADISO_MAX_NOTIFY_PER_TICK;
            }
            while (context->PacketsDone < packetsNow &&
                   notifyCount < PARADISO_MAX_NOTIFY_PER_TICK) {
                LONGLONG packetStart =
                    context->StartFrame + (LONGLONG)(context->PacketsDone * context->PacketFrames);
                context->LastPacketStartQpc = ParadisoClockQpcAt(&context->Clock, packetStart);
                notifyPacket[notifyCount] = context->PacketsDone;
                notifyQpc[notifyCount] = ParadisoClockQpcAt(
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

static VOID
ParadisoStopTimer(_In_ PPARADISO_STREAM_CONTEXT Context)
{
    if (Context->Timer != NULL) {
        // Wait = TRUE: returns after any queued tick has run. PASSIVE_LEVEL.
        (VOID)WdfTimerStop(Context->Timer, TRUE);
    }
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
    LONGLONG now;

    if (context->Timer == NULL || context->Buffer == NULL) {
        return STATUS_INVALID_DEVICE_STATE;
    }

    // Position continues from where a pause froze it: the run is re-based on
    // the card frame now (design §2, "Stream position vs card frame").
    KeAcquireSpinLock(&context->Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    context->StartFrame = ParadisoClockFrameAt(&context->Clock, now) - (LONGLONG)context->Position;
    context->Running = TRUE;
    KeReleaseSpinLock(&context->Lock, irql);

    // Negative due time = relative; required for a high-resolution timer.
    (VOID)WdfTimerStart(context->Timer, WDF_REL_TIMEOUT_IN_MS(PARADISO_TICK_MS));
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
    return STATUS_SUCCESS;
}

static NTSTATUS
ParadisoEvtStreamGetHwLatency(_In_ ACXSTREAM Stream, _Out_ ULONG *FifoSize, _Out_ ULONG *Delay)
{
    UNREFERENCED_PARAMETER(Stream);

    // No FIFO; the delay is one timer tick, the time a frame can wait before
    // the timer moves the position past it. In 100 ns units.
    *FifoSize = 0;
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
// page). PacketCount = 1 (timer driven): one page-aligned, page-sized
// buffer at offset 0, which ACX maps twice back to back (ACX streaming page);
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

    *Packets = NULL;

    if (context->Packets != NULL) {
        return STATUS_INVALID_DEVICE_STATE; // already allocated for this stream
    }
    if (PacketCount < 1 || PacketCount > 2 || PacketSize == 0 ||
        PacketSize > PARADISO_MAX_PACKET_BYTES || PacketSize % context->BlockAlign != 0) {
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

    context->Packets = packets;
    context->Buffer = buffer;
    context->Mdl = mdl;
    context->BufferBytes = bufferBytes;
    context->PacketCount = PacketCount;
    context->PacketBytes = packetBytes;
    context->FirstPacketOffset = firstOffset;
    context->PacketFrames = packetBytes / context->BlockAlign;

    *Packets = packets;
    return STATUS_SUCCESS;
}

// Clears the stream's packet fields under the lock, then frees the memory.
// After the clear the timer callback cannot reach the buffer (it checks
// Buffer under the same lock), so the free is safe even if a tick is queued.
// StopTimer is FALSE from the cleanup callback, where the timer (a child of
// the stream) may already be on its way out.
static VOID
ParadisoReleasePackets(_In_ PPARADISO_STREAM_CONTEXT Context, _In_ BOOLEAN StopTimer)
{
    PACX_RTPACKET packets;
    PMDL mdl;
    PUCHAR buffer;
    KIRQL irql;

    if (StopTimer) {
        ParadisoStopTimer(Context);
    }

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
    ParadisoReleasePackets(context, TRUE);
}

// "The driver should clean up system memory resources associated with the
// ACXSTREAM object in EvtCleanupCallback if the resources aren't already
// cleaned up" (ACX streaming page, "Stream close process").
static VOID
ParadisoEvtStreamCleanup(_In_ WDFOBJECT Object)
{
    PPARADISO_STREAM_CONTEXT context = ParadisoGetStreamContext((ACXSTREAM)Object);

    ParadisoReleasePackets(context, FALSE);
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
        // The packet being played now (stage 1 reads nothing from it).
        current = context->Position / context->PacketFrames;
        if ((ULONGLONG)Packet < current || (context->Running && (ULONGLONG)Packet == current)) {
            status = STATUS_DATA_LATE_ERROR;
        } else if ((ULONGLONG)Packet >= current + context->PacketCount + 1) {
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
        qpc = ParadisoClockQpcAt(&context->Clock,
                                 context->StartFrame + (LONGLONG)context->Position);
    } else {
        qpc = KeQueryPerformanceCounter(NULL).QuadPart;
    }
    KeReleaseSpinLock(&context->Lock, irql);
    *QPCPosition = (ULONGLONG)qpc;
    return STATUS_SUCCESS;
}
