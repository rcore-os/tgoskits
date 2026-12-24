#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#include <errno.h>

#include "test_framework.h"

#define TMPFILE  "/tmp/test-utimensat-file"
#define TMPFILE2 "/tmp/test-utimensat-file2"
#define TMPLINK  "/tmp/test-utimensat-link"
#define NONFILE  "/tmp/test-utimensat-noent"

/* /tmp is a memory filesystem; /var/tmp lies on the ext4 root. */
#define EXT4DIR  "/var/tmp"
#define EXT4FILE "/var/tmp/test-utimensat-ext4-file"
#define EXT4_SUPER_MAGIC 0xEF53

#ifndef UTIME_NOW
#define UTIME_NOW  ((1L << 30) - 1)
#endif
#ifndef UTIME_OMIT
#define UTIME_OMIT ((1L << 30) - 2)
#endif
#ifndef STATX_ATIME
#define STATX_ATIME 0x00000020U
#endif
#ifndef STATX_CTIME
#define STATX_CTIME 0x00000080U
#endif
#ifndef STATX_MTIME
#define STATX_MTIME 0x00000040U
#endif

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

static int create_tmpfile(const char *path)
{
	int fd = creat(path, 0644);
	if (fd < 0) {
		perror("creat");
		exit(1);
	}
	CHECK_RET(write(fd, "x", 1), 1, "write tmpfile");
	close(fd);
	return fd;
}

/* Record a failed call. The caller must not read the call's output afterwards.
 * Pass the return value and errno saved right after the call, since fprintf
 * may change errno. */
#define FAIL_CALL(name, ret, saved_errno)                                      \
	do {                                                                   \
		fprintf(stderr,                                                \
			"FAIL:%s: %s returned %ld, errno=%d:%s\n",             \
			_current_test, name, (long)(ret), saved_errno,         \
			strerror(saved_errno));                                \
		_test_fail_count++;                                            \
	} while (0)

/* ================================================================ */

/* New inodes must start at their creation time, before any read, write,
 * close or explicit timestamp update can conceal an uninitialized value. */
static void check_initial_times(int dirfd, const char *name, int flags,
				const struct timespec *before,
				const struct timespec *after)
{
	struct statx_abi stx;
	memset(&stx, 0, sizeof(stx));
	long ret = syscall(SYS_statx, dirfd, name, flags,
			   STATX_ATIME | STATX_MTIME | STATX_CTIME, &stx);
	int saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("statx new inode", ret, saved_errno);
		return;
	}
	printf("  initial %s atime %lld.%09u mtime %lld.%09u ctime %lld.%09u\n",
	       name[0] ? name : "anonymous",
	       (long long)stx.stx_atime.tv_sec, stx.stx_atime.tv_nsec,
	       (long long)stx.stx_mtime.tv_sec, stx.stx_mtime.tv_nsec,
	       (long long)stx.stx_ctime.tv_sec, stx.stx_ctime.tv_nsec);
	CHECK((stx.stx_mask & (STATX_ATIME | STATX_MTIME | STATX_CTIME)) ==
		(STATX_ATIME | STATX_MTIME | STATX_CTIME),
	      "new inode timestamp mask incomplete");
	CHECK(stx.stx_atime.tv_sec == stx.stx_mtime.tv_sec &&
	      stx.stx_atime.tv_nsec == stx.stx_mtime.tv_nsec &&
	      stx.stx_atime.tv_sec == stx.stx_ctime.tv_sec &&
	      stx.stx_atime.tv_nsec == stx.stx_ctime.tv_nsec,
	      "new inode timestamps do not share one initial value");
	/* Linux may use a coarse realtime sample for inode timestamps. Compare
	 * the inclusive seconds enclosing creation, without waiting for a tick. */
	CHECK(stx.stx_ctime.tv_sec >= before->tv_sec &&
	      stx.stx_ctime.tv_sec <= after->tv_sec,
	      "new inode timestamp lies outside its creation interval");
	CHECK(stx.stx_ctime.tv_nsec < 1000000000,
	      "new inode timestamp nanoseconds out of range");
}

