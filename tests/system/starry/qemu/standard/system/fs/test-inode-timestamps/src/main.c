#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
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

struct flag_writer {
	pthread_barrier_t *barrier;
	int fd;
	int flags;
	int failed;
	int observed;
};

static void *race_status_flags(void *arg)
{
	struct flag_writer *writer = arg;

	for (int i = 0; i < 256; i++) {
		pthread_barrier_wait(writer->barrier);
		int ret = fcntl(writer->fd, F_SETFL, writer->flags);
		/* Sample while the other setter may still be running. */
		int flags = fcntl(writer->fd, F_GETFL) & (O_APPEND | O_NOATIME);
		if (!writer->failed && (ret != 0 || (flags != O_APPEND && flags != O_NOATIME))) {
			writer->failed = 1;
			writer->observed = ret ? -1 : flags;
		}
		pthread_barrier_wait(writer->barrier);
	}
	return NULL;
}

static void check_shared_status_flags(int fd)
{
	int original = fcntl(fd, F_GETFL);
	int alias = dup(fd);
	pthread_barrier_t barrier;
	pthread_t thread;

	if (alias < 0) {
		CHECK(0, "duplicate status flags fd");
		return;
	}
	if (original < 0 || pthread_barrier_init(&barrier, NULL, 2) != 0) {
		CHECK(0, "prepare shared flags");
		goto out;
	}

	struct flag_writer peer = { &barrier, alias, O_NOATIME, 0, 0 };
	if (pthread_create(&thread, NULL, race_status_flags, &peer) == 0) {
		struct flag_writer local = { &barrier, fd, O_APPEND, 0, 0 };
		race_status_flags(&local);
		CHECK_CLEANUP(pthread_join(thread, NULL) == 0, "join flag writer");
		if (local.failed || peer.failed) {
			fprintf(stderr, "FAIL:%s: fd %d observed invalid flags %#x\n",
				current_test, fd, local.failed ? local.observed : peer.observed);
			fail_count++;
		}
		int final = fcntl(fd, F_GETFL);
		CHECK(final == (original | O_APPEND) || final == (original | O_NOATIME),
		      "shared flags must match one complete F_SETFL");
		CHECK_CLEANUP(fcntl(fd, F_SETFL, original) == 0, "restore flags");
	} else {
		CHECK(0, "create flag writer");
	}
	CHECK_CLEANUP(pthread_barrier_destroy(&barrier) == 0, "destroy flag barrier");
out:
	CHECK_CLEANUP(close(alias) == 0, "close flag alias");
}

static void check_write_times(int flags, int read_first)
{
	struct timespec times[2] = { { .tv_sec = 42 }, { .tv_sec = 43 } };
	int fd = sys_open_at(TMPFILE, O_RDWR, 0);
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, times, 0), 0,
		  "reset access and modification times");
	struct stat before = fd_status(fd);
	CHECK(timespec_eq(before.st_atim, times[0]), "old atime installed");
	wait_timestamp_tick();

	if (read_first) {
		char byte;
		CHECK_RET(read(fd, &byte, 1), 1, "ordinary read before write");
	}
	CHECK_RET(fcntl(fd, F_SETFL, flags | O_NOATIME), 0, "enable before write");
	if (!(flags & O_NOATIME))
		CHECK_RET(fcntl(fd, F_SETFL, flags), 0, "clear before write");
	CHECK_RET(write(fd, "w", 1), 1, "write one byte");
	CHECK_RET(close(fd), 0, "close after write");

	struct stat after;
	if (stat(TMPFILE, &after) != 0) {
		CHECK(0, "stat after write");
		return;
	}
	if (read_first)
		CHECK(timespec_gt(after.st_atim, before.st_atim), "write lost prior read");
	else
		CHECK(timespec_eq(after.st_atim, before.st_atim), "pure write changed atime");
	CHECK(timespec_gt(after.st_mtim, before.st_mtim), "write must advance mtime");
	CHECK(timespec_gt(after.st_ctim, before.st_ctim), "write must advance ctime");
}

