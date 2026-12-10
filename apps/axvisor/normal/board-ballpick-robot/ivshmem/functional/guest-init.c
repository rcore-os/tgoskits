/*
 * PID 1 wrapper for the StarryOS functional initramfs.
 *
 * The wrapper uses the same AArch64 syscall surface as the board benchmark:
 * open the console, install the standard descriptors, and replace PID 1 with
 * BusyBox. A failed exec stays alive with a visible marker so the guest does
 * not silently disappear.
 */

#define AT_FDCWD (-100)
#define O_RDWR 02

#define SYS_OPENAT 56
#define SYS_WRITE 64
#define SYS_PPOLL 73
#define SYS_EXIT 94
#define SYS_DUP3 24
#define SYS_EXECVE 221

static int console_fd = -1;

__asm__(
    ".global _start\n"
    ".type _start, %function\n"
    "_start:\n"
    "mov x0, sp\n"
    "bl init_main\n"
    "mov x0, #1\n"
    "mov x8, #94\n"
    "svc #0\n"
    "1:\n"
    "b 1b\n"
    ".size _start, .-_start\n"
);

static long syscall1(long number, long a0) {
    register long x0 __asm__("x0") = a0;
    register long x8 __asm__("x8") = number;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8) : "memory", "cc");
    return x0;
}

static long syscall3(long number, long a0, long a1, long a2) {
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x8 __asm__("x8") = number;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x8)
                     : "memory", "cc");
    return x0;
}

static long syscall5(long number, long a0, long a1, long a2, long a3,
                     long a4) {
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x3 __asm__("x3") = a3;
    register long x4 __asm__("x4") = a4;
    register long x8 __asm__("x8") = number;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x8)
                     : "memory", "cc");
    return x0;
}

static unsigned long text_len(const char *text) {
    unsigned long length = 0;
    while (text[length] != '\0') {
        length++;
    }
    return length;
}

static void write_all(const char *text) {
    const char *cursor = text;
    unsigned long remaining = text_len(text);
    while (remaining != 0) {
        long written =
            syscall3(SYS_WRITE, console_fd, (long)cursor, (long)remaining);
        if (written <= 0) {
            return;
        }
        cursor += written;
        remaining -= (unsigned long)written;
    }
}

static void open_console(void) {
    long fd = syscall3(SYS_OPENAT, AT_FDCWD, (long)"/dev/ttyS0", O_RDWR);
    if (fd < 0) {
        fd = syscall3(SYS_OPENAT, AT_FDCWD, (long)"/dev/console", O_RDWR);
    }
    if (fd < 0) {
        console_fd = 1;
        return;
    }
    console_fd = (int)fd;
    if (fd != 0) {
        syscall3(SYS_DUP3, fd, 0, 0);
    }
    if (fd != 1) {
        syscall3(SYS_DUP3, fd, 1, 0);
    }
    if (fd != 2) {
        syscall3(SYS_DUP3, fd, 2, 0);
    }
}

__attribute__((noreturn)) static void stable_idle(void) {
    for (;;) {
        syscall5(SYS_PPOLL, 0, 0, 0, 0, 8);
    }
}

__attribute__((noreturn)) static void init_fail(const char *reason) {
    write_all("BALLPICK_STARRY_INIT_FAIL reason=");
    write_all(reason);
    write_all("\n");
    stable_idle();
}

__attribute__((noreturn)) void init_main(unsigned long *stack) {
    (void)stack;
    open_console();

    static char busybox_path[] = "/bin/busybox";
    static char arg0[] = "sh";
    static char arg1[] = "-i";
    static char *const argv[] = {arg0, arg1, 0};
    static char home_env[] = "HOME=/root";
    static char user_env[] = "USER=root";
    static char logname_env[] = "LOGNAME=root";
    static char hostname_env[] = "HOSTNAME=starry-ivshmem";
    static char path_env[] = "PATH=/bin:/sbin:/usr/bin:/usr/sbin";
    static char term_env[] = "TERM=dumb";
    static char env_env[] = "ENV=/etc/profile";
    static char prompt_env[] = "PS1=root@starry-ivshmem:~# ";
    static char *const envp[] = {
        home_env, user_env, logname_env, hostname_env,
        path_env, term_env, env_env, prompt_env, 0,
    };

    syscall3(SYS_EXECVE, (long)busybox_path, (long)argv, (long)envp);
    init_fail("execve-busybox");
    syscall1(SYS_EXIT, 127);
    stable_idle();
}
