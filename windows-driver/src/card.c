// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 2: the card.
//
// The card's state is one global (ANYWAY_CARD, anyway.h): the card
// clock, the configuration read at each start, and the owner's attachment.
// The clock is the layout crate's CardClock (Rust, layout.h), on QPC. It
// starts at frame 0 when the device starts and runs, never restarting,
// until the device stops (design note §2). Whoever needs the card's time
// steps it under the card lock first: each stream tick (1 ms while a stream
// runs, on the copy thread) and the idle timer (every ANYWAY_IDLE_MS, always while started).
// CardClock gives the same timeline however often it is stepped. Each step
// with an owner attached reads the owner's clock target (the Rust core
// validates it and ignores a stale one) and publishes the card time and
// status into the region.

#include "anyway.h"

ANYWAY_CARD AnywayCard;

// The Rust core uses f64 (the card clock) and f32 (samples) on SSE, which
// the x64 kernel allows without saving state ("Floating-point support for
// 64-bit drivers", Learn). Compilers that target the MSVC ABI mark any
// object that uses floating point with a reference to the symbol _fltused,
// which the user-mode C runtime defines; a driver links no C runtime, so
// the driver defines it. Its value is never read.
#ifdef __cplusplus
extern "C"
#endif
int _fltused = 0;

static EVT_WDF_TIMER AnywayEvtIdleTimer;
static KSTART_ROUTINE AnywayWorker;

// Declared in ntifs.h, which this driver does not include (Learn,
// ZwWaitForSingleObject: "Header ntifs.h"; kernel mode, PASSIVE_LEVEL).
NTSYSAPI NTSTATUS NTAPI ZwWaitForSingleObject(_In_ HANDLE Handle, _In_ BOOLEAN Alertable,
                                              _In_opt_ PLARGE_INTEGER Timeout);

// Card frames from the registry: the driver's service Parameters key,
// values "Inputs", "Outputs" (2..PK_MAX_CHANNELS), "InputLead" and
// "OutputLag" (0..PK_MAX_TIMING_FRAMES). A missing or out-of-range value
// takes its default (design note §4, "Registry"). Read at PASSIVE_LEVEL at
// each start, so a change takes effect at the next device restart.
static ULONG
AnywayReadValue(_In_opt_ WDFKEY Key, _In_ PCUNICODE_STRING Name, _In_ ULONG Low, _In_ ULONG High,
                  _In_ ULONG Default)
{
    ULONG value = 0;

    if (Key == NULL || !NT_SUCCESS(WdfRegistryQueryULong(Key, Name, &value)) || value < Low ||
        value > High) {
        return Default;
    }
    return value;
}

static VOID
AnywayReadConfig(_In_ WDFDEVICE Fdo)
{
    DECLARE_CONST_UNICODE_STRING(inputsName, L"Inputs");
    DECLARE_CONST_UNICODE_STRING(outputsName, L"Outputs");
    DECLARE_CONST_UNICODE_STRING(leadName, L"InputLead");
    DECLARE_CONST_UNICODE_STRING(lagName, L"OutputLag");
    WDFKEY key = NULL;

    if (!NT_SUCCESS(WdfDriverOpenParametersRegistryKey(WdfDeviceGetDriver(Fdo), KEY_READ,
                                                       WDF_NO_OBJECT_ATTRIBUTES, &key))) {
        key = NULL;
    }
    AnywayCard.Inputs = AnywayReadValue(key, &inputsName, PK_MIN_CHANNELS, PK_MAX_CHANNELS,
                                            ANYWAY_DEFAULT_CHANNELS);
    AnywayCard.Outputs = AnywayReadValue(key, &outputsName, PK_MIN_CHANNELS, PK_MAX_CHANNELS,
                                             ANYWAY_DEFAULT_CHANNELS);
    AnywayCard.InputLead =
        AnywayReadValue(key, &leadName, 0, PK_MAX_TIMING_FRAMES, ANYWAY_DEFAULT_INPUT_LEAD);
    AnywayCard.OutputLag =
        AnywayReadValue(key, &lagName, 0, PK_MAX_TIMING_FRAMES, ANYWAY_DEFAULT_OUTPUT_LAG);
    if (key != NULL) {
        WdfRegistryClose(key);
    }
}

