#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <utime.h>

#include "test_framework.h"

#define TMPFILE     "/tmp/test-utimensat-file"
#define TMPFILE2    "/tmp/test-utimensat-file2"
#define TMPLINK     "/tmp/test-utimensat-link"
#define NONFILE     "/tmp/test-utimensat-noent"
#define TMPMMAPFILE "/tmp/utimensat_denied_mmap"

/* /tmp is a memory filesystem; /var/tmp lies on the ext4 root. */
#define EXT4DIR    "/var/tmp"
#define EXT4FILE   "/var/tmp/test-utimensat-ext4-file"
#define EXT4CANARY "/var/tmp/test-utimensat-ext4-canary"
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

struct open_how_abi {
	uint64_t flags;
	uint64_t mode;
	uint64_t resolve;
};

#ifndef SYS_openat2
#define SYS_openat2 437
#endif

#ifndef MADV_POPULATE_WRITE
#define MADV_POPULATE_WRITE 23
#endif

#ifndef FALLOC_FL_KEEP_SIZE
#define FALLOC_FL_KEEP_SIZE 0x01
#endif
#ifndef FALLOC_FL_PUNCH_HOLE
#define FALLOC_FL_PUNCH_HOLE 0x02
#endif

#define AIO_IOCB_CMD_PWRITE 1

struct aio_io_event_abi {
	uint64_t data;
	uint64_t obj;
	int64_t res;
	int64_t res2;
};

struct aio_iocb_abi {
	uint64_t aio_data;
#if defined(__BYTE_ORDER__) && __BYTE_ORDER__ == __ORDER_BIG_ENDIAN__
	uint32_t aio_rw_flags;
	uint32_t aio_key;
#else
	uint32_t aio_key;
	uint32_t aio_rw_flags;
#endif
	uint16_t aio_lio_opcode;
	int16_t aio_reqprio;
	uint32_t aio_fildes;
	uint64_t aio_buf;
	uint64_t aio_nbytes;
	int64_t aio_offset;
	uint64_t aio_reserved2;
	uint32_t aio_flags;
	uint32_t aio_resfd;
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
	/* Closing the descriptor after write + utimensat must not clobber times. */
	CHECK_RET(stat(TMPFILE, &st), 0, "stat after close");
	CHECK(st.st_atim.tv_sec == 1700000000, "atime clobbered by close");
	CHECK(st.st_mtim.tv_sec == 1800000000, "mtime clobbered by close");
	unlink(TMPFILE);
	TEST_DONE();
}

static void check_preserve_times_on_path(const char *path, const char *label)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, label);
	CHECK(write(fd, "hello", 5) == 5, "write before utimensat");

	struct timespec ts[2];
	ts[0].tv_sec  = 1700000100;
	ts[0].tv_nsec = 111000000;
	ts[1].tv_sec  = 1704164640;
	ts[1].tv_nsec = 222000000;

	CHECK_RET(utimensat(fd, NULL, ts, 0), 0, "futimens after write");
	CHECK_RET(fsync(fd), 0, "fsync after futimens");
	CHECK_RET(close(fd), 0, "close after write+futimens");

	struct stat st;
	CHECK_RET(stat(path, &st), 0, "stat after write+futimens+fsync+close");
	CHECK(st.st_atim.tv_sec == 1700000100, "atime lost after fsync/close");
	CHECK(st.st_mtim.tv_sec == 1704164640, "mtime lost after fsync/close");

	/* Also verify read -> futimens -> close preserves explicit atime/mtime. */
	fd = open(path, O_RDONLY);
	CHECK(fd >= 0, "reopen readonly for read+futimens");
	char buf[8];
	CHECK(read(fd, buf, 5) == 5, "read before futimens");
	ts[0].tv_sec  = 1600000200;
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = 1600000300;
	ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(fd, NULL, ts, 0), 0, "futimens after read");
	CHECK_RET(close(fd), 0, "close after read+futimens");

	CHECK_RET(stat(path, &st), 0, "stat after read+futimens+close");
	CHECK(st.st_atim.tv_sec == 1600000200, "atime clobbered by close after read");
	CHECK(st.st_mtim.tv_sec == 1600000300, "mtime clobbered by close after read");

	unlink(path);
}

static void check_ext4_writeback_preserves_mtime(void)
{
	unlink(EXT4FILE);
	int fd = open(EXT4FILE, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "open ext4 file for writeback test");
	CHECK(write(fd, "payload", 7) == 7, "write ext4 payload");

	struct stat st1;
	CHECK_RET(fstat(fd, &st1), 0, "fstat right after ext4 write");

	/* Advance wall clock before flushing dirty page-cache pages. */
	sleep(1);
	CHECK_RET(fdatasync(fd), 0, "fdatasync after ext4 write");
	CHECK_RET(fsync(fd), 0, "fsync after ext4 write");

	struct stat st2;
	CHECK_RET(fstat(fd, &st2), 0, "fstat after ext4 writeback");
	CHECK(st2.st_mtim.tv_sec == st1.st_mtim.tv_sec &&
	      st2.st_mtim.tv_nsec == st1.st_mtim.tv_nsec,
	      "ext4 page-cache writeback altered write mtime");
	CHECK_RET(close(fd), 0, "close ext4 writeback test");
	unlink(EXT4FILE);
}

void test_preserve_after_io_fsync_close(void)
{
	TEST_START("preserve_after_io_fsync_close");
	check_preserve_times_on_path(TMPFILE, "open tmpfs file");
	if (mkdir(EXT4DIR, 01777) != 0 && errno != EEXIST) {
		perror("mkdir " EXT4DIR);
		exit(1);
	}
	check_preserve_times_on_path(EXT4FILE, "open ext4 file");
	check_ext4_writeback_preserves_mtime();
	TEST_DONE();
}

static void check_open_trunc_mtime(const char *path)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "seed file for O_TRUNC");
	CHECK(write(fd, "abcdef", 6) == 6, "seed bytes for O_TRUNC");
	CHECK_RET(close(fd), 0, "close seeded file");

	struct timespec old_ts[2];
	old_ts[0].tv_sec  = 1000000000;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec  = 1100000000;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, path, old_ts, 0), 0, "set old times before O_TRUNC");

	/* 1. open(O_WRONLY | O_TRUNC) on a non-empty file must update mtime immediately. */
	fd = open(path, O_WRONLY | O_TRUNC);
	CHECK(fd >= 0, "open(O_WRONLY|O_TRUNC)");
	struct stat st;
	CHECK_RET(fstat(fd, &st), 0, "fstat after open(O_TRUNC)");
	CHECK(st.st_size == 0, "open(O_TRUNC) must truncate size to 0");
	CHECK(st.st_atim.tv_sec == 1000000000, "open(O_TRUNC) must preserve atime");
	CHECK(st.st_mtim.tv_sec != 1100000000, "open(O_TRUNC) must update mtime immediately");
	struct timespec trunc_mtime = st.st_mtim;
	CHECK_RET(close(fd), 0, "close after open(O_TRUNC)");

	CHECK_RET(stat(path, &st), 0, "stat after close(O_TRUNC)");
	CHECK(st.st_mtim.tv_sec == trunc_mtime.tv_sec &&
	      st.st_mtim.tv_nsec == trunc_mtime.tv_nsec,
	      "close after open(O_TRUNC) altered mtime");

	/* 2. openat2(O_WRONLY | O_TRUNC) on an already-empty file must also update mtime. */
	CHECK_RET(utimensat(AT_FDCWD, path, old_ts, 0), 0, "reset old times before openat2");
	struct open_how_abi how = {
		.flags = O_WRONLY | O_TRUNC,
		.mode = 0,
		.resolve = 0,
	};
	long fd2 = syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how));
	CHECK(fd2 >= 0, "openat2(O_WRONLY|O_TRUNC)");
	CHECK_RET(fstat((int)fd2, &st), 0, "fstat after openat2(O_TRUNC)");
	CHECK(st.st_atim.tv_sec == 1000000000, "openat2(O_TRUNC) must preserve atime");
	CHECK(st.st_mtim.tv_sec != 1100000000, "openat2(O_TRUNC) on empty file must update mtime");
	CHECK_RET(close((int)fd2), 0, "close after openat2(O_TRUNC)");

	unlink(path);
}

