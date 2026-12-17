// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 2.
//
// The two ACX circuits. Each is a whole single-circuit endpoint and the
// streaming circuit for it (ACX streaming page): a streaming pin, which
// takes the RT packet stream, and a bridge pin, which describes the
// endpoint (a line connector). Both endpoints offer 48 kHz in three
// formats, for the RAW and DEFAULT signal processing modes, at the card's
// channel counts (render: the output ring's, capture: the input ring's),
// read from the registry at each start (card.c).

#include "paradiso.h"

// Circuit names. Each must match the reference string of the device
// interfaces the INF adds for it (AcxCircuitInitAssignName page). Keep in
// step with KSNAME_Render / KSNAME_Capture in ParadisoCard.inf.
DECLARE_CONST_UNICODE_STRING(ParadisoRenderName, L"ParadisoRender");
DECLARE_CONST_UNICODE_STRING(ParadisoCaptureName, L"ParadisoCapture");

// Component IDs (AcxCircuitInitSetComponentId). Generated for Paradiso.
static const GUID ParadisoRenderComponentId = {
    0x098656BB, 0x2ECA, 0x43FD, {0x90, 0xB6, 0x86, 0x67, 0x9C, 0x60, 0xEC, 0xEB}};
static const GUID ParadisoCaptureComponentId = {
    0xC0967A23, 0x7457, 0x4B20, {0xBB, 0x1A, 0x9B, 0x51, 0x33, 0xA6, 0xEF, 0xE3}};

// System GUIDs, taken from the headers' STATIC_ forms so no INITGUID is needed.
static const GUID ParadisoCategoryAudio = {STATIC_KSCATEGORY_AUDIO};
static const GUID ParadisoNodeLineConnector = {STATIC_KSNODETYPE_LINE_CONNECTOR};
static const GUID ParadisoModeDefault = {STATIC_AUDIO_SIGNALPROCESSINGMODE_DEFAULT};
static const GUID ParadisoTypeAudio = {STATIC_KSDATAFORMAT_TYPE_AUDIO};
static const GUID ParadisoSubtypePcm = {STATIC_KSDATAFORMAT_SUBTYPE_PCM};
static const GUID ParadisoSubtypeFloat = {STATIC_KSDATAFORMAT_SUBTYPE_IEEE_FLOAT};
static const GUID ParadisoSpecifierWaveFormatEx = {STATIC_KSDATAFORMAT_SPECIFIER_WAVEFORMATEX};

#define PARADISO_WAVE_FORMAT_EXTENSIBLE 0xFFFEu

// Speaker positions for the usual layouts (ksmedia.h's KSAUDIO_SPEAKER_*,
// written out): stereo, quad, 5.1 and 7.1. Any other count has no positions
// (mask 0: "direct out", design note §3).
static ULONG
ParadisoChannelMask(_In_ ULONG Channels)
{
    switch (Channels) {
    case 2:
        return 0x3u;   // front left, front right
    case 4:
        return 0x33u;  // front left/right, back left/right
    case 6:
        return 0x3Fu;  // 5.1
    case 8:
        return 0x63Fu; // 7.1 (side left/right)
    default:
        return 0;
    }
}

static VOID
ParadisoFillKsFormat(_Out_ KSDATAFORMAT_WAVEFORMATEXTENSIBLE *Format,
                     _In_ ULONG Channels,
                     _In_ USHORT ContainerBits,
                     _In_ USHORT ValidBits,
                     _In_ BOOLEAN IsFloat)
{
    USHORT blockAlign = (USHORT)(Channels * (ContainerBits / 8u)); // at most 256 * 4

    RtlZeroMemory(Format, sizeof(*Format));

    Format->DataFormat.FormatSize = sizeof(KSDATAFORMAT_WAVEFORMATEXTENSIBLE);
    Format->DataFormat.Flags = 0;
    Format->DataFormat.SampleSize = blockAlign;
    Format->DataFormat.Reserved = 0;
    Format->DataFormat.MajorFormat = ParadisoTypeAudio;
    Format->DataFormat.SubFormat = IsFloat ? ParadisoSubtypeFloat : ParadisoSubtypePcm;
    Format->DataFormat.Specifier = ParadisoSpecifierWaveFormatEx;

    Format->WaveFormatExt.Format.wFormatTag = PARADISO_WAVE_FORMAT_EXTENSIBLE;
    Format->WaveFormatExt.Format.nChannels = (USHORT)Channels;
    Format->WaveFormatExt.Format.nSamplesPerSec = PARADISO_SAMPLE_RATE;
    Format->WaveFormatExt.Format.nAvgBytesPerSec = PARADISO_SAMPLE_RATE * blockAlign;
    Format->WaveFormatExt.Format.nBlockAlign = blockAlign;
    Format->WaveFormatExt.Format.wBitsPerSample = ContainerBits;
    Format->WaveFormatExt.Format.cbSize =
        (USHORT)(sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX));
    Format->WaveFormatExt.Samples.wValidBitsPerSample = ValidBits;
    Format->WaveFormatExt.dwChannelMask = ParadisoChannelMask(Channels);
    Format->WaveFormatExt.SubFormat = IsFloat ? ParadisoSubtypeFloat : ParadisoSubtypePcm;
}

