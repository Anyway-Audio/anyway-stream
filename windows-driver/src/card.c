// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 2: the card.
//
// The card's state is one global (PARADISO_CARD, paradiso.h): the card
// clock, the configuration read at each start, and the owner's attachment.
// The clock is the layout crate's CardClock (Rust, layout.h), on QPC. It
// starts at frame 0 when the device starts and runs, never restarting,
// until the device stops (design note §2). Whoever needs the card's time
// steps it under the card lock first: each stream tick (1 ms while a stream
// runs) and the idle timer (every PARADISO_IDLE_MS, always while started).
// CardClock gives the same timeline however often it is stepped. Each step
// with an owner attached reads the owner's clock target (the Rust core
// validates it and ignores a stale one) and publishes the card time and
// status into the region.

#include "paradiso.h"

PARADISO_CARD ParadisoCard;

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

static EVT_WDF_TIMER ParadisoEvtIdleTimer;

// Card frames from the registry: the driver's service Parameters key,
// values "Inputs", "Outputs" (2..PK_MAX_CHANNELS), "InputLead" and
// "OutputLag" (0..PK_MAX_TIMING_FRAMES). A missing or out-of-range value
// takes its default (design note §4, "Registry"). Read at PASSIVE_LEVEL at
// each start, so a change takes effect at the next device restart.
static ULONG
ParadisoReadValue(_In_opt_ WDFKEY Key, _In_ PCUNICODE_STRING Name, _In_ ULONG Low, _In_ ULONG High,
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
ParadisoReadConfig(_In_ WDFDEVICE Fdo)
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
    ParadisoCard.Inputs = ParadisoReadValue(key, &inputsName, PK_MIN_CHANNELS, PK_MAX_CHANNELS,
                                            PARADISO_DEFAULT_CHANNELS);
    ParadisoCard.Outputs = ParadisoReadValue(key, &outputsName, PK_MIN_CHANNELS, PK_MAX_CHANNELS,
                                             PARADISO_DEFAULT_CHANNELS);
    ParadisoCard.InputLead =
        ParadisoReadValue(key, &leadName, 0, PK_MAX_TIMING_FRAMES, PARADISO_DEFAULT_INPUT_LEAD);
    ParadisoCard.OutputLag =
        ParadisoReadValue(key, &lagName, 0, PK_MAX_TIMING_FRAMES, PARADISO_DEFAULT_OUTPUT_LAG);
    if (key != NULL) {
        WdfRegistryClose(key);
    }
}

// From DriverEntry, once.
VOID
ParadisoCardInitialize(VOID)
{
    LARGE_INTEGER frequency;

    RtlZeroMemory(&ParadisoCard, sizeof(ParadisoCard));
    KeInitializeSpinLock(&ParadisoCard.Lock);
    (VOID)KeQueryPerformanceCounter(&frequency);
    // Fixed at boot and never zero; guard anyway.
    ParadisoCard.QpcFrequency = frequency.QuadPart > 0 ? frequency.QuadPart : 1;
    ParadisoCard.Inputs = PARADISO_DEFAULT_CHANNELS;
    ParadisoCard.Outputs = PARADISO_DEFAULT_CHANNELS;
}

// From EvtDriverDeviceAdd, after the FDO exists: claims the card for this
// device, makes the idle timer and the control device. Only one device:
// a second one fails here.
NTSTATUS
ParadisoCardDeviceAdd(_In_ WDFDEVICE Fdo)
{
    NTSTATUS status;
    WDF_TIMER_CONFIG timerConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDEVICE control;
    WDFTIMER idleTimer;

    if (ParadisoCard.Fdo != NULL) {
        return STATUS_DEVICE_CONFIGURATION_ERROR;
    }

    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, ParadisoEvtIdleTimer, PARADISO_IDLE_MS);
    timerConfig.AutomaticSerialization = FALSE;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Fdo;
    status = WdfTimerCreate(&timerConfig, &attributes, &idleTimer);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = ParadisoControlCreate(WdfDeviceGetDriver(Fdo), &control);
    if (!NT_SUCCESS(status)) {
        return status; // the FDO's deletion deletes the timer
    }
    ParadisoCard.IdleTimer = idleTimer;
    ParadisoCard.Control = control;
    ParadisoCard.Fdo = Fdo;
    return STATUS_SUCCESS;
}

// From EvtDevicePrepareHardware (PASSIVE_LEVEL): reads the configuration,
// starts the clock at frame 0 and the idle timer.
NTSTATUS
ParadisoCardStart(_In_ WDFDEVICE Fdo)
{
    KIRQL irql;
    LONGLONG now;

    ParadisoReadConfig(Fdo);

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    pk_clock_init(&ParadisoCard.Clock, (ULONGLONG)now, (ULONGLONG)ParadisoCard.QpcFrequency);
    pk_clock_advance(&ParadisoCard.Clock, (ULONGLONG)now, NULL,
                     (ULONGLONG)ParadisoCard.QpcFrequency, &ParadisoCard.Time);
    ParadisoCard.LateTicks = 0;
    ParadisoCard.Ticks = 0;
    ParadisoCard.MaxTickQpc = 0;
    ParadisoCard.Attaches = 0;
    ParadisoCard.RenderState = PARADISO_STREAM_NONE;
    ParadisoCard.CaptureState = PARADISO_STREAM_NONE;
    ParadisoCard.Started = TRUE;
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);

    if (ParadisoCard.IdleTimer != NULL) {
        (VOID)WdfTimerStart(ParadisoCard.IdleTimer, WDF_REL_TIMEOUT_IN_MS(PARADISO_IDLE_MS));
    }
    return STATUS_SUCCESS;
}

