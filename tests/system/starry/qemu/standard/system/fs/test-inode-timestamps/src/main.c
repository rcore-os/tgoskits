#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef UTIME_NOW
#define UTIME_NOW ((1l << 30) - 1l)
#endif
#ifndef UTIME_OMIT
#define UTIME_OMIT ((1l << 30) - 2l)
#endif
#ifndef STATX_ATIME
#define STATX_ATIME 0x00000020U
#endif
#ifndef STATX_MTIME
#define STATX_MTIME 0x00000040U
#endif
#ifndef STATX_CTIME
#define STATX_CTIME 0x00000080U
#endif

#define EXT4_SUPER_MAGIC_VAL 0xef53UL
#define TMPFS_MAGIC_VAL      0x01021994UL
#define RAMFS_MAGIC_VAL      0x858458f6UL

#define TMPFILE  "/tmp/test-inode-ts-file"
#define TMPFILE2 "/tmp/test-inode-ts-file2"

struct statx_timestamp_abi {
	int64_t tv_sec;
	uint32_t tv_nsec;
	int32_t reserved;
};

struct statx_abi {
	uint32_t stx_mask;
	uint32_t stx_blksize;
	uint64_t stx_attributes;
	uint32_t stx_nlink;
	uint32_t stx_uid;
	uint32_t stx_gid;
	uint16_t stx_mode;
	uint16_t pad0;
	uint64_t stx_ino;
	uint64_t stx_size;
	uint64_t stx_blocks;
	uint64_t stx_attributes_mask;
	struct statx_timestamp_abi stx_atime;
	struct statx_timestamp_abi stx_btime;
	struct statx_timestamp_abi stx_ctime;
	struct statx_timestamp_abi stx_mtime;
	uint32_t stx_rdev_major;
	uint32_t stx_rdev_minor;
	uint32_t stx_dev_major;
	uint32_t stx_dev_minor;
	uint64_t stx_mnt_id;
	uint64_t spare[13];
};

static int failed_tests;
static int fail_count;
static int cleanup_failures;
static const char *current_test = NULL;

#define TEST_START(name)                                                       \
	do {                                                                   \
		current_test = (name);                                         \
		fail_count = 0;                                                \
		printf("  RUN  %s\n", current_test);                           \
	} while (0)

#define TEST_DONE()                                                            \
	do {                                                                   \
		if (fail_count > 0) {                                          \
			printf("  FAIL %s (%d failures)\n", current_test,      \
			       fail_count);                                    \
			failed_tests++;                                        \
			return;                                                \
		}                                                              \
		printf("  OK   %s\n", current_test);                           \
	} while (0)

#define CHECK(cond, msg)                                                       \
	do {                                                                   \
		if (!(cond)) {                                                 \
			fprintf(stderr, "FAIL:%s: %s\n", current_test, (msg)); \
			fail_count++;                                          \
		}                                                              \
	} while (0)

#define CHECK_RET(call, expected, msg)                                         \
	do {                                                                   \
		errno = 0;                                                     \
		long _ret = (long)(call);                                      \
		if (_ret != (long)(expected)) {                                \
			fprintf(stderr,                                        \
				"FAIL:%s: %s: expected %ld got %ld (errno=%d:%s)\n", \
				current_test, (msg), (long)(expected), _ret,   \
				errno, strerror(errno));                       \
			fail_count++;                                          \
		}                                                              \
	} while (0)

#define CHECK_ERR(call, expected_errno, msg)                                   \
	do {                                                                   \
		errno = 0;                                                     \
		long _ret = (long)(call);                                      \
		if (_ret != -1 || errno != (expected_errno)) {                 \
			fprintf(stderr,                                        \
				"FAIL:%s: %s: expected -1/errno=%d got %ld/errno=%d (%s)\n", \
				current_test, (msg), (expected_errno), _ret,   \
				errno, strerror(errno));                       \
			fail_count++;                                          \
		}                                                              \
	} while (0)

#define CHECK_CLEANUP(cond, msg)                                               \
	do {                                                                   \
		if (!(cond)) {                                                 \
			fprintf(stderr,                                        \
				"FAIL:%s: cleanup_failure: %s (errno=%d:%s)\n", \
				current_test, (msg), errno, strerror(errno));  \
			fail_count++;                                          \
			cleanup_failures++;                                    \
		}                                                              \
	} while (0)

static int timespec_eq(struct timespec a, struct timespec b)
{
	return a.tv_sec == b.tv_sec && a.tv_nsec == b.tv_nsec;
}

static int timespec_gt(struct timespec a, struct timespec b)
{
	return a.tv_sec > b.tv_sec ||
	       (a.tv_sec == b.tv_sec && a.tv_nsec > b.tv_nsec);
}

static int stx_ts_eq(struct statx_timestamp_abi a, struct statx_timestamp_abi b)
{
	return a.tv_sec == b.tv_sec && a.tv_nsec == b.tv_nsec;
}

static int stx_ts_in_range(struct statx_timestamp_abi ts,
			   struct timespec lo, struct timespec hi)
{
	int ge_lo = ts.tv_sec > (int64_t)lo.tv_sec ||
		    (ts.tv_sec == (int64_t)lo.tv_sec &&
		     ts.tv_nsec >= (uint32_t)lo.tv_nsec);
	int le_hi = ts.tv_sec < (int64_t)hi.tv_sec ||
		    (ts.tv_sec == (int64_t)hi.tv_sec &&
		     ts.tv_nsec <= (uint32_t)hi.tv_nsec);
	return ge_lo && le_hi;
}

