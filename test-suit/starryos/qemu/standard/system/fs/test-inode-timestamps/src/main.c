#define _GNU_SOURCE
#include <errno.h>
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

#define TMPFILE  "/tmp/test-inode-ts-file"
#define TMPFILE2 "/tmp/test-inode-ts-file2"
#define EXT4DIR  "/var/tmp"
#define EXT4FILE "/var/tmp/test-inode-ts-ext4"
#define EXT4_SUPER_MAGIC 0xEF53U

#ifndef UTIME_NOW
#define UTIME_NOW ((1L << 30) - 1)
#endif
#ifndef UTIME_OMIT
#define UTIME_OMIT ((1L << 30) - 2)
#endif
#ifndef FALLOC_FL_KEEP_SIZE
#define FALLOC_FL_KEEP_SIZE 0x01
#endif
#ifndef FALLOC_FL_PUNCH_HOLE
#define FALLOC_FL_PUNCH_HOLE 0x02
#endif
#ifndef FALLOC_FL_ZERO_RANGE
#define FALLOC_FL_ZERO_RANGE 0x10
#endif

static int fail_count = 0;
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
			exit(1);                                               \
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
		long _ret = (long)(call);                                      \
		if (_ret != (long)(expected)) {                                \
			fprintf(stderr,                                        \
				"FAIL:%s: %s: expected %ld got %ld (errno=%d:%s)\n", \
				current_test, (msg), (long)(expected), _ret,   \
				errno, strerror(errno));                       \
			fail_count++;                                          \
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

static void advance_realtime_clock(long delta_sec)
{
	struct timespec now;
	CHECK_RET(syscall(SYS_clock_gettime, CLOCK_REALTIME, &now), 0,
		  "clock_gettime");
	now.tv_sec += delta_sec;
	CHECK_RET(syscall(SYS_clock_settime, CLOCK_REALTIME, &now), 0,
		  "clock_settime");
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

static struct stat path_status(const char *path)
{
	struct stat st;
	if (stat(path, &st) != 0) {
		perror(path);
		exit(1);
	}
	return st;
}

static void create_seed_file(const char *path, const char *payload, size_t len)
{
	sys_unlink_ignore(path);
	int fd = sys_open_at(path, O_CREAT | O_EXCL | O_WRONLY, 0644);
	CHECK_RET(syscall(SYS_write, fd, payload, len), (long)len,
		  "seed write");
	CHECK_RET(syscall(SYS_close, fd), 0, "seed close");
}

static void test_create_timestamps(void)
{
	TEST_START("create_timestamps");
	sys_unlink_ignore(TMPFILE);
	int fd = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_WRONLY, 0644);
	struct stat st = fd_status(fd);
	CHECK(st.st_ctim.tv_sec > 0, "ctime not initialized at creation");
	CHECK(st.st_atim.tv_sec > 0, "atime not initialized at creation");
	CHECK(st.st_mtim.tv_sec > 0, "mtime not initialized at creation");
	CHECK(timespec_eq(st.st_atim, st.st_ctim) &&
		      timespec_eq(st.st_mtim, st.st_ctim),
	      "creation timestamps mismatch");
	CHECK_RET(syscall(SYS_close, fd), 0, "close created file");
	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_write_and_pwrite_timestamps(void)
{
	TEST_START("write_and_pwrite_timestamps");
	sys_unlink_ignore(TMPFILE);
	int fd = sys_open_at(TMPFILE, O_CREAT | O_EXCL | O_WRONLY, 0644);
	struct stat created = fd_status(fd);

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_write, fd, "a", 1), 1, "write first byte");
	struct stat written = fd_status(fd);
	CHECK(timespec_gt(written.st_mtim, created.st_mtim),
	      "write did not advance mtime before close");
	CHECK(timespec_gt(written.st_ctim, created.st_ctim),
	      "write did not advance ctime before close");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_pwrite64, fd, "b", 1, (off_t)0), 1, "pwrite64");
	struct stat overwritten = fd_status(fd);
	CHECK(timespec_gt(overwritten.st_mtim, written.st_mtim),
	      "pwrite64 did not advance mtime before close");
	CHECK(timespec_gt(overwritten.st_ctim, written.st_ctim),
	      "pwrite64 did not advance ctime before close");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_close, fd), 0, "close after write/pwrite64");
	struct stat closed = path_status(TMPFILE);
	CHECK(timespec_eq(closed.st_mtim, overwritten.st_mtim),
	      "close changed mtime after memory write");
	CHECK(timespec_eq(closed.st_ctim, overwritten.st_ctim),
	      "close changed ctime after memory write");

	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_fallocate_and_truncate_timestamps(void)
{
	TEST_START("fallocate_and_truncate_timestamps");
	create_seed_file(TMPFILE, "abcdef", 6);
	int fd = sys_open_at(TMPFILE, O_RDWR, 0);
	struct stat t0 = fd_status(fd);

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_fallocate, fd, 0, (off_t)0, (off_t)64), 0,
		  "fallocate extend size");
	struct stat t1 = fd_status(fd);
	CHECK(t1.st_size == 64, "fallocate extend size mismatch");
	CHECK(timespec_gt(t1.st_mtim, t0.st_mtim),
	      "fallocate extend did not advance mtime");
	CHECK(timespec_gt(t1.st_ctim, t0.st_ctim),
	      "fallocate extend did not advance ctime");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_fallocate, fd,
			  FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, (off_t)0,
			  (off_t)16),
		  0, "fallocate zero range keep size");
	struct stat t2 = fd_status(fd);
	CHECK(timespec_gt(t2.st_mtim, t1.st_mtim),
	      "fallocate zero range did not advance mtime");
	CHECK(timespec_gt(t2.st_ctim, t1.st_ctim),
	      "fallocate zero range did not advance ctime");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_fallocate, fd,
			  FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, (off_t)0,
			  (off_t)16),
		  0, "fallocate punch hole");
	struct stat t3 = fd_status(fd);
	CHECK(timespec_gt(t3.st_mtim, t2.st_mtim),
	      "fallocate punch hole did not advance mtime");
	CHECK(timespec_gt(t3.st_ctim, t2.st_ctim),
	      "fallocate punch hole did not advance ctime");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_ftruncate, fd, (off_t)4), 0, "ftruncate");
	struct stat t4 = fd_status(fd);
	CHECK(timespec_gt(t4.st_mtim, t3.st_mtim),
	      "ftruncate did not advance mtime");
	CHECK(timespec_gt(t4.st_ctim, t3.st_ctim),
	      "ftruncate did not advance ctime");
	CHECK_RET(syscall(SYS_close, fd), 0, "close after ftruncate");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_truncate, TMPFILE, (off_t)1), 0, "truncate");
	struct stat truncated = path_status(TMPFILE);
	CHECK(truncated.st_size == 1, "truncate did not change size");
	CHECK(timespec_gt(truncated.st_mtim, t4.st_mtim),
	      "truncate did not advance mtime");
	CHECK(timespec_gt(truncated.st_ctim, t4.st_ctim),
	      "truncate did not advance ctime");

	advance_realtime_clock(2);
	int trunc_fd = sys_open_at(TMPFILE, O_WRONLY | O_TRUNC, 0);
	CHECK_RET(syscall(SYS_close, trunc_fd), 0, "close after O_TRUNC");
	struct stat t5 = path_status(TMPFILE);
	CHECK(timespec_gt(t5.st_mtim, truncated.st_mtim),
	      "O_TRUNC did not advance mtime");
	CHECK(timespec_gt(t5.st_ctim, truncated.st_ctim),
	      "O_TRUNC did not advance ctime");

	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_read_touch_keeps_ctime(void)
{
	TEST_START("read_touch_keeps_ctime");
	create_seed_file(TMPFILE, "payload", 7);

	struct timespec seed[2] = {
		{ .tv_sec = 1700000000, .tv_nsec = 0 },
		{ .tv_sec = 1700000000, .tv_nsec = 0 },
	};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, TMPFILE, seed, 0), 0,
		  "seed baseline times");
	struct stat st0 = path_status(TMPFILE);

	advance_realtime_clock(2);
	int fd = sys_open_at(TMPFILE, O_RDONLY, 0);
	char buf[8];
	CHECK_RET(syscall(SYS_read, fd, buf, sizeof(buf)), 7, "read file");
	CHECK_RET(syscall(SYS_close, fd), 0, "close read file");

	struct stat st1 = path_status(TMPFILE);
	CHECK(timespec_gt(st1.st_atim, st0.st_atim),
	      "read did not advance atime");
	CHECK(timespec_eq(st1.st_ctim, st0.st_ctim),
	      "read changed ctime");
	CHECK(timespec_eq(st1.st_mtim, st0.st_mtim),
	      "read changed mtime");

	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_chmod_chown_ctime(void)
{
	TEST_START("chmod_chown_ctime");
	create_seed_file(TMPFILE, "meta", 4);
	int fd = sys_open_at(TMPFILE, O_RDONLY, 0);
	struct stat initial = fd_status(fd);

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_fchmod, fd, 0640), 0, "fchmod");
	struct stat changed = fd_status(fd);
	CHECK(timespec_gt(changed.st_ctim, initial.st_ctim),
	      "fchmod did not advance ctime");
	CHECK(timespec_eq(changed.st_atim, initial.st_atim),
	      "fchmod altered atime");
	CHECK(timespec_eq(changed.st_mtim, initial.st_mtim),
	      "fchmod altered mtime");

	advance_realtime_clock(2);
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
	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_link_and_unlink_ctime(void)
{
	TEST_START("link_and_unlink_ctime");
	sys_unlink_ignore(TMPFILE);
	sys_unlink_ignore(TMPFILE2);
	create_seed_file(TMPFILE, "link", 4);
	int fd = sys_open_at(TMPFILE, O_RDONLY, 0);
	struct stat base = fd_status(fd);

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_linkat, AT_FDCWD, TMPFILE, AT_FDCWD, TMPFILE2, 0),
		  0, "linkat");
	struct stat linked = fd_status(fd);
	CHECK(linked.st_nlink == 2, "linkat nlink mismatch");
	CHECK(timespec_gt(linked.st_ctim, base.st_ctim),
	      "linkat did not advance ctime");

	advance_realtime_clock(2);
	CHECK_RET(syscall(SYS_unlinkat, AT_FDCWD, TMPFILE2, 0), 0,
		  "unlinkat hard link");
	struct stat unlinked = fd_status(fd);
	CHECK(unlinked.st_nlink == 1, "unlinkat nlink mismatch");
	CHECK(timespec_gt(unlinked.st_ctim, linked.st_ctim),
	      "unlinkat did not advance surviving ctime");

	CHECK_RET(syscall(SYS_close, fd), 0, "close linked file");
	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

