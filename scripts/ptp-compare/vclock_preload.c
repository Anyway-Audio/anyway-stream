// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore
/*
 * LD_PRELOAD library: gives one program a simulated CLOCK_REALTIME and
 * CLOCK_MONOTONIC_RAW (vclock.h, the file named by VCLOCK_FILE), which it
 * reads and steers through the C library as it would the machine's. The
 * kernel's receive and transmit stamps (SO_TIMESTAMP, SO_TIMESTAMPNS,
 * SO_TIMESTAMPING) are brought onto the simulated clock as recvmsg hands
 * them over. No call that sets a clock is ever passed to the kernel.
 *
 * Written from the manual pages (clock_gettime(2), adjtimex(2),
 * socket(7), cmsg(3)) and the kernel's Documentation/networking/
 * timestamping.rst.
 *
 * CLOCK_MONOTONIC stays the host's: programs wait on absolute times of it
 * inside the kernel. A program that measured PTP on it would be judged
 * wrongly; none tried here does.
 *
 * cc -O2 -Wall -shared -fPIC -o vclock_preload.so vclock_preload.c -ldl -lm
 */
#define _GNU_SOURCE
#include "vclock.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timex.h>
#include <unistd.h>

#define NS 1000000000LL
static struct vclock *vc;
static long (*real_syscall)(long, ...);
static ssize_t (*real_recvmsg)(int, struct msghdr *, int);
static int (*real_recvmmsg)(int, struct mmsghdr *, unsigned, int, struct timespec *);
static int (*real_gettime)(clockid_t, struct timespec *);

static void die(const char *what)
{
	fprintf(stderr, "vclock_preload: %s: %s\n", what, strerror(errno));
	_exit(97);
}

