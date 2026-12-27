#define _GNU_SOURCE
#include "test_framework.h"

#include <elf.h>
#include <errno.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <fcntl.h>
#include <sched.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/auxv.h>
#include <unistd.h>

#ifndef AT_SECURE
#define AT_SECURE 23
#endif

#ifndef AT_UID
#define AT_UID 11
#endif

#ifndef AT_EUID
#define AT_EUID 12
#endif

#ifndef AT_GID
#define AT_GID 13
#endif

#ifndef AT_EGID
#define AT_EGID 14
#endif

#ifndef AT_FLAGS
#define AT_FLAGS 8
#endif

#ifndef AT_CLKTCK
#define AT_CLKTCK 17
#endif

#ifndef AT_RANDOM
#define AT_RANDOM 25
#endif

static const char PRINT_AT_RANDOM[] = "--print-at-random";

extern char **environ;

static const Elf64_auxv_t *initial_auxv(void)
{
    char **envp = environ;
    while (*envp != NULL) {
        envp++;
    }
    return (const Elf64_auxv_t *)(envp + 1);
}

static int find_auxv_value(unsigned long key, unsigned long *value)
{
    const Elf64_auxv_t *auxv = initial_auxv();

    for (size_t i = 0; i < 128; i++) {
        if (auxv[i].a_type == AT_NULL) {
            return 0;
        }
        if (auxv[i].a_type == key) {
            *value = auxv[i].a_un.a_val;
            return 1;
        }
    }

    return -1;
}

#ifndef PR_GET_AUXV
#define PR_GET_AUXV 0x41555856
#endif

static void check_auxv_views(void)
{
    const Elf64_auxv_t *auxv = initial_auxv();
    unsigned char buf[128 * sizeof(*auxv)];
    size_t count = 0;
    while (count < 128 && auxv[count].a_type != AT_NULL) {
        count++;
    }
    CHECK(count < 128, "initial auxv contains AT_NULL within 128 entries");
    if (count == 128) {
        return;
    }
    size_t used = (count + 1) * sizeof(*auxv);
    int fd = open("/proc/self/auxv", O_RDONLY);
    CHECK(fd >= 0, "open process auxv");
    if (fd >= 0) {
        CHECK(read(fd, buf, sizeof(buf)) == (ssize_t)used &&
              memcmp(buf, auxv, used) == 0, "proc matches the stack through AT_NULL");
        close(fd);
    }

    long size = syscall(SYS_prctl, PR_GET_AUXV, NULL, 0UL, 0UL, 0UL);
    CHECK(size >= (long)used && size < (long)sizeof(buf), "query saved auxv size");
    if (size >= (long)used && size < (long)sizeof(buf)) {
        memset(buf, 0xff, sizeof(buf));
        CHECK(syscall(SYS_prctl, PR_GET_AUXV, buf, sizeof(buf), 0UL, 0UL) == size &&
              memcmp(buf, auxv, used) == 0 && buf[size] == 0xff,
              "prctl copies the saved vector and respects its capacity");
        size_t i = used;
        while (i < (size_t)size && buf[i] == 0) {
            i++;
        }
        CHECK(i == (size_t)size, "saved auxv padding is zero");
        memset(buf, 0xff, sizeof(buf));
        CHECK(syscall(SYS_prctl, PR_GET_AUXV, buf, 7UL, 0UL, 0UL) == size &&
              memcmp(buf, auxv, 7) == 0 && buf[7] == 0xff, "short copy returns full size");
    }
    CHECK(syscall(SYS_prctl, PR_GET_AUXV, NULL, 1UL, 0UL, 0UL) == -1 &&
          errno == EFAULT, "invalid output pointer");
    CHECK(syscall(SYS_prctl, PR_GET_AUXV, NULL, 1UL, 1UL, 0UL) == -1 &&
          errno == EINVAL, "reject arg4 before copying");
    CHECK(syscall(SYS_prctl, PR_GET_AUXV, NULL, 1UL, 0UL, 1UL) == -1 &&
          errno == EINVAL, "reject arg5 before copying");
}

static void check_getauxval_entry(unsigned long key, unsigned long expected,
                                  const char *msg)
{
    errno = 0;
    unsigned long value = getauxval(key);
    CHECK(errno == 0, "getauxval reports existing auxv entry");
    CHECK(value == expected, msg);
}