void test_initial_inode_times(void)
{
	TEST_START("initial_inode_times");
	char directory[] = "/tmp/test-inode-times-XXXXXX";
	if (!mkdtemp(directory)) {
		perror("mkdtemp inode times");
		exit(1);
	}
	int dirfd = open(directory, O_RDONLY | O_DIRECTORY);
	if (dirfd < 0) {
		perror("open inode times directory");
		exit(1);
	}
	struct timespec before, after;
	long ret = syscall(SYS_clock_gettime, CLOCK_REALTIME_COARSE, &before);
	int saved_errno = errno;
	if (ret != 0 || before.tv_sec <= 0) {
		FAIL_CALL("positive creation clock", ret, saved_errno);
		goto cleanup;
	}
	int fd = (int)syscall(SYS_openat, dirfd, "file",
			     O_CREAT | O_EXCL | O_RDWR, 0600);
	int anonymous = (int)syscall(SYS_memfd_create, "inode-times", 0);
	if (fd < 0 || anonymous < 0 ||
	    syscall(SYS_mkdirat, dirfd, "directory", 0700) != 0 ||
	    syscall(SYS_symlinkat, "missing-target", dirfd, "symlink") != 0 ||
	    syscall(SYS_mknodat, dirfd, "fifo", S_IFIFO | 0600, 0) != 0) {
		FAIL_CALL("create fresh inodes", -1, errno);
		goto close_files;
	}
	ret = syscall(SYS_clock_gettime, CLOCK_REALTIME, &after);
	saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("creation clock end", ret, saved_errno);
		goto close_files;
	}
	check_initial_times(dirfd, "file", AT_SYMLINK_NOFOLLOW, &before, &after);
	check_initial_times(dirfd, "directory", AT_SYMLINK_NOFOLLOW, &before, &after);
	check_initial_times(dirfd, "symlink", AT_SYMLINK_NOFOLLOW, &before, &after);
	check_initial_times(dirfd, "fifo", AT_SYMLINK_NOFOLLOW, &before, &after);
	check_initial_times(anonymous, "", AT_EMPTY_PATH, &before, &after);
close_files:
	if (anonymous >= 0)
		close(anonymous);
	if (fd >= 0)
		close(fd);
cleanup:
	unlinkat(dirfd, "file", 0);
	unlinkat(dirfd, "directory", AT_REMOVEDIR);
	unlinkat(dirfd, "symlink", 0);
	unlinkat(dirfd, "fifo", 0);
	close(dirfd);
	rmdir(directory);
	TEST_DONE();
}

