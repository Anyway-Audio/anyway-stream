// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Anyway Card for Windows, STAGE 1: builds with the EWDK; not yet loaded.
//
// The card clock in stage 1: QPC at nominal rate, 48,000 frames a second.
// Integer arithmetic only. Stage 2 replaces this with the layout crate's
// CardClock (steered by the engine) behind the same two functions.

#include "anyway.h"

VOID
AnywayClockInit(_Out_ PANYWAY_CLOCK Clock)
{
    LARGE_INTEGER frequency;
    LARGE_INTEGER now;

    now = KeQueryPerformanceCounter(&frequency);
    Clock->OriginQpc = now.QuadPart;
    // The frequency is fixed at boot and never zero; guard anyway so a
    // division by zero is impossible.
    Clock->QpcFrequency = frequency.QuadPart > 0 ? frequency.QuadPart : 1;
}

// Card frame at QPC value Qpc: floor((Qpc - origin) * rate / frequency),
// computed as whole seconds plus remainder so the product cannot overflow
// for any uptime (remainder < frequency, and frequency * 48000 fits in 64
// bits for any frequency below about 3.8e14 Hz).
LONGLONG
AnywayClockFrameAt(_In_ const ANYWAY_CLOCK *Clock, _In_ LONGLONG Qpc)
{
    ULONGLONG elapsed;
    ULONGLONG frequency = (ULONGLONG)Clock->QpcFrequency;

    if (Qpc <= Clock->OriginQpc) {
        return 0;
    }
    elapsed = (ULONGLONG)(Qpc - Clock->OriginQpc);
    return (LONGLONG)((elapsed / frequency) * ANYWAY_SAMPLE_RATE +
                      ((elapsed % frequency) * ANYWAY_SAMPLE_RATE) / frequency);
}

// The QPC value at which card frame Frame starts (the inverse, rounded up so
// that AnywayClockFrameAt(AnywayClockQpcAt(f)) == f).
LONGLONG
AnywayClockQpcAt(_In_ const ANYWAY_CLOCK *Clock, _In_ LONGLONG Frame)
{
    ULONGLONG frames;
    ULONGLONG frequency = (ULONGLONG)Clock->QpcFrequency;
    ULONGLONG seconds;
    ULONGLONG rest;

    if (Frame <= 0) {
        return Clock->OriginQpc;
    }
    frames = (ULONGLONG)Frame;
    seconds = frames / ANYWAY_SAMPLE_RATE;
    rest = frames % ANYWAY_SAMPLE_RATE;
    return Clock->OriginQpc + (LONGLONG)(seconds * frequency +
                                         (rest * frequency + ANYWAY_SAMPLE_RATE - 1) /
                                             ANYWAY_SAMPLE_RATE);
}