/* Wait one full tick even on filesystems with whole-second timestamps. */
static void wait_timestamp_tick(void)
{
	struct timespec deadline;

	if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0) {
		perror("clock_gettime");
		exit(1);
	}
	deadline.tv_sec++;
	int err = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &deadline, NULL);
	if (err != 0) {
		fprintf(stderr, "FAIL:%s: clock_nanosleep: %s\n",
			current_test, strerror(err));
		exit(1);
	}
}

static int sys_open_at(const char *path, int flags, mode_t mode)
{
	int fd = (int)syscall(SYS_openat, AT_FDCWD, path, flags, mode);
	if (fd < 0) {
		perror(path);
		exit(1);
	}
	return fd;
}

static void sys_unlink_ignore(const char *path)
{
	(void)syscall(SYS_unlinkat, AT_FDCWD, path, 0);
}

static struct stat fd_status(int fd)
{
	struct stat st;
	if (fstat(fd, &st) != 0) {
		perror("fstat");
		exit(1);
	}
	return st;
}

static int try_path_statx(const char *path, struct statx_abi *stx)
{
	memset(stx, 0, sizeof(*stx));
	if (syscall(SYS_statx, AT_FDCWD, path, 0,
		    STATX_ATIME | STATX_MTIME | STATX_CTIME, stx) != 0) {
		fprintf(stderr, "FAIL:%s: statx(%s): errno=%d (%s)\n",
			current_test, path, errno, strerror(errno));
		fail_count++;
		return -1;
	}
	return 0;
}

static int try_realtime_now(struct timespec *ts)
{
	if (clock_gettime(CLOCK_REALTIME, ts) != 0) {
		fprintf(stderr, "FAIL:%s: clock_gettime(CLOCK_REALTIME): errno=%d (%s)\n",
			current_test, errno, strerror(errno));
		fail_count++;
		return -1;
	}
	return 0;
}

static void test_create_timestamps(void)
{
	TEST_START("create_timestamps");
	sys_unlink_ignore(TMPFILE);
	int fd = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_RDONLY, 0644);
	struct stat st = fd_status(fd);
	CHECK(st.st_ctim.tv_sec > 0, "ctime not initialized at creation");
	CHECK(st.st_atim.tv_sec > 0, "atime not initialized at creation");
	CHECK(st.st_mtim.tv_sec > 0, "mtime not initialized at creation");
	CHECK(timespec_eq(st.st_atim, st.st_ctim) &&
		      timespec_eq(st.st_mtim, st.st_ctim),
	      "creation timestamps mismatch");
	CHECK_RET(syscall(SYS_close, fd), 0, "close created file");
	CHECK_CLEANUP(syscall(SYS_unlinkat, AT_FDCWD, TMPFILE, 0) == 0,
		      "unlink create_timestamps file");
	TEST_DONE();
}

static void test_chmod_chown_ctime(void)
{
	TEST_START("chmod_chown_ctime");
	sys_unlink_ignore(TMPFILE);
	int fd = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_RDONLY, 0644);
	struct stat initial = fd_status(fd);

	wait_timestamp_tick();
	CHECK_RET(syscall(SYS_fchmod, fd, 0640), 0, "fchmod");
	struct stat changed = fd_status(fd);
	CHECK((changed.st_mode & 07777) == 0640, "fchmod did not change mode");
	CHECK(timespec_gt(changed.st_ctim, initial.st_ctim),
	      "fchmod did not advance ctime");
	CHECK(timespec_eq(changed.st_atim, initial.st_atim),
	      "fchmod altered atime");
	CHECK(timespec_eq(changed.st_mtim, initial.st_mtim),
	      "fchmod altered mtime");

	wait_timestamp_tick();
	uid_t owner = changed.st_uid == 0 ? 1 : 0;
	CHECK_RET(syscall(SYS_fchown, fd, owner, (gid_t)-1), 0, "fchown");
	struct stat owned = fd_status(fd);
	CHECK(owned.st_uid == owner, "fchown did not change owner");
	CHECK(owned.st_gid == changed.st_gid, "fchown changed group");
	CHECK(timespec_gt(owned.st_ctim, changed.st_ctim),
	      "fchown did not advance ctime");
	CHECK(timespec_eq(owned.st_atim, changed.st_atim),
	      "fchown altered atime");
	CHECK(timespec_eq(owned.st_mtim, changed.st_mtim),
	      "fchown altered mtime");

	CHECK_RET(syscall(SYS_close, fd), 0, "close metadata file");
	CHECK_CLEANUP(syscall(SYS_unlinkat, AT_FDCWD, TMPFILE, 0) == 0,
		      "unlink chmod_chown_ctime file");
	TEST_DONE();
}