void test_set_specific_times(void)
{
	TEST_START("set_specific_times");
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);

	struct timespec ts[2];
	ts[0].tv_sec  = 1000000000; /* atime: 2001-09-09 */
	ts[0].tv_nsec = 123456789;
	ts[1].tv_sec  = 1100000000; /* mtime: 2004-11-10 */
	ts[1].tv_nsec = 987654321;

	CHECK_RET(utimensat(AT_FDCWD, TMPFILE, ts, 0), 0, "utimensat set times");

	struct stat st;
	CHECK_RET(stat(TMPFILE, &st), 0, "stat file");
	CHECK(st.st_atim.tv_sec == 1000000000, "atime sec mismatch");
	CHECK(st.st_atim.tv_nsec == 123456789, "atime nsec mismatch");
	CHECK(st.st_mtim.tv_sec == 1100000000, "mtime sec mismatch");
	CHECK(st.st_mtim.tv_nsec == 987654321, "mtime nsec mismatch");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_ext4_whole_times(void)
{
	TEST_START("ext4_whole_times");
	if (mkdir(EXT4DIR, 01777) != 0 && errno != EEXIST) {
		perror("mkdir " EXT4DIR);
		exit(1);
	}
	unlink(EXT4FILE);
	create_tmpfile(EXT4FILE);

	/* Read an output only after its call succeeded. On failure record the
	 * call, its return value and errno, then remove the file and fail. */
	struct statfs fs;
	long ret = statfs(EXT4FILE, &fs);
	int saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("statfs ext4 file", ret, saved_errno);
		goto cleanup;
	}
	CHECK(fs.f_type == EXT4_SUPER_MAGIC, "test file is not on ext4");

	/* The mtime lies past 2106, beyond an unsigned 32-bit seconds field,
	 * so ext4 keeps part of it in the inode's extra time field. */
	struct timespec ts[2];
	ts[0].tv_sec  = 1700000000;
	ts[0].tv_nsec = 123456789;
	ts[1].tv_sec  = 5000000000LL;
	ts[1].tv_nsec = 999999999;
	ret = utimensat(AT_FDCWD, EXT4FILE, ts, 0);
	saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("utimensat ext4 file", ret, saved_errno);
		goto cleanup;
	}

	struct stat st;
	ret = stat(EXT4FILE, &st);
	saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("stat ext4 file", ret, saved_errno);
		goto cleanup;
	}
	printf("  stat  atime %lld.%09ld mtime %lld.%09ld\n",
	       (long long)st.st_atim.tv_sec, (long)st.st_atim.tv_nsec,
	       (long long)st.st_mtim.tv_sec, (long)st.st_mtim.tv_nsec);
	CHECK(st.st_atim.tv_sec == 1700000000, "stat atime sec mismatch");
	CHECK(st.st_atim.tv_nsec == 123456789, "stat atime nsec mismatch");
	CHECK(st.st_mtim.tv_sec == 5000000000LL, "stat mtime sec mismatch");
	CHECK(st.st_mtim.tv_nsec == 999999999, "stat mtime nsec mismatch");

	struct statx_abi stx;
	memset(&stx, 0, sizeof(stx));
	ret = syscall(SYS_statx, AT_FDCWD, EXT4FILE, 0,
		      STATX_ATIME | STATX_MTIME, &stx);
	saved_errno = errno;
	if (ret != 0) {
		FAIL_CALL("statx ext4 file", ret, saved_errno);
		goto cleanup;
	}
	printf("  statx atime %lld.%09u mtime %lld.%09u\n",
	       (long long)stx.stx_atime.tv_sec, stx.stx_atime.tv_nsec,
	       (long long)stx.stx_mtime.tv_sec, stx.stx_mtime.tv_nsec);
	CHECK((stx.stx_mask & (STATX_ATIME | STATX_MTIME)) ==
		      (STATX_ATIME | STATX_MTIME),
	      "statx mask lacks atime or mtime");
	CHECK(stx.stx_atime.tv_sec == 1700000000, "statx atime sec mismatch");
	CHECK(stx.stx_atime.tv_nsec == 123456789, "statx atime nsec mismatch");
	CHECK(stx.stx_mtime.tv_sec == 5000000000LL, "statx mtime sec mismatch");
	CHECK(stx.stx_mtime.tv_nsec == 999999999, "statx mtime nsec mismatch");

cleanup:
	unlink(EXT4FILE);
	TEST_DONE();
}