// From DriverEntry, once.
VOID
AnywayCardInitialize(VOID)
{
    LARGE_INTEGER frequency;

    RtlZeroMemory(&AnywayCard, sizeof(AnywayCard));
    KeInitializeSpinLock(&AnywayCard.Lock);
    KeInitializeEvent(&AnywayCard.WorkEvent, SynchronizationEvent, FALSE);
    (VOID)KeQueryPerformanceCounter(&frequency);
    // Fixed at boot and never zero; guard anyway.
    AnywayCard.QpcFrequency = frequency.QuadPart > 0 ? frequency.QuadPart : 1;
    AnywayCard.Inputs = ANYWAY_DEFAULT_CHANNELS;
    AnywayCard.Outputs = ANYWAY_DEFAULT_CHANNELS;
}

// From EvtDriverDeviceAdd, after the FDO exists: claims the card for this
// device, makes the idle timer and the control device. Only one device:
// a second one fails here.
NTSTATUS
AnywayCardDeviceAdd(_In_ WDFDEVICE Fdo)
{
    NTSTATUS status;
    WDF_TIMER_CONFIG timerConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDEVICE control;
    WDFTIMER idleTimer;

    if (AnywayCard.Fdo != NULL) {
        return STATUS_DEVICE_CONFIGURATION_ERROR;
    }

    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, AnywayEvtIdleTimer, ANYWAY_IDLE_MS);
    timerConfig.AutomaticSerialization = FALSE;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Fdo;
    status = WdfTimerCreate(&timerConfig, &attributes, &idleTimer);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = AnywayControlCreate(WdfDeviceGetDriver(Fdo), &control);
    if (!NT_SUCCESS(status)) {
        return status; // the FDO's deletion deletes the timer
    }
    AnywayCard.IdleTimer = idleTimer;
    AnywayCard.Control = control;
    AnywayCard.Fdo = Fdo;
    return STATUS_SUCCESS;
}

// The copy thread: one pass ticks every registered stream (stream.c,
// AnywayStreamTick), then completes the ATTACH a detach handed over, if
// any. Completing only here, between copies, is what keeps the region
// mapped while a copy uses it. Returns TRUE when the thread should end:
// asked to stop and nothing left to complete.
static BOOLEAN
AnywayWorkerPass(VOID)
{
    ULONG i;
    KIRQL irql;
    WDFREQUEST request;
    NTSTATUS status;
    BOOLEAN stop;

    for (i = 0; i < 2; i++) {
        PANYWAY_STREAM_CONTEXT context = NULL;
        ACXSTREAM stream = NULL;

        // The rundown reference is taken under the card lock, so an
        // unregister (which clears the entry under the same lock and then
        // waits) either sees it or prevents it.
        KeAcquireSpinLock(&AnywayCard.Lock, &irql);
        if (AnywayCard.Streams[i] != NULL &&
            ExAcquireRundownProtection(&AnywayCard.Streams[i]->TickRundown)) {
            context = AnywayCard.Streams[i];
            stream = AnywayCard.StreamHandles[i];
        }
        KeReleaseSpinLock(&AnywayCard.Lock, irql);
        if (context != NULL) {
            AnywayStreamTick(context, stream);
            ExReleaseRundownProtection(&context->TickRundown);
        }
    }

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    request = AnywayCard.CompleteRequest;
    status = AnywayCard.CompleteStatus;
    AnywayCard.CompleteRequest = NULL;
    if (request != NULL) {
        pk_slot_drained(&AnywayCard.Slot);
    }
    stop = AnywayCard.WorkerStop && AnywayCard.Slot.State != PK_SLOT_DRAINING;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    if (request != NULL) {
        // Unlocks the region's pages and drops the system mapping.
        WdfRequestComplete(request, status);
    }
    return stop;
}

static VOID
AnywayWorker(_In_ PVOID StartContext)
{
    UNREFERENCED_PARAMETER(StartContext);

    (VOID)KeSetPriorityThread(KeGetCurrentThread(), ANYWAY_WORKER_PRIORITY);
    for (;;) {
        (VOID)KeWaitForSingleObject(&AnywayCard.WorkEvent, Executive, KernelMode, FALSE, NULL);
        if (AnywayWorkerPass()) {
            break;
        }
    }
    PsTerminateSystemThread(STATUS_SUCCESS);
}

// Wakes the copy thread. IRQL <= DISPATCH_LEVEL.
VOID
AnywayCardWake(VOID)
{
    (VOID)KeSetEvent(&AnywayCard.WorkEvent, IO_NO_INCREMENT, FALSE);
}

// From Run (PASSIVE_LEVEL): the copy thread ticks this stream from now on.
VOID
AnywayCardRegisterStream(_In_ PANYWAY_STREAM_CONTEXT Context, _In_ ACXSTREAM Stream)
{
    KIRQL irql;
    ULONG index = Context->IsCapture ? 1u : 0u;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.Streams[index] = Context;
    AnywayCard.StreamHandles[index] = Stream;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
}