// From EvtDeviceReleaseHardware (PASSIVE_LEVEL): no new attach, the owner
// told to attach again (STATUS_DEVICE_REMOVED), the idle timer stopped.
VOID
ParadisoCardStop(VOID)
{
    KIRQL irql;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    ParadisoCard.Started = FALSE;
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);

    ParadisoDetach(STATUS_DEVICE_REMOVED, NULL);

    if (ParadisoCard.IdleTimer != NULL) {
        (VOID)WdfTimerStop(ParadisoCard.IdleTimer, TRUE);
    }
}

// The FDO's EvtCleanupCallback (PASSIVE_LEVEL). Learn, "Using Control
// Device Objects": a driver with both kinds of device must delete its
// control devices, and only after the framework has deleted the PnP ones,
// which it learns from their cleanup callbacks. Any attach still pending
// is completed first (it should be gone already: release hardware detached).
VOID
ParadisoCardDeviceCleanup(_In_ WDFDEVICE Fdo)
{
    KIRQL irql;
    WDFDEVICE control;

    if (ParadisoCard.Fdo != Fdo) {
        return; // a device that never got the card
    }
    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    ParadisoCard.Started = FALSE;
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);
    ParadisoDetach(STATUS_DEVICE_REMOVED, NULL);

    control = ParadisoCard.Control;
    ParadisoCard.Control = NULL;
    ParadisoCard.IdleTimer = NULL; // a child of the FDO, deleted with it
    ParadisoCard.Fdo = NULL;
    if (control != NULL) {
        WdfObjectDelete(control);
    }
}

// Steps the card clock to Now (toward the owner's target, if attached),
// and publishes the card time and status into the region.
_Requires_lock_held_(ParadisoCard.Lock)
VOID
ParadisoCardAdvanceLocked(_In_ LONGLONG Now)
{
    const PK_VIEW *view = ParadisoCard.Attached ? &ParadisoCard.View : NULL;

    pk_clock_advance(&ParadisoCard.Clock, (ULONGLONG)Now, view,
                     (ULONGLONG)ParadisoCard.QpcFrequency, &ParadisoCard.Time);
    if (ParadisoCard.Attached) {
        pk_publish_card_time(&ParadisoCard.View, &ParadisoCard.Time);
        pk_publish_status(&ParadisoCard.View, ParadisoCard.LateTicks, ParadisoCard.OwnerPid);
    }
}

// The card frame at Qpc on the latest zero timestamp's line, rounded down.
_Requires_lock_held_(ParadisoCard.Lock)
LONGLONG
ParadisoCardFrameAtLocked(_In_ LONGLONG Qpc)
{
    return pk_frame_at(&ParadisoCard.Time, (ULONGLONG)Qpc);
}

// The QPC value at which card frame Frame starts on the same line.
_Requires_lock_held_(ParadisoCard.Lock)
LONGLONG
ParadisoCardQpcAtLocked(_In_ LONGLONG Frame)
{
    return pk_qpc_at(&ParadisoCard.Time, Frame);
}

// Steps the clock to now and returns the card frame now (and the QPC used).
// IRQL <= DISPATCH_LEVEL; takes the card lock (callers may hold a stream's).
LONGLONG
ParadisoCardFrameNow(_Out_opt_ PLONGLONG Qpc)
{
    KIRQL irql;
    LONGLONG now;
    LONGLONG frame;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    now = KeQueryPerformanceCounter(NULL).QuadPart;
    ParadisoCardAdvanceLocked(now);
    frame = ParadisoCardFrameAtLocked(now);
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);
    if (Qpc != NULL) {
        *Qpc = now;
    }
    return frame;
}

VOID
ParadisoCardSetStreamState(_In_ BOOLEAN IsCapture, _In_ ULONG State)
{
    KIRQL irql;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    if (IsCapture) {
        ParadisoCard.CaptureState = State;
    } else {
        ParadisoCard.RenderState = State;
    }
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);
}

// Every PARADISO_IDLE_MS while the device is started (DISPATCH_LEVEL).
static VOID
ParadisoEvtIdleTimer(_In_ WDFTIMER Timer)
{
    LONGLONG now;

    UNREFERENCED_PARAMETER(Timer);

    KeAcquireSpinLockAtDpcLevel(&ParadisoCard.Lock);
    if (ParadisoCard.Started) {
        now = KeQueryPerformanceCounter(NULL).QuadPart;
        ParadisoCardAdvanceLocked(now);
    }
    KeReleaseSpinLockFromDpcLevel(&ParadisoCard.Lock);
}