void test_utime_now(void)
{
	TEST_START("utime_now");
	unlink(TMPFILE);

	/* Set old timestamp first */
	create_tmpfile(TMPFILE);
	struct timespec old_ts[2];
	old_ts[0].tv_sec  = 1000000000;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec  = 1000000000;
	old_ts[1].tv_nsec = 0;
	utimensat(AT_FDCWD, TMPFILE, old_ts, 0);

	time_t before = time(NULL);

	struct timespec ts[2];
	ts[0].tv_nsec = UTIME_NOW;
	ts[1].tv_nsec = UTIME_NOW;
	CHECK_RET(utimensat(AT_FDCWD, TMPFILE, ts, 0), 0, "utimensat UTIME_NOW");

	time_t after = time(NULL);

	struct stat st;
	CHECK_RET(stat(TMPFILE, &st), 0, "stat");
	/* Timestamps should be within [before, after] window */
	CHECK(st.st_atim.tv_sec >= before, "atime before window");
	CHECK(st.st_atim.tv_sec <= after, "atime after window");
	CHECK(st.st_mtim.tv_sec >= before, "mtime before window");
	CHECK(st.st_mtim.tv_sec <= after, "mtime after window");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_utime_omit(void)
{
	TEST_START("utime_omit");
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);

	/* Set known atime, then omit mtime */
	struct timespec ts_set[2];
	ts_set[0].tv_sec  = 1000000000;
	ts_set[0].tv_nsec = 0;
	ts_set[1].tv_sec  = 1100000000;
	ts_set[1].tv_nsec = 0;
	utimensat(AT_FDCWD, TMPFILE, ts_set, 0);

	struct timespec ts[2];
	ts[0].tv_nsec = UTIME_OMIT;      /* leave atime */
	ts[1].tv_sec  = 1200000000;      /* update mtime */
	ts[1].tv_nsec = 555000000;
	CHECK_RET(utimensat(AT_FDCWD, TMPFILE, ts, 0), 0, "utimensat OMIT+set");

	struct stat st;
	CHECK_RET(stat(TMPFILE, &st), 0, "stat");
	CHECK(st.st_atim.tv_sec == 1000000000, "atime should be unchanged");
	CHECK(st.st_mtim.tv_sec == 1200000000, "mtime should be updated");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_null_times(void)
{
	TEST_START("null_times");
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);

	/* Set old time first */
	struct timespec old_ts[2];
	old_ts[0].tv_sec  = 1000000000;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec  = 1000000000;
	old_ts[1].tv_nsec = 0;
	utimensat(AT_FDCWD, TMPFILE, old_ts, 0);

	time_t before = time(NULL);
	CHECK_RET(utimensat(AT_FDCWD, TMPFILE, NULL, 0), 0, "utimensat NULL");
	time_t after = time(NULL);

	struct stat st;
	CHECK_RET(stat(TMPFILE, &st), 0, "stat");
	CHECK(st.st_atim.tv_sec >= before, "atime before");
	CHECK(st.st_atim.tv_sec <= after, "atime after");
	CHECK(st.st_mtim.tv_sec >= before, "mtime before");
	CHECK(st.st_mtim.tv_sec <= after, "mtime after");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_both_omit(void)
{
	TEST_START("both_omit");
	unlink(NONFILE);

	/* Both OMIT on a non-existent file should skip path lookup. */
	struct timespec omit_ts[2] = {
		{ .tv_sec = 1000000000, .tv_nsec = UTIME_OMIT },
		{ .tv_sec = 1100000000, .tv_nsec = UTIME_OMIT },
	};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, NONFILE, omit_ts, 0), 0,
		  "utimensat both OMIT non-existent");

	unlink(TMPFILE);
	create_tmpfile(TMPFILE);
	struct timespec old_ts[2] = {
		{ .tv_sec = 1200000000, .tv_nsec = 123456789 },
		{ .tv_sec = 1300000000, .tv_nsec = 987654321 },
	};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, old_ts, 0), 0,
		  "set times before both OMIT");

	/* With nothing to update, Linux accepts the call before validating flags. */
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, omit_ts, 0xDEAD), 0,
		  "both OMIT with invalid flags");
	int fd = open(TMPFILE, O_RDONLY);
	if (fd < 0) {
		int saved_errno = errno;
		FAIL_CALL("open for fd-only both OMIT", fd, saved_errno);
		goto cleanup;
	}
	CHECK_RET(syscall(SYS_utimensat, fd, NULL, omit_ts, 0xDEAD), 0,
		  "fd-only both OMIT with invalid flags");
	close(fd);

	struct stat st;
	int ret = stat(TMPFILE, &st);
	if (ret != 0) {
		int saved_errno = errno;
		FAIL_CALL("stat after both OMIT", ret, saved_errno);
		goto cleanup;
	}
	CHECK(st.st_atim.tv_sec == 1200000000 &&
		      st.st_atim.tv_nsec == 123456789,
	      "both OMIT changed atime");
	CHECK(st.st_mtim.tv_sec == 1300000000 &&
		      st.st_mtim.tv_nsec == 987654321,
	      "both OMIT changed mtime");

cleanup:
	unlink(TMPFILE);
	TEST_DONE();
}