static VOID
ParadisoFillKsFormats(_Inout_ PPARADISO_CIRCUIT_CONTEXT Context)
{
    ParadisoFillKsFormat(&Context->KsFormats[ParadisoFormatFloat32], Context->Channels, 32, 32, TRUE);
    ParadisoFillKsFormat(&Context->KsFormats[ParadisoFormatPcm24In32], Context->Channels, 32, 24,
                         FALSE);
    ParadisoFillKsFormat(&Context->KsFormats[ParadisoFormatPcm16], Context->Channels, 16, 16, FALSE);
}

// Creates the circuit's three ACXDATAFORMAT objects and adds them to the
// streaming pin's RAW list and to a new DEFAULT-mode list.
static NTSTATUS
ParadisoAddFormats(_In_ WDFDEVICE Device, _In_ ACXCIRCUIT Circuit, _In_ ACXPIN StreamPin)
{
    NTSTATUS status;
    PPARADISO_CIRCUIT_CONTEXT circuitContext = ParadisoGetCircuitContext(Circuit);
    WDF_OBJECT_ATTRIBUTES attributes;
    ACX_DATAFORMAT_CONFIG formatConfig;
    ACX_DATAFORMAT_LIST_CONFIG listConfig;
    ACXDATAFORMATLIST rawList;
    ACXDATAFORMATLIST defaultList;
    ULONG i;

    ParadisoFillKsFormats(circuitContext);
    for (i = 0; i < ParadisoFormatCount; i++) {
        ACX_DATAFORMAT_CONFIG_INIT_KS(&formatConfig, &circuitContext->KsFormats[i]);
        WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
        attributes.ParentObject = Circuit;
        status = AcxDataFormatCreate(Device, &attributes, &formatConfig,
                                     &circuitContext->Formats[i]);
        if (!NT_SUCCESS(status)) {
            return status;
        }
    }

    rawList = AcxPinGetRawDataFormatList(StreamPin);
    if (rawList == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    ACX_DATAFORMAT_LIST_CONFIG_INIT(&listConfig);
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Circuit;
    status = AcxDataFormatListCreate(Device, &attributes, &listConfig, &defaultList);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // The first format added to a list becomes its default (float).
    for (i = 0; i < ParadisoFormatCount; i++) {
        status = AcxDataFormatListAddDataFormat(rawList, circuitContext->Formats[i]);
        if (!NT_SUCCESS(status)) {
            return status;
        }
        status = AcxDataFormatListAddDataFormat(defaultList, circuitContext->Formats[i]);
        if (!NT_SUCCESS(status)) {
            return status;
        }
    }

    return AcxPinAssignModeDataFormatList(StreamPin, &ParadisoModeDefault, defaultList);
}

// The pins, in data-flow order: render is [streaming sink -> bridge source],
// capture is [bridge sink -> streaming source]. ACX connects a circuit's
// elements in the order they are added (ACX summary of objects).
static NTSTATUS
ParadisoAddPins(_In_ WDFDEVICE Device, _In_ ACXCIRCUIT Circuit, _In_ BOOLEAN IsCapture)
{
    NTSTATUS status;
    WDF_OBJECT_ATTRIBUTES attributes;
    ACX_PIN_CONFIG streamConfig;
    ACX_PIN_CONFIG bridgeConfig;
    ACXPIN streamPin;
    ACXPIN bridgePin;
    ACXPIN pins[2];

    // The streaming pin: the one applications' streams are created on.
    ACX_PIN_CONFIG_INIT(&streamConfig);
    streamConfig.Type = IsCapture ? AcxPinTypeSource : AcxPinTypeSink;
    streamConfig.Communication = AcxPinCommunicationSink;
    streamConfig.Category = &ParadisoCategoryAudio;
    streamConfig.MaxStreams = 1; // one stream per direction (design §3)
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Circuit;
    status = AcxPinCreate(Circuit, &attributes, &streamConfig, &streamPin);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // The bridge pin: the endpoint side, a line connector both ways (design §3).
    ACX_PIN_CONFIG_INIT(&bridgeConfig);
    bridgeConfig.Type = IsCapture ? AcxPinTypeSink : AcxPinTypeSource;
    bridgeConfig.Communication = AcxPinCommunicationNone;
    bridgeConfig.Category = &ParadisoNodeLineConnector;
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Circuit;
    status = AcxPinCreate(Circuit, &attributes, &bridgeConfig, &bridgePin);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = ParadisoAddFormats(Device, Circuit, streamPin);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    if (IsCapture) {
        pins[0] = bridgePin;
        pins[1] = streamPin;
    } else {
        pins[0] = streamPin;
        pins[1] = bridgePin;
    }
    return AcxCircuitAddPins(Circuit, pins, 2);
}

static NTSTATUS
ParadisoCreateCircuit(_In_ WDFDEVICE Device, _In_ BOOLEAN IsCapture, _Out_ ACXCIRCUIT *Circuit)
{
    NTSTATUS status;
    PACXCIRCUIT_INIT circuitInit;
    WDF_OBJECT_ATTRIBUTES attributes;
    ACXCIRCUIT circuit = NULL;
    PPARADISO_CIRCUIT_CONTEXT circuitContext;

    *Circuit = NULL;

    circuitInit = AcxCircuitInitAllocate(Device);
    if (circuitInit == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    AcxCircuitInitSetComponentId(circuitInit, IsCapture ? &ParadisoCaptureComponentId
                                                        : &ParadisoRenderComponentId);
    status = AcxCircuitInitAssignName(circuitInit, IsCapture ? &ParadisoCaptureName
                                                             : &ParadisoRenderName);
    if (!NT_SUCCESS(status)) {
        AcxCircuitInitFree(circuitInit);
        return status;
    }
    AcxCircuitInitSetCircuitType(circuitInit,
                                 IsCapture ? AcxCircuitTypeCapture : AcxCircuitTypeRender);
    status = AcxCircuitInitAssignAcxCreateStreamCallback(circuitInit,
                                                         ParadisoEvtCircuitCreateStream);
    if (!NT_SUCCESS(status)) {
        AcxCircuitInitFree(circuitInit);
        return status;
    }

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, PARADISO_CIRCUIT_CONTEXT);
    status = AcxCircuitCreate(Device, &attributes, &circuitInit, &circuit);
    if (!NT_SUCCESS(status)) {
        // The caller frees the init object when AcxCircuitCreate fails
        // (AcxCircuitInitAllocate page).
        if (circuitInit != NULL) {
            AcxCircuitInitFree(circuitInit);
        }
        return status;
    }

    circuitContext = ParadisoGetCircuitContext(circuit);
    RtlZeroMemory(circuitContext, sizeof(*circuitContext));
    circuitContext->IsCapture = IsCapture;
    circuitContext->Channels = IsCapture ? ParadisoCard.Inputs : ParadisoCard.Outputs;

    status = ParadisoAddPins(Device, circuit, IsCapture);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(circuit);
        return status;
    }

    *Circuit = circuit;
    return STATUS_SUCCESS;
}

