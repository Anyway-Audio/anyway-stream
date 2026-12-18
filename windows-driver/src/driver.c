// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 1: builds with the EWDK; not yet loaded.
//
// Driver and device: DriverEntry, EvtDriverDeviceAdd, and the device's
// prepare/release hardware callbacks, which add and remove the two ACX
// circuits (one render endpoint, one capture endpoint). The order follows
// Microsoft Learn's "ACX device enumeration" page for a static device.

#include "anyway.h"

#ifdef __cplusplus
extern "C" {
#endif
DRIVER_INITIALIZE DriverEntry;
#ifdef __cplusplus
}
#endif

static EVT_WDF_DRIVER_DEVICE_ADD AnywayEvtDeviceAdd;
static EVT_WDF_DEVICE_PREPARE_HARDWARE AnywayEvtDevicePrepareHardware;
static EVT_WDF_DEVICE_RELEASE_HARDWARE AnywayEvtDeviceReleaseHardware;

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

    WDF_DRIVER_CONFIG_INIT(&config, AnywayEvtDeviceAdd);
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
AnywayEvtDeviceAdd(_In_ WDFDRIVER Driver, _Inout_ PWDFDEVICE_INIT DeviceInit)
{
    NTSTATUS status;
    WDF_PNPPOWER_EVENT_CALLBACKS pnpPower;
    ACX_DEVICEINIT_CONFIG deviceInitConfig;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDEVICE device;
    ACX_DEVICE_CONFIG deviceConfig;
    PANYWAY_DEVICE_CONTEXT deviceContext;

    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpPower);
    pnpPower.EvtDevicePrepareHardware = AnywayEvtDevicePrepareHardware;
    pnpPower.EvtDeviceReleaseHardware = AnywayEvtDeviceReleaseHardware;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpPower);

    // ACX adds what it needs to the device before it is created.
    ACX_DEVICEINIT_CONFIG_INIT(&deviceInitConfig);
    status = AcxDeviceInitInitialize(DeviceInit, &deviceInitConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, ANYWAY_DEVICE_CONTEXT);
    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ACX_DEVICE_CONFIG_INIT(&deviceConfig);
    status = AcxDeviceInitialize(device, &deviceConfig);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // The card clock starts with the device and runs for its whole life, so
    // its frame count never restarts while the device exists (design §2).
    deviceContext = AnywayGetDeviceContext(device);
    AnywayClockInit(&deviceContext->Clock);
    deviceContext->Render = NULL;
    deviceContext->Capture = NULL;
    return STATUS_SUCCESS;
}

// AcxDeviceAddCircuit may only be called from here, and AcxDeviceRemoveCircuit
// only from release hardware (both reference pages). The circuits are created
// on each prepare and removed on each release: the "always destroy and
// recreate" choice the ACX device enumeration page allows for rebalance.
static NTSTATUS
AnywayEvtDevicePrepareHardware(_In_ WDFDEVICE Device,
                                 _In_ WDFCMRESLIST ResourcesRaw,
                                 _In_ WDFCMRESLIST ResourcesTranslated)
{
    UNREFERENCED_PARAMETER(ResourcesRaw);
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    return AnywayCreateCircuits(Device);
}

static NTSTATUS
AnywayEvtDeviceReleaseHardware(_In_ WDFDEVICE Device,
                                 _In_ WDFCMRESLIST ResourcesTranslated)
{
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    AnywayRemoveCircuits(Device);
    return STATUS_SUCCESS;
}