void test_io_timestamp_semantics(void)
{
	TEST_START("io_timestamp_semantics");
	unlink(TMPFILE);
	int fd = open(TMPFILE, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "open tmpfile");
	CHECK(write(fd, "ab", 2) == 2, "seed write");

	struct timespec old_ts[2];
	old_ts[0].tv_sec  = 1000000000;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec  = 1100000000;
	old_ts[1].tv_nsec = 0;

	/* 1. write() updates mtime immediately before close, without changing atime. */
	CHECK_RET(utimensat(fd, NULL, old_ts, 0), 0, "reset times before write");
	CHECK(write(fd, "c", 1) == 1, "write 1 byte");
	struct stat st;
	CHECK_RET(fstat(fd, &st), 0, "fstat after write");
	CHECK(st.st_atim.tv_sec == 1000000000, "write must not update atime");
	CHECK(st.st_mtim.tv_sec != 1100000000, "write must update mtime immediately");

	/* 2. Zero-byte write() leaves both atime and mtime unchanged. */
	CHECK_RET(utimensat(fd, NULL, old_ts, 0), 0, "reset times before 0-write");
	CHECK(write(fd, "", 0) == 0, "write 0 bytes");
	CHECK_RET(fstat(fd, &st), 0, "fstat after 0-write");
	CHECK(st.st_atim.tv_sec == 1000000000, "0-byte write must not update atime");
	CHECK(st.st_mtim.tv_sec == 1100000000, "0-byte write must not update mtime");

	/* 3. pwrite() updates mtime immediately without changing atime. */
	CHECK_RET(utimensat(fd, NULL, old_ts, 0), 0, "reset times before pwrite");
	CHECK(pwrite(fd, "d", 1, 0) == 1, "pwrite 1 byte");
	CHECK_RET(fstat(fd, &st), 0, "fstat after pwrite");
	CHECK(st.st_atim.tv_sec == 1000000000, "pwrite must not update atime");
	CHECK(st.st_mtim.tv_sec != 1100000000, "pwrite must update mtime immediately");

	/* 4. pread() updates atime immediately without changing mtime. */
	CHECK_RET(utimensat(fd, NULL, old_ts, 0), 0, "reset times before pread");
	char ch = 0;
	CHECK(pread(fd, &ch, 1, 0) == 1, "pread 1 byte");
	CHECK_RET(fstat(fd, &st), 0, "fstat after pread");
	CHECK(st.st_atim.tv_sec != 1000000000, "pread must update atime immediately");
	CHECK(st.st_mtim.tv_sec == 1100000000, "pread must not update mtime");

	/* 5. ftruncate() updates mtime immediately without changing atime. */
	CHECK_RET(utimensat(fd, NULL, old_ts, 0), 0, "reset times before ftruncate");
	CHECK_RET(ftruncate(fd, 1), 0, "ftruncate to 1");
	CHECK_RET(fstat(fd, &st), 0, "fstat after ftruncate");
	CHECK(st.st_atim.tv_sec == 1000000000, "ftruncate must not update atime");
	CHECK(st.st_mtim.tv_sec != 1100000000, "ftruncate must update mtime immediately");

	CHECK_RET(close(fd), 0, "close rw fd");

	/* 6. Failed write (EBADF on O_RDONLY) must not update atime or mtime. */
	int rfd = open(TMPFILE, O_RDONLY);
	CHECK(rfd >= 0, "open readonly fd");
	CHECK_RET(utimensat(rfd, NULL, old_ts, 0), 0, "reset times before EBADF write");
	CHECK_ERR(write(rfd, "z", 1), EBADF, "write to O_RDONLY fd");
	CHECK_RET(close(rfd), 0, "close readonly fd");
	CHECK_RET(stat(TMPFILE, &st), 0, "stat after failed write + close");
	CHECK(st.st_atim.tv_sec == 1000000000, "failed write must not update atime");
	CHECK(st.st_mtim.tv_sec == 1100000000, "failed write must not update mtime");

	unlink(TMPFILE);

	/* 7. open(O_TRUNC) and openat2(O_TRUNC) update mtime on both tmpfs and ext4. */
	check_open_trunc_mtime(TMPFILE);
	if (mkdir(EXT4DIR, 01777) != 0 && errno != EEXIST) {
		perror("mkdir " EXT4DIR);
		exit(1);
	}
	check_open_trunc_mtime(EXT4FILE);
	TEST_DONE();
}

static void check_relatime_future_skip(const char *path)
{
	unlink(path);
	create_tmpfile(path);

	time_t now = time(NULL);
	struct timespec ts[2];
	ts[0].tv_sec  = now + 120; /* atime newer than mtime, ctime, and now */
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = now - 100;
	ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, path, ts, 0), 0, "set fresh future atime");

	int fd = open(path, O_RDONLY);
	CHECK(fd >= 0, "open for relatime skip check");
	char ch = 0;
	CHECK(read(fd, &ch, 1) == 1, "read with fresh atime");
	struct stat st;
	CHECK_RET(fstat(fd, &st), 0, "fstat after fresh-atime read");
	CHECK(st.st_atim.tv_sec == now + 120,
	      "relatime updated atime when atime > mtime/ctime and within 24h");
	CHECK_RET(close(fd), 0, "close relatime skip fd");
	unlink(path);
}

void test_relatime_semantics(void)
{
	TEST_START("relatime_semantics");
	check_relatime_future_skip(TMPFILE);
	if (mkdir(EXT4DIR, 01777) != 0 && errno != EEXIST) {
		perror("mkdir " EXT4DIR);
		exit(1);
	}
	check_relatime_future_skip(EXT4FILE);

	/* On ext4: read updates atime when ctime >= atime without advancing ctime,
	 * then a second read skips because atime > mtime, atime > ctime, and < 24h. */
	unlink(EXT4FILE);
	create_tmpfile(EXT4FILE);

	time_t now = time(NULL);
	struct timespec ts[2];
	ts[0].tv_sec  = now - 10;
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = now - 100;
	ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, EXT4FILE, ts, 0), 0, "set atime older than ctime");

	struct stat st_set;
	CHECK_RET(stat(EXT4FILE, &st_set), 0, "stat after utimensat");

	sleep(1);
	int fd = open(EXT4FILE, O_RDWR);
	CHECK(fd >= 0, "open ext4 relatime sequence");
	char ch = 0;
	CHECK(read(fd, &ch, 1) == 1, "first read when ctime >= atime");
	struct stat st_r1;
	CHECK_RET(fstat(fd, &st_r1), 0, "fstat after first read");
	CHECK(st_r1.st_atim.tv_sec > ts[0].tv_sec,
	      "relatime must update atime when ctime >= atime");
	CHECK(st_r1.st_ctim.tv_sec == st_set.st_ctim.tv_sec &&
	      st_r1.st_ctim.tv_nsec == st_set.st_ctim.tv_nsec,
	      "read must not update ctime");

	sleep(1);
	CHECK(pread(fd, &ch, 1, 0) == 1, "second read with fresh atime");
	struct stat st_r2;
	CHECK_RET(fstat(fd, &st_r2), 0, "fstat after second read");
	CHECK(st_r2.st_atim.tv_sec == st_r1.st_atim.tv_sec &&
	      st_r2.st_atim.tv_nsec == st_r1.st_atim.tv_nsec,
	      "relatime updated atime again within 24h despite atime > mtime/ctime");

	/* Writing updates mtime/ctime >= atime, so the next read updates atime again. */
	CHECK(pwrite(fd, "y", 1, 0) == 1, "write to make mtime >= atime");
	sleep(1);
	CHECK(pread(fd, &ch, 1, 0) == 1, "read after write");
	struct stat st_r3;
	CHECK_RET(fstat(fd, &st_r3), 0, "fstat after post-write read");
	CHECK(st_r3.st_atim.tv_sec > st_r2.st_atim.tv_sec,
	      "relatime did not update atime after mtime/ctime advanced");

	/* O_DIRECT read on ext4 must honor mount relatime policy as well. */
	void *direct_buf = NULL;
	CHECK(posix_memalign(&direct_buf, 4096, 4096) == 0, "alloc O_DIRECT buffer");
	int dfd = open(EXT4FILE, O_RDONLY | O_DIRECT);
	CHECK(dfd >= 0, "open O_DIRECT on ext4");
	struct timespec dts[2];
	dts[0].tv_sec  = (time_t)st_r3.st_ctim.tv_sec + 120;
	dts[0].tv_nsec = 0;
	dts[1].tv_sec  = (time_t)st_r3.st_mtim.tv_sec;
	dts[1].tv_nsec = 0;
	CHECK_RET(futimens(dfd, dts), 0, "set fresh atime for O_DIRECT");
	CHECK(pread(dfd, direct_buf, 4096, 0) >= 0, "O_DIRECT read with fresh atime");
	struct stat st_d1;
	CHECK_RET(fstat(dfd, &st_d1), 0, "fstat after O_DIRECT fresh read");
	CHECK(st_d1.st_atim.tv_sec == dts[0].tv_sec,
	      "O_DIRECT read bypassed relatime with fresh atime");

	dts[0].tv_sec  = 5000;
	dts[0].tv_nsec = 0;
	dts[1].tv_sec  = UTIME_OMIT;
	dts[1].tv_nsec = UTIME_OMIT;
	CHECK_RET(futimens(dfd, dts), 0, "set stale atime for O_DIRECT");
	struct stat st_d_before;
	CHECK_RET(fstat(dfd, &st_d_before), 0, "fstat before O_DIRECT stale read");
	CHECK(pread(dfd, direct_buf, 4096, 0) >= 0, "O_DIRECT read with stale atime");
	struct stat st_d2;
	CHECK_RET(fstat(dfd, &st_d2), 0, "fstat after O_DIRECT stale read");
	CHECK(st_d2.st_atim.tv_sec > 5000,
	      "O_DIRECT read failed to update stale atime");
	CHECK(st_d2.st_ctim.tv_sec == st_d_before.st_ctim.tv_sec &&
	      st_d2.st_ctim.tv_nsec == st_d_before.st_ctim.tv_nsec,
	      "O_DIRECT atime update must not alter ctime");
	CHECK_RET(close(dfd), 0, "close O_DIRECT fd");
	free(direct_buf);

	CHECK_RET(close(fd), 0, "close ext4 relatime sequence");
	unlink(EXT4FILE);
	TEST_DONE();
}