static void test_link_and_unlink_ctime(void)
{
	TEST_START("link_and_unlink_ctime");
	sys_unlink_ignore(TMPFILE);
	sys_unlink_ignore(TMPFILE2);
	int fd = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_RDONLY, 0644);
	struct stat base = fd_status(fd);

	wait_timestamp_tick();
	CHECK_RET(syscall(SYS_linkat, AT_FDCWD, TMPFILE, AT_FDCWD, TMPFILE2, 0),
		  0, "linkat");
	struct stat linked = fd_status(fd);
	CHECK(linked.st_nlink == 2, "linkat nlink mismatch");
	CHECK(timespec_gt(linked.st_ctim, base.st_ctim),
	      "linkat did not advance ctime");

	wait_timestamp_tick();
	CHECK_RET(syscall(SYS_linkat, AT_FDCWD, TMPFILE, AT_FDCWD, TMPFILE2, 0),
		  -1, "duplicate linkat");
	CHECK(errno == EEXIST, "duplicate linkat did not return EEXIST");
	struct stat rejected = fd_status(fd);
	CHECK(rejected.st_nlink == 2, "duplicate linkat changed nlink");
	CHECK(timespec_eq(rejected.st_ctim, linked.st_ctim),
	      "duplicate linkat changed ctime");

	wait_timestamp_tick();
	CHECK_RET(syscall(SYS_unlinkat, AT_FDCWD, TMPFILE2, 0), 0,
		  "unlinkat hard link");
	struct stat unlinked = fd_status(fd);
	CHECK(unlinked.st_nlink == 1, "unlinkat nlink mismatch");
	CHECK(timespec_gt(unlinked.st_ctim, linked.st_ctim),
	      "unlinkat did not advance surviving ctime");

	CHECK_RET(syscall(SYS_close, fd), 0, "close linked file");
	CHECK_CLEANUP(syscall(SYS_unlinkat, AT_FDCWD, TMPFILE, 0) == 0,
		      "unlink link_and_unlink_ctime file");
	TEST_DONE();
}

