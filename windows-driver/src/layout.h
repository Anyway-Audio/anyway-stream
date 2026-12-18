// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// The shared region (layout version 3) and the Rust kernel core's C
// surface (windows-driver/core, linked as anyway_card_kcore.lib).
//
// Every number here is checked against the Rust definitions on Linux:
// windows-driver/core/src/tests.rs parses this file and compares each
// PK_ define with the layout crate (offset_of! for the header fields), so
// a reordering on either side breaks the Linux CI. The C structures below
// are checked against the same defines with static assertions, so the
// driver build breaks too.
//
// Include after ntddk.h (ULONG, ULONGLONG, PUCHAR).

#ifndef ANYWAY_LAYOUT_H
#define ANYWAY_LAYOUT_H

#define PK_LAYOUT_VERSION 3
#define PK_SAMPLE_RATE 48000
#define PK_RING_FRAMES 8192
#define PK_MIN_CHANNELS 2
#define PK_MAX_CHANNELS 256
#define PK_MAX_TIMING_FRAMES 4096
#define PK_REGION_BYTES 16924672
#define PK_HEADER_BYTES 16384
#define PK_HOST_CLOCK_MACH 1
#define PK_HOST_CLOCK_QPC 2
#define PK_FLAG_KERNEL_CLAIM 1

// Sample formats of pk_render / pk_capture.
#define PK_FORMAT_FLOAT32 0
#define PK_FORMAT_PCM24_IN_32 1
#define PK_FORMAT_PCM16 2

// Sizes of the structures shared with the Rust core.
#define PK_CLOCK_BYTES 40
#define PK_CARD_TIME_BYTES 24
#define PK_INIT_BYTES 48
#define PK_VIEW_BYTES 48
#define PK_SLOT_BYTES 16

// The attachment slot's states and results (PK_SLOT, pk_slot_*).
#define PK_SLOT_FREE 0
#define PK_SLOT_CLAIMING 1
#define PK_SLOT_ATTACHED 2
#define PK_SLOT_DRAINING 3
#define PK_SLOT_OK 0
#define PK_SLOT_BUSY 1
#define PK_SLOT_CLOSED 2
#define PK_SLOT_NOT_CLAIMING 3

// Byte offsets of the region header's fields. The driver never touches the
// header itself (the Rust core does); these are for a C port of the core
// (design note section 1.5, fallback) and for debugging.
#define PK_OFF_MARK 0
#define PK_OFF_VERSION 8
#define PK_OFF_GENERATION 12
#define PK_OFF_INPUTS 16
#define PK_OFF_OUTPUTS 20
#define PK_OFF_INSTANCE 24
#define PK_OFF_OWNER 32
#define PK_OFF_INPUT_HEAD 40
#define PK_OFF_OUTPUT_HEAD 48
#define PK_OFF_INPUT_MISSING 56
#define PK_OFF_TARGET_SEQ 64
#define PK_OFF_TARGET_GEN 68
#define PK_OFF_TARGET_HOST 72
#define PK_OFF_TARGET_FRAME 80
#define PK_OFF_TARGET_RATIO 88
#define PK_OFF_HEARTBEAT 96
#define PK_OFF_CARD_SEQ 104
#define PK_OFF_CARD_HOST 112
#define PK_OFF_CARD_FRAME 120
#define PK_OFF_CARD_TICKS_PER_FRAME 128
#define PK_OFF_HOST_CLOCK 136
#define PK_OFF_SAMPLE_RATE 140
#define PK_OFF_TICKS_PER_SECOND 144
#define PK_OFF_RING_FRAMES 152
#define PK_OFF_MAX_CHANNELS 156
#define PK_OFF_INPUT_LEAD 160
#define PK_OFF_OUTPUT_LAG 164
#define PK_OFF_TIMING_EPOCH 168
#define PK_OFF_FLAGS 172
#define PK_OFF_LATE_TICKS 176
#define PK_OFF_OUTPUT_RING 16384
#define PK_OFF_INPUT_RING 8470528
#define PK_OFF_RING_STAMPS 8388608
#define PK_RING_BYTES 8454144

// The header as C sees it (all fields are accessed atomically by the Rust
// core; plain types here, for offsets only).
typedef struct _PK_REGION_HEADER {
    ULONGLONG Mark;
    ULONG Version;
    ULONG Generation;
    ULONG Inputs;
    ULONG Outputs;
    ULONGLONG Instance;
    ULONGLONG Owner;
    ULONGLONG InputHead;
    ULONGLONG OutputHead;
    ULONGLONG InputMissing;
    ULONG TargetSeq;
    ULONG TargetGen;
    ULONGLONG TargetHost;
    ULONGLONG TargetFrame; // f64 bits
    ULONGLONG TargetRatio; // f64 bits
    ULONGLONG Heartbeat;
    ULONG CardSeq;
    ULONG Pad0;
    ULONGLONG CardHost;
    ULONGLONG CardFrame;
    ULONGLONG CardTicksPerFrame; // f64 bits
    ULONG HostClock;
    ULONG SampleRate;
    ULONGLONG TicksPerSecond;
    ULONG RingFrames;
    ULONG MaxChannels;
    ULONG InputLead;
    ULONG OutputLag;
    ULONG TimingEpoch;
    ULONG Flags;
    ULONGLONG LateTicks;
} PK_REGION_HEADER;