void test_symlink_nofollow(void)
{
	TEST_START("symlink_nofollow");
	unlink(TMPFILE);
	unlink(TMPFILE2);
	unlink(TMPLINK);
	create_tmpfile(TMPFILE2);

	/* Create symlink pointing to TMPFILE2 */
	CHECK_RET(symlink("test-utimensat-file2", TMPLINK), 0, "create symlink");

	/* Set times on the symlink itself with AT_SYMLINK_NOFOLLOW */
	struct timespec ts[2];
	ts[0].tv_sec  = 1500000000;
	ts[0].tv_nsec = 111000000;
	ts[1].tv_sec  = 1600000000;
	ts[1].tv_nsec = 222000000;
	CHECK_RET(utimensat(AT_FDCWD, TMPLINK, ts, AT_SYMLINK_NOFOLLOW), 0,
		  "utimensat symlink nofollow");

	/* Verify target file is UNCHANGED */
	struct stat st_target;
	CHECK_RET(stat(TMPFILE2, &st_target), 0, "stat target");
	CHECK(st_target.st_atim.tv_sec != 1500000000, "target atime changed!");

	unlink(TMPFILE);
	unlink(TMPFILE2);
	unlink(TMPLINK);
	TEST_DONE();
}

void test_empty_path(void)
{
	TEST_START("empty_path");
	unlink(TMPFILE);
	int fd = open(TMPFILE, O_CREAT | O_RDWR, 0644);
	CHECK(fd >= 0, "open tmpfile");
	CHECK_RET(write(fd, "x", 1), 1, "write tmpfile");

	struct timespec ts[2];
	ts[0].tv_sec  = 1700000000;
	ts[0].tv_nsec = 333000000;
	ts[1].tv_sec  = 1800000000;
	ts[1].tv_nsec = 444000000;

	/* NULL path with valid fd → AT_EMPTY_PATH auto-set in kernel */
	CHECK_RET(utimensat(fd, NULL, ts, 0), 0, "utimensat NULL path");

	struct stat st;
	CHECK_RET(fstat(fd, &st), 0, "fstat");
	CHECK(st.st_atim.tv_sec == 1700000000, "atime sec mismatch (empty path)");
	CHECK(st.st_mtim.tv_sec == 1800000000, "mtime sec mismatch (empty path)");

	close(fd);
	unlink(TMPFILE);
	TEST_DONE();
}

void test_invalid_flags(void)
{
	TEST_START("invalid_flags");
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);

	struct timespec ts[2] = {
		{ .tv_sec = 1800000000, .tv_nsec = UTIME_NOW },
		{ .tv_sec = 1900000000, .tv_nsec = UTIME_NOW },
	};

	/* 0xDEAD is not a valid flag combination */
	CHECK_ERR(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, ts, 0xDEAD), EINVAL,
		  "invalid flags");

	/* Linux copies the time array before rejecting invalid flags. */
	struct timespec *bad_times = (struct timespec *)(uintptr_t)1;
	CHECK_ERR(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, bad_times, 0xDEAD),
		  EFAULT, "time copy before invalid flags");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_invalid_nsec(void)
{
	TEST_START("invalid_nsec");
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);

	struct timespec ts[2];
	ts[0].tv_sec  = 0;
	ts[0].tv_nsec = 1000000001; /* > 999999999, not UTIME special */
	ts[1].tv_nsec = UTIME_NOW;
	CHECK_ERR(utimensat(AT_FDCWD, TMPFILE, ts, 0), EINVAL,
		  "tv_nsec > 999999999");

	ts[0].tv_nsec = -1; /* negative */
	CHECK_ERR(utimensat(AT_FDCWD, TMPFILE, ts, 0), EINVAL, "tv_nsec < 0");

	unlink(TMPFILE);
	TEST_DONE();
}

void test_enoent(void)
{
	TEST_START("enoent");
	unlink(NONFILE);

	struct timespec ts[2];
	ts[0].tv_nsec = UTIME_NOW;
	ts[1].tv_nsec = UTIME_NOW;
	CHECK_ERR(utimensat(AT_FDCWD, NONFILE, ts, 0), ENOENT, "ENOENT");

	TEST_DONE();
}

