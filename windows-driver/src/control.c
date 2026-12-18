// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 2: the control device (design note
// §1.2-§1.4, §4).
//
// A KMDF control device, \Device\AnywayCard<n> with the symbolic link
// \DosDevices\AnywayCard, created in the order of Learn's "Using Control
// Device Objects": WdfControlDeviceInitAllocate with the SDDL string
// (SYSTEM, Administrators and the engine service's SID only), the name, a
// file object configuration for the cleanup callback, WdfDeviceCreate, a
// default parallel queue (not power managed), the symbolic link, then
// WdfControlFinishInitializing. card.c deletes it in the FDO's cleanup.
//
// The I/O controls (ioctl.h) are checked exactly: the code from a fixed
// table, the input and output lengths equal to the sizes given, the ABI
// and every flag. The one pending ATTACH is the claim on the card: a
// second fails with STATUS_DEVICE_BUSY.
//
// Memory: the ATTACH output buffer (METHOD_OUT_DIRECT) arrives locked by
// the I/O manager. Its MDL must describe exactly PK_REGION_BYTES starting
// on a page boundary; it is mapped into system space with
// MmGetSystemAddressForMdlSafe(..., NormalPagePriority |
// MdlMappingNoExecute). That mapping, and the lock on the pages, last until
// the request completes, so the region is used only while the request is
// held. Teardown (DETACH, handle cleanup, cancel at process exit, device
// stop) clears the attachment under the card lock and hands the request
// to the copy thread (card.c), the region's only user outside that lock,
// which completes it between two copies.
//
// ATTACH claims the card before it writes the region, and stores the
// region's mark only once the request is kept: an ATTACH that is refused,
// at any point, leaves a region an owner reads as "not a card".
//
// The claim is the card's attachment slot (AnywayCard.Slot, the Rust
// core's slot.rs), stepped only under the card lock. It records the file
// object the ATTACH came through. The handle can be closed at any point
// of an ATTACH: IRP_MJ_CLEANUP comes when "the last handle for a file
// object ... has been closed (but, due to outstanding I/O requests, might
// not have been released)" (Learn, IRP_MJ_CLEANUP), so before the request
// reaches the driver (while the I/O manager locks its buffer), between
// the claim and the keep, or after. The cleanup sets the file object's
// Closed flag (its WDF context, ANYWAY_FILE_CONTEXT) and ends an
// attachment through it, in one hold of the card lock; the claim and the
// keep, under the same lock, refuse a closed file with STATUS_CANCELLED
// and leave the card free (review N-1, C-1). Otherwise the request would
// stay pending, holding the card, until its thread ended. The I/O
// manager's own FO_CLEANUP_COMPLETE is not used: it is set outside the
// card lock.
//
// Cancel safety follows the WdfRequestUnmarkCancelable page: the cancel
// callback always completes the request (through the copy thread); any
// other path completes it only if WdfRequestUnmarkCancelable, called under
// the card lock while the request is still the attached one, did not
// return STATUS_CANCELLED. The cancel callback takes the same lock, so it
// cannot act between another path taking the request and unmarking it.

#include "anyway.h"
#include <ntstrsafe.h>

// Each control device gets a new kernel name, \Device\AnywayCard<n>:
// a program can still hold a handle to the previous one (deleted at a
// device restart) while the new one is created, and the old name lasts as
// long as such a handle. The symbolic link, which is what programs open,
// is always the same and is the deleted device's no longer.
static LONG AnywayControlSerial;
DECLARE_CONST_UNICODE_STRING(AnywayControlLink, L"\\DosDevices\\AnywayCard");
DECLARE_CONST_UNICODE_STRING(AnywayControlSddl, ANYWAY_CONTROL_SDDL);

// Declared in ntifs.h (its Learn reference page, "IoGetRequestorProcessId
// function (ntifs.h)"), which this driver does not otherwise include;
// exported by the kernel. The ID of the process that sent the IRP.
NTKERNELAPI ULONG IoGetRequestorProcessId(_In_ PIRP Irp);

static EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL AnywayEvtControlIoctl;
static EVT_WDF_FILE_CLEANUP AnywayEvtControlFileCleanup;
static EVT_WDF_REQUEST_CANCEL AnywayEvtAttachCancel;