static void test_ext4_read_write_and_pwrite_timestamps(void)
{
	TEST_START("ext4_read_write_and_pwrite_timestamps");
	int dirfd = sys_open_at(EXT4DIR, O_RDONLY | O_DIRECTORY, 0);
	struct statfs sfs;
	if (syscall(SYS_fstatfs, dirfd, &sfs) != 0) {
		perror("fstatfs " EXT4DIR);
		exit(1);
	}
	CHECK_RET(syscall(SYS_close, dirfd), 0, "close ext4 dir");
	if ((unsigned long)sfs.f_type != EXT4_SUPER_MAGIC) {
		fprintf(stderr, "Expected ext4 at %s, got %#lx\n", EXT4DIR,
			(unsigned long)sfs.f_type);
		exit(1);
	}

	create_seed_file(EXT4FILE, "payload", 7);

	struct timespec seed[2] = {
		{ .tv_sec = 1700000000, .tv_nsec = 0 },
		{ .tv_sec = 1700000000, .tv_nsec = 0 },
	};
	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, EXT4FILE, seed, 0), 0,
		  "seed ext4 baseline before read");
	struct stat before_read = path_status(EXT4FILE);

	advance_realtime_clock(2);
	int rfd = sys_open_at(EXT4FILE, O_RDONLY, 0);
	char buf[8];
	CHECK_RET(syscall(SYS_read, rfd, buf, sizeof(buf)), 7,
		  "read ext4 file");
	CHECK_RET(syscall(SYS_close, rfd), 0, "close ext4 read fd");
	struct stat after_read = path_status(EXT4FILE);
	CHECK(timespec_gt(after_read.st_atim, before_read.st_atim),
	      "ext4 read did not advance atime");
	CHECK(timespec_eq(after_read.st_ctim, before_read.st_ctim),
	      "ext4 read changed ctime");
	CHECK(timespec_eq(after_read.st_mtim, before_read.st_mtim),
	      "ext4 read changed mtime");

	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, EXT4FILE, seed, 0), 0,
		  "reset ext4 baseline before write");
	struct stat before_write = path_status(EXT4FILE);
	advance_realtime_clock(2);
	int wfd = sys_open_at(EXT4FILE, O_WRONLY, 0);
	CHECK_RET(syscall(SYS_write, wfd, "updated", 7), 7,
		  "write ext4 file");
	CHECK_RET(syscall(SYS_close, wfd), 0, "close ext4 write fd");
	struct stat after_write = path_status(EXT4FILE);
	CHECK(timespec_eq(after_write.st_atim, before_write.st_atim),
	      "ext4 write-only changed atime");
	CHECK(timespec_gt(after_write.st_mtim, before_write.st_mtim),
	      "ext4 write-only did not advance mtime");
	CHECK(timespec_gt(after_write.st_ctim, before_write.st_ctim),
	      "ext4 write-only did not advance ctime");

	CHECK_RET(syscall(SYS_utimensat, AT_FDCWD, EXT4FILE, seed, 0), 0,
		  "reset ext4 baseline before pwrite64");
	struct stat before_pwrite = path_status(EXT4FILE);
	advance_realtime_clock(2);
	int pfd = sys_open_at(EXT4FILE, O_WRONLY, 0);
	CHECK_RET(syscall(SYS_pwrite64, pfd, "pwrite!", 7, (off_t)0), 7,
		  "pwrite64 ext4 file");
	CHECK_RET(syscall(SYS_close, pfd), 0, "close ext4 pwrite64 fd");
	struct stat after_pwrite = path_status(EXT4FILE);
	CHECK(timespec_eq(after_pwrite.st_atim, before_pwrite.st_atim),
	      "ext4 pwrite64-only changed atime");
	CHECK(timespec_gt(after_pwrite.st_mtim, before_pwrite.st_mtim),
	      "ext4 pwrite64-only did not advance mtime");
	CHECK(timespec_gt(after_pwrite.st_ctim, before_pwrite.st_ctim),
	      "ext4 pwrite64-only did not advance ctime");

	sys_unlink_ignore(EXT4FILE);
	TEST_DONE();
}

int main(void)
{
	printf("STARRY_GROUPED_TEST_START\n");

	test_create_timestamps();
	test_write_and_pwrite_timestamps();
	test_fallocate_and_truncate_timestamps();
	test_read_touch_keeps_ctime();
	test_chmod_chown_ctime();
	test_link_and_unlink_ctime();
	test_ext4_read_write_and_pwrite_timestamps();

	printf("INODE_TIMESTAMPS_TESTS_PASSED\n");
	return 0;
}
