// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 2: the control device (design note
// §1.2-§1.4, §4).
//
// A KMDF control device, \Device\ParadisoCard<n> with the symbolic link
// \DosDevices\ParadisoCard, created in the order of Learn's "Using Control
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
// stop) clears the attachment under the card lock, which every user of the
// region holds, and only then completes the request.
//
// Cancel safety follows the WdfRequestUnmarkCancelable page: the cancel
// callback always completes the request; any other path completes it only
// if WdfRequestUnmarkCancelable, called under the card lock while the
// request is still the attached one, did not return STATUS_CANCELLED. The
// cancel callback takes the same lock before completing, so it cannot
// complete the request between another path taking it and unmarking it.

#include "paradiso.h"
#include <ntstrsafe.h>

// Each control device gets a new kernel name, \Device\ParadisoCard<n>:
// a program can still hold a handle to the previous one (deleted at a
// device restart) while the new one is created, and the old name lasts as
// long as such a handle. The symbolic link, which is what programs open,
// is always the same and is the deleted device's no longer.
static LONG ParadisoControlSerial;
DECLARE_CONST_UNICODE_STRING(ParadisoControlLink, L"\\DosDevices\\ParadisoCard");
DECLARE_CONST_UNICODE_STRING(ParadisoControlSddl, PARADISO_CONTROL_SDDL);

// Declared in ntifs.h (its Learn reference page, "IoGetRequestorProcessId
// function (ntifs.h)"), which this driver does not otherwise include;
// exported by the kernel. The ID of the process that sent the IRP.
NTKERNELAPI ULONG IoGetRequestorProcessId(_In_ PIRP Irp);

static EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL ParadisoEvtControlIoctl;
static EVT_WDF_FILE_CLEANUP ParadisoEvtControlFileCleanup;
static EVT_WDF_REQUEST_CANCEL ParadisoEvtAttachCancel;

NTSTATUS
ParadisoControlCreate(_In_ WDFDRIVER Driver, _Out_ WDFDEVICE *Control)
{
    NTSTATUS status;
    PWDFDEVICE_INIT init;
    WDF_FILEOBJECT_CONFIG fileConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_IO_QUEUE_CONFIG queueConfig;
    WDFDEVICE control;
    DECLARE_UNICODE_STRING_SIZE(name, 64);

    *Control = NULL;

    status = RtlUnicodeStringPrintf(&name, L"\\Device\\ParadisoCard%ld",
                                    InterlockedIncrement(&ParadisoControlSerial));
    if (!NT_SUCCESS(status)) {
        return status;
    }

    init = WdfControlDeviceInitAllocate(Driver, &ParadisoControlSddl);
    if (init == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    status = WdfDeviceInitAssignName(init, &name);
    if (!NT_SUCCESS(status)) {
        WdfDeviceInitFree(init);
        return status;
    }
    WDF_FILEOBJECT_CONFIG_INIT(&fileConfig, WDF_NO_EVENT_CALLBACK, WDF_NO_EVENT_CALLBACK,
                               ParadisoEvtControlFileCleanup);
    WdfDeviceInitSetFileObjectConfig(init, &fileConfig, WDF_NO_OBJECT_ATTRIBUTES);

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
    queueConfig.EvtIoDeviceControl = ParadisoEvtControlIoctl;
    queueConfig.PowerManaged = WdfFalse; // control devices have no power management
    status = WdfIoQueueCreate(control, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, WDF_NO_HANDLE);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(control);
        return status;
    }

    status = WdfDeviceCreateSymbolicLink(control, &ParadisoControlLink);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(control);
        return status;
    }

    WdfControlFinishInitializing(control);
    *Control = control;
    return STATUS_SUCCESS;
}

// Ends the attachment, if there is one (and, with OnlyFile, if it was made
// through that file object), completing its ATTACH request with Status.
// Returns TRUE if it ended one. IRQL <= DISPATCH_LEVEL.
BOOLEAN
ParadisoDetach(_In_ NTSTATUS Status, _In_opt_ WDFFILEOBJECT OnlyFile)
{
    KIRQL irql;
    WDFREQUEST request = NULL;
    NTSTATUS unmark = STATUS_SUCCESS;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    if (ParadisoCard.AttachRequest != NULL &&
        (OnlyFile == NULL || ParadisoCard.AttachFile == OnlyFile)) {
        request = ParadisoCard.AttachRequest;
        ParadisoCard.AttachRequest = NULL;
        ParadisoCard.AttachFile = NULL;
        ParadisoCard.Attached = FALSE; // no tick uses the region from here on
        ParadisoCard.OwnerPid = 0;
        ParadisoCard.Instance = 0;
        unmark = WdfRequestUnmarkCancelable(request);
    }
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);

    if (request != NULL && unmark != STATUS_CANCELLED) {
        // Unlocks the region's pages and drops the system mapping.
        WdfRequestComplete(request, Status);
    }
    return request != NULL;
}

