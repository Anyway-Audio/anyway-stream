// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore
/*
 * Makes simulated clocks (vclock.h), disturbs them, and judges them: every
 * clock is evaluated at one and the same reading of the host's
 * CLOCK_MONOTONIC_RAW, so the differences have no reading noise and owe
 * nothing to any program under test.
 *
 *   vclockctl create FILE SEED FREQ_PPM WANDER_PPB SINE_PPB OFFSET_NS
 *   vclockctl step FILE NS            the wall clock jumps
 *   vclockctl slew FILE NS TAU_S SECONDS   the wall clock is slewed by NS as
 *       an NTP client slews one: by NS / TAU_S at once, dying away
 *   vclockctl info FILE               counters, as key=value
 *   vclockctl judge PERIOD_MS REF FILE...   CSV on stdout until killed:
 *       host seconds, then for each FILE its wall clock less REF's, ns,
 *       and its steering frequency, ppb
 *
 * cc -O2 -Wall -o vclockctl vclockctl.c -lm
 */
#define _GNU_SOURCE
#include "vclock.h"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/timex.h>
#include <unistd.h>

static int64_t raw_now(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC_RAW, &t);
	return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static struct vclock *map(const char *path, int make)
{
	int fd = open(path, make ? O_RDWR | O_CREAT | O_TRUNC : O_RDWR, 0644);
	if (fd < 0 || (make && ftruncate(fd, sizeof(struct vclock)))) {
		perror(path);
		exit(1);
	}
	struct vclock *v = mmap(NULL, sizeof *v, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (v == MAP_FAILED || (!make && v->magic != VCLOCK_MAGIC)) {
		fprintf(stderr, "%s: not a vclock file\n", path);
		exit(1);
	}
	close(fd);
	return v;
}

static double uniform(uint64_t *s)
{ /* splitmix64 */
	uint64_t z = (*s += 0x9e3779b97f4a7c15ULL);
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
	z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
	return ((z ^ (z >> 31)) >> 11) * (1.0 / 9007199254740992.0);
}

static double gauss(uint64_t *s)
{
	return sqrt(-2 * log(1 - uniform(s))) * cos(2 * M_PI * uniform(s));
}

int main(int argc, char **argv)
{
	if (argc == 8 && !strcmp(argv[1], "create")) {
		struct vclock *v = map(argv[2], 1);
		uint64_t seed = strtoull(argv[3], NULL, 0);
		double ppm = atof(argv[4]), wander = atof(argv[5]) * 1e-9, sine = atof(argv[6]) * 1e-9;
		double phase = 2 * M_PI * uniform(&seed), walk = 0, sum = 0;
		struct timespec w;
		for (int i = 0; i < VCLOCK_SEGMENTS; i++) {
			v->osc_sum[i] = sum;
			v->osc_rate[i] = ppm * 1e-6 + walk + sine * sin(phase + 2 * M_PI * i / 900.0);
			sum += v->osc_rate[i] * 1e9;
			walk += wander * gauss(&seed);
		}
		v->host0 = raw_now();
		clock_gettime(CLOCK_REALTIME, &w);
		v->raw0 = v->raw_ref = v->host0;
		v->wall_ref = w.tv_sec * 1000000000LL + w.tv_nsec + atoll(argv[7]);
		v->tick = 10000;
		v->tai = 37;
		v->status = STA_UNSYNC;
		v->maxerror = v->esterror = 16000000;
		__atomic_thread_fence(__ATOMIC_SEQ_CST);
		v->magic = VCLOCK_MAGIC;
		return 0;
	}
	if (argc == 4 && !strcmp(argv[1], "step")) {
		vclock_step(map(argv[2], 0), raw_now(), atoll(argv[3]));
		return 0;
	}
	if (argc == 6 && !strcmp(argv[1], "slew")) {
		struct vclock *v = map(argv[2], 0);
		double left = atof(argv[3]), tau = atof(argv[4]), was = 0;
		/* Set once a second, as the kernel's PLL does it. */
		for (int i = atoi(argv[5]); i > 0; i--) {
			double rate = left / tau * 1e-9;
			vclock_lock(v);
			vclock_rebase(v, raw_now());
			v->rate += rate - was;
			vclock_unlock(v);
			was = rate;
			left -= left / tau;
			sleep(1);
		}
		return 0;
	}
	if (argc == 3 && !strcmp(argv[1], "info")) {
		struct vclock *v = map(argv[2], 0);
		printf("adjustments=%lu steps=%lu unsupported=%lu stamps=%lu wall_reads=%lu freq_ppb=%.1f\n",
		       v->adjustments, v->steps, v->unsupported, v->stamps_converted, v->wall_reads,
		       v->rate * 1e9);
		return 0;
	}
	if (argc >= 5 && !strcmp(argv[1], "judge")) {
		long period = atol(argv[2]) * 1000000L;
		int n = argc - 3;
		struct vclock *v[64];
		if (n > 64 || period <= 0)
			return 2;
		for (int i = 0; i < n; i++)
			v[i] = map(argv[3 + i], 0);
		struct timespec next;
		clock_gettime(CLOCK_MONOTONIC, &next);
		for (;;) {
			int64_t now = raw_now(), ref = vclock_wall(v[0], now);
			printf("%.6f", now * 1e-9);
			for (int i = 1; i < n; i++)
				printf(",%ld,%.1f", vclock_wall(v[i], now) - ref, v[i]->rate * 1e9);
			if (puts("") < 0 || fflush(stdout))
				return 0;
			next.tv_nsec += period;
			while (next.tv_nsec >= 1000000000L) {
				next.tv_nsec -= 1000000000L;
				next.tv_sec++;
			}
			clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &next, NULL);
		}
	}
	fprintf(stderr, "usage: see the head of vclockctl.c\n");
	return 2;
}