static int is_ext4_path(const char *path)
{
	struct statfs fs;
	return statfs(path, &fs) == 0 && (uint64_t)fs.f_type == EXT4_SUPER_MAGIC;
}

static void check_write_clears_setid(const char *path, int use_pwrite)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create setid test file");
	CHECK(write(fd, "seed", 4) == 4, "seed setid test file");
	CHECK_RET(fchmod(fd, 06757), 0, "chmod 06757");
	CHECK_RET(close(fd), 0, "close seeded setid test file");

	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged writer");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
		int wfd = open(path, O_RDWR);
		if (wfd < 0)
			_exit(11);
		ssize_t n = use_pwrite ? pwrite(wfd, "X", 1, 1) : write(wfd, "X", 1);
		close(wfd);
		_exit(n == 1 ? 0 : 12);
	}
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid setid writer");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged cached write succeeded");

	struct stat st;
	CHECK_RET(stat(path, &st), 0, "stat after setid write");
	CHECK((st.st_mode & (S_ISUID | S_ISGID)) == 0,
	      "cached write did not clear S_ISUID/S_ISGID");

	/* S_ISGID without group-execute (02644, 02744) must remain intact. */
	fd = open(path, O_RDWR);
	CHECK(fd >= 0, "reopen setid test file");
	CHECK_RET(fchmod(fd, 02644), 0, "chmod 02644");
	CHECK(write(fd, "Y", 1) == 1, "write non-exec sgid file");
	CHECK_RET(fstat(fd, &st), 0, "fstat 02644 after write");
	CHECK((st.st_mode & S_ISGID) != 0,
	      "write cleared S_ISGID without S_IXGRP (02644)");
	CHECK_RET(fchmod(fd, 02744), 0, "chmod 02744");
	CHECK(write(fd, "Z", 1) == 1, "write user-exec-only sgid file");
	CHECK_RET(fstat(fd, &st), 0, "fstat 02744 after write");
	CHECK((st.st_mode & S_ISGID) != 0,
	      "write cleared S_ISGID without S_IXGRP (02744)");
	CHECK_RET(close(fd), 0, "close setid test file");
	unlink(path);
}

void test_setid_clearing_on_write(void)
{
	TEST_START("setid_clearing_on_write");
	check_write_clears_setid(TMPFILE, 0);
	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for setid test");
	check_write_clears_setid(EXT4FILE, 0);
	check_write_clears_setid(EXT4FILE, 1);
	TEST_DONE();
}

static void check_mmap_shared_timestamps(const char *path, int check_ctime)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create mmap shared test file");
	CHECK_RET(ftruncate(fd, 12288), 0, "ftruncate mmap test file");

	struct timespec ts[2];
	time_t old_sec = time(NULL) - 60;
	ts[0].tv_sec  = old_sec;
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = old_sec;
	ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, ts), 0, "set old mtime before mmap");

	struct stat st0;
	CHECK_RET(fstat(fd, &st0), 0, "fstat before mmap");

	char *map = mmap(NULL, 12288, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(map != MAP_FAILED, "mmap MAP_SHARED");

	/* Read fault alone must not advance mtime. */
	volatile char dummy = *(volatile char *)map;
	(void)dummy;
	struct stat st_after_read;
	CHECK_RET(fstat(fd, &st_after_read), 0, "fstat after mmap read");
	CHECK(st_after_read.st_mtim.tv_sec == st0.st_mtim.tv_sec &&
	      st_after_read.st_mtim.tv_nsec == st0.st_mtim.tv_nsec,
	      "mmap read must not advance mtime");

	sleep(1);
	*(volatile char *)map = 'M';
	struct stat st_after_write;
	CHECK_RET(fstat(fd, &st_after_write), 0, "fstat immediately after mmap write");
	CHECK(st_after_write.st_mtim.tv_sec > st0.st_mtim.tv_sec,
	      "MAP_SHARED write did not update mtime before msync");
	if (check_ctime) {
		CHECK(st_after_write.st_ctim.tv_sec > st0.st_ctim.tv_sec,
		      "MAP_SHARED write did not update ext4 ctime");
	}

	/* Explicit futimens while page 0 is still dirty survives msync and close. */
	ts[0].tv_sec  = 1111111;
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = 2222222;
	ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, ts), 0, "futimens while MAP_SHARED page is dirty");
	sleep(1);
	CHECK_RET(msync((void *)map, 4096, MS_SYNC), 0, "msync after futimens");
	struct stat st_after_msync;
	CHECK_RET(fstat(fd, &st_after_msync), 0, "fstat after msync following futimens");
	CHECK(st_after_msync.st_mtim.tv_sec == 2222222,
	      "msync overwrote explicit futimens mtime after MAP_SHARED write");

	/* Writing again after futimens/msync must re-trigger mtime update. */
	*(volatile char *)map = 'N';
	struct stat st_rewrite;
	CHECK_RET(fstat(fd, &st_rewrite), 0, "fstat after rewrite post-futimens");
	CHECK(st_rewrite.st_mtim.tv_sec > 2222222,
	      "MAP_SHARED store after futimens did not update mtime");

	/* MADV_POPULATE_WRITE on unmapped page 1 (NotMapped -> RW) updates mtime
	 * immediately and marks the page dirty so subsequent stores persist. */
	CHECK_RET(futimens(fd, ts), 0, "reset explicit mtime before MADV_POPULATE_WRITE");
	CHECK_RET(madvise((void *)(map + 4096), 4096, MADV_POPULATE_WRITE), 0,
		  "madvise MADV_POPULATE_WRITE on unmapped MAP_SHARED page");
	struct stat st_pop;
	CHECK_RET(fstat(fd, &st_pop), 0, "fstat after MADV_POPULATE_WRITE (NotMapped)");
	CHECK(st_pop.st_mtim.tv_sec > 2222222,
	      "MADV_POPULATE_WRITE (NotMapped) did not update mtime");
	*(volatile char *)(map + 4096) = 'P';

	/* MADV_POPULATE_WRITE on already read-faulted page 2 (RO -> RW) updates
	 * mtime immediately and marks the page dirty so subsequent stores persist. */
	volatile char dummy2 = *(volatile char *)(map + 8192);
	(void)dummy2;
	CHECK_RET(futimens(fd, ts), 0, "reset explicit mtime before RO->RW MADV_POPULATE_WRITE");
	CHECK_RET(madvise((void *)(map + 8192), 4096, MADV_POPULATE_WRITE), 0,
		  "madvise MADV_POPULATE_WRITE on read-faulted MAP_SHARED page");
	struct stat st_pop_ro;
	CHECK_RET(fstat(fd, &st_pop_ro), 0, "fstat after MADV_POPULATE_WRITE (RO->RW)");
	CHECK(st_pop_ro.st_mtim.tv_sec > 2222222,
	      "MADV_POPULATE_WRITE (RO->RW) did not update mtime");
	*(volatile char *)(map + 8192) = 'Q';

	CHECK_RET(fsync(fd), 0, "fsync after MADV_POPULATE_WRITE stores");
	CHECK_RET(munmap((void *)map, 12288), 0, "munmap shared mapping");
	CHECK_RET(close(fd), 0, "close mmap file");

	int rfd = open(path, O_RDONLY);
	CHECK(rfd >= 0, "reopen after MADV_POPULATE_WRITE");
	char verify_p = 0;
	char verify_q = 0;
	CHECK(pread(rfd, &verify_p, 1, 4096) == 1 && verify_p == 'P',
	      "MADV_POPULATE_WRITE (NotMapped) store did not persist after fsync");
	CHECK(pread(rfd, &verify_q, 1, 8192) == 1 && verify_q == 'Q',
	      "MADV_POPULATE_WRITE (RO->RW) store did not persist after fsync");
	CHECK_RET(close(rfd), 0, "close verify fd after MADV_POPULATE_WRITE");

	unlink(path);
}