/* Executes this binary again and collects the AT_RANDOM bytes it received. */
static int child_at_random(const char *self, unsigned char *out, int use_fd)
{
    int fds[2];
    if (pipe(fds) != 0) {
        return 0;
    }

    pid_t pid = fork();
    if (pid == 0) {
        close(fds[0]);
        dup2(fds[1], STDOUT_FILENO);
        if (use_fd) {
            int fd = open(self, O_PATH);
            char filename[64];
            snprintf(filename, sizeof(filename), "/dev/fd/%d", fd);
            char *const args[] = {"alternate-name", (char *)PRINT_AT_RANDOM, filename, NULL};
            syscall(SYS_execveat, fd, "", args, environ, AT_EMPTY_PATH);
            _exit(127);
        }
        execl(self, "alternate-name", PRINT_AT_RANDOM, self, (char *)NULL);
        _exit(127);
    }
    close(fds[1]);

    size_t got = 0;
    while (pid > 0 && got < 16) {
        ssize_t n = read(fds[0], out + got, 16 - got);
        if (n <= 0) {
            break;
        }
        got += (size_t)n;
    }
    close(fds[0]);

    int status = 0;
    int reaped = pid > 0 && waitpid(pid, &status, 0) == pid;
    return reaped && WIFEXITED(status) && WEXITSTATUS(status) == 0 && got == 16;
}

static void check_at_random(const char *self)
{
    const unsigned char *own = (const unsigned char *)getauxval(AT_RANDOM);
    CHECK(own != NULL, "AT_RANDOM is present");
    if (own == NULL) {
        return;
    }

    unsigned char first[16];
    unsigned char second[16];
    int first_ok = child_at_random(self, first, 0);
    int second_ok = child_at_random(self, second, 1);
    CHECK(first_ok, "execve preserves AT_EXECFN and reports AT_RANDOM");
    CHECK(second_ok, "execveat preserves AT_EXECFN and reports AT_RANDOM");
    if (!first_ok || !second_ok) {
        return;
    }
    /* libc derives the stack protector canary and pointer guard from AT_RANDOM. */
    CHECK(memcmp(first, second, 16) != 0, "AT_RANDOM differs between execs");
    CHECK(memcmp(own, first, 16) != 0, "AT_RANDOM differs from the parent's");
}

static void check_extended_auxv(const char *self)
{
    unsigned long clktck = 0;
    CHECK(find_auxv_value(AT_CLKTCK, &clktck) == 1, "AT_CLKTCK is present");
    CHECK(clktck == 100, "AT_CLKTCK is USER_HZ");
    CHECK(sysconf(_SC_CLK_TCK) == 100, "sysconf(_SC_CLK_TCK) is USER_HZ");

    unsigned long flags = 1;
    CHECK(find_auxv_value(AT_FLAGS, &flags) == 1, "AT_FLAGS is present");
    CHECK(flags == 0, "AT_FLAGS is zero for a normal exec");

    check_at_random(self);

}

static int check_current_identity(unsigned long expected_secure)
{
    TEST_START("ELF auxiliary vector process identity ABI");


    unsigned long secure = 1;
    int secure_found = find_auxv_value(AT_SECURE, &secure);
    CHECK(secure_found == 1, "AT_SECURE is present in initial auxv");
    if (secure_found == 1) {
        CHECK(secure == expected_secure, "AT_SECURE matches the exec identity rule");
        check_getauxval_entry(AT_SECURE, expected_secure,
                             "getauxval(AT_SECURE) matches the initial stack");
    }

    unsigned long uid = 0;
    unsigned long euid = 0;
    unsigned long gid = 0;
    unsigned long egid = 0;
    CHECK(find_auxv_value(AT_UID, &uid) == 1, "AT_UID is present");
    CHECK(find_auxv_value(AT_EUID, &euid) == 1, "AT_EUID is present");
    CHECK(find_auxv_value(AT_GID, &gid) == 1, "AT_GID is present");
    CHECK(find_auxv_value(AT_EGID, &egid) == 1, "AT_EGID is present");

    CHECK(uid == (unsigned long)getuid(), "AT_UID matches getuid()");
    CHECK(euid == (unsigned long)geteuid(), "AT_EUID matches geteuid()");
    CHECK(gid == (unsigned long)getgid(), "AT_GID matches getgid()");
    CHECK(egid == (unsigned long)getegid(), "AT_EGID matches getegid()");

    check_getauxval_entry(AT_UID, (unsigned long)getuid(), "getauxval(AT_UID) matches getuid()");
    check_getauxval_entry(AT_EUID, (unsigned long)geteuid(), "getauxval(AT_EUID) matches geteuid()");
    check_getauxval_entry(AT_GID, (unsigned long)getgid(), "getauxval(AT_GID) matches getgid()");
    check_getauxval_entry(AT_EGID, (unsigned long)getegid(), "getauxval(AT_EGID) matches getegid()");

    TEST_DONE();
}


static int write_map(const char *path, const char *mapping)
{
    int fd = open(path, O_WRONLY);
    if (fd < 0) {
        return -1;
    }
    size_t length = strlen(mapping);
    ssize_t written = write(fd, mapping, length);
    int result = written == (ssize_t)length ? 0 : -1;
    if (close(fd) != 0) {
        result = -1;
    }
    return result;
}

