#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define TMPFILE  "/tmp/test-inode-ts-file"
#define TMPFILE2 "/tmp/test-inode-ts-file2"

static int failed_tests;
static int fail_count;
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
	sys_unlink_ignore(TMPFILE);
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
	sys_unlink_ignore(TMPFILE);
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
	sys_unlink_ignore(TMPFILE);
	TEST_DONE();
}

int main(void)
{
	printf("STARRY_GROUPED_TEST_START\n");

	test_create_timestamps();
	test_chmod_chown_ctime();
	test_link_and_unlink_ctime();

	if (failed_tests)
		return 1;
	printf("INODE_TIMESTAMPS_TESTS_PASSED\n");
	return 0;
}