static void check_mmap_mprotect_shared_write(const char *path, int check_ctime)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create mprotect shared test file");
	CHECK_RET(ftruncate(fd, 4096), 0, "ftruncate mprotect shared test file");
	CHECK(pwrite(fd, "A", 1, 0) == 1, "seed mprotect shared test file");
	CHECK_RET(fsync(fd), 0, "fsync seeded mprotect shared file");

	struct timespec ts[2];
	time_t old_sec = time(NULL) - 60;
	ts[0].tv_sec  = old_sec;
	ts[0].tv_nsec = 0;
	ts[1].tv_sec  = old_sec;
	ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, ts), 0, "set baseline times before PROT_READ mmap");

	struct stat st0;
	CHECK_RET(fstat(fd, &st0), 0, "fstat before PROT_READ mmap");

	char *map = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
	CHECK(map != MAP_FAILED, "mmap PROT_READ MAP_SHARED");

	/* Fault the clean page in with a read-only PTE. */
	volatile char initial = *(volatile char *)map;
	CHECK(initial == 'A', "unexpected initial byte in PROT_READ MAP_SHARED");

	struct stat st_after_read;
	CHECK_RET(fstat(fd, &st_after_read), 0, "fstat after PROT_READ fault");
	CHECK(st_after_read.st_mtim.tv_sec == st0.st_mtim.tv_sec &&
	      st_after_read.st_mtim.tv_nsec == st0.st_mtim.tv_nsec,
	      "PROT_READ fault must not advance mtime");

	/* Upgrading VMA permissions via mprotect must keep hardware PTEs
	 * write-protected until the first store dirties the page. */
	CHECK_RET(mprotect((void *)map, 4096, PROT_READ | PROT_WRITE), 0,
		  "mprotect MAP_SHARED PROT_READ->PROT_READ|PROT_WRITE");

	struct stat st_before_write;
	CHECK_RET(fstat(fd, &st_before_write), 0, "fstat after mprotect before write");
	sleep(1);

	*(volatile char *)map = 'Z';

	struct stat st_after_write;
	CHECK_RET(fstat(fd, &st_after_write), 0, "fstat immediately after mprotect+write");
	CHECK(st_after_write.st_mtim.tv_sec > st_before_write.st_mtim.tv_sec,
	      "mprotect(+W) MAP_SHARED write did not update mtime immediately");
	if (check_ctime) {
		CHECK(st_after_write.st_ctim.tv_sec > st_before_write.st_ctim.tv_sec,
		      "mprotect(+W) MAP_SHARED write did not update ext4 ctime");
	}

	CHECK_RET(fsync(fd), 0, "fsync after mprotect+write");
	CHECK_RET(munmap((void *)map, 4096), 0, "munmap after mprotect+write");
	CHECK_RET(close(fd), 0, "close after mprotect+write");

	int rfd = open(path, O_RDONLY);
	CHECK(rfd >= 0, "reopen after mprotect+write");
	char persisted = 0;
	CHECK(read(rfd, &persisted, 1) == 1 && persisted == 'Z',
	      "mprotect(+W) MAP_SHARED write was lost after fsync");
	CHECK_RET(close(rfd), 0, "close verify fd after mprotect+write");

	unlink(path);
}

void test_mmap_shared_timestamps(void)
{
	TEST_START("mmap_shared_timestamps");
	check_mmap_shared_timestamps(TMPFILE, 0);
	check_mmap_mprotect_shared_write(TMPFILE, 0);
	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for mmap test");
	check_mmap_shared_timestamps(EXT4FILE, 1);
	check_mmap_mprotect_shared_write(EXT4FILE, 1);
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

void test_utime_utimes_perms_and_validation(void)
{
	TEST_START("utime_utimes_perms_and_validation");
#if defined(SYS_utimes) || defined(SYS_utime)
	unlink(TMPFILE);
	create_tmpfile(TMPFILE);
	CHECK_RET(chmod(TMPFILE, 0644), 0, "chmod 0644 for utime/utimes test");

#ifdef SYS_utimes
	{
		struct timeval bad_sec[2] = { { -1, 0 }, { 1000, 0 } };
		CHECK_ERR(syscall(SYS_utimes, TMPFILE, bad_sec), EINVAL,
			  "utimes negative tv_sec");
		struct timeval bad_usec_hi[2] = { { 1000, 1000000 }, { 1000, 0 } };
		CHECK_ERR(syscall(SYS_utimes, TMPFILE, bad_usec_hi), EINVAL,
			  "utimes tv_usec >= 1000000");
		struct timeval bad_usec_lo[2] = { { 1000, -1 }, { 1000, 0 } };
		CHECK_ERR(syscall(SYS_utimes, TMPFILE, bad_usec_lo), EINVAL,
			  "utimes negative tv_usec");
	}
#endif

#ifdef SYS_utime
	{
		struct utimbuf bad_actime = { -1, 1000 };
		CHECK_ERR(syscall(SYS_utime, TMPFILE, &bad_actime), EINVAL,
			  "utime negative actime");
		struct utimbuf bad_modtime = { 1000, -1 };
		CHECK_ERR(syscall(SYS_utime, TMPFILE, &bad_modtime), EINVAL,
			  "utime negative modtime");
	}
#endif

	/* Non-owner without write permission: explicit times -> EPERM, NULL -> EACCES. */
	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged utime/utimes 0644 check");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
#ifdef SYS_utimes
		struct timeval tv[2] = { { 1000, 0 }, { 2000, 0 } };
		if (syscall(SYS_utimes, TMPFILE, tv) != -1 || errno != EPERM)
			_exit(11);
		if (syscall(SYS_utimes, TMPFILE, NULL) != -1 || errno != EACCES)
			_exit(12);
#endif
#ifdef SYS_utime
		struct utimbuf ub = { 1000, 2000 };
		if (syscall(SYS_utime, TMPFILE, &ub) != -1 || errno != EPERM)
			_exit(13);
		if (syscall(SYS_utime, TMPFILE, NULL) != -1 || errno != EACCES)
			_exit(14);
#endif
		_exit(0);
	}
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged utime/utimes 0644");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged utime/utimes on 0644 returned expected EPERM/EACCES");

	/* Non-owner with write permission: explicit times -> EPERM, NULL -> succeeds. */
	CHECK_RET(chmod(TMPFILE, 0666), 0, "chmod 0666 for utime/utimes test");
	struct timespec old_ts[2];
	time_t old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, TMPFILE, old_ts, 0), 0,
		  "set old baseline timestamps before writable NULL utime/utimes");

	pid = fork();
	CHECK(pid >= 0, "fork unprivileged utime/utimes 0666 check");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(20);
#ifdef SYS_utimes
		struct timeval tv[2] = { { 1000, 0 }, { 2000, 0 } };
		if (syscall(SYS_utimes, TMPFILE, tv) != -1 || errno != EPERM)
			_exit(21);
		if (syscall(SYS_utimes, TMPFILE, NULL) != 0)
			_exit(22);
#endif
#ifdef SYS_utime
		struct utimbuf ub = { 1000, 2000 };
		if (syscall(SYS_utime, TMPFILE, &ub) != -1 || errno != EPERM)
			_exit(23);
		if (syscall(SYS_utime, TMPFILE, NULL) != 0)
			_exit(24);