// The pending ATTACH was cancelled: the owner cancelled it, or its thread
// or process ended (IRP cancellation). Always completes the request.
static VOID
ParadisoEvtAttachCancel(_In_ WDFREQUEST Request)
{
    KIRQL irql;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    if (ParadisoCard.AttachRequest == Request) {
        ParadisoCard.AttachRequest = NULL;
        ParadisoCard.AttachFile = NULL;
        ParadisoCard.Attached = FALSE;
        ParadisoCard.OwnerPid = 0;
        ParadisoCard.Instance = 0;
    }
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);

    WdfRequestComplete(Request, STATUS_CANCELLED);
}

// IRP_MJ_CLEANUP: the last handle of a file object was closed. If the
// attachment was made through it, end it.
static VOID
ParadisoEvtControlFileCleanup(_In_ WDFFILEOBJECT FileObject)
{
    (VOID)ParadisoDetach(STATUS_CANCELLED, FileObject);
}

static NTSTATUS
ParadisoQuery(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    NTSTATUS status;
    PARADISO_CARD_INFO *info;
    size_t length;
    KIRQL irql;
    LONGLONG now;

    if (InputLength != 0 || OutputLength != sizeof(PARADISO_CARD_INFO)) {
        return STATUS_INVALID_PARAMETER;
    }
    status = WdfRequestRetrieveOutputBuffer(Request, sizeof(PARADISO_CARD_INFO),
                                            (PVOID *)&info, &length);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    if (length != sizeof(PARADISO_CARD_INFO)) {
        return STATUS_INVALID_PARAMETER;
    }
    RtlZeroMemory(info, sizeof(*info));
    info->Abi = PARADISO_ABI;
    info->LayoutVersion = PK_LAYOUT_VERSION;
    info->RegionBytes = PK_REGION_BYTES;
    info->SampleRate = PARADISO_SAMPLE_RATE;
    info->Formats = PARADISO_FORMATS_ALL;
    info->QpcFrequency = (ULONGLONG)ParadisoCard.QpcFrequency;

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    info->Inputs = ParadisoCard.Inputs;
    info->Outputs = ParadisoCard.Outputs;
    info->InputLead = ParadisoCard.InputLead;
    info->OutputLag = ParadisoCard.OutputLag;
    info->RenderState = ParadisoCard.RenderState;
    info->CaptureState = ParadisoCard.CaptureState;
    info->OwnerPid = ParadisoCard.Attached ? ParadisoCard.OwnerPid : 0;
    info->Status = ParadisoCard.Started ? PARADISO_STATUS_STARTED : 0;
    info->Instance = ParadisoCard.Attached ? ParadisoCard.Instance : 0;
    info->LateTicks = ParadisoCard.LateTicks;
    info->Ticks = ParadisoCard.Ticks;
    info->MaxTickQpc = ParadisoCard.MaxTickQpc;
    info->InputMissing = ParadisoCard.Attached ? pk_input_missing(&ParadisoCard.View) : 0;
    info->Attaches = ParadisoCard.Attaches;
    if (ParadisoCard.Started) {
        now = KeQueryPerformanceCounter(NULL).QuadPart;
        ParadisoCardAdvanceLocked(now);
        info->CardFrame = (ULONGLONG)ParadisoCardFrameAtLocked(now);
    }
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);

    WdfRequestSetInformation(Request, sizeof(PARADISO_CARD_INFO));
    return STATUS_SUCCESS;
}

