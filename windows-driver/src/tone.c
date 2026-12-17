// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Paradiso Windows sound card, STAGE 1: builds with the EWDK; not yet loaded.
//
// One period of the capture test tone: 1 kHz at 48 kHz is exactly 48
// frames, so frame f of the card clock carries sample (f mod 48) and the
// phase follows the card frame count exactly. Amplitude 0.5 (-6 dBFS).
// The values were computed off line (0.5 * sin(2 * pi * k / 48)), so the
// driver does no floating-point arithmetic at all. The float table holds
// IEEE 754 single-precision bit patterns; the 24-in-32 table holds the
// 24-bit value in the top three bytes (low byte zero).

#include "paradiso.h"

const ULONG ParadisoToneFloatBits[PARADISO_TONE_PERIOD] = {
    0x00000000u, 0x3D85A8A8u, 0x3E0483EEu, 0x3E43EF15u, 0x3E800000u, 0x3E9BD7CAu,
    0x3EB504F3u, 0x3ECB1934u, 0x3EDDB3D7u, 0x3EEC835Eu, 0x3EF746EAu, 0x3EFDCF55u,
    0x3F000000u, 0x3EFDCF55u, 0x3EF746EAu, 0x3EEC835Eu, 0x3EDDB3D7u, 0x3ECB1934u,
    0x3EB504F3u, 0x3E9BD7CAu, 0x3E800000u, 0x3E43EF15u, 0x3E0483EEu, 0x3D85A8A8u,
    0x00000000u, 0xBD85A8A8u, 0xBE0483EEu, 0xBE43EF15u, 0xBE800000u, 0xBE9BD7CAu,
    0xBEB504F3u, 0xBECB1934u, 0xBEDDB3D7u, 0xBEEC835Eu, 0xBEF746EAu, 0xBEFDCF55u,
    0xBF000000u, 0xBEFDCF55u, 0xBEF746EAu, 0xBEEC835Eu, 0xBEDDB3D7u, 0xBECB1934u,
    0xBEB504F3u, 0xBE9BD7CAu, 0xBE800000u, 0xBE43EF15u, 0xBE0483EEu, 0xBD85A8A8u,
};

const LONG ParadisoTonePcm24In32[PARADISO_TONE_PERIOD] = {
    0, 140151296, 277904896, 410903040, 536870912, 653652480,
    759249920, 851856640, 929887488, 992007936, 1037154816, 1064555776,
    1073741824, 1064555776, 1037154816, 992007936, 929887488, 851856640,
    759249920, 653652480, 536870912, 410903040, 277904896, 140151296,
    0, -140151296, -277904896, -410903040, -536870912, -653652480,
    -759249920, -851856640, -929887488, -992007936, -1037154816, -1064555776,
    -1073741824, -1064555776, -1037154816, -992007936, -929887488, -851856640,
    -759249920, -653652480, -536870912, -410903040, -277904896, -140151296,
};

const SHORT ParadisoTonePcm16[PARADISO_TONE_PERIOD] = {
    0, 2138, 4240, 6270, 8192, 9974, 11585, 12998,
    14189, 15136, 15825, 16243, 16384, 16243, 15825, 15136,
    14189, 12998, 11585, 9974, 8192, 6270, 4240, 2138,
    0, -2138, -4240, -6270, -8192, -9974, -11585, -12998,
    -14189, -15136, -15825, -16243, -16384, -16243, -15825, -15136,
    -14189, -12998, -11585, -9974, -8192, -6270, -4240, -2138,
};