// CardTime (layout crate): the latest zero timestamp of the card clock.
typedef struct _PK_CARD_TIME {
    ULONGLONG HostTicks;
    ULONGLONG Frame;
    double TicksPerFrame;
} PK_CARD_TIME, *PPK_CARD_TIME;

// CardClock: opaque storage, written only by pk_clock_init/pk_clock_advance.
typedef struct _PK_CLOCK {
    ULONGLONG Opaque[PK_CLOCK_BYTES / 8];
} PK_CLOCK, *PPK_CLOCK;

// Init (layout crate): what pk_attach_init writes into a fresh header.
typedef struct _PK_INIT {
    ULONG Inputs;
    ULONG Outputs;
    ULONGLONG Instance;
    ULONG HostClock;
    ULONG InputLead;
    ULONGLONG TicksPerSecond;
    ULONG OutputLag;
    ULONG Flags;
    ULONGLONG Owner;
} PK_INIT;

// KernelView (layout crate): the driver's private state for an attached
// region. Opaque; written only by the Rust core.
typedef struct _PK_VIEW {
    ULONGLONG Opaque[PK_VIEW_BYTES / 8];
} PK_VIEW, *PPK_VIEW;

// Slot (windows-driver/core/src/slot.rs): who holds the claim on the card.
// Written only by the pk_slot_* functions, under the card lock; State may
// be read directly under the same lock. All zero is PK_SLOT_FREE.
typedef struct _PK_SLOT {
    ULONG State;      // PK_SLOT_FREE .. PK_SLOT_DRAINING
    ULONG FileClosed; // claiming only: the claiming handle was cleaned up
    ULONG_PTR File;   // the WDFFILEOBJECT of the claim or attachment
} PK_SLOT, *PPK_SLOT;

// C_ASSERT (ntdef.h / winnt.h): MSVC's C mode has no _Static_assert
// without /std:c11, which the WDK project does not set.
#define PK_STATIC_ASSERT(e, name) C_ASSERT(e)
PK_STATIC_ASSERT(sizeof(PK_CARD_TIME) == PK_CARD_TIME_BYTES, "PK_CARD_TIME");
PK_STATIC_ASSERT(sizeof(PK_CLOCK) == PK_CLOCK_BYTES, "PK_CLOCK");
PK_STATIC_ASSERT(sizeof(PK_INIT) == PK_INIT_BYTES, "PK_INIT");
PK_STATIC_ASSERT(sizeof(PK_VIEW) == PK_VIEW_BYTES, "PK_VIEW");
PK_STATIC_ASSERT(sizeof(PK_SLOT) == PK_SLOT_BYTES, "PK_SLOT");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_SLOT, File) == 8, "PK_SLOT.File");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Version) == PK_OFF_VERSION, "Version");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Generation) == PK_OFF_GENERATION, "Generation");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Inputs) == PK_OFF_INPUTS, "Inputs");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Outputs) == PK_OFF_OUTPUTS, "Outputs");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Instance) == PK_OFF_INSTANCE, "Instance");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Owner) == PK_OFF_OWNER, "Owner");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, InputHead) == PK_OFF_INPUT_HEAD, "InputHead");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, OutputHead) == PK_OFF_OUTPUT_HEAD, "OutputHead");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, InputMissing) == PK_OFF_INPUT_MISSING, "InputMissing");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TargetSeq) == PK_OFF_TARGET_SEQ, "TargetSeq");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TargetGen) == PK_OFF_TARGET_GEN, "TargetGen");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TargetHost) == PK_OFF_TARGET_HOST, "TargetHost");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TargetFrame) == PK_OFF_TARGET_FRAME, "TargetFrame");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TargetRatio) == PK_OFF_TARGET_RATIO, "TargetRatio");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Heartbeat) == PK_OFF_HEARTBEAT, "Heartbeat");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, CardSeq) == PK_OFF_CARD_SEQ, "CardSeq");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, CardHost) == PK_OFF_CARD_HOST, "CardHost");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, CardFrame) == PK_OFF_CARD_FRAME, "CardFrame");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, CardTicksPerFrame) == PK_OFF_CARD_TICKS_PER_FRAME, "CardTicksPerFrame");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, HostClock) == PK_OFF_HOST_CLOCK, "HostClock");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, SampleRate) == PK_OFF_SAMPLE_RATE, "SampleRate");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TicksPerSecond) == PK_OFF_TICKS_PER_SECOND, "TicksPerSecond");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, RingFrames) == PK_OFF_RING_FRAMES, "RingFrames");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, MaxChannels) == PK_OFF_MAX_CHANNELS, "MaxChannels");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, InputLead) == PK_OFF_INPUT_LEAD, "InputLead");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, OutputLag) == PK_OFF_OUTPUT_LAG, "OutputLag");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, TimingEpoch) == PK_OFF_TIMING_EPOCH, "TimingEpoch");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, Flags) == PK_OFF_FLAGS, "Flags");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_REGION_HEADER, LateTicks) == PK_OFF_LATE_TICKS, "LateTicks");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, Instance) == 8, "PK_INIT.Instance");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, TicksPerSecond) == 24, "PK_INIT.TicksPerSecond");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, HostClock) == 16, "PK_INIT.HostClock");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, InputLead) == 20, "PK_INIT.InputLead");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, OutputLag) == 32, "PK_INIT.OutputLag");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, Flags) == 36, "PK_INIT.Flags");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_INIT, Owner) == 40, "PK_INIT.Owner");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_CARD_TIME, Frame) == 8, "PK_CARD_TIME.Frame");
PK_STATIC_ASSERT(FIELD_OFFSET(PK_CARD_TIME, TicksPerFrame) == 16, "PK_CARD_TIME.TicksPerFrame");
PK_STATIC_ASSERT(PK_OFF_INPUT_RING == PK_OFF_OUTPUT_RING + PK_RING_BYTES, "rings");
PK_STATIC_ASSERT(PK_REGION_BYTES == PK_HEADER_BYTES + 2 * PK_RING_BYTES, "region");