// Returns STATUS_PENDING when the request was kept (the attachment); any
// other status is the caller's to complete the request with.
static NTSTATUS
ParadisoAttach(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    NTSTATUS status;
    PARADISO_ATTACH_IN *in;
    size_t length;
    PMDL mdl;
    PUCHAR base;
    PK_INIT init;
    PK_VIEW view;
    KIRQL irql;
    ULONG pid;
    LONGLONG now;

    if (InputLength != sizeof(PARADISO_ATTACH_IN) || OutputLength != PK_REGION_BYTES) {
        return STATUS_INVALID_PARAMETER;
    }
    status = WdfRequestRetrieveInputBuffer(Request, sizeof(PARADISO_ATTACH_IN), (PVOID *)&in,
                                           &length);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    // Read once each from the system buffer.
    if (length != sizeof(PARADISO_ATTACH_IN) || in->Abi != PARADISO_ABI || in->Flags != 0) {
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

    // Quick refusals before the mapping; checked again under the lock.
    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    status = !ParadisoCard.Started             ? STATUS_DEVICE_NOT_READY
             : ParadisoCard.AttachRequest != NULL ? STATUS_DEVICE_BUSY
                                                  : STATUS_SUCCESS;
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // Never executable (Learn: drivers "should always specify no-execute").
    base = (PUCHAR)MmGetSystemAddressForMdlSafe(mdl, NormalPagePriority | MdlMappingNoExecute);
    if (base == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    pid = (ULONG)IoGetRequestorProcessId(WdfRequestWdmGetIrp(Request));
    now = KeQueryPerformanceCounter(NULL).QuadPart;

    RtlZeroMemory(&init, sizeof(init));
    init.Inputs = ParadisoCard.Inputs;
    init.Outputs = ParadisoCard.Outputs;
    init.Instance = (ULONGLONG)now; // distinct for every attach
    init.HostClock = PK_HOST_CLOCK_QPC;
    init.InputLead = ParadisoCard.InputLead;
    init.TicksPerSecond = (ULONGLONG)ParadisoCard.QpcFrequency;
    init.OutputLag = ParadisoCard.OutputLag;
    init.Flags = PK_FLAG_KERNEL_CLAIM;
    init.Owner = pid;
    // Only stores into the region (layout crate, Region::init_with).
    if (pk_attach_init(&view, base, PK_REGION_BYTES, &init) != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    KeAcquireSpinLock(&ParadisoCard.Lock, &irql);
    if (!ParadisoCard.Started) {
        status = STATUS_DEVICE_NOT_READY;
    } else if (ParadisoCard.AttachRequest != NULL) {
        status = STATUS_DEVICE_BUSY;
    } else {
        ParadisoCard.AttachRequest = Request;
        ParadisoCard.AttachFile = WdfRequestGetFileObject(Request);
        ParadisoCard.View = view;
        ParadisoCard.OwnerPid = pid;
        ParadisoCard.Instance = init.Instance;
        ParadisoCard.Attached = TRUE;
        // Under the lock: a cancel callback cannot run before the request
        // is recorded as the attachment. If it was already cancelled, the
        // Ex form returns STATUS_CANCELLED without calling the callback.
        status = WdfRequestMarkCancelableEx(Request, ParadisoEvtAttachCancel);
        if (NT_SUCCESS(status)) {
            ParadisoCard.Attaches++;
            // The owner sees the card's time at once.
            ParadisoCardAdvanceLocked(KeQueryPerformanceCounter(NULL).QuadPart);
            status = STATUS_PENDING;
        } else {
            ParadisoCard.AttachRequest = NULL;
            ParadisoCard.AttachFile = NULL;
            ParadisoCard.Attached = FALSE;
            ParadisoCard.OwnerPid = 0;
            ParadisoCard.Instance = 0;
        }
    }
    KeReleaseSpinLock(&ParadisoCard.Lock, irql);
    return status;
}

static NTSTATUS
ParadisoDetachRequest(_In_ WDFREQUEST Request, _In_ size_t OutputLength, _In_ size_t InputLength)
{
    if (InputLength != 0 || OutputLength != 0) {
        return STATUS_INVALID_PARAMETER;
    }
    return ParadisoDetach(STATUS_SUCCESS, WdfRequestGetFileObject(Request))
               ? STATUS_SUCCESS
               : STATUS_INVALID_DEVICE_STATE;
}

static VOID
ParadisoEvtControlIoctl(_In_ WDFQUEUE Queue,
                        _In_ WDFREQUEST Request,
                        _In_ size_t OutputBufferLength,
                        _In_ size_t InputBufferLength,
                        _In_ ULONG IoControlCode)
{
    NTSTATUS status;

    UNREFERENCED_PARAMETER(Queue);

    switch (IoControlCode) {
    case PARADISO_IOCTL_QUERY:
        status = ParadisoQuery(Request, OutputBufferLength, InputBufferLength);
        break;
    case PARADISO_IOCTL_ATTACH:
        status = ParadisoAttach(Request, OutputBufferLength, InputBufferLength);
        if (status == STATUS_PENDING) {
            return; // kept: completed by detach or cancel
        }
        break;
    case PARADISO_IOCTL_DETACH:
        status = ParadisoDetachRequest(Request, OutputBufferLength, InputBufferLength);
        break;
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }
    WdfRequestComplete(Request, status);
}