static void test_utimens_abi_on_dir(const char *test_name, const char *dir,
				    int expect_ext4)
{
	char path[256];
	char missing[256];
	struct statfs sfs;

	TEST_START(test_name);
	CHECK(statfs(dir, &sfs) == 0, "statfs target directory");
	if (expect_ext4) {
		CHECK((unsigned long)sfs.f_type == EXT4_SUPER_MAGIC_VAL,
		      "expected ext4 backing for workspace");
	} else {
		CHECK((unsigned long)sfs.f_type == TMPFS_MAGIC_VAL ||
			      (unsigned long)sfs.f_type == RAMFS_MAGIC_VAL,
		      "expected tmpfs/ramfs backing for /tmp");
	}

	int n = snprintf(path, sizeof(path), "%s/utimens-abi-%ld", dir,
			 (long)getpid());
	CHECK(n > 0 && (size_t)n < sizeof(path), "format target path");
	n = snprintf(missing, sizeof(missing), "%s/does-not-exist-%ld", dir,
		     (long)getpid());
	CHECK(n > 0 && (size_t)n < sizeof(missing), "format missing path");

	sys_unlink_ignore(path);
	int fd = (int)syscall(SYS_openat, AT_FDCWD, path,
			      O_CREAT | O_EXCL | O_RDWR, 0644);
	if (fd < 0) {
		fprintf(stderr, "FAIL:%s: openat(%s): errno=%d (%s)\n",
			current_test, path, errno, strerror(errno));
		fail_count++;
		TEST_DONE();
		return;
	}
	CHECK_RET(syscall(SYS_close, fd), 0, "close created utimens target");

	struct timespec lo;
	struct timespec hi;
	struct statx_abi stx;
	struct statx_abi before_omit;
	struct statx_abi after_omit;
	struct statx_abi prev;

	/* 1. Signed pre-1970 and > u32::MAX timestamps via SYS_utimensat + statx. */
	struct timespec signed_times[2] = {
		{ .tv_sec = -1, .tv_nsec = 250000000 },
		{ .tv_sec = 5000000000LL, .tv_nsec = 750000000 },
	};
	if (try_realtime_now(&lo) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, signed_times, 0), 0,
		  "SYS_utimensat pre-1970 + post-2106");
	if (try_realtime_now(&hi) != 0 || try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx.stx_atime.tv_sec == -1 && stx.stx_atime.tv_nsec == 250000000,
	      "statx atime matches (-1, 250000000)");
	CHECK(stx.stx_mtime.tv_sec == 5000000000LL &&
		      stx.stx_mtime.tv_nsec == 750000000,
	      "statx mtime matches (5000000000, 750000000)");
	CHECK(stx_ts_in_range(stx.stx_ctime, lo, hi),
	      "SYS_utimensat updated ctime within bounded realtime window");

	/* 2. Double UTIME_OMIT short-circuits before path/flags and keeps ctime. */
	struct timespec both_omit[2] = {
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
	};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, missing, both_omit, 0x1234),
		  0, "double UTIME_OMIT ignores missing path and invalid flags");
	if (try_path_statx(path, &before_omit) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, both_omit, 0), 0,
		  "double UTIME_OMIT on existing file");
	if (try_path_statx(path, &after_omit) != 0)
		goto cleanup;
	CHECK(stx_ts_eq(before_omit.stx_atime, after_omit.stx_atime) &&
		      stx_ts_eq(before_omit.stx_mtime, after_omit.stx_mtime) &&
		      stx_ts_eq(before_omit.stx_ctime, after_omit.stx_ctime),
	      "double UTIME_OMIT preserves atime/mtime/ctime verbatim");

	/* 3. Single UTIME_OMIT preserves omitted field; UTIME_NOW aligns with ctime. */
	struct timespec now_and_omit[2] = {
		{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
	};
	if (try_realtime_now(&lo) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, now_and_omit, 0), 0,
		  "SYS_utimensat [UTIME_NOW, UTIME_OMIT]");
	if (try_realtime_now(&hi) != 0 || try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx.stx_mtime.tv_sec == 5000000000LL &&
		      stx.stx_mtime.tv_nsec == 750000000,
	      "UTIME_OMIT preserved mtime");
	CHECK(stx_ts_eq(stx.stx_atime, stx.stx_ctime),
	      "UTIME_NOW and ctime share one clock sample");
	CHECK(stx_ts_in_range(stx.stx_atime, lo, hi),
	      "UTIME_NOW sample within bounded realtime window");

	prev = stx;
	struct timespec omit_and_set[2] = {
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		{ .tv_sec = 3000, .tv_nsec = 333000000 },
	};
	if (try_realtime_now(&lo) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, omit_and_set, 0), 0,
		  "SYS_utimensat [UTIME_OMIT, Set]");
	if (try_realtime_now(&hi) != 0 || try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx_ts_eq(stx.stx_atime, prev.stx_atime),
	      "UTIME_OMIT preserved atime");
	CHECK(stx.stx_mtime.tv_sec == 3000 && stx.stx_mtime.tv_nsec == 333000000,
	      "explicit mtime applied verbatim");
	CHECK(stx_ts_in_range(stx.stx_ctime, lo, hi),
	      "explicit mtime updated ctime within bounded realtime window");

	/* 4. Invalid tv_nsec returns EINVAL without mutating existing metadata. */
	prev = stx;
	struct timespec bad_hi[2] = {
		{ .tv_sec = 100, .tv_nsec = 1000000000L },
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
	};
	struct timespec bad_lo[2] = {
		{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		{ .tv_sec = 100, .tv_nsec = -1L },
	};
	CHECK_ERR(syscall(SYS_utimensat, AT_FDCWD, path, bad_hi, 0), EINVAL,
		  "tv_nsec == 1_000_000_000 returns EINVAL");
	CHECK_ERR(syscall(SYS_utimensat, AT_FDCWD, path, bad_lo, 0), EINVAL,
		  "tv_nsec == -1 returns EINVAL");
	if (try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx_ts_eq(stx.stx_atime, prev.stx_atime) &&
		      stx_ts_eq(stx.stx_mtime, prev.stx_mtime) &&
		      stx_ts_eq(stx.stx_ctime, prev.stx_ctime),
	      "invalid tv_nsec left existing timestamps untouched");

#if defined(__x86_64__) && defined(SYS_utime) && defined(SYS_utimes)
	/* 5. x86_64 SYS_utime and SYS_utimes accept signed 64-bit timestamps. */
	struct {
		long actime;
		long modtime;
	} ut_buf = { .actime = -100L, .modtime = 5000000000L };
	if (try_realtime_now(&lo) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utime, path, &ut_buf), 0,
		  "SYS_utime signed pre-1970 + post-2106");
	if (try_realtime_now(&hi) != 0 || try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx.stx_atime.tv_sec == -100 && stx.stx_atime.tv_nsec == 0,
	      "SYS_utime atime matches (-100, 0)");
	CHECK(stx.stx_mtime.tv_sec == 5000000000LL && stx.stx_mtime.tv_nsec == 0,
	      "SYS_utime mtime matches (5000000000, 0)");
	CHECK(stx_ts_in_range(stx.stx_ctime, lo, hi),
	      "SYS_utime updated ctime within bounded realtime window");

	struct timeval tvs[2] = {
		{ .tv_sec = -1, .tv_usec = 250000 },
		{ .tv_sec = 5000000000L, .tv_usec = 750000 },
	};
	if (try_realtime_now(&lo) != 0)
		goto cleanup;
	CHECK_RET(syscall(SYS_utimes, path, tvs), 0,
		  "SYS_utimes signed pre-1970 + post-2106");
	if (try_realtime_now(&hi) != 0 || try_path_statx(path, &stx) != 0)
		goto cleanup;
	CHECK(stx.stx_atime.tv_sec == -1 && stx.stx_atime.tv_nsec == 250000000,
	      "SYS_utimes atime matches (-1, 250000000)");
	CHECK(stx.stx_mtime.tv_sec == 5000000000LL &&
		      stx.stx_mtime.tv_nsec == 750000000,
	      "SYS_utimes mtime matches (5000000000, 750000000)");
	CHECK(stx_ts_in_range(stx.stx_ctime, lo, hi),
	      "SYS_utimes updated ctime within bounded realtime window");
#endif

cleanup:
	CHECK_CLEANUP(syscall(SYS_unlinkat, AT_FDCWD, path, 0) == 0,
		      "unlink utimens ABI target");
	TEST_DONE();
}