void test_ebadf(void)
{
	TEST_START("ebadf");
	int badfd = 9999;

	struct timespec ts[2];
	ts[0].tv_nsec = UTIME_NOW;
	ts[1].tv_nsec = UTIME_NOW;
	CHECK_ERR(utimensat(badfd, "relative/path", ts, 0), EBADF, "EBADF");

	TEST_DONE();
}

/* ================================================================ */

/* Backdate mtime so even operations in the same clock tick are observable. */
static void backdate_dir(const char *path)
{
	struct timespec times[2] = {{.tv_nsec = UTIME_OMIT}, {.tv_sec = 1}};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, path, times, 0), 0, path);
}

static void check_dir_times(const char *path, const char *operation)
{
	struct statx_abi st;
	long ret = syscall(SYS_statx, AT_FDCWD, path, 0,
			   STATX_MTIME | STATX_CTIME, &st);
	if (ret != 0) {
		FAIL_CALL(path, ret, errno);
		return;
	}
	CHECK(st.stx_mtime.tv_sec > 1 &&
	      st.stx_mtime.tv_sec == st.stx_ctime.tv_sec &&
	      st.stx_mtime.tv_nsec == st.stx_ctime.tv_nsec, operation);
}

static void test_directory_times(void)
{
	TEST_START("directory_times");
	const char *src = "/tmp/utimensat-src";
	const char *dst = "/tmp/utimensat-dst";
	const char *file = "/tmp/utimensat-src/file";
	const char *alias = "/tmp/utimensat-src/alias";
	const char *moved = "/tmp/utimensat-dst/file";

	CHECK_RET(syscall(SYS_mkdirat, AT_FDCWD, src, 0700), 0, src);
	CHECK_RET(syscall(SYS_mkdirat, AT_FDCWD, dst, 0700), 0, dst);
	backdate_dir(src);
	int fd = syscall(SYS_openat, AT_FDCWD, file, O_CREAT | O_EXCL | O_RDWR, 0600);
	CHECK(fd >= 0, "create file");
	if (fd >= 0)
		close(fd);
	check_dir_times(src, "create");

	backdate_dir(src);
	CHECK_RET(syscall(SYS_linkat, AT_FDCWD, file, AT_FDCWD, alias, 0), 0, "link");
	check_dir_times(src, "hard link");

	backdate_dir(src);
	CHECK_ERR(syscall(SYS_linkat, AT_FDCWD, file, AT_FDCWD, alias, 0), EEXIST, "duplicate link");
	CHECK_RET(syscall(SYS_renameat2, AT_FDCWD, file, AT_FDCWD, alias, 0), 0, "same inode");
	struct stat st;
	if (stat(src, &st) == 0)
		CHECK(st.st_mtime == 1, "failed link or no-op rename changed parent mtime");
	else
		FAIL_CALL(src, -1, errno);

	backdate_dir(dst);
	CHECK_RET(syscall(SYS_renameat2, AT_FDCWD, file, AT_FDCWD, moved, 0), 0, "rename");
	check_dir_times(src, "rename source");
	check_dir_times(dst, "rename target");

	backdate_dir(src);
	CHECK_RET(syscall(SYS_unlinkat, AT_FDCWD, alias, 0), 0, "unlink");
	check_dir_times(src, "unlink");
	CHECK_RET(unlink(moved), 0, moved);
	CHECK_RET(rmdir(src), 0, src);
	CHECK_RET(rmdir(dst), 0, dst);
	TEST_DONE();
}

int main(void)
{
	printf("STARRY_GROUPED_TEST_START\n");
	test_directory_times();

	test_initial_inode_times();
	test_set_specific_times();
	test_ext4_whole_times();
	test_utime_now();
	test_utime_omit();
	test_null_times();
	test_both_omit();
	test_symlink_nofollow();
	test_empty_path();
	test_invalid_flags();
	test_invalid_nsec();
	test_enoent();
	test_ebadf();

	printf("UTIMENSAT_TESTS_PASSED\n");
	return 0;
}
