#ifndef STARRY_FS_REALTIME_CLOCK_H
#define STARRY_FS_REALTIME_CLOCK_H

#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static struct timespec initial_realtime, initial_monotonic;

static void restore_realtime_clock(void)
{
	struct timespec now;
	if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &now) != 0) {
		perror("read monotonic clock during cleanup");
		_Exit(1);
	}

	/* Preserve elapsed time while undoing all artificial clock advances. */
	struct timespec target = initial_realtime;
	target.tv_sec += now.tv_sec - initial_monotonic.tv_sec;
	target.tv_nsec += now.tv_nsec - initial_monotonic.tv_nsec;
	if (target.tv_nsec < 0) {
		target.tv_sec--;
		target.tv_nsec += 1000000000L;
	} else if (target.tv_nsec >= 1000000000L) {
		target.tv_sec++;
		target.tv_nsec -= 1000000000L;
	}
	if (syscall(SYS_clock_settime, CLOCK_REALTIME, &target) != 0) {
		perror("restore realtime clock");
		_Exit(1);
	}
}

static void advance_realtime_clock(long delta_sec)
{
	static int registered;
	struct timespec now;
	if (syscall(SYS_clock_gettime, CLOCK_REALTIME, &now) != 0) {
		perror("read realtime clock");
		exit(1);
	}
	if (!registered) {
		initial_realtime = now;
		if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &initial_monotonic) != 0) {
			perror("read monotonic clock");
			exit(1);
		}
		if (atexit(restore_realtime_clock) != 0) {
			fprintf(stderr, "cannot register realtime clock cleanup\n");
			exit(1);
		}
		registered = 1;
	}
	now.tv_sec += delta_sec;
	if (syscall(SYS_clock_settime, CLOCK_REALTIME, &now) != 0) {
		perror("advance realtime clock");
		exit(1);
	}
}

#endif
