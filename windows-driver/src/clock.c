// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 1: builds with the EWDK; not yet loaded.
//
// The card clock in stage 1: QPC at nominal rate, 48,000 frames a second.
// Integer arithmetic only. Stage 2 replaces this with the layout crate's
// CardClock (steered by the engine) behind the same two functions.

#include "paradiso.h"

VOID
ParadisoClockInit(_Out_ PPARADISO_CLOCK Clock)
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
ParadisoClockFrameAt(_In_ const PARADISO_CLOCK *Clock, _In_ LONGLONG Qpc)
{
    ULONGLONG elapsed;
    ULONGLONG frequency = (ULONGLONG)Clock->QpcFrequency;

    if (Qpc <= Clock->OriginQpc) {
        return 0;
    }
    elapsed = (ULONGLONG)(Qpc - Clock->OriginQpc);
    return (LONGLONG)((elapsed / frequency) * PARADISO_SAMPLE_RATE +
                      ((elapsed % frequency) * PARADISO_SAMPLE_RATE) / frequency);
}

// The QPC value at which card frame Frame starts (the inverse, rounded up so
// that ParadisoClockFrameAt(ParadisoClockQpcAt(f)) == f).
LONGLONG
ParadisoClockQpcAt(_In_ const PARADISO_CLOCK *Clock, _In_ LONGLONG Frame)
{
    ULONGLONG frames;
    ULONGLONG frequency = (ULONGLONG)Clock->QpcFrequency;
    ULONGLONG seconds;
    ULONGLONG rest;

    if (Frame <= 0) {
        return Clock->OriginQpc;
    }
    frames = (ULONGLONG)Frame;
    seconds = frames / PARADISO_SAMPLE_RATE;
    rest = frames % PARADISO_SAMPLE_RATE;
    return Clock->OriginQpc + (LONGLONG)(seconds * frequency +
                                         (rest * frequency + PARADISO_SAMPLE_RATE - 1) /
                                             PARADISO_SAMPLE_RATE);
}