// PASSIVE_LEVEL: the copy thread no longer ticks this stream, and no tick
// of it is running when this returns. Safe to call more than once.
VOID
AnywayCardUnregisterStream(_In_ PANYWAY_STREAM_CONTEXT Context)
{
    KIRQL irql;
    ULONG index = Context->IsCapture ? 1u : 0u;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    if (AnywayCard.Streams[index] == Context) {
        AnywayCard.Streams[index] = NULL;
        AnywayCard.StreamHandles[index] = NULL;
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    ExWaitForRundownProtectionRelease(&Context->TickRundown);
    ExReInitializeRundownProtection(&Context->TickRundown);
}

// Starts the copy thread (PASSIVE_LEVEL).
static NTSTATUS
AnywayStartWorker(VOID)
{
    NTSTATUS status;
    HANDLE handle;
    OBJECT_ATTRIBUTES attributes;
    PKTHREAD thread = NULL;
    KIRQL irql;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.WorkerStop = FALSE;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    KeClearEvent(&AnywayCard.WorkEvent);

    InitializeObjectAttributes(&attributes, NULL, OBJ_KERNEL_HANDLE, NULL, NULL);
    status = PsCreateSystemThread(&handle, THREAD_ALL_ACCESS, &attributes, NULL, NULL,
                                  AnywayWorker, NULL);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    status = ObReferenceObjectByHandle(handle, THREAD_ALL_ACCESS, *PsThreadType, KernelMode,
                                       (PVOID *)&thread, NULL);
    if (!NT_SUCCESS(status)) {
        // Cannot wait on the object without a reference: stop it through
        // its handle instead.
        KeAcquireSpinLock(&AnywayCard.Lock, &irql);
        AnywayCard.WorkerStop = TRUE;
        KeReleaseSpinLock(&AnywayCard.Lock, irql);
        AnywayCardWake();
        (VOID)ZwWaitForSingleObject(handle, FALSE, NULL);
        (VOID)ZwClose(handle);
        return status;
    }
    (VOID)ZwClose(handle);
    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.Worker = thread;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    return STATUS_SUCCESS;
}

// Stops the copy thread and waits for it to end (PASSIVE_LEVEL). It first
// completes any detached ATTACH it was handed.
static VOID
AnywayStopWorker(VOID)
{
    KIRQL irql;
    PKTHREAD thread;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    thread = AnywayCard.Worker;
    AnywayCard.WorkerStop = TRUE;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    if (thread == NULL) {
        return;
    }
    AnywayCardWake();
    (VOID)KeWaitForSingleObject(thread, Executive, KernelMode, FALSE, NULL);
    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.Worker = NULL;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    ObDereferenceObject(thread);
}

// From EvtDevicePrepareHardware (PASSIVE_LEVEL): reads the configuration,
// starts the copy thread, the clock at frame 0 and the idle timer.
NTSTATUS
AnywayCardStart(_In_ WDFDEVICE Fdo)
{
    KIRQL irql;
    LONGLONG now;
    NTSTATUS status;

    AnywayReadConfig(Fdo);

    status = AnywayStartWorker();
    if (!NT_SUCCESS(status)) {
        return status;
    }

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    pk_clock_init(&AnywayCard.Clock, (ULONGLONG)now, (ULONGLONG)AnywayCard.QpcFrequency);
    pk_clock_advance(&AnywayCard.Clock, (ULONGLONG)now, NULL,
                     (ULONGLONG)AnywayCard.QpcFrequency, &AnywayCard.Time);
    AnywayCard.LateTicks = 0;
    AnywayCard.Ticks = 0;
    AnywayCard.MaxTickQpc = 0;
    AnywayCard.MaxDpcQpc = 0;
    AnywayCard.DpcCalls = 0;
    AnywayCard.DpcSlow = 0;
    AnywayCard.SkippedFrames = 0;
    AnywayCard.Attaches = 0;
    AnywayCard.RenderState = ANYWAY_STREAM_NONE;
    AnywayCard.CaptureState = ANYWAY_STREAM_NONE;
    AnywayCard.StartSerial++;
    AnywayCard.Started = TRUE;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    if (AnywayCard.IdleTimer != NULL) {
        (VOID)WdfTimerStart(AnywayCard.IdleTimer, WDF_REL_TIMEOUT_IN_MS(ANYWAY_IDLE_MS));
    }
    return STATUS_SUCCESS;
}

// From EvtDeviceReleaseHardware (PASSIVE_LEVEL): no new attach, the owner
// told to attach again (STATUS_DEVICE_REMOVED), the idle timer and the
// copy thread stopped (after it has completed the detached ATTACH).
VOID
AnywayCardStop(VOID)
{
    KIRQL irql;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.Started = FALSE;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    AnywayDetach(STATUS_DEVICE_REMOVED, NULL);

    if (AnywayCard.IdleTimer != NULL) {
        (VOID)WdfTimerStop(AnywayCard.IdleTimer, TRUE);
    }
    AnywayStopWorker();
}

// The FDO's EvtCleanupCallback (PASSIVE_LEVEL). Learn, "Using Control
// Device Objects": a driver with both kinds of device must delete its
// control devices, and only after the framework has deleted the PnP ones,
// which it learns from their cleanup callbacks. Any attach still pending
// is completed first (it should be gone already: release hardware detached).
VOID
AnywayCardDeviceCleanup(_In_ WDFDEVICE Fdo)
{
    KIRQL irql;
    WDFDEVICE control;

    if (AnywayCard.Fdo != Fdo) {
        return; // a device that never got the card
    }
    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    AnywayCard.Started = FALSE;
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    AnywayDetach(STATUS_DEVICE_REMOVED, NULL);
    AnywayStopWorker(); // normally stopped already, by release hardware

    control = AnywayCard.Control;
    AnywayCard.Control = NULL;
    AnywayCard.IdleTimer = NULL; // a child of the FDO, deleted with it
    AnywayCard.Fdo = NULL;
    if (control != NULL) {
        WdfObjectDelete(control);
    }
}

// Steps the card clock to Now (toward the owner's target, if attached),
// and publishes the card time and status into the region.
_Requires_lock_held_(AnywayCard.Lock)
VOID
AnywayCardAdvanceLocked(_In_ LONGLONG Now)
{
    const PK_VIEW *view = ANYWAY_ATTACHED() ? &AnywayCard.View : NULL;

    pk_clock_advance(&AnywayCard.Clock, (ULONGLONG)Now, view,
                     (ULONGLONG)AnywayCard.QpcFrequency, &AnywayCard.Time);
    if (ANYWAY_ATTACHED()) {
        pk_publish_card_time(&AnywayCard.View, &AnywayCard.Time);
        pk_publish_status(&AnywayCard.View, AnywayCard.LateTicks, AnywayCard.OwnerPid);
    }
}

// The card frame at Qpc on the latest zero timestamp's line, rounded down.
_Requires_lock_held_(AnywayCard.Lock)
LONGLONG
AnywayCardFrameAtLocked(_In_ LONGLONG Qpc)
{
    return pk_frame_at(&AnywayCard.Time, (ULONGLONG)Qpc);
}

// The QPC value at which card frame Frame starts on the same line.
_Requires_lock_held_(AnywayCard.Lock)
LONGLONG
AnywayCardQpcAtLocked(_In_ LONGLONG Frame)
{
    return pk_qpc_at(&AnywayCard.Time, Frame);
}

// Steps the clock to now and returns the card frame now (and the QPC used).
// IRQL <= DISPATCH_LEVEL; takes the card lock (callers may hold a stream's).
LONGLONG
AnywayCardFrameNow(_Out_opt_ PLONGLONG Qpc)
{
    KIRQL irql;
    LONGLONG now;
    LONGLONG frame;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    AnywayCardAdvanceLocked(now);
    frame = AnywayCardFrameAtLocked(now);
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    if (Qpc != NULL) {
        *Qpc = now;
    }
    return frame;
}

VOID
AnywayCardSetStreamState(_In_ BOOLEAN IsCapture, _In_ ULONG State)
{
    KIRQL irql;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    if (IsCapture) {
        AnywayCard.CaptureState = State;
    } else {
        AnywayCard.RenderState = State;
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
}

// Every ANYWAY_IDLE_MS while the device is started (DISPATCH_LEVEL).
static VOID
AnywayEvtIdleTimer(_In_ WDFTIMER Timer)
{
    LONGLONG now;

    UNREFERENCED_PARAMETER(Timer);

    KeAcquireSpinLockAtDpcLevel(&AnywayCard.Lock);
    if (AnywayCard.Started) {
        now = KeQueryPerformanceCounter(NULL).QuadPart;
        AnywayCardAdvanceLocked(now);
    }
    KeReleaseSpinLockFromDpcLevel(&AnywayCard.Lock);
}