NTSTATUS
ParadisoCreateCircuits(_In_ WDFDEVICE Device)
{
    NTSTATUS status;
    PPARADISO_DEVICE_CONTEXT deviceContext = ParadisoGetDeviceContext(Device);
    ACXCIRCUIT circuit;

    if (deviceContext->Render == NULL) {
        status = ParadisoCreateCircuit(Device, FALSE, &circuit);
        if (!NT_SUCCESS(status)) {
            return status;
        }
        status = AcxDeviceAddCircuit(Device, circuit);
        if (!NT_SUCCESS(status)) {
            WdfObjectDelete(circuit);
            return status;
        }
        deviceContext->Render = circuit;
    }

    if (deviceContext->Capture == NULL) {
        status = ParadisoCreateCircuit(Device, TRUE, &circuit);
        if (!NT_SUCCESS(status)) {
            // The render circuit stays registered; release hardware removes
            // it ("The framework always calls the driver's
            // EvtDeviceReleaseHardware callback function if the driver's
            // EvtDevicePrepareHardware callback function has been called, even
            // if EvtDevicePrepareHardware returned a failure code").
            return status;
        }
        status = AcxDeviceAddCircuit(Device, circuit);
        if (!NT_SUCCESS(status)) {
            WdfObjectDelete(circuit);
            return status;
        }
        deviceContext->Capture = circuit;
    }

    return STATUS_SUCCESS;
}

// Un-registering a circuit is how ACX deletes it (ACX device enumeration page,
// "ACX device rebalance").
VOID
ParadisoRemoveCircuits(_In_ WDFDEVICE Device)
{
    PPARADISO_DEVICE_CONTEXT deviceContext = ParadisoGetDeviceContext(Device);

    if (deviceContext->Render != NULL) {
        (VOID)AcxDeviceRemoveCircuit(Device, deviceContext->Render);
        deviceContext->Render = NULL;
    }
    if (deviceContext->Capture != NULL) {
        (VOID)AcxDeviceRemoveCircuit(Device, deviceContext->Capture);
        deviceContext->Capture = NULL;
    }
}