#endif
		_exit(0);
	}
	status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged utime/utimes 0666");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged utime/utimes on 0666 allowed NULL and rejected explicit times");

	struct stat st;
	CHECK_RET(stat(TMPFILE, &st), 0, "stat after writable NULL utime/utimes");
	CHECK(st.st_atim.tv_sec > old_sec && st.st_mtim.tv_sec > old_sec,
	      "writable NULL utime/utimes did not advance atime/mtime");

	unlink(TMPFILE);
#endif
	TEST_DONE();
}

#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
static void check_aio_pwrite_clears_setid_and_updates_times(const char *path, int check_ctime)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create aio setid test file");
	CHECK(write(fd, "seed", 4) == 4, "seed aio setid test file");
	CHECK_RET(fchmod(fd, 04757), 0, "chmod 04757 for aio pwrite");

	struct timespec old_ts[2];
	time_t old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, old_ts), 0, "set old baseline times before aio pwrite");

	struct stat st_before;
	CHECK_RET(fstat(fd, &st_before), 0, "fstat before aio pwrite");
	CHECK_RET(close(fd), 0, "close seeded aio setid test file");

	sleep(1);

	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged aio writer");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
		int wfd = open(path, O_RDWR);
		if (wfd < 0)
			_exit(11);

		unsigned long ctx = 0;
		if (syscall(SYS_io_setup, 4U, &ctx) != 0)
			_exit(errno == ENOSYS ? 77 : 12);

		char payload[4] = { 'A', 'I', 'O', '!' };
		struct aio_iocb_abi cb;
		memset(&cb, 0, sizeof(cb));
		cb.aio_fildes = (uint32_t)wfd;
		cb.aio_lio_opcode = AIO_IOCB_CMD_PWRITE;
		cb.aio_buf = (uint64_t)(uintptr_t)payload;
		cb.aio_nbytes = sizeof(payload);
		cb.aio_offset = 0;

		struct aio_iocb_abi *cbs[1] = { &cb };
		if (syscall(SYS_io_submit, ctx, 1L, cbs) != 1) {
			syscall(SYS_io_destroy, ctx);
			close(wfd);
			_exit(13);
		}

		struct aio_io_event_abi ev;
		memset(&ev, 0, sizeof(ev));
		if (syscall(SYS_io_getevents, ctx, 1L, 1L, &ev, NULL) != 1 || ev.res != 4) {
			syscall(SYS_io_destroy, ctx);
			close(wfd);
			_exit(14);
		}

		if (syscall(SYS_io_destroy, ctx) != 0) {
			close(wfd);
			_exit(15);
		}
		close(wfd);
		_exit(0);
	}

	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged aio writer");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged aio pwrite succeeded");

	struct stat st_after;
	CHECK_RET(stat(path, &st_after), 0, "stat after aio pwrite");
	CHECK((st_after.st_mode & S_ISUID) == 0,
	      "aio pwrite did not clear S_ISUID");
	CHECK(st_after.st_mtim.tv_sec > st_before.st_mtim.tv_sec,
	      "aio pwrite did not update mtime");
	if (check_ctime) {
		CHECK(st_after.st_ctim.tv_sec > st_before.st_ctim.tv_sec,
		      "aio pwrite did not update ctime");
	}

	int rfd = open(path, O_RDONLY);
	CHECK(rfd >= 0, "reopen after aio pwrite");
	char verify[4] = { 0 };
	CHECK(pread(rfd, verify, 4, 0) == 4 && memcmp(verify, "AIO!", 4) == 0,
	      "aio pwrite data mismatch");
	CHECK_RET(close(rfd), 0, "close verify fd after aio pwrite");

	unlink(path);
}
#endif

void test_aio_pwrite_setid_and_times(void)
{
	TEST_START("aio_pwrite_setid_and_times");
#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
	check_aio_pwrite_clears_setid_and_updates_times(TMPFILE, 0);
	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for aio pwrite test");
	check_aio_pwrite_clears_setid_and_updates_times(EXT4FILE, 1);
#endif
	TEST_DONE();
}

#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
static int run_aio_pwrite_once(int fd, const char *payload, size_t len, int64_t offset)
{
	unsigned long ctx = 0;
	if (syscall(SYS_io_setup, 4U, &ctx) != 0)
		return errno == ENOSYS ? 77 : 12;

	struct aio_iocb_abi cb;
	memset(&cb, 0, sizeof(cb));
	cb.aio_fildes = (uint32_t)fd;
	cb.aio_lio_opcode = AIO_IOCB_CMD_PWRITE;
	cb.aio_buf = (uint64_t)(uintptr_t)payload;
	cb.aio_nbytes = len;
	cb.aio_offset = offset;

	struct aio_iocb_abi *cbs[1] = { &cb };
	if (syscall(SYS_io_submit, ctx, 1L, cbs) != 1) {
		syscall(SYS_io_destroy, ctx);
		return 13;
	}

	struct aio_io_event_abi ev;
	memset(&ev, 0, sizeof(ev));
	if (syscall(SYS_io_getevents, ctx, 1L, 1L, &ev, NULL) != 1 || ev.res != (int64_t)len) {
		syscall(SYS_io_destroy, ctx);
		return 14;
	}

	if (syscall(SYS_io_destroy, ctx) != 0)
		return 15;
	return 0;
}
#endif

static void run_unprivileged_mutation_and_check_cleared(const char *path, int kind)
{
	CHECK_RET(chmod(path, 04757), 0, "re-arm 04757 before unprivileged mutation");

	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged cap_fsetid child");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
		int wfd = open(path, O_RDWR);
		if (wfd < 0)
			_exit(11);
		int rc = 0;
		if (kind == 0) {
			if (pwrite(wfd, "U", 1, 0) != 1)
				rc = 21;
		} else if (kind == 1) {
			if (ftruncate(wfd, 8192) != 0)
				rc = 22;
		} else if (kind == 2) {
			if (fallocate(wfd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096) != 0)
				rc = 23;
		} else if (kind == 3) {
#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
			rc = run_aio_pwrite_once(wfd, "UNPR", 4, 0);
#endif
		}
		close(wfd);
		_exit(rc);
	}

	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged cap_fsetid child");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged mutation succeeded");

	struct stat st;
	CHECK_RET(stat(path, &st), 0, "stat after unprivileged mutation");
	CHECK((st.st_mode & S_ISUID) == 0,
	      "unprivileged mutation did not clear S_ISUID");
}

static void check_cap_fsetid_exemption(const char *path, int check_ctime)
{
	unlink(path);
	int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create cap_fsetid test file");
	char seed[8192];
	memset(seed, 'S', sizeof(seed));
	CHECK(write(fd, seed, sizeof(seed)) == (ssize_t)sizeof(seed),
	      "seed cap_fsetid test file");
	CHECK_RET(fchmod(fd, 04757), 0, "chmod 04757 for cap_fsetid test");

	struct timespec old_ts[2];
	time_t old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, old_ts), 0, "set baseline times for cap_fsetid test");

	struct stat st_before;
	CHECK_RET(fstat(fd, &st_before), 0, "fstat before root cap_fsetid mutations");
	sleep(1);

	/* Root (CAP_FSETID) retains S_ISUID on pwrite, ftruncate, PUNCH_HOLE, and AIO PWRITE. */
	struct stat st;
	CHECK(pwrite(fd, "R", 1, 0) == 1, "root pwrite");
	CHECK_RET(fstat(fd, &st), 0, "fstat after root pwrite");
	CHECK((st.st_mode & S_ISUID) != 0, "root pwrite cleared S_ISUID despite CAP_FSETID");
	CHECK(st.st_mtim.tv_sec > st_before.st_mtim.tv_sec, "root pwrite did not update mtime");
	if (check_ctime) {
		CHECK(st.st_ctim.tv_sec > st_before.st_ctim.tv_sec,
		      "root pwrite did not update ctime");
	}

	CHECK_RET(ftruncate(fd, 6144), 0, "root ftruncate");
	CHECK_RET(fstat(fd, &st), 0, "fstat after root ftruncate");
	CHECK((st.st_mode & S_ISUID) != 0, "root ftruncate cleared S_ISUID despite CAP_FSETID");

	CHECK_RET(ftruncate(fd, 8192), 0, "root restore size before punch hole");
	CHECK_RET(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096), 0,
		  "root fallocate PUNCH_HOLE");
	CHECK_RET(fstat(fd, &st), 0, "fstat after root PUNCH_HOLE");
	CHECK((st.st_mode & S_ISUID) != 0,
	      "root fallocate PUNCH_HOLE cleared S_ISUID despite CAP_FSETID");