NTSTATUS
AnywayControlCreate(_In_ WDFDRIVER Driver, _Out_ WDFDEVICE *Control)
{
    NTSTATUS status;
    PWDFDEVICE_INIT init;
    WDF_FILEOBJECT_CONFIG fileConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_OBJECT_ATTRIBUTES fileAttributes;
    WDF_IO_QUEUE_CONFIG queueConfig;
    WDFDEVICE control;
    DECLARE_UNICODE_STRING_SIZE(name, 64);

    *Control = NULL;

    status = RtlUnicodeStringPrintf(&name, L"\\Device\\AnywayCard%ld",
                                    InterlockedIncrement(&AnywayControlSerial));
    if (!NT_SUCCESS(status)) {
        return status;
    }

    init = WdfControlDeviceInitAllocate(Driver, &AnywayControlSddl);
    if (init == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    status = WdfDeviceInitAssignName(init, &name);
    if (!NT_SUCCESS(status)) {
        WdfDeviceInitFree(init);
        return status;
    }
    WDF_FILEOBJECT_CONFIG_INIT(&fileConfig, WDF_NO_EVENT_CALLBACK, WDF_NO_EVENT_CALLBACK,
                               AnywayEvtControlFileCleanup);
    // Context space for each file object (Learn, "Framework Object Context
    // Space"): the Closed flag.
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&fileAttributes, ANYWAY_FILE_CONTEXT);
    WdfDeviceInitSetFileObjectConfig(init, &fileConfig, &fileAttributes);

    // Every callback at PASSIVE_LEVEL, so the IOCTL handler may map memory
    // and the file cleanup may wait.
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ExecutionLevel = WdfExecutionLevelPassive;
    status = WdfDeviceCreate(&init, &attributes, &control);
    if (!NT_SUCCESS(status)) {
        if (init != NULL) {
            WdfDeviceInitFree(init);
        }
        return status;
    }

    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchParallel);
    queueConfig.EvtIoDeviceControl = AnywayEvtControlIoctl;
    queueConfig.PowerManaged = WdfFalse; // control devices have no power management
    status = WdfIoQueueCreate(control, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, WDF_NO_HANDLE);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(control);
        return status;
    }

    status = WdfDeviceCreateSymbolicLink(control, &AnywayControlLink);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(control);
        return status;
    }

    WdfControlFinishInitializing(control);
    *Control = control;
    return STATUS_SUCCESS;
}

// Hands a detached request to the copy thread to complete with Status, or
// completes it here when there is no copy thread (then no copy can be using
// the region). Called with the card lock held; returns TRUE if the caller
// must complete Request itself after releasing the lock.
_Requires_lock_held_(AnywayCard.Lock)
static BOOLEAN
AnywayQueueCompletionLocked(_In_ WDFREQUEST Request, _In_ NTSTATUS Status)
{
    if (AnywayCard.Worker == NULL) {
        pk_slot_drained(&AnywayCard.Slot);
        return TRUE;
    }
    // One completion slot: a new ATTACH is refused while the attachment
    // slot is DRAINING, so at most one detached request is ever waiting.
    AnywayCard.CompleteRequest = Request;
    AnywayCard.CompleteStatus = Status;
    return FALSE;
}