__attribute__((constructor)) static void start(void)
{
	if (vc)
		return;
	real_syscall = dlsym(RTLD_NEXT, "syscall");
	real_recvmsg = dlsym(RTLD_NEXT, "recvmsg");
	real_recvmmsg = dlsym(RTLD_NEXT, "recvmmsg");
	real_gettime = dlsym(RTLD_NEXT, "clock_gettime");
	const char *path = getenv("VCLOCK_FILE");
	if (!path) {
		errno = ENOENT;
		die("VCLOCK_FILE is not set");
	}
	int fd = open(path, O_RDWR | O_CLOEXEC);
	if (fd < 0)
		die(path);
	struct vclock *m = mmap(NULL, sizeof *m, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	close(fd);
	if (m == MAP_FAILED || m->magic != VCLOCK_MAGIC)
		die("not a vclock file");
	vc = m;
}

static int64_t host(clockid_t c)
{
	struct timespec t;
	real_gettime(c, &t);
	return t.tv_sec * NS + t.tv_nsec;
}

static void put(struct timespec *t, int64_t ns)
{
	t->tv_sec = ns / NS;
	t->tv_nsec = ns % NS;
}

/* A stamp of the host's CLOCK_REALTIME, on the simulated wall clock. The
 * host's two clocks are read against each other in the narrowest of
 * several brackets, once per message. */
static int64_t wall_less_raw(void)
{
	int64_t best = INT64_MAX, off = 0;
	for (int i = 0; i < 5; i++) {
		int64_t a = host(CLOCK_MONOTONIC_RAW), w = host(CLOCK_REALTIME),
			b = host(CLOCK_MONOTONIC_RAW);
		if (b - a < best) {
			best = b - a;
			off = w - (a + (b - a) / 2);
		}
	}
	return off;
}

int clock_gettime(clockid_t c, struct timespec *t)
{
	if (!vc)
		start();
	switch (c) {
	case CLOCK_REALTIME:
	case CLOCK_REALTIME_COARSE:
	case CLOCK_TAI: {
		int64_t w = vclock_wall(vc, host(CLOCK_MONOTONIC_RAW));
		put(t, w + (c == CLOCK_TAI ? vc->tai * NS : 0));
		__atomic_fetch_add(&vc->wall_reads, 1, __ATOMIC_RELAXED);
		return 0;
	}
	case CLOCK_MONOTONIC_RAW:
		put(t, vclock_raw(vc, host(CLOCK_MONOTONIC_RAW)));
		return 0;
	default:
		return real_gettime(c, t);
	}
}

int gettimeofday(struct timeval *restrict tv, void *restrict tz)
{
	struct timespec t;
	(void)tz;
	clock_gettime(CLOCK_REALTIME, &t);
	/* The header says tv is never NULL; some callers pass it so. */
	void *volatile given = tv;
	if (given) {
		tv->tv_sec = t.tv_sec;
		tv->tv_usec = t.tv_nsec / 1000;
	}
	return 0;
}

time_t time(time_t *out)
{
	struct timespec t;
	clock_gettime(CLOCK_REALTIME, &t);
	if (out)
		*out = t.tv_sec;
	return t.tv_sec;
}

static int set_wall(int64_t to)
{
	int64_t now = host(CLOCK_MONOTONIC_RAW);
	vclock_step(vc, now, to - vclock_wall(vc, now));
	return 0;
}

int clock_settime(clockid_t c, const struct timespec *t)
{
	if (!vc)
		start();
	if (c != CLOCK_REALTIME) {
		errno = EPERM;
		return -1;
	}
	return set_wall(t->tv_sec * NS + t->tv_nsec);
}

int settimeofday(const struct timeval *tv, const struct timezone *tz)
{
	(void)tz;
	return tv ? set_wall(tv->tv_sec * NS + tv->tv_usec * 1000) : 0;
}

static void unsupported(const char *what)
{
	if (__atomic_fetch_add(&vc->unsupported, 1, __ATOMIC_RELAXED) < 5)
		fprintf(stderr, "vclock_preload: UNSUPPORTED %s\n", what);
}

int adjtimex(struct timex *x)
{
	if (!vc)
		start();
	unsigned m = x->modes;
	if ((m & 0x8000) == 0x8000 && m != 0x8000) { /* old adjtime forms */
		if (m == ADJ_OFFSET_SINGLESHOT && x->offset)
			unsupported("ADJ_OFFSET_SINGLESHOT");
		m = 0;
		x->offset = 0;
	}
	int64_t now = host(CLOCK_MONOTONIC_RAW);
	vclock_lock(vc);
	vclock_rebase(vc, now);
	if (m & ADJ_STATUS)
		vc->status = x->status & 0x00ff;
	if (m & ADJ_NANO)
		vc->status |= STA_NANO;
	if (m & ADJ_MICRO)
		vc->status &= ~STA_NANO;
	if (m & ADJ_FREQUENCY) {
		int64_t f = x->freq, lim = 500LL << 16;
		vc->freq = f > lim ? lim : f < -lim ? -lim : f;
	}
	if (m & ADJ_TICK) {
		if (x->tick < 9000 || x->tick > 11000) {
			vclock_unlock(vc);
			errno = EINVAL;
			return -1;
		}
		vc->tick = x->tick;
	}
	if (m & ADJ_TAI)
		vc->tai = x->constant;
	if (m & ADJ_MAXERROR)
		vc->maxerror = x->maxerror;
	if (m & ADJ_ESTERROR)
		vc->esterror = x->esterror;
	if (m & ADJ_SETOFFSET) {
		vc->wall_ref += x->time.tv_sec * NS +
				x->time.tv_usec * ((m & ADJ_NANO) ? 1 : 1000);
		vc->steps++;
	}
	int pll = (m & ADJ_OFFSET) && x->offset && (vc->status & STA_PLL);
	vc->rate = vc->freq / 65536.0 * 1e-6 + (vc->tick - 10000) * 1e-4;
	if (m)
		vc->adjustments++;
	int nano = vc->status & STA_NANO;
	x->status = vc->status;
	x->freq = vc->freq;
	x->tick = vc->tick;
	x->tai = vc->tai;
	x->maxerror = vc->maxerror;
	x->esterror = vc->esterror;
	int64_t w = vc->wall_ref;
	int unsync = vc->status & STA_UNSYNC;
	vclock_unlock(vc);
	if (pll)
		unsupported("ADJ_OFFSET with the kernel's PLL");
	x->offset = 0;
	x->constant = 2;
	x->precision = 1;
	x->tolerance = 500 << 16;
	x->time.tv_sec = w / NS;
	x->time.tv_usec = nano ? w % NS : w % NS / 1000;
	return unsync ? TIME_ERROR : TIME_OK;
}

int ntp_adjtime(struct timex *x) { return adjtimex(x); }
int __adjtimex(struct timex *x) { return adjtimex(x); }

int clock_adjtime(clockid_t c, struct timex *x)
{
	if (c != CLOCK_REALTIME) {
		errno = EOPNOTSUPP;
		return -1;
	}
	return adjtimex(x);
}

int adjtime(const struct timeval *delta, struct timeval *old)
{
	if (!vc)
		start();
	if (delta && (delta->tv_sec || delta->tv_usec))
		unsupported("adjtime()");
	if (old)
		memset(old, 0, sizeof *old);
	return 0;
}

static void convert(struct msghdr *msg)
{
	int have = 0;
	int64_t off = 0;
	for (struct cmsghdr *c = CMSG_FIRSTHDR(msg); c; c = CMSG_NXTHDR(msg, c)) {
		if (c->cmsg_level != SOL_SOCKET)
			continue;
		int n = 0, micro = 0;
		if (c->cmsg_type == SO_TIMESTAMP)
			n = 1, micro = 1;
		else if (c->cmsg_type == SO_TIMESTAMPNS)
			n = 1;
		else if (c->cmsg_type == SO_TIMESTAMPING)
			n = 1; /* ts[0], the software stamp; ts[2] is a card's */
		if (!n)
			continue;
		struct timespec t;
		memcpy(&t, CMSG_DATA(c), sizeof t);
		if (!t.tv_sec && !t.tv_nsec)
			continue;
		if (!have)
			off = wall_less_raw(), have = 1;
		int64_t ns = t.tv_sec * NS + t.tv_nsec * (micro ? 1000 : 1);
		put(&t, vclock_wall(vc, ns - off));
		if (micro)
			t.tv_nsec /= 1000;
		memcpy(CMSG_DATA(c), &t, sizeof t);
		__atomic_fetch_add(&vc->stamps_converted, 1, __ATOMIC_RELAXED);
	}
}

ssize_t recvmsg(int fd, struct msghdr *msg, int flags)
{
	if (!vc)
		start();
	ssize_t n = real_recvmsg(fd, msg, flags);
	if (n >= 0 && msg->msg_control && msg->msg_controllen)
		convert(msg);
	return n;
}

int recvmmsg(int fd, struct mmsghdr *v, unsigned len, int flags, struct timespec *t)
{
	if (!vc)
		start();
	int n = real_recvmmsg(fd, v, len, flags, t);
	for (int i = 0; i < n; i++)
		if (v[i].msg_hdr.msg_control && v[i].msg_hdr.msg_controllen)
			convert(&v[i].msg_hdr);
	return n;
}

/* Programs that go round the C library's wrappers. */
long syscall(long n, ...)
{
	va_list ap;
	long a[6];
	va_start(ap, n);
	for (int i = 0; i < 6; i++)
		a[i] = va_arg(ap, long);
	va_end(ap);
	if (!real_syscall)
		real_syscall = dlsym(RTLD_NEXT, "syscall");
	switch (n) {
	case SYS_clock_gettime:
		return clock_gettime(a[0], (struct timespec *)a[1]);
	case SYS_clock_settime:
		return clock_settime(a[0], (const struct timespec *)a[1]);
	case SYS_clock_adjtime:
		return clock_adjtime(a[0], (struct timex *)a[1]);
	case SYS_adjtimex:
		return adjtimex((struct timex *)a[0]);
	case SYS_settimeofday:
		return settimeofday((const struct timeval *)a[0], NULL);
	}
	return real_syscall(n, a[0], a[1], a[2], a[3], a[4], a[5]);
}
