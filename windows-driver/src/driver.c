// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 2.
//
// Driver and device: DriverEntry, EvtDriverDeviceAdd, and the device's
// prepare/release hardware callbacks, which start and stop the card
// (card.c) and add and remove the two ACX circuits (one render endpoint,
// one capture endpoint). The order follows Microsoft Learn's "ACX device
// enumeration" page for a static device. The device add also makes the
// control device (control.c); the device's cleanup deletes it.

#include "paradiso.h"

#ifdef __cplusplus
extern "C" {
#endif
DRIVER_INITIALIZE DriverEntry;
#ifdef __cplusplus
}
#endif

static EVT_WDF_DRIVER_DEVICE_ADD ParadisoEvtDeviceAdd;
static EVT_WDF_DEVICE_PREPARE_HARDWARE ParadisoEvtDevicePrepareHardware;
static EVT_WDF_DEVICE_RELEASE_HARDWARE ParadisoEvtDeviceReleaseHardware;
static EVT_WDF_OBJECT_CONTEXT_CLEANUP ParadisoEvtDeviceCleanup;

#ifdef __cplusplus
extern "C"
#endif
NTSTATUS
DriverEntry(_In_ PDRIVER_OBJECT DriverObject, _In_ PUNICODE_STRING RegistryPath)
{
    NTSTATUS status;
    WDF_DRIVER_CONFIG config;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDRIVER driver;
    ACX_DRIVER_CONFIG acxConfig;

    ParadisoCardInitialize();

    WDF_DRIVER_CONFIG_INIT(&config, ParadisoEvtDeviceAdd);
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);

    status = WdfDriverCreate(DriverObject, RegistryPath, &attributes, &config, &driver);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_DRIVER_CONFIG_INIT(&acxConfig);
    status = AcxDriverInitialize(driver, &acxConfig);
    return status;
}

static NTSTATUS
ParadisoEvtDeviceAdd(_In_ WDFDRIVER Driver, _Inout_ PWDFDEVICE_INIT DeviceInit)
{
    NTSTATUS status;
    WDF_PNPPOWER_EVENT_CALLBACKS pnpPower;
    ACX_DEVICEINIT_CONFIG deviceInitConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDEVICE device;
    ACX_DEVICE_CONFIG deviceConfig;
    PPARADISO_DEVICE_CONTEXT deviceContext;

    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpPower);
    pnpPower.EvtDevicePrepareHardware = ParadisoEvtDevicePrepareHardware;
    pnpPower.EvtDeviceReleaseHardware = ParadisoEvtDeviceReleaseHardware;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpPower);

    // ACX adds what it needs to the device before it is created.
    ACX_DEVICEINIT_CONFIG_INIT(&deviceInitConfig);
    status = AcxDeviceInitInitialize(DeviceInit, &deviceInitConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, PARADISO_DEVICE_CONTEXT);
    attributes.EvtCleanupCallback = ParadisoEvtDeviceCleanup;
    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_DEVICE_CONFIG_INIT(&deviceConfig);
    status = AcxDeviceInitialize(device, &deviceConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    deviceContext = ParadisoGetDeviceContext(device);
    deviceContext->Render = NULL;
    deviceContext->Capture = NULL;

    return ParadisoCardDeviceAdd(device);
}

static VOID
ParadisoEvtDeviceCleanup(_In_ WDFOBJECT Object)
{
    ParadisoCardDeviceCleanup((WDFDEVICE)Object);
}

// AcxDeviceAddCircuit may only be called from here, and AcxDeviceRemoveCircuit
// only from release hardware (both reference pages). The circuits are created
// on each prepare and removed on each release: the "always destroy and
// recreate" choice the ACX device enumeration page allows for rebalance.
static NTSTATUS
ParadisoEvtDevicePrepareHardware(_In_ WDFDEVICE Device,
                                 _In_ WDFCMRESLIST ResourcesRaw,
                                 _In_ WDFCMRESLIST ResourcesTranslated)
{
    NTSTATUS status;

    UNREFERENCED_PARAMETER(ResourcesRaw);
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    // The card first: it reads the channel counts the circuits are made with,
    // and starts the clock at frame 0 (design §2: the card frame count runs
    // from each device start).
    status = ParadisoCardStart(Device);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    status = ParadisoCreateCircuits(Device);
    if (!NT_SUCCESS(status)) {
        ParadisoCardStop();
    }
    return status;
}

static NTSTATUS
ParadisoEvtDeviceReleaseHardware(_In_ WDFDEVICE Device,
                                 _In_ WDFCMRESLIST ResourcesTranslated)
{
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    ParadisoRemoveCircuits(Device);
    ParadisoCardStop();
    return STATUS_SUCCESS;
}