// Ends the attachment, if there is one (and, with OnlyFile, if it was made
// through that file object); its ATTACH request is completed with Status by
// the copy thread. With Closing (OnlyFile's cleanup), first marks OnlyFile
// closed, in the same hold of the lock. Returns TRUE if it ended one.
// IRQL <= DISPATCH_LEVEL.
static BOOLEAN
AnywayDetachEx(_In_ NTSTATUS Status, _In_opt_ WDFFILEOBJECT OnlyFile, _In_ BOOLEAN Closing)
{
    KIRQL irql;
    WDFREQUEST request = NULL;
    BOOLEAN completeHere = FALSE;
    PANYWAY_FILE_CONTEXT file =
        (Closing && OnlyFile != NULL) ? AnywayGetFileContext(OnlyFile) : NULL;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    if (file != NULL) {
        file->Closed = TRUE; // no claim or keep on this file from here on
    }
    // ATTACHED to DRAINING: no tick takes the region from here on.
    if (pk_slot_detach(&AnywayCard.Slot, (ULONG_PTR)OnlyFile) != 0) {
        request = AnywayCard.AttachRequest;
        AnywayCard.AttachRequest = NULL;
        AnywayCard.OwnerPid = 0;
        AnywayCard.Instance = 0;
        // STATUS_CANCELLED: the cancel callback owns the request and will
        // hand it to the copy thread itself.
        if (WdfRequestUnmarkCancelable(request) != STATUS_CANCELLED) {
            completeHere = AnywayQueueCompletionLocked(request, Status);
        }
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    if (completeHere) {
        WdfRequestComplete(request, Status);
    } else if (request != NULL) {
        AnywayCardWake();
    }
    return request != NULL;
}

BOOLEAN
AnywayDetach(_In_ NTSTATUS Status, _In_opt_ WDFFILEOBJECT OnlyFile)
{
    return AnywayDetachEx(Status, OnlyFile, FALSE);
}

// The pending ATTACH was cancelled: the owner cancelled it, or its thread
// or process ended (IRP cancellation). Always completes the request,
// through the copy thread.
static VOID
AnywayEvtAttachCancel(_In_ WDFREQUEST Request)
{
    KIRQL irql;
    BOOLEAN completeHere;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    // A claim is never in progress here: DRAINING lasts until this callback
    // has queued its request (review M-1).
    NT_ASSERT(AnywayCard.Slot.State != PK_SLOT_CLAIMING);
    if (AnywayCard.AttachRequest == Request) {
        AnywayCard.AttachRequest = NULL;
        AnywayCard.OwnerPid = 0;
        AnywayCard.Instance = 0;
    }
    // Detached already (its unmark returned STATUS_CANCELLED) or just now:
    // either way the slot is DRAINING until the copy thread completes it.
    pk_slot_cancelled(&AnywayCard.Slot);
    completeHere = AnywayQueueCompletionLocked(Request, STATUS_CANCELLED);
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    if (completeHere) {
        WdfRequestComplete(Request, STATUS_CANCELLED);
    } else {
        AnywayCardWake();
    }
}

// The last handle to FileObject was closed. Its Closed flag is set, so an
// ATTACH through it that has not yet claimed or kept is refused; an
// attachment through it ends. One hold of the card lock.
static VOID
AnywayEvtControlFileCleanup(_In_ WDFFILEOBJECT FileObject)
{
    (VOID)AnywayDetachEx(STATUS_CANCELLED, FileObject, TRUE);
}

static NTSTATUS
AnywayQuery(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    NTSTATUS status;
    ANYWAY_CARD_INFO *info;
    size_t length;
    KIRQL irql;
    LONGLONG now;

    if (InputLength != 0 || OutputLength != sizeof(ANYWAY_CARD_INFO)) {
        return STATUS_INVALID_PARAMETER;
    }
    status = WdfRequestRetrieveOutputBuffer(Request, sizeof(ANYWAY_CARD_INFO),
                                            (PVOID *)&info, &length);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    if (length != sizeof(ANYWAY_CARD_INFO)) {
        return STATUS_INVALID_PARAMETER;
    }
    RtlZeroMemory(info, sizeof(*info));
    info->Abi = ANYWAY_ABI;
    info->LayoutVersion = PK_LAYOUT_VERSION;
    info->RegionBytes = PK_REGION_BYTES;
    info->SampleRate = ANYWAY_SAMPLE_RATE;
    info->Formats = ANYWAY_FORMATS_ALL;
    info->QpcFrequency = (ULONGLONG)AnywayCard.QpcFrequency;

    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    info->Inputs = AnywayCard.Inputs;
    info->Outputs = AnywayCard.Outputs;
    info->InputLead = AnywayCard.InputLead;
    info->OutputLag = AnywayCard.OutputLag;
    info->RenderState = AnywayCard.RenderState;
    info->CaptureState = AnywayCard.CaptureState;
    info->OwnerPid = ANYWAY_ATTACHED() ? AnywayCard.OwnerPid : 0;
    info->Status = AnywayCard.Started ? ANYWAY_STATUS_STARTED : 0;
    info->Instance = ANYWAY_ATTACHED() ? AnywayCard.Instance : 0;
    info->LateTicks = AnywayCard.LateTicks;
    info->Ticks = AnywayCard.Ticks;
    info->MaxTickQpc = AnywayCard.MaxTickQpc;
    info->InputMissing = ANYWAY_ATTACHED() ? AnywayCard.InputMissing : 0;
    info->MaxDpcQpc = AnywayCard.MaxDpcQpc;
    info->SkippedFrames = AnywayCard.SkippedFrames;
    info->DpcCalls = AnywayCard.DpcCalls;
    info->DpcSlow = AnywayCard.DpcSlow;
    info->Attaches = AnywayCard.Attaches;
    if (AnywayCard.Started) {
        now = KeQueryPerformanceCounter(NULL).QuadPart;
        AnywayCardAdvanceLocked(now);
        info->CardFrame = (ULONGLONG)AnywayCardFrameAtLocked(now);
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);

    WdfRequestSetInformation(Request, sizeof(ANYWAY_CARD_INFO));
    return STATUS_SUCCESS;
}

// Returns STATUS_PENDING when the request was kept (the attachment); any
// other status is the caller's to complete the request with.
static NTSTATUS
AnywayAttach(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    NTSTATUS status;
    ANYWAY_ATTACH_IN *in;
    size_t length;
    PMDL mdl;
    PUCHAR base;
    PK_INIT init;
    PK_VIEW view;
    KIRQL irql;
    ULONG pid = 0;
    ULONG serial = 0;
    LONGLONG now;
    WDFFILEOBJECT fileObject;
    PANYWAY_FILE_CONTEXT file;
    ULONG claim;
    ULONG keep;

    RtlZeroMemory(&init, sizeof(init));
    RtlZeroMemory(&view, sizeof(view));
    if (InputLength != sizeof(ANYWAY_ATTACH_IN) || OutputLength != PK_REGION_BYTES) {
        return STATUS_INVALID_PARAMETER;
    }
    // The owner is a user-mode program (design §4 rule 1: requestor mode
    // from WDF); a kernel-mode sender's buffer is not an owner's region.
    if (WdfRequestGetRequestorMode(Request) != UserMode) {
        return STATUS_ACCESS_DENIED;
    }
    status = WdfRequestRetrieveInputBuffer(Request, sizeof(ANYWAY_ATTACH_IN), (PVOID *)&in,
                                           &length);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    // Read once each from the system buffer.
    if (length != sizeof(ANYWAY_ATTACH_IN) || in->Abi != ANYWAY_ABI || in->Flags != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    status = WdfRequestRetrieveOutputWdmMdl(Request, &mdl);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    if (mdl == NULL || mdl->Next != NULL || MmGetMdlByteOffset(mdl) != 0 ||
        MmGetMdlByteCount(mdl) != PK_REGION_BYTES) {
        return STATUS_INVALID_PARAMETER;
    }

    // The file object it came through (every request on this control
    // device has one: it has a file object configuration).
    fileObject = WdfRequestGetFileObject(Request);
    if (fileObject == NULL) {
        return STATUS_INVALID_DEVICE_REQUEST;
    }
    file = AnywayGetFileContext(fileObject);

    // 1. The claim, under the lock: from here on every other ATTACH is
    // refused (CLAIMING), and the configuration is the one this start read.
    // A file whose cleanup has already run is refused (review C-1).
    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    if (!AnywayCard.Started) {
        status = STATUS_DEVICE_NOT_READY;
    } else {
        claim = pk_slot_claim(&AnywayCard.Slot, (ULONG_PTR)fileObject, file->Closed);
        status = claim == PK_SLOT_OK       ? STATUS_SUCCESS
                 : claim == PK_SLOT_CLOSED ? STATUS_CANCELLED
                                           : STATUS_DEVICE_BUSY;
    }
    if (NT_SUCCESS(status)) {
        serial = AnywayCard.StartSerial;
        init.Inputs = AnywayCard.Inputs;
        init.Outputs = AnywayCard.Outputs;
        init.InputLead = AnywayCard.InputLead;
        init.OutputLag = AnywayCard.OutputLag;
        init.TicksPerSecond = (ULONGLONG)AnywayCard.QpcFrequency;
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // 2. The header, at PASSIVE_LEVEL, without the mark.
    // Never executable (Learn: drivers "should always specify no-execute").
    base = (PUCHAR)MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute);
    if (base == NULL) {
        status = STATUS_INSUFFICIENT_RESOURCES;
    } else {
        pid = (ULONG)IoGetRequestorProcessId(WdfRequestWdmGetIrp(Request));
        now = KeQueryPerformanceCounter(NULL).QuadPart;
        init.Instance = (ULONGLONG)now; // distinct for every attach
        init.HostClock = PK_HOST_CLOCK_QPC;
        init.Flags = PK_FLAG_KERNEL_CLAIM;
        init.Owner = pid;
        // Only stores into the region (layout crate, Region::init_unpublished).
        if (pk_attach_init(&view, base, PK_REGION_BYTES, &init) != 0) {
            status = STATUS_INVALID_PARAMETER;
        }
    }

    // 3. Keep the request, then publish: the mark is stored only once
    // nothing can refuse this ATTACH any more.
    KeAcquireSpinLock(&AnywayCard.Lock, &irql);
    if (NT_SUCCESS(status)) {
        if (!AnywayCard.Started || AnywayCard.StartSerial != serial) {
            status = STATUS_DEVICE_NOT_READY; // stopped, or restarted with a new configuration
        } else if (pk_slot_keep_check(&AnywayCard.Slot, file->Closed) != PK_SLOT_OK) {
            // The handle this ATTACH came through was closed after the
            // claim (its cleanup set Closed): nobody is left to cancel a
            // kept request, so it is not kept (review N-1).
            status = STATUS_CANCELLED;
        } else {
            // Under the lock: a cancel callback cannot run before the request
            // is recorded as the attachment. If it was already cancelled, the
            // Ex form returns STATUS_CANCELLED without calling the callback.
            status = WdfRequestMarkCancelableEx(Request, AnywayEvtAttachCancel);
        }
        if (NT_SUCCESS(status)) {
            // CLAIMING to ATTACHED; cannot refuse: checked above under the
            // same hold of the lock (review M-2: asserted).
            keep = pk_slot_keep(&AnywayCard.Slot, file->Closed);
            NT_ASSERT(keep == PK_SLOT_OK);
            UNREFERENCED_PARAMETER(keep);
            AnywayCard.AttachRequest = Request;
            AnywayCard.View = view;
            AnywayCard.CopyView = view; // no copy uses it: not attached, not draining
            AnywayCard.OwnerPid = pid;
            AnywayCard.Instance = init.Instance;
            AnywayCard.InputMissing = 0;
            pk_attach_publish(&AnywayCard.View);
            AnywayCard.Attaches++;
            // The owner sees the card's time at once.
            AnywayCardAdvanceLocked(KeQueryPerformanceCounter(NULL).QuadPart);
            status = STATUS_PENDING;
        }
    }
    if (status != STATUS_PENDING) {
        pk_slot_abandon(&AnywayCard.Slot); // CLAIMING to FREE
    }
    KeReleaseSpinLock(&AnywayCard.Lock, irql);
    return status;
}

static NTSTATUS
AnywayDetachRequest(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    if (InputLength != 0 || OutputLength != 0) {
        return STATUS_INVALID_PARAMETER;
    }
    return AnywayDetach(STATUS_SUCCESS, WdfRequestGetFileObject(Request))
               ? STATUS_SUCCESS
               : STATUS_INVALID_DEVICE_STATE;
}

static VOID
AnywayEvtControlIoctl(_In_ WDFQUEUE Queue,
                        _In_ WDFREQUEST Request,
                        _In_ size_t OutputBufferLength,
                        _In_ size_t InputBufferLength,
                        _In_ ULONG IoControlCode)
{
    NTSTATUS status;

    UNREFERENCED_PARAMETER(Queue);

    switch (IoControlCode) {
    case ANYWAY_IOCTL_QUERY:
        status = AnywayQuery(Request, OutputBufferLength, InputBufferLength);
        break;
    case ANYWAY_IOCTL_ATTACH:
        status = AnywayAttach(Request, OutputBufferLength, InputBufferLength);
        if (status == STATUS_PENDING) {
            return; // kept: completed by detach or cancel
        }
        break;
    case ANYWAY_IOCTL_DETACH:
        status = AnywayDetachRequest(Request, OutputBufferLength, InputBufferLength);
        break;
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }
    WdfRequestComplete(Request, status);
}