static void test_fcntl_noatime(void)
{
	TEST_START("fcntl_noatime");
	sys_unlink_ignore(TMPFILE);
	int writer = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_WRONLY, 0600);
	CHECK_RET(write(writer, "x", 1), 1, "seed file");
	CHECK_RET(close(writer), 0, "close writer");

	struct timespec times[2] = { { .tv_sec = 42 }, { .tv_nsec = UTIME_OMIT } };
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, times, 0), 0,
		  "set old atime");
	int fd = sys_open_at(TMPFILE, O_RDONLY, 0);
	int other = sys_open_at(TMPFILE, O_RDONLY | O_NOATIME, 0);
	int alias = dup(fd);
	CHECK(alias >= 0, "duplicate fd");
	int original = fcntl(fd, F_GETFL);
	CHECK(original >= 0 && !(original & O_NOATIME), "initial flags");

	CHECK_RET(fcntl(other, F_GETFL), original | O_NOATIME, "initial O_NOATIME");
	int mem = syscall(SYS_memfd_create, "noatime", 0);
	int dir = sys_open_at("/tmp", O_RDONLY | O_DIRECTORY | O_NOATIME, 0);
	int mounts = sys_open_at("/proc/self/mounts", O_RDONLY, 0);
	CHECK(mem >= 0 && dir >= 0 && mounts >= 0, "open wrapped files and directory");
	CHECK_RET(fcntl(dir, F_SETFL, 0), 0, "clear directory O_NOATIME");
	int dir_flags = fcntl(dir, F_GETFL);
	CHECK(dir_flags >= 0 && !(dir_flags & O_NOATIME), "directory cleared");

	pid_t pid = fork();
	CHECK(pid >= 0, "fork non-owner");
	if (pid == 0) {
		if (syscall(SYS_setresuid, 1000, 1000, 1000) != 0)
			_exit(2);
		/* Only enabling the bit needs ownership. */
		if (fcntl(other, F_SETFL, O_NOATIME) != 0 ||
		    fcntl(other, F_SETFL, 0) != 0)
			_exit(3);
		int flags = O_NOATIME | O_APPEND | O_NONBLOCK;
		if (fcntl(alias, F_SETFL, flags) != -1 || errno != EPERM)
			_exit(1);
		if (fcntl(mem, F_SETFL, flags) != -1 || errno != EPERM)
			_exit(4);
		_exit(fcntl(dir, F_SETFL, flags) == -1 && errno == EPERM ? 0 : 5);
	}
	if (pid > 0) {
		int status;
		CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
			      WEXITSTATUS(status) == 0, "non-owner can retain/clear but not enable");
		CHECK_RET(fcntl(fd, F_GETFL), original, "rejection preserves all flags");
	}

	CHECK_RET(fcntl(dir, F_GETFL), dir_flags, "rejection preserves directory flags");
	check_shared_status_flags(fd);
	check_shared_status_flags(dir);
	int fds[] = { mem, dir, mounts };
	for (size_t i = 0; i < sizeof(fds) / sizeof(fds[0]); ++i) {
		int before = fcntl(fds[i], F_GETFL);
		CHECK(before >= 0 && !(before & (O_NOATIME | O_APPEND | O_NONBLOCK)),
		      "initial wrapper or directory flags");
		CHECK_RET(fcntl(fds[i], F_SETFL, O_NOATIME), 0, "enable O_NOATIME");
		CHECK_RET(fcntl(fds[i], F_GETFL), before | O_NOATIME, "read back O_NOATIME");
		CHECK_RET(fcntl(fds[i], F_SETFL, 0), 0, "clear O_NOATIME");
		CHECK_RET(fcntl(fds[i], F_GETFL), before, "restore original flags");
		CHECK_RET(close(fds[i]), 0, "close wrapper or directory");
	}

	CHECK_RET(fcntl(alias, F_SETFL, O_NOATIME), 0, "enable via dup");
	CHECK_RET(fcntl(fd, F_GETFL), original | O_NOATIME, "shared status flags");
	CHECK_RET(fcntl(other, F_GETFL), original, "independent open");
	char byte;
	CHECK_RET(read(fd, &byte, 1), 1, "read with O_NOATIME");
	/* Clearing before the last close must not retroactively charge the read. */
	CHECK_RET(fcntl(fd, F_SETFL, 0), 0, "clear O_NOATIME");
	CHECK_RET(fcntl(alias, F_GETFL), original, "dup sees cleared flags");
	CHECK_RET(close(alias), 0, "close dup");
	CHECK_RET(close(fd), 0, "close original");
	CHECK(timespec_eq(fd_status(other).st_atim, times[0]), "atime preserved");

	CHECK_RET(read(other, &byte, 1), 1, "ordinary read");
	CHECK_RET(fcntl(other, F_SETFL, O_NOATIME), 0, "enable after read");
	CHECK_RET(close(other), 0, "close independent fd");
	struct stat st;
	CHECK(stat(TMPFILE, &st) == 0 && st.st_atim.tv_sec > times[0].tv_sec,
	      "earlier ordinary read still updates atime");
	check_write_times(0, 0);
	check_write_times(O_APPEND | O_NOATIME, 0);
	check_write_times(O_NOATIME, 1);
	CHECK_CLEANUP(unlink(TMPFILE) == 0, "unlink noatime file");
	TEST_DONE();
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

int main(void)
{
	printf("STARRY_GROUPED_TEST_START\n");

	test_fcntl_noatime();
	test_create_timestamps();
	test_chmod_chown_ctime();
	test_link_and_unlink_ctime();

	char ext4_dir[] = "/var/tmp/inode-ts-XXXXXX";
	if (mkdtemp(ext4_dir) == NULL) {
		perror("FAIL:main: mkdtemp /var/tmp/inode-ts-XXXXXX");
		failed_tests++;
	} else {
		test_utimens_abi_on_dir("utimens_abi_ext4", ext4_dir, 1);
		if (rmdir(ext4_dir) != 0) {
			perror("FAIL:main: cleanup_failure rmdir ext4_dir");
			cleanup_failures++;
		}
	}

	const char *workspace = getenv("STARRY_TEST_TMPDIR");
	const char *tmpfs_dir =
		(workspace != NULL && workspace[0] == '/') ? workspace : "/tmp";
	test_utimens_abi_on_dir("utimens_abi_tmpfs", tmpfs_dir, 0);
	test_utimensat_non_owner_permissions();

	if (cleanup_failures)
		return 125;
	if (failed_tests)
		return 1;
	printf("INODE_TIMESTAMPS_TESTS_PASSED\n");
	return 0;
}