static int run_non_owner_utimens_probe(const char *path, int writable_by_other)
{
	pid_t pid = fork();
	if (pid < 0) {
		perror("fork");
		return -1;
	}
	if (pid == 0) {
		int child_fail = 0;
		if (syscall(SYS_setresgid, 1000, 1000, 1000) != 0 ||
		    syscall(SYS_setresuid, 1000, 1000, 1000) != 0) {
			perror("drop privileges");
			_exit(2);
		}
		struct timespec both_now[2] = {
			{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
			{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
		};
		struct timespec explicit_set[2] = {
			{ .tv_sec = 1234, .tv_nsec = 0 },
			{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		};
		struct timespec one_now_one_omit[2] = {
			{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
			{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		};
		struct timespec both_omit[2] = {
			{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
			{ .tv_sec = 0, .tv_nsec = UTIME_OMIT },
		};

		/* NULL and [NOW, NOW] succeed iff non-owner has write permission (else EACCES). */
		errno = 0;
		long r_null = syscall(SYS_utimensat, AT_FDCWD, path, NULL, 0);
		if (writable_by_other) {
			if (r_null != 0)
				child_fail |= 1 << 0;
		} else if (r_null != -1 || errno != EACCES) {
			child_fail |= 1 << 0;
		}

		errno = 0;
		long r_now = syscall(SYS_utimensat, AT_FDCWD, path, both_now, 0);
		if (writable_by_other) {
			if (r_now != 0)
				child_fail |= 1 << 1;
		} else if (r_now != -1 || errno != EACCES) {
			child_fail |= 1 << 1;
		}

		/* Explicit Set and single NOW+OMIT always require owner or CAP_FOWNER (EPERM). */
		errno = 0;
		long r_set =
			syscall(SYS_utimensat, AT_FDCWD, path, explicit_set, 0);
		if (r_set != -1 || errno != EPERM)
			child_fail |= 1 << 2;

		errno = 0;
		long r_mix = syscall(SYS_utimensat, AT_FDCWD, path,
				     one_now_one_omit, 0);
		if (r_mix != -1 || errno != EPERM)
			child_fail |= 1 << 3;

		/* Double UTIME_OMIT is always a no-op returning 0. */
		errno = 0;
		if (syscall(SYS_utimensat, AT_FDCWD, path, both_omit, 0) != 0)
			child_fail |= 1 << 4;

		_exit(child_fail);
	}

	int status = 0;
	if (waitpid(pid, &status, 0) != pid) {
		perror("waitpid");
		return -1;
	}
	if (!WIFEXITED(status))
		return -1;
	return WEXITSTATUS(status);
}

static void test_utimensat_non_owner_permissions(void)
{
	char path[256];

	TEST_START("utimensat_non_owner_permissions");
	int n = snprintf(path, sizeof(path), "/tmp/test-inode-ts-perm-%ld",
			 (long)getpid());
	CHECK(n > 0 && (size_t)n < sizeof(path), "format perm target path");
	sys_unlink_ignore(path);

	int fd = (int)syscall(SYS_openat, AT_FDCWD, path,
			      O_CREAT | O_EXCL | O_RDWR, 0644);
	if (fd < 0) {
		fprintf(stderr, "FAIL:%s: openat(%s): errno=%d (%s)\n",
			current_test, path, errno, strerror(errno));
		fail_count++;
		TEST_DONE();
		return;
	}
	CHECK_RET(syscall(SYS_fchmod, fd, 0644), 0, "chmod 0644");
	CHECK_RET(syscall(SYS_close, fd), 0, "close perm file");

	struct statx_abi before_ro;
	struct statx_abi after_ro;
	if (try_path_statx(path, &before_ro) != 0)
		goto cleanup;
	CHECK_RET(run_non_owner_utimens_probe(path, 0), 0,
		  "non-owner on 0644: NOW/NULL->EACCES, Set/mix->EPERM, OMIT->0");
	if (try_path_statx(path, &after_ro) != 0)
		goto cleanup;
	CHECK(stx_ts_eq(before_ro.stx_atime, after_ro.stx_atime) &&
		      stx_ts_eq(before_ro.stx_mtime, after_ro.stx_mtime) &&
		      stx_ts_eq(before_ro.stx_ctime, after_ro.stx_ctime),
	      "rejected non-owner utimensat left timestamps unchanged");

	CHECK_RET(syscall(SYS_fchmodat, AT_FDCWD, path, 0666, 0), 0,
		  "chmod 0666");
	CHECK_RET(run_non_owner_utimens_probe(path, 1), 0,
		  "non-owner on 0666: NOW/NULL->0, Set/mix->EPERM, OMIT->0");

cleanup:
	CHECK_CLEANUP(syscall(SYS_unlinkat, AT_FDCWD, path, 0) == 0,
		      "unlink perm test file");
	TEST_DONE();
}

static const struct timespec fixed[2] = { { 123, 456 }, { 789, 123 } };

static void check_final_close(const char *path, int sync_file, int duplicate)
{
	int fd = sys_open_at(path, O_CREAT | O_EXCL | O_RDWR, 0644);
	int last = duplicate ? dup(fd) : fd;
	CHECK(last >= 0, "dup");
	CHECK_RET(write(fd, "a", 1), 1, "initial write");
	if (duplicate) {
		char byte;
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before read");
		CHECK_RET(lseek(fd, 0, SEEK_SET), 0, "rewind for read");
		CHECK_RET(syscall(SYS_read, fd, &byte, 1), 1, "read before utimensat");
		CHECK(timespec_gt(fd_status(last).st_atim, fixed[0]),
		      "read did not publish atime before close");
	}
	CHECK_RET(fchmod(fd, 04755), 0, "set mode after write");
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "set times after write");
	if (last >= 0 && duplicate)
		CHECK_RET(close(fd), 0, "close original");
	if (last < 0)
		last = fd;
	struct stat before = fd_status(last), after = { 0 };
	if (sync_file)
		CHECK_RET(fsync(last), 0, "fsync");
	CHECK_RET(close(last), 0, "last close");
	CHECK_RET(stat(path, &after), 0, "stat after close");
	CHECK((after.st_mode & 07777) == 04755, "close changed mode");
	CHECK(timespec_eq(after.st_atim, fixed[0]), "close changed atime");
	CHECK(timespec_eq(after.st_mtim, fixed[1]), "close changed mtime");
	CHECK(timespec_eq(after.st_ctim, before.st_ctim), "close changed ctime");
	CHECK_CLEANUP(unlink(path) == 0, "unlink close target");
}

enum { AIO_CMD_PREAD = 0, AIO_CMD_PREADV = 7 };
struct aio_event_abi { uint64_t data, obj; int64_t res, res2; };
struct aio_iocb_abi {
	uint64_t aio_data, aio_key_flags;
	uint16_t aio_lio_opcode;
	int16_t aio_reqprio;
	uint32_t aio_fildes;
	uint64_t aio_buf, aio_nbytes;
	int64_t aio_offset;
	uint64_t aio_reserved2;
	uint32_t aio_flags, aio_resfd;
};
_Static_assert(sizeof(off_t) == 8, "off_t size");
_Static_assert(sizeof(struct aio_event_abi) == 32, "io_event size");
_Static_assert(sizeof(struct aio_iocb_abi) == 64, "iocb size");

static void check_aio_read_atime(unsigned long ctx, int fd, const char *path,
				 uint16_t op, uint64_t buf, uint64_t nbytes,
				 int expect_advance, const char *msg)
{
	struct aio_iocb_abi cb = { .aio_lio_opcode = op, .aio_fildes = (uint32_t)fd,
				   .aio_buf = buf, .aio_nbytes = nbytes };
	struct aio_iocb_abi *cbs[1] = { &cb };
	struct aio_event_abi ev = { 0 };
	struct timespec timeout = { .tv_sec = 5, .tv_nsec = 0 };
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before aio read");
	long sub = syscall(SYS_io_submit, ctx, 1L, cbs);
	CHECK_RET(sub, 1, "io_submit read");
	if (sub == 1) {
		CHECK_RET(syscall(SYS_io_getevents, ctx, 1L, 1L, &ev, &timeout), 1, "io_getevents read");
		CHECK_RET(ev.res, (long)nbytes, "aio read result");
	}
	struct timespec got = fd_status(fd).st_atim;
	CHECK(expect_advance ? timespec_gt(got, fixed[0]) : timespec_eq(got, fixed[0]), msg);
}

static void check_write_mode(int fd, mode_t mode, gid_t gid, mode_t expected)
{
	CHECK_RET(fchmod(fd, mode), 0, "set write mode");
	CHECK((fd_status(fd).st_mode & 07777) == mode, "initial set-id mode");
	pid_t pid = fork();
	CHECK(pid >= 0, "fork writer");
	if (pid == 0) {
		/* The inherited descriptor stays writable after dropping privileges. */
		if (gid && (syscall(SYS_setgroups, 0, NULL) ||
			    syscall(SYS_setresgid, gid, gid, gid) ||
			    syscall(SYS_setresuid, 1000, 1000, 1000)))
			_exit(2);
		_exit(pwrite(fd, "b", 1, 0) != 1);
	}
	int status = 0;
	if (pid > 0)
		CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
			      WEXITSTATUS(status) == 0, "child write");
	CHECK_RET(fd_status(fd).st_mode & 07777, expected, "mode after pwrite");
}

static void test_write_metadata(const char *name, const char *dir)
{
	TEST_START(name);
	char path[256];
	int n = snprintf(path, sizeof(path), "%s/write-meta-%ld", dir, (long)getpid());
	CHECK(n > 0 && (size_t)n < sizeof(path), "format write target");
	sys_unlink_ignore(path);
	check_final_close(path, 1, 0);
	check_final_close(path, 0, 0);
	check_final_close(path, 0, 1);
	check_final_close(path, 1, 1);

	int fd = sys_open_at(path, O_CREAT | O_EXCL | O_RDWR, 0644);
	CHECK_RET(fchown(fd, (uid_t)-1, 1001), 0, "set file group");
	check_write_mode(fd, 06755, 0, 06755);
	check_write_mode(fd, 06755, 1001, 0755);
	check_write_mode(fd, 06644, 1001, 02644);
	check_write_mode(fd, 02644, 1001, 02644);
	check_write_mode(fd, 02644, 1002, 0644);
	check_write_mode(fd, 06644, 1002, 0644);

	char byte;
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before pread");
	CHECK_RET(syscall(SYS_pread64, fd, &byte, 1, 0), 1, "pread after write");
	CHECK(timespec_gt(fd_status(fd).st_atim, fixed[0]), "pread did not publish atime");
	struct iovec iov = { .iov_base = &byte, .iov_len = 1 };
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before preadv");
	CHECK_RET(syscall(SYS_preadv, fd, &iov, 1, 0, 0), 1, "preadv after write");
	CHECK(timespec_gt(fd_status(fd).st_atim, fixed[0]), "preadv did not publish atime");
	int pfd[2] = { -1, -1 };
	CHECK_RET(pipe(pfd), 0, "pipe for splice");
	if (pfd[0] >= 0) {
		off_t off_in = 0;
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before splice");
		long sr = splice(fd, &off_in, pfd[1], NULL, 1, 0);
		CHECK_RET(sr, 1, "splice from offset");
		if (sr == 1)
			CHECK_RET(read(pfd[0], &byte, 1), 1, "drain spliced byte");
		CHECK(timespec_gt(fd_status(fd).st_atim, fixed[0]), "splice did not publish atime");
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before zero splice");
		CHECK_RET(splice(fd, &off_in, pfd[1], NULL, 0, 0), 0, "zero splice from offset");
		CHECK(timespec_eq(fd_status(fd).st_atim, fixed[0]), "zero splice changed atime");
		int c0 = close(pfd[0]), c1 = close(pfd[1]);
		CHECK_CLEANUP(c0 == 0 && c1 == 0, "close splice pipe");
	}
	char dst_path[272];
	int cn = snprintf(dst_path, sizeof(dst_path), "%s.copy", path);
	CHECK(cn > 0 && (size_t)cn < sizeof(dst_path), "format copy target");
	sys_unlink_ignore(dst_path);
	int dst_fd = (int)syscall(SYS_openat, AT_FDCWD, dst_path, O_CREAT | O_EXCL | O_RDWR, 0644);
	CHECK(dst_fd >= 0, "open copy target");
	if (dst_fd >= 0) {
		off_t off_in = 0, off_out = 0;
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before copy_file_range");
		CHECK_RET(syscall(SYS_copy_file_range, fd, &off_in, dst_fd, &off_out, 1UL, 0U), 1, "copy_file_range");
		CHECK(timespec_gt(fd_status(fd).st_atim, fixed[0]), "copy_file_range did not publish atime");
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before eof copy_file_range");
		CHECK_RET(syscall(SYS_copy_file_range, fd, &off_in, dst_fd, &off_out, 1UL, 0U), 0, "eof copy_file_range");
		CHECK(timespec_eq(fd_status(fd).st_atim, fixed[0]), "eof copy_file_range changed atime");
		int ro_fd = (int)syscall(SYS_openat, AT_FDCWD, dst_path, O_RDONLY, 0);
		CHECK(ro_fd >= 0, "open readonly copy target");
		if (ro_fd >= 0) {
			off_in = 0;
			CHECK_ERR(syscall(SYS_copy_file_range, fd, &off_in, ro_fd, &off_out, 1UL, 0U),
				  EBADF, "readonly target copy_file_range");
			CHECK(timespec_eq(fd_status(fd).st_atim, fixed[0]), "failed copy_file_range changed atime");
			CHECK_CLEANUP(close(ro_fd) == 0, "close readonly copy target");
		}
		/* Same-inode short copy clamped at EOF must not be misclassified as overlapping. */
		int same_fd = (int)syscall(SYS_openat, AT_FDCWD, dst_path, O_RDWR, 0);
		CHECK(same_fd >= 0, "open second same-inode copy fd");
		if (same_fd >= 0) {
			CHECK_RET(ftruncate(dst_fd, 0), 0, "truncate same-inode copy file");
			CHECK_RET(pwrite(dst_fd, "abcd", 4, 0), 4, "seed same-inode copy file");
			off_t s_in = 3, s_out = 4;
			CHECK_RET(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 2UL, 0U),
				  1, "same-inode short copy at eof");
			CHECK(s_in == 4 && s_out == 5, "same-inode short copy offsets");
			char content[6] = { 0 };
			CHECK_RET(pread(dst_fd, content, sizeof(content), 0), 5, "read same-inode copy result");
			CHECK(memcmp(content, "abcdd", 5) == 0, "same-inode short copy bytes");

			/* Source already at EOF with equal offsets returns 0 without advancing atime. */
			CHECK_RET(utimensat(AT_FDCWD, dst_path, fixed, 0), 0, "reset before same-inode eof copy");
			s_in = 5;
			s_out = 5;
			CHECK_RET(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 2UL, 0U),
				  0, "same-inode eof equal-offset copy");
			CHECK(s_in == 5 && s_out == 5, "same-inode eof copy offsets");
			CHECK(timespec_eq(fd_status(dst_fd).st_atim, fixed[0]),
			      "same-inode eof copy changed atime");

			/* Actual overlap on the clamped range still returns EINVAL. */
			s_in = 1;
			s_out = 2;
			CHECK_ERR(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 2UL, 0U),
				  EINVAL, "same-inode overlapping copy");

			/* Raw unsigned wrap, negative offset, past-EOF INT64_MAX source, and INT64_MAX target. */
			s_in = -1;
			s_out = 0;
			CHECK_ERR(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 1UL, 0U),
				  EOVERFLOW, "wrapping offset copy_file_range");
			s_in = -2;
			s_out = 0;
			CHECK_ERR(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 1UL, 0U),
				  EINVAL, "negative offset copy_file_range");
			s_in = INT64_MAX;
			s_out = 0;
			CHECK_RET(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 1UL, 0U),
				  0, "past-eof INT64_MAX source copy_file_range");
			CHECK(timespec_eq(fd_status(dst_fd).st_atim, fixed[0]),
			      "past-eof INT64_MAX source copy_file_range changed atime");
			s_in = 0;
			s_out = INT64_MAX;
			CHECK_ERR(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 1UL, 0U),
				  EFBIG, "INT64_MAX target copy_file_range");
			s_in = -2;
			s_out = INT64_MAX;
			CHECK_ERR(syscall(SYS_copy_file_range, dst_fd, &s_in, same_fd, &s_out, 1UL, 0U),
				  EFBIG, "negative-in INT64_MAX-target copy_file_range");
			CHECK_CLEANUP(close(same_fd) == 0, "close second same-inode copy fd");
		}
		int cd = close(dst_fd), ud = unlink(dst_path);
		CHECK_CLEANUP(cd == 0 && ud == 0, "cleanup copy target");
	}
	unsigned long aio_ctx = 0;
	CHECK_RET(syscall(SYS_io_setup, 1, &aio_ctx), 0, "io_setup");
	if (aio_ctx != 0) {
		struct statfs sfs = { 0 };
		check_aio_read_atime(aio_ctx, fd, path, AIO_CMD_PREAD, (uintptr_t)&byte, 1, 1,
				     "aio pread did not publish atime");
		if (fstatfs(fd, &sfs) == 0 && (unsigned long)sfs.f_type == EXT4_SUPER_MAGIC_VAL)
			check_aio_read_atime(aio_ctx, fd, path, AIO_CMD_PREAD, (uintptr_t)&byte, 0, 0,
					     "zero aio pread changed atime");
		check_aio_read_atime(aio_ctx, fd, path, AIO_CMD_PREADV, (uintptr_t)&iov, 1, 1,
				     "aio preadv did not publish atime");
		CHECK_CLEANUP(syscall(SYS_io_destroy, aio_ctx) == 0, "io_destroy");
	}

	CHECK_RET(fchmod(fd, 0644), 0, "ordinary mode");
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before pwrite");
	struct stat before = fd_status(fd);
	wait_timestamp_tick();
	CHECK_RET(pwrite(fd, "c", 1, 0), 1, "overwrite");
	struct stat written = fd_status(fd);
	CHECK(timespec_gt(written.st_mtim, fixed[1]) &&
		      timespec_gt(written.st_ctim, before.st_ctim), "overwrite times");

	CHECK_RET(fchmod(fd, 06755), 0, "set mode before mmap");
	CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset before mmap");
	before = fd_status(fd);
	volatile char *map = mmap(NULL, 1, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(map != MAP_FAILED, "shared mmap");
	if (map != MAP_FAILED) {
		CHECK(map[0] == 'c', "mapped read");
		CHECK(timespec_eq(fd_status(fd).st_mtim, fixed[1]), "read changed mtime");
		wait_timestamp_tick();
		map[0] = 'd';
		written = fd_status(fd);
		CHECK(timespec_gt(written.st_mtim, fixed[1]) &&
			      timespec_gt(written.st_ctim, before.st_ctim), "shared store times");
		CHECK_RET(mprotect((void *)map, 1, PROT_READ), 0, "revoke write");
		CHECK_RET(mprotect((void *)map, 1, PROT_READ | PROT_WRITE), 0, "restore write");
		CHECK_RET(utimensat(AT_FDCWD, path, fixed, 0), 0, "reset after mprotect");
		map[0] = 'e';
		written = fd_status(fd);
		CHECK(timespec_gt(written.st_mtim, fixed[1]), "store after mprotect");
		CHECK_RET(msync((void *)map, 1, MS_SYNC), 0, "msync");
		CHECK_RET(munmap((void *)map, 1), 0, "munmap");
	}
	CHECK_RET(close(fd), 0, "close mapped file");
	struct stat after = { 0 };
	CHECK_RET(stat(path, &after), 0, "stat after msync and close");
	CHECK((after.st_mode & 07777) == 06755, "shared store changed mode");
	CHECK(timespec_eq(after.st_atim, fixed[0]) &&
		      timespec_eq(after.st_mtim, written.st_mtim) &&
		      timespec_eq(after.st_ctim, written.st_ctim), "shared times replayed");
	CHECK_CLEANUP(unlink(path) == 0, "unlink write target");
	TEST_DONE();
}