// The Rust core (windows-driver/core/src/lib.rs). None blocks, allocates
// or makes a system call; all are callable at IRQL <= DISPATCH_LEVEL.
// Floating point is used inside (SSE only, which x64 kernel code may use
// without saving state).
#ifdef __cplusplus
extern "C" {
#endif
void pk_clock_init(PPK_CLOCK Clock, ULONGLONG Now, ULONGLONG TicksPerSecond);
void pk_clock_advance(PPK_CLOCK Clock, ULONGLONG Now, const PK_VIEW *View,
                      ULONGLONG TicksPerSecond, PPK_CARD_TIME Out);
LONGLONG pk_frame_at(const PK_CARD_TIME *Time, ULONGLONG Qpc);
LONGLONG pk_qpc_at(const PK_CARD_TIME *Time, LONGLONG Frame);
// Writes the header but not the mark; pk_attach_publish stores the mark
// once the ATTACH is kept, so a refused ATTACH never looks like a card.
int pk_attach_init(PPK_VIEW View, PUCHAR Base, SIZE_T Length, const PK_INIT *Init);
void pk_attach_publish(const PK_VIEW *View);
void pk_publish_card_time(PPK_VIEW View, const PK_CARD_TIME *Time);
void pk_publish_status(const PK_VIEW *View, ULONGLONG LateTicks, ULONGLONG Owner);
void pk_publish_timing(PPK_VIEW View, ULONG InputLead, ULONG OutputLag);
ULONGLONG pk_input_missing(const PK_VIEW *View);
void pk_render(PPK_VIEW View, ULONGLONG Frame, const UCHAR *Source, ULONG Frames,
               ULONG Format, ULONG Channels);
ULONG pk_capture(PPK_VIEW View, ULONGLONG Frame, PUCHAR Destination, ULONG Frames,
                 ULONG Format, ULONG Channels);
// The attachment slot (slot.rs), each called with the card lock held.
// Claim: PK_SLOT_OK or PK_SLOT_BUSY. Keep: PK_SLOT_OK (now attached),
// PK_SLOT_CLOSED (the claiming handle was closed; the slot is free again)
// or PK_SLOT_NOT_CLAIMING; keep_check answers the same without a change.
// FileClosed: marks a claim through File, and returns 1 if an attachment
// through File is to be ended. Detach (File 0: any): 1 if it ended one.
ULONG pk_slot_claim(PPK_SLOT Slot, ULONG_PTR File);
ULONG pk_slot_keep_check(const PK_SLOT *Slot);
ULONG pk_slot_keep(PPK_SLOT Slot);
void pk_slot_abandon(PPK_SLOT Slot);
ULONG pk_slot_file_closed(PPK_SLOT Slot, ULONG_PTR File);
ULONG pk_slot_detach(PPK_SLOT Slot, ULONG_PTR File);
void pk_slot_cancelled(PPK_SLOT Slot);
void pk_slot_drained(PPK_SLOT Slot);
#ifdef __cplusplus
}
#endif

#endif // ANYWAY_LAYOUT_H