#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
	CHECK(run_aio_pwrite_once(fd, "ROOT", 4, 0) == 0, "root aio pwrite");
	CHECK_RET(fstat(fd, &st), 0, "fstat after root aio pwrite");
	CHECK((st.st_mode & S_ISUID) != 0,
	      "root aio pwrite cleared S_ISUID despite CAP_FSETID");
#endif
	CHECK_RET(close(fd), 0, "close root cap_fsetid fd");

	/* Unprivileged uid=1000 strips S_ISUID on the same operations. */
	run_unprivileged_mutation_and_check_cleared(path, 0);
	run_unprivileged_mutation_and_check_cleared(path, 1);
	run_unprivileged_mutation_and_check_cleared(path, 2);
#if defined(SYS_io_setup) && defined(SYS_io_submit) && defined(SYS_io_getevents) && \
	defined(SYS_io_destroy)
	run_unprivileged_mutation_and_check_cleared(path, 3);
#endif

	unlink(path);
}

void test_cap_fsetid_exemption(void)
{
	TEST_START("cap_fsetid_exemption");
	check_cap_fsetid_exemption(TMPFILE, 0);
	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for cap_fsetid test");
	check_cap_fsetid_exemption(EXT4FILE, 1);
	TEST_DONE();
}

static void run_unprivileged_fallocate_check(const char *path, int mode, off_t offset,
					     off_t len, off_t expected_size)
{
	CHECK_RET(chmod(path, 04757), 0, "re-arm 04757 before unprivileged fallocate");

	struct timespec old_ts[2];
	time_t old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, path, old_ts, 0), 0,
		  "reset baseline times before unprivileged fallocate");

	struct stat st_before;
	CHECK_RET(stat(path, &st_before), 0, "stat before unprivileged fallocate");
	sleep(1);

	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged fallocate allocate child");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
		int wfd = open(path, O_RDWR);
		if (wfd < 0)
			_exit(11);
		int rc = fallocate(wfd, mode, offset, len) == 0 ? 0 : 12;
		close(wfd);
		_exit(rc);
	}
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged fallocate child");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged fallocate allocate succeeded");

	struct stat st_after;
	CHECK_RET(stat(path, &st_after), 0, "stat after unprivileged fallocate");
	CHECK(st_after.st_size == expected_size, "unprivileged fallocate size mismatch");
	CHECK((st_after.st_mode & S_ISUID) == 0,
	      "unprivileged fallocate did not clear S_ISUID");
	CHECK(st_after.st_mtim.tv_sec > st_before.st_mtim.tv_sec,
	      "unprivileged fallocate did not advance mtime");
	CHECK(st_after.st_ctim.tv_sec > st_before.st_ctim.tv_sec,
	      "unprivileged fallocate did not advance ctime");
}

void test_fallocate_allocate_semantics(void)
{
	TEST_START("fallocate_allocate_semantics");
	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for fallocate allocate test");

	unlink(EXT4FILE);
	int fd = open(EXT4FILE, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create ext4 fallocate allocate test file");
	CHECK_RET(ftruncate(fd, 8192), 0, "ftruncate ext4 fallocate file to 8192");
	CHECK_RET(fchmod(fd, 04757), 0, "chmod 04757 for ext4 fallocate allocate test");

	struct timespec old_ts[2];
	time_t old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, old_ts), 0, "set baseline times before fallocate");

	struct stat st0;
	CHECK_RET(fstat(fd, &st0), 0, "fstat baseline before fallocate");
	sleep(1);

	/* 1. Root (CAP_FSETID) FALLOC_FL_KEEP_SIZE preserves S_ISUID and updates mtime and ctime. */
	CHECK_RET(fallocate(fd, FALLOC_FL_KEEP_SIZE, 8192, 4096), 0,
		  "root fallocate FALLOC_FL_KEEP_SIZE");
	struct stat st1;
	CHECK_RET(fstat(fd, &st1), 0, "fstat after root FALLOC_FL_KEEP_SIZE");
	CHECK(st1.st_size == 8192, "FALLOC_FL_KEEP_SIZE changed file size");
	CHECK((st1.st_mode & S_ISUID) != 0,
	      "root FALLOC_FL_KEEP_SIZE cleared S_ISUID despite CAP_FSETID");
	CHECK(st1.st_mtim.tv_sec > st0.st_mtim.tv_sec,
	      "root FALLOC_FL_KEEP_SIZE did not advance mtime");
	CHECK(st1.st_ctim.tv_sec > st0.st_ctim.tv_sec,
	      "root FALLOC_FL_KEEP_SIZE did not advance ctime");

	sleep(1);

	/* 2. Root (CAP_FSETID) non-extending mode=0 preserves S_ISUID and updates mtime and ctime. */
	CHECK_RET(fallocate(fd, 0, 0, 4096), 0, "root non-extending fallocate mode=0");
	struct stat st2;
	CHECK_RET(fstat(fd, &st2), 0, "fstat after root non-extending fallocate mode=0");
	CHECK(st2.st_size == 8192, "non-extending fallocate mode=0 changed file size");
	CHECK((st2.st_mode & S_ISUID) != 0,
	      "root non-extending fallocate mode=0 cleared S_ISUID despite CAP_FSETID");
	CHECK(st2.st_mtim.tv_sec > st1.st_mtim.tv_sec,
	      "root non-extending fallocate mode=0 did not advance mtime");
	CHECK(st2.st_ctim.tv_sec > st1.st_ctim.tv_sec,
	      "root non-extending fallocate mode=0 did not advance ctime");

	sleep(1);

	/* 3. Root (CAP_FSETID) extending mode=0 preserves S_ISUID and updates mtime and ctime. */
	CHECK_RET(fallocate(fd, 0, 8192, 8192), 0, "root extending fallocate mode=0");
	struct stat st3;
	CHECK_RET(fstat(fd, &st3), 0, "fstat after root extending fallocate mode=0");
	CHECK(st3.st_size == 16384, "extending fallocate mode=0 did not update size");
	CHECK((st3.st_mode & S_ISUID) != 0,
	      "root extending fallocate mode=0 cleared S_ISUID despite CAP_FSETID");
	CHECK(st3.st_mtim.tv_sec > st2.st_mtim.tv_sec,
	      "root extending fallocate mode=0 did not advance mtime");
	CHECK(st3.st_ctim.tv_sec > st2.st_ctim.tv_sec,
	      "root extending fallocate mode=0 did not advance ctime");
	CHECK_RET(close(fd), 0, "close ext4 fallocate allocate fd");

	/* 4. Unprivileged uid=1000 clears S_ISUID and updates mtime and ctime for all allocate modes. */
	run_unprivileged_fallocate_check(EXT4FILE, FALLOC_FL_KEEP_SIZE, 16384, 4096, 16384);
	run_unprivileged_fallocate_check(EXT4FILE, 0, 0, 4096, 16384);
	run_unprivileged_fallocate_check(EXT4FILE, 0, 16384, 4096, 20480);

	/* 5. Invalid flags and invalid ranges fail without clearing S_ISUID or updating mtime/ctime. */
	CHECK_RET(chmod(EXT4FILE, 04757), 0, "re-arm 04757 before invalid fallocate checks");
	old_sec = time(NULL) - 60;
	old_ts[0].tv_sec = old_sec;
	old_ts[0].tv_nsec = 0;
	old_ts[1].tv_sec = old_sec;
	old_ts[1].tv_nsec = 0;
	CHECK_RET(utimensat(AT_FDCWD, EXT4FILE, old_ts, 0), 0,
		  "reset baseline times before invalid fallocate checks");
	struct stat st_inv_before;
	CHECK_RET(stat(EXT4FILE, &st_inv_before), 0, "stat before invalid fallocate checks");
	sleep(1);

	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged invalid fallocate child");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);
		int wfd = open(EXT4FILE, O_RDWR);
		if (wfd < 0)
			_exit(11);
		int rc = 0;
		if (fallocate(wfd, FALLOC_FL_PUNCH_HOLE, 0, 4096) != -1 || errno != EOPNOTSUPP)
			rc = 21;
		else if (fallocate(wfd, 0x1000, 0, 4096) != -1 || errno != EOPNOTSUPP)
			rc = 22;
		else if (fallocate(wfd, 0, 0, 0) != -1 || errno != EINVAL)
			rc = 23;
		else if (fallocate(wfd, 0, 0, -4096) != -1 || errno != EINVAL)
			rc = 24;
		else if (fallocate(wfd, 0, -4096, 4096) != -1 || errno != EINVAL)
			rc = 25;
		close(wfd);
		_exit(rc);
	}
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid invalid fallocate child");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "invalid fallocate calls returned expected errors");

	struct stat st_inv_after;
	CHECK_RET(stat(EXT4FILE, &st_inv_after), 0, "stat after invalid fallocate checks");
	CHECK((st_inv_after.st_mode & S_ISUID) != 0,
	      "invalid fallocate cleared S_ISUID");
	CHECK(st_inv_after.st_mtim.tv_sec == st_inv_before.st_mtim.tv_sec &&
	      st_inv_after.st_mtim.tv_nsec == st_inv_before.st_mtim.tv_nsec,
	      "invalid fallocate modified mtime");
	CHECK(st_inv_after.st_ctim.tv_sec == st_inv_before.st_ctim.tv_sec &&
	      st_inv_after.st_ctim.tv_nsec == st_inv_before.st_ctim.tv_nsec,
	      "invalid fallocate modified ctime");

	unlink(EXT4FILE);
	TEST_DONE();
}