enum identity_case {
    MATCHED_IDS,
    DISTINCT_EFFECTIVE_IDS,
    DISTINCT_FSUID,
    DISTINCT_FSGID,
    FSGID_WITH_SUPPLEMENTARY_GROUP,
    UNMAPPED_NAMESPACE,
    MAPPED_NAMESPACE,
};

/* Each child loads the same cached ELF with a different credential snapshot. */
static void check_reexec_identity(const char *self, enum identity_case identity,
                                  int use_execveat)
{
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork one auxiliary-vector identity case");
    if (child < 0) {
        return;
    }
    if (child == 0) {
        if (identity <= FSGID_WITH_SUPPLEMENTARY_GROUP) {
            gid_t effective_gid = identity == DISTINCT_EFFECTIVE_IDS ? 2001 : 2000;
            uid_t effective_uid = identity == DISTINCT_EFFECTIVE_IDS ? 1001 : 1000;
            gid_t group = 2000;
            if (identity == FSGID_WITH_SUPPLEMENTARY_GROUP &&
                syscall(SYS_setgroups, 1, &group) != 0) {
                perror("prepare supplementary exec group");
                _exit(125);
            }
            if (syscall(SYS_setresgid, 2000, effective_gid, 2002) != 0 ||
                syscall(SYS_setresuid, 1000, effective_uid, 1002) != 0) {
                perror("prepare exec identity");
                _exit(125);
            }
            if (identity == DISTINCT_FSUID) {
                syscall(SYS_setfsuid, 1002);
                if ((uid_t)syscall(SYS_setfsuid, (uid_t)-1) != 1002) { _exit(125); }
            }
            if (identity == DISTINCT_FSGID || identity == FSGID_WITH_SUPPLEMENTARY_GROUP) {
                syscall(SYS_setfsgid, 2002);
                if ((gid_t)syscall(SYS_setfsgid, (gid_t)-1) != 2002) { _exit(125); }
            }
        } else {
            if (unshare(CLONE_NEWUSER) != 0) {
                perror("prepare exec user namespace");
                _exit(125);
            }
            if (identity == MAPPED_NAMESPACE &&
                (write_map("/proc/self/uid_map", "1234 0 1\n") != 0 ||
                 write_map("/proc/self/setgroups", "deny\n") != 0 ||
                 write_map("/proc/self/gid_map", "2345 0 1\n") != 0)) {
                perror("configure exec identity maps");
                _exit(125);
            }
        }
        char *const args[] = {(char *)self, "--identity-child",
            (identity == DISTINCT_EFFECTIVE_IDS || identity == DISTINCT_FSGID) ? "1" : "0", NULL};
        if (use_execveat) {
            int fd = open(self, O_PATH);
            if (fd < 0) {
                perror("open execveat identity image");
                _exit(125);
            }
            syscall(SYS_execveat, fd, "", args, environ, AT_EMPTY_PATH);
        } else {
            syscall(SYS_execve, self, args, environ);
        }
        perror("reexec auxiliary-vector identity image");
        _exit(126);
    }
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child, "collect the reexecuted identity case");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "exec identity entries and AT_SECURE agree with the resulting process");
}

int main(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], PRINT_AT_RANDOM) == 0) {
        const char *filename = (const char *)getauxval(AT_EXECFN);
        if (!filename || strcmp(filename, argv[2]) != 0) {
            return 2;
        }
        const unsigned char *bytes = (const unsigned char *)getauxval(AT_RANDOM);
        return bytes != NULL && write(STDOUT_FILENO, bytes, 16) == 16 ? 0 : 1;
    }

    if (argc == 3 && strcmp(argv[1], "--identity-child") == 0) {
        return check_current_identity(strtoul(argv[2], NULL, 10));
    }
    TEST_START("ELF auxiliary vector process ABI");
    CHECK(geteuid() == 0, "identity conformance cases start with root credentials");
    if (geteuid() != 0) {
        TEST_DONE();
    }
    CHECK(check_current_identity(0) == 0, "initial root identity vector is valid");
    check_auxv_views();
    check_extended_auxv(argv[0]);
    char self[4096];
    ssize_t length = readlink("/proc/self/exe", self, sizeof(self) - 1);
    CHECK(length > 0 && (size_t)length < sizeof(self) - 1,
          "resolve the same executable for every identity case");
    if (length <= 0 || (size_t)length >= sizeof(self) - 1) {
        TEST_DONE();
    }
    self[length] = '\0';
    for (int api = 0; api < 2; api++) {
        for (int identity = MATCHED_IDS; identity <= MAPPED_NAMESPACE; identity++) {
            check_reexec_identity(self, (enum identity_case)identity, api);
        }
    }
    TEST_DONE();
}