int main(void)
{
	printf("STARRY_GROUPED_TEST_START\n");

	test_create_timestamps();
	test_chmod_chown_ctime();
	test_link_and_unlink_ctime();

	char ext4_dir[] = "/var/tmp/inode-ts-XXXXXX";
	if (mkdtemp(ext4_dir) == NULL) {
		perror("FAIL:main: mkdtemp /var/tmp/inode-ts-XXXXXX");
		failed_tests++;
	} else {
		test_utimens_abi_on_dir("utimens_abi_ext4", ext4_dir, 1);
		test_write_metadata("write_metadata_ext4", ext4_dir);
		if (rmdir(ext4_dir) != 0) {
			perror("FAIL:main: cleanup_failure rmdir ext4_dir");
			cleanup_failures++;
		}
	}

	const char *workspace = getenv("STARRY_TEST_TMPDIR");
	const char *tmpfs_dir =
		(workspace != NULL && workspace[0] == '/') ? workspace : "/tmp";
	test_utimens_abi_on_dir("utimens_abi_tmpfs", tmpfs_dir, 0);
	test_write_metadata("write_metadata_tmpfs", tmpfs_dir);
	test_utimensat_non_owner_permissions();

	if (cleanup_failures)
		return 125;
	if (failed_tests)
		return 1;
	printf("INODE_TIMESTAMPS_TESTS_PASSED\n");
	return 0;
}