static int timespec_eq(struct timespec a, struct timespec b)
{
	return a.tv_sec == b.tv_sec && a.tv_nsec == b.tv_nsec;
}

static void run_denied_utime_syscalls(const char *path, const char *label)
{
	pid_t pid = fork();
	CHECK(pid >= 0, "fork unprivileged dirty mmap utimensat check");
	if (pid == 0) {
		if (setgid(1000) != 0 || setuid(1000) != 0)
			_exit(10);

		struct timespec exp_ts[2] = {
			{ .tv_sec = 1000, .tv_nsec = 0 },
			{ .tv_sec = 2000, .tv_nsec = 0 },
		};
		if (utimensat(AT_FDCWD, path, exp_ts, 0) != -1 || errno != EPERM)
			_exit(11);
		if (utimensat(AT_FDCWD, path, NULL, 0) != -1 || errno != EACCES)
			_exit(12);

		struct timespec now_ts[2] = {
			{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
			{ .tv_sec = 0, .tv_nsec = UTIME_NOW },
		};
		if (utimensat(AT_FDCWD, path, now_ts, 0) != -1 || errno != EACCES)
			_exit(13);

#ifdef SYS_utimes
		struct timeval tv[2] = { { 1000, 0 }, { 2000, 0 } };
		if (syscall(SYS_utimes, path, tv) != -1 || errno != EPERM)
			_exit(14);
		if (syscall(SYS_utimes, path, NULL) != -1 || errno != EACCES)
			_exit(15);
#endif
#ifdef SYS_utime
		struct utimbuf ub = { 1000, 2000 };
		if (syscall(SYS_utime, path, &ub) != -1 || errno != EPERM)
			_exit(16);
		if (syscall(SYS_utime, path, NULL) != -1 || errno != EACCES)
			_exit(17);
#endif
		_exit(0);
	}
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid, "waitpid unprivileged dirty mmap utimensat");
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, label);
}

static void check_tmpfs_unprivileged_utimensat_dirty_mmap_no_writeback(void)
{
	unlink(TMPMMAPFILE);
	int fd = open(TMPMMAPFILE, O_CREAT | O_RDWR | O_TRUNC, 0644);
	CHECK(fd >= 0, "create tmpfs dirty mmap perms test file");
	CHECK_RET(fchmod(fd, 0644), 0, "fchmod 0644 tmpfs dirty mmap test file");
	CHECK_RET(ftruncate(fd, 4096), 0, "ftruncate tmpfs dirty mmap test file");

	struct timespec base_ts[2];
	time_t base_sec = time(NULL) - 60;
	base_ts[0].tv_sec = base_sec;
	base_ts[0].tv_nsec = 0;
	base_ts[1].tv_sec = base_sec;
	base_ts[1].tv_nsec = 0;
	CHECK_RET(futimens(fd, base_ts), 0,
		  "set baseline futimens before tmpfs dirty mmap");

	char *map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(map != MAP_FAILED, "mmap MAP_SHARED for tmpfs dirty mmap perms test");

	/* Dirty page 0 and leave it mapped writable without msync/fsync. */
	*(volatile char *)map = 'D';
	struct stat st_before;
	CHECK_RET(fstat(fd, &st_before), 0,
		  "fstat after initial tmpfs dirty mmap store");
	CHECK(st_before.st_mtim.tv_sec > base_sec,
	      "initial tmpfs dirty mmap store did not advance mtime");

	run_denied_utime_syscalls(
		TMPMMAPFILE,
		"unprivileged utimensat/utimes/utime on tmpfs dirty mmap file returned expected EPERM/EACCES");

	struct stat st_after_denied;
	CHECK_RET(fstat(fd, &st_after_denied), 0,
		  "fstat after denied tmpfs utimensat calls");
	CHECK(timespec_eq(st_after_denied.st_atim, st_before.st_atim),
	      "denied tmpfs utimensat modified atime");
	CHECK(timespec_eq(st_after_denied.st_mtim, st_before.st_mtim),
	      "denied tmpfs utimensat modified mtime");
	CHECK(timespec_eq(st_after_denied.st_ctim, st_before.st_ctim),
	      "denied tmpfs utimensat modified ctime");

	/* Without background ext4-commit on /tmp, this store deterministically
	 * proves denied utimensat did not write-protect the dirty MAP_SHARED PTE. */
	sleep(1);
	*(volatile char *)map = 'E';
	struct stat st_after_store;
	CHECK_RET(fstat(fd, &st_after_store), 0,
		  "fstat after second tmpfs dirty mmap store");
	CHECK(timespec_eq(st_after_store.st_mtim, st_before.st_mtim),
	      "denied tmpfs utimensat write-protected MAP_SHARED PTE (mtime advanced)");
	CHECK(timespec_eq(st_after_store.st_ctim, st_before.st_ctim),
	      "denied tmpfs utimensat write-protected MAP_SHARED PTE (ctime advanced)");

	/* Allowed root futimens must write-protect the dirty page so explicit
	 * mtime sticks across msync and a subsequent store re-faults and advances
	 * timestamps. */
	struct timespec explicit_ts[2] = {
		{ .tv_sec = 1111111, .tv_nsec = 0 },
		{ .tv_sec = 2222222, .tv_nsec = 0 },
	};
	CHECK_RET(futimens(fd, explicit_ts), 0,
		  "root futimens on tmpfs dirty mmap file");
	sleep(1);
	CHECK_RET(msync((void *)map, 4096, MS_SYNC), 0,
		  "msync after root futimens on tmpfs");

	struct stat st_after_msync;
	CHECK_RET(fstat(fd, &st_after_msync), 0,
		  "fstat after msync following root futimens on tmpfs");
	CHECK(st_after_msync.st_mtim.tv_sec == 2222222 &&
	      st_after_msync.st_mtim.tv_nsec == 0,
	      "tmpfs msync overwrote explicit root futimens mtime");

	*(volatile char *)map = 'G';
	struct stat st_after_rewrite;
	CHECK_RET(fstat(fd, &st_after_rewrite), 0,
		  "fstat after tmpfs rewrite post-futimens");
	/* ramfs does not update file ctime on MetadataUpdate (see
	 * check_mmap_shared_timestamps(TMPFILE, 0)); mtime advance proves the
	 * allowed futimens write-protected the PTE and the store re-faulted. */
	CHECK(st_after_rewrite.st_mtim.tv_sec > 2222222,
	      "tmpfs MAP_SHARED store after allowed futimens did not advance mtime");

	CHECK_RET(munmap((void *)map, 4096), 0, "munmap tmpfs dirty mmap perms file");
	CHECK_RET(close(fd), 0, "close tmpfs dirty mmap perms file");

	int rfd = open(TMPMMAPFILE, O_RDONLY);
	CHECK(rfd >= 0, "reopen tmpfs dirty mmap perms file");
	char verify_byte = 0;
	CHECK(pread(rfd, &verify_byte, 1, 0) == 1 && verify_byte == 'G',
	      "tmpfs dirty mmap store 'G' did not persist");
	CHECK_RET(close(rfd), 0, "close verify fd for tmpfs dirty mmap perms file");

	unlink(TMPMMAPFILE);
}

