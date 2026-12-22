/* SPDX-License-Identifier: AGPL-3.0-or-later */
/* Copyright (C) 2026 Chase Fiore */
/*
 * A simulated machine clock, shared by a program under test (through
 * vclock_preload.c) and by the judge (vclockctl.c).
 *
 * The oscillator is a fixed, seeded function of the host's
 * CLOCK_MONOTONIC_RAW: a constant frequency error, a random walk of the
 * frequency and a slow sine (temperature). On top of it sits what
 * the kernel keeps for a real one: a frequency adjustment and steps.
 * Nothing here ever changes a clock of the host.
 */
#ifndef VCLOCK_H
#define VCLOCK_H
#include <math.h>
#include <stdint.h>
#include <time.h>

#define VCLOCK_MAGIC 0x76636c6b30303032ULL
#define VCLOCK_SEGMENTS 14400 /* one second each: 4 hours */

struct vclock {
	uint64_t magic;
	uint32_t seq; /* odd while the steering state is written */
	uint32_t lock;
	int64_t host0; /* host CLOCK_MONOTONIC_RAW at the oscillator's start */
	int64_t raw0;  /* the simulated CLOCK_MONOTONIC_RAW then */
	/* The steering: from raw_ref the wall clock runs at 1 + rate. */
	int64_t raw_ref;
	int64_t wall_ref;
	double wall_frac;
	double rate;
	int64_t freq; /* struct timex units, 2^-16 ppm */
	int64_t tick; /* microseconds, 10000 nominal */
	int32_t status, tai;
	int64_t maxerror, esterror;
	/* Counters the harness reads. */
	uint64_t adjustments, steps, unsupported;
	uint64_t stamps_converted, wall_reads;
	double osc_rate[VCLOCK_SEGMENTS];
	double osc_sum[VCLOCK_SEGMENTS]; /* ns gained by the start of the segment */
};

#define VC_LOAD(p) __atomic_load_n(&(p), __ATOMIC_ACQUIRE)

static inline double vclock_osc_ns(const struct vclock *v, int64_t host_raw)
{
	int64_t dt = host_raw - v->host0;
	int64_t i = dt / 1000000000;
	if (dt < 0)
		i = 0;
	if (i >= VCLOCK_SEGMENTS)
		i = VCLOCK_SEGMENTS - 1;
	return v->osc_sum[i] + v->osc_rate[i] * (double)(dt - i * 1000000000);
}

/* The simulated CLOCK_MONOTONIC_RAW at a host CLOCK_MONOTONIC_RAW. */
static inline int64_t vclock_raw(const struct vclock *v, int64_t host_raw)
{
	return v->raw0 + (host_raw - v->host0) + llround(vclock_osc_ns(v, host_raw));
}

/* The simulated CLOCK_REALTIME at a host CLOCK_MONOTONIC_RAW, on the
 * steering in force now (a time before the last change is a little off:
 * the change of rate times the age of the time asked, 0.1 ns at worst for a
 * 100 ppm change 1 us old). */
static inline int64_t vclock_wall(const struct vclock *v, int64_t host_raw)
{
	for (;;) {
		uint32_t s = VC_LOAD(v->seq);
		if (!(s & 1)) {
			int64_t d = vclock_raw(v, host_raw) - v->raw_ref;
			int64_t w = v->wall_ref + d + llround(v->wall_frac + v->rate * (double)d);
			__atomic_thread_fence(__ATOMIC_ACQUIRE);
			if (VC_LOAD(v->seq) == s)
				return w;
		}
	}
}

static inline void vclock_lock(struct vclock *v)
{
	uint32_t zero = 0;
	while (!__atomic_compare_exchange_n(&v->lock, &zero, 1, 0, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED))
		zero = 0;
	__atomic_fetch_add(&v->seq, 1, __ATOMIC_ACQ_REL);
}

static inline void vclock_unlock(struct vclock *v)
{
	__atomic_fetch_add(&v->seq, 1, __ATOMIC_ACQ_REL);
	__atomic_store_n(&v->lock, 0, __ATOMIC_RELEASE);
}

/* With the lock held: starts a new steering segment at host_raw. */
static inline void vclock_rebase(struct vclock *v, int64_t host_raw)
{
	int64_t raw = vclock_raw(v, host_raw);
	int64_t d = raw - v->raw_ref;
	double extra = v->wall_frac + v->rate * (double)d;
	double whole = floor(extra);
	v->wall_ref += d + (int64_t)whole;
	v->wall_frac = extra - whole;
	v->raw_ref = raw;
}

static inline void vclock_step(struct vclock *v, int64_t host_raw, int64_t by_ns)
{
	vclock_lock(v);
	vclock_rebase(v, host_raw);
	v->wall_ref += by_ns;
	v->steps++;
	vclock_unlock(v);
}
#endif