void test_unprivileged_utimensat_dirty_mmap_no_writeback(void)
{
	TEST_START("unprivileged_utimensat_dirty_mmap_no_writeback");

	/* Deterministic tmpfs check without 5s background ext4-commit noise. */
	check_tmpfs_unprivileged_utimensat_dirty_mmap_no_writeback();

	CHECK(access(EXT4DIR, W_OK | X_OK) == 0 && is_ext4_path(EXT4DIR),
	      "ext4 test dir not available for unprivileged dirty mmap test");

	int clean_window = 0;
	for (int attempt = 0; attempt < 3; attempt++) {
		unlink(EXT4CANARY);
		unlink(EXT4FILE);

		/* Create the canary before EXT4FILE so inode(EXT4CANARY) < inode(EXT4FILE)
		 * and inode-ordered background flush visits the canary first. */
		int canary_fd = open(EXT4CANARY, O_CREAT | O_RDWR | O_TRUNC, 0644);
		CHECK(canary_fd >= 0, "create dirty mmap canary file");
		CHECK_RET(fchmod(canary_fd, 0644), 0,
			  "fchmod 0644 dirty mmap canary file");
		CHECK_RET(ftruncate(canary_fd, 4096), 0,
			  "ftruncate dirty mmap canary file");

		int fd = open(EXT4FILE, O_CREAT | O_RDWR | O_TRUNC, 0644);
		CHECK(fd >= 0, "create dirty mmap perms test file");
		CHECK_RET(fchmod(fd, 0644), 0, "fchmod 0644 dirty mmap test file");
		CHECK_RET(ftruncate(fd, 4096), 0, "ftruncate dirty mmap test file");

		struct timespec base_ts[2];
		time_t base_sec = time(NULL) - 60;
		base_ts[0].tv_sec = base_sec;
		base_ts[0].tv_nsec = 0;
		base_ts[1].tv_sec = base_sec;
		base_ts[1].tv_nsec = 0;
		CHECK_RET(futimens(canary_fd, base_ts), 0,
			  "set baseline futimens before dirty mmap canary");
		CHECK_RET(futimens(fd, base_ts), 0,
			  "set baseline futimens before dirty mmap");

		char *canary_map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED,
					canary_fd, 0);
		CHECK(canary_map != MAP_FAILED, "mmap MAP_SHARED for dirty mmap canary");
		char *map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
		CHECK(map != MAP_FAILED, "mmap MAP_SHARED for dirty mmap perms test");

		/* Dirty page 0 on both same-mount files and leave them mapped writable
		 * without msync/fsync. The untouched canary detects background 5s
		 * ext4-commit writeback landing inside this window. */
		*(volatile char *)canary_map = 'C';
		struct stat st_canary_before;
		CHECK_RET(fstat(canary_fd, &st_canary_before), 0,
			  "fstat canary after initial dirty mmap store");
		CHECK(st_canary_before.st_mtim.tv_sec > base_sec,
		      "initial canary dirty mmap store did not advance mtime");

		*(volatile char *)map = 'D';
		struct stat st_before;
		CHECK_RET(fstat(fd, &st_before), 0,
			  "fstat after initial dirty mmap store");
		CHECK(st_before.st_mtim.tv_sec > base_sec,
		      "initial ext4 dirty mmap store did not advance mtime");

		run_denied_utime_syscalls(
			EXT4FILE,
			"unprivileged utimensat/utimes/utime on dirty mmap file returned expected EPERM/EACCES");

		struct stat st_after_denied;
		CHECK_RET(fstat(fd, &st_after_denied), 0,
			  "fstat after denied utimensat calls");
		CHECK(timespec_eq(st_after_denied.st_atim, st_before.st_atim),
		      "denied utimensat modified atime");
		CHECK(timespec_eq(st_after_denied.st_mtim, st_before.st_mtim),
		      "denied utimensat modified mtime");
		CHECK(timespec_eq(st_after_denied.st_ctim, st_before.st_ctim),
		      "denied utimensat modified ctime");

		/* If denied utimensat had wrongly triggered writeback and write-protected
		 * the MAP_SHARED PTE, this store would fault into mark_mmap_dirty_page
		 * and advance mtime/ctime. */
		sleep(1);
		*(volatile char *)map = 'E';
		*(volatile char *)canary_map = 'F';

		struct stat st_after_store;
		struct stat st_canary_after;
		CHECK_RET(fstat(fd, &st_after_store), 0,
			  "fstat after second dirty mmap store");
		CHECK_RET(fstat(canary_fd, &st_canary_after), 0,
			  "fstat canary after second dirty mmap store");

		int canary_flushed =
			!timespec_eq(st_canary_after.st_mtim, st_canary_before.st_mtim) ||
			!timespec_eq(st_canary_after.st_ctim, st_canary_before.st_ctim);
		if (canary_flushed) {
			printf("  NOTE %s: background ext4-commit overlapped attempt %d/%d; retrying\n",
			       _current_test, attempt + 1, 3);
			CHECK_RET(munmap((void *)canary_map, 4096), 0,
				  "munmap dirty mmap canary before retry");
			CHECK_RET(close(canary_fd), 0,
				  "close dirty mmap canary before retry");
			CHECK_RET(munmap((void *)map, 4096), 0,
				  "munmap dirty mmap perms file before retry");
			CHECK_RET(close(fd), 0,
				  "close dirty mmap perms file before retry");
			unlink(EXT4CANARY);
			unlink(EXT4FILE);
			continue;
		}

		clean_window = 1;
		CHECK(timespec_eq(st_after_store.st_mtim, st_before.st_mtim),
		      "denied utimensat write-protected MAP_SHARED PTE (mtime advanced)");
		CHECK(timespec_eq(st_after_store.st_ctim, st_before.st_ctim),
		      "denied utimensat write-protected MAP_SHARED PTE (ctime advanced)");

		CHECK_RET(munmap((void *)canary_map, 4096), 0,
			  "munmap dirty mmap canary");
		CHECK_RET(close(canary_fd), 0, "close dirty mmap canary");
		unlink(EXT4CANARY);

		/* Root futimens must succeed, flush the dirty page first, and preserve
		 * the explicit mtime across a subsequent msync. */
		struct timespec explicit_ts[2] = {
			{ .tv_sec = 1111111, .tv_nsec = 0 },
			{ .tv_sec = 2222222, .tv_nsec = 0 },
		};
		CHECK_RET(futimens(fd, explicit_ts), 0,
			  "root futimens on dirty mmap file");
		sleep(1);
		CHECK_RET(msync((void *)map, 4096, MS_SYNC), 0,
			  "msync after root futimens");

		struct stat st_after_msync;
		CHECK_RET(fstat(fd, &st_after_msync), 0,
			  "fstat after msync following root futimens");
		CHECK(st_after_msync.st_mtim.tv_sec == 2222222 &&
		      st_after_msync.st_mtim.tv_nsec == 0,
		      "msync overwrote explicit root futimens mtime");

		CHECK_RET(munmap((void *)map, 4096), 0, "munmap dirty mmap perms file");
		CHECK_RET(close(fd), 0, "close dirty mmap perms file");

		int rfd = open(EXT4FILE, O_RDONLY);
		CHECK(rfd >= 0, "reopen dirty mmap perms file");
		char verify_byte = 0;
		CHECK(pread(rfd, &verify_byte, 1, 0) == 1 && verify_byte == 'E',
		      "dirty mmap store 'E' did not persist after root futimens and msync");
		CHECK_RET(close(rfd), 0, "close verify fd for dirty mmap perms file");

		unlink(EXT4FILE);
		break;
	}
	CHECK(clean_window,
	      "could not obtain a clean ext4 window without background ext4-commit after 3 attempts");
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

	unlink(file);
	unlink(alias);
	unlink(moved);
	rmdir(src);
	rmdir(dst);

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

	test_set_specific_times();
	test_ext4_whole_times();
	test_utime_now();
	test_utime_omit();
	test_null_times();
	test_both_omit();
	test_symlink_nofollow();
	test_empty_path();
	test_preserve_after_io_fsync_close();
	test_io_timestamp_semantics();
	test_relatime_semantics();
	test_setid_clearing_on_write();
	test_mmap_shared_timestamps();
	test_invalid_flags();
	test_invalid_nsec();
	test_enoent();
	test_ebadf();
	test_utime_utimes_perms_and_validation();
	test_aio_pwrite_setid_and_times();
	test_cap_fsetid_exemption();
	test_fallocate_allocate_semantics();
	test_unprivileged_utimensat_dirty_mmap_no_writeback();

	printf("UTIMENSAT_TESTS_PASSED\n");
	return 0;
}
