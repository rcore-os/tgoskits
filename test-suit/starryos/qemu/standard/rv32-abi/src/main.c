// RV32 userspace ABI probe: SysV shm status layout, wall-clock timestamps,
// ENOSYS for syscall numbers absent from the RISC-V32 Linux table, signal
// frames, high-offset preadv/pwritev, seccomp and RISC-V probes.
//
// Build with clang + lld from the repository root:
//   clang --target=riscv32-unknown-elf -march=rv32imac -mabi=ilp32 -O2 \
//     -ffreestanding -fno-builtin -fno-stack-protector -fno-pic -nostdlib \
//     -static -fuse-ld=lld -mno-relax -Wl,--no-relax \
//     -Wl,-T,test-suit/starryos/qemu/standard/rv32-abi/linker.ld \
//     -Wl,--build-id=none \
//     -o test-suit/starryos/qemu/standard/rv32-abi/root/init \
//     test-suit/starryos/qemu/standard/rv32-abi/src/main.c

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define SYS_FCNTL64 25
#define SYS_STATFS64 43
#define SYS_FSTATFS64 44
#define SYS_OPENAT 56
#define SYS_CLOSE 57
#define SYS_LLSEEK 62
#define SYS_WRITE 64
#define SYS_PREADV 69
#define SYS_PWRITEV 70
#define SYS_GETPID 172
#define SYS_MEMFD_CREATE 279
#define SYS_PREADV2 286
#define SYS_PWRITEV2 287
#define SYS_MUNMAP 215
#define SYS_MMAP2 222
#define SYS_KILL 129
#define SYS_RT_SIGALTSTACK 132
#define SYS_RT_SIGACTION 134
#define SYS_RT_SIGPROCMASK 135
#define SYS_PRCTL 167
#define SYS_SHMGET 194
#define SYS_SHMCTL 195
#define SYS_SHMAT 196
#define SYS_SHMDT 197
#define SYS_RISCV_HWPROBE 258
#define SYS_RISCV_FLUSH_ICACHE 259
#define SYS_SECCOMP 277
#define SYS_CLOCK_SETTIME64 404
#define SYS_CLOCK_NANOSLEEP_TIME64 407

#define CLOCK_REALTIME 0
#define CLOCK_MONOTONIC 1
#define IPC_CREAT 01000
#define IPC_STAT 2
#define SHM_STAT 13

#define SHM_KEY 0x1234567u
#define SHM_SIZE 4096u
#define SHM_MODE 0600u

#define TIME_HI 1u
#define TIME_CTIME_LO 1705032704u /* 6_000_000_000 s */
#define TIME_ATIME_LO 2205032704u /* 6_500_000_000 s */
#define TIME_DTIME_LO 2705032704u /* 7_000_000_000 s */
#define TIME_TOLERANCE 60u

#define SIG_SETMASK 2
#define SIGUSR1 10
#define SA_SIGINFO 4
#define SS_DISABLE 2

#define MFD_ALLOW_SEALING 2
#define F_ADD_SEALS 1033
#define F_SEAL_GROW 4

#define PROT_READ 1
#define MAP_PRIVATE 2
#define AT_FDCWD (-100)
#define O_RDONLY 0
#define O_DIRECTORY 0x10000
#define SEEK_SET 0

#define PR_SET_NO_NEW_PRIVS 38
#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_RET_ALLOW 0x7fff0000u
#define SECCOMP_RET_ERRNO 0x00050000u

#define BPF_LD_W_ABS 0x20
#define BPF_JMP_JEQ_K 0x15
#define BPF_RET_K 0x06

static long sys0(long nr) {
    register long r0 asm("a0") = 0;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r7)
                 : "memory");
    return r0;
}

static long sys1(long nr, long a0) {
    register long r0 asm("a0") = a0;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r7)
                 : "memory");
    return r0;
}

static long sys2(long nr, long a0, long a1) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r1), "r"(r7)
                 : "memory");
    return r0;
}

static long sys3(long nr, long a0, long a1, long a2) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r1), "r"(r2), "r"(r7)
                 : "memory");
    return r0;
}

static long sys4(long nr, long a0, long a1, long a2, long a3) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r3 asm("a3") = a3;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r1), "r"(r2), "r"(r3), "r"(r7)
                 : "memory");
    return r0;
}

static long sys5(long nr, long a0, long a1, long a2, long a3, long a4) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r3 asm("a3") = a3;
    register long r4 asm("a4") = a4;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r1), "r"(r2), "r"(r3), "r"(r4), "r"(r7)
                 : "memory");
    return r0;
}

static long sys6(long nr, long a0, long a1, long a2, long a3, long a4, long a5) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r3 asm("a3") = a3;
    register long r4 asm("a4") = a4;
    register long r5 asm("a5") = a5;
    register long r7 asm("a7") = nr;
    asm volatile("ecall"
                 : "+r"(r0)
                 : "r"(r1), "r"(r2), "r"(r3), "r"(r4), "r"(r5), "r"(r7)
                 : "memory");
    return r0;
}

static u32 text_length(const char *text) {
    u32 len = 0;
    while (text[len] != 0) {
        len++;
    }
    return len;
}

static void write_text(const char *text) {
    sys4(SYS_WRITE, 1, (long)text, (long)text_length(text), 0);
}

static void __attribute__((noreturn)) sleep_forever(void) {
    u32 one_second[4] = { 1u, 0u, 0u, 0u };
    for (;;) {
        sys4(SYS_CLOCK_NANOSLEEP_TIME64, CLOCK_MONOTONIC, 0,
             (long)one_second, 0);
    }
}

static void __attribute__((noreturn)) fail(const char *condition) {
    write_text("ABI_CHECK_FAILED: ");
    write_text(condition);
    write_text("\nSTARRY_RV32_ABI_FAILED\n");
    sleep_forever();
}

#define CHECK(cond)                    \
    do {                               \
        if (!(cond)) {                 \
            fail(#cond);               \
        }                              \
    } while (0)

static void fill_sentinel(u32 *buf) {
    for (u32 i = 0; i < 24; i++) {
        buf[i] = 0xA5A5A5A5u;
    }
}

static void check_tail_sentinel(const u32 *buf) {
    for (u32 i = 21; i < 24; i++) {
        CHECK(buf[i] == 0xA5A5A5A5u);
    }
}

static void set_realtime(u32 low) {
    u32 timespec[4] = { low, TIME_HI, 0u, 0u };
    CHECK(sys4(SYS_CLOCK_SETTIME64, CLOCK_REALTIME, (long)timespec, 0, 0) == 0);
}

struct iovec32 {
    void *base;
    u32 len;
};

struct sock_filter {
    u16 code;
    u8 jt;
    u8 jf;
    u32 k;
};

struct sock_fprog {
    u16 len;
    struct sock_filter *filter;
};

struct hwprobe_pair {
    u64 key;
    u64 value;
};

volatile u32 abi_handler_ran = 0xDEADBEEFu;
volatile u32 abi_handler_sig;
volatile u32 abi_handler_info;
volatile u32 abi_handler_uc;
volatile u32 abi_handler_sp;
volatile u32 abi_handler_saved_sp;
volatile u32 abi_handler_sigmask_lo;
volatile u32 abi_handler_sigmask_hi;
volatile u32 abi_handler_info_signo;
volatile u32 abi_handler_info_code;

extern void abi_sig_handler(void);

__asm__(
    ".text\n"
    ".balign 4\n"
    ".global abi_sig_handler\n"
    ".type abi_sig_handler, @function\n"
    "abi_sig_handler:\n"
    "    la t0, abi_handler_sig\n"
    "    sw a0, 0(t0)\n"
    "    la t0, abi_handler_info\n"
    "    sw a1, 0(t0)\n"
    "    la t0, abi_handler_uc\n"
    "    sw a2, 0(t0)\n"
    "    la t0, abi_handler_sp\n"
    "    sw sp, 0(t0)\n"
    "    la t0, abi_handler_info_signo\n"
    "    lw t1, 0(a1)\n"
    "    sw t1, 0(t0)\n"
    "    la t0, abi_handler_info_code\n"
    "    lw t1, 8(a1)\n"
    "    sw t1, 0(t0)\n"
    "    la t0, abi_handler_saved_sp\n"
    "    lw t1, 168(a2)\n"
    "    sw t1, 0(t0)\n"
    "    la t0, abi_handler_sigmask_lo\n"
    "    lw t1, 20(a2)\n"
    "    sw t1, 0(t0)\n"
    "    la t0, abi_handler_sigmask_hi\n"
    "    lw t1, 24(a2)\n"
    "    sw t1, 0(t0)\n"
    "    la t0, abi_handler_ran\n"
    "    li t1, 1\n"
    "    sw t1, 0(t0)\n"
    "    ret\n"
    ".size abi_sig_handler, . - abi_sig_handler\n"
);

static void check_sigaltstack_layout(void) {
    u32 alt_stack[0x4000 / 4];
    u32 ss[4] = { (u32)(unsigned long)alt_stack, 0u, 0x4000u, 0u };
    u32 old[4] = { 0u, 0u, 0u, 0xA5A5A5A5u };

    // The kernel must read exactly 12 bytes: the trailing word is the guard
    // that used to be mistaken for a 16-byte struct's ss_size (0 -> ENOMEM).
    CHECK(sys2(SYS_RT_SIGALTSTACK, (long)ss, 0) == 0);
    // Query must write exactly 12 bytes, leaving the guard word untouched.
    CHECK(sys2(SYS_RT_SIGALTSTACK, 0, (long)old) == 0);
    CHECK(old[0] == ss[0]);
    CHECK(old[1] == 0u);
    CHECK(old[2] == 0x4000u);
    CHECK(old[3] == 0xA5A5A5A5u);

    // Disable before the handler test, which runs on the normal stack.
    u32 disable[4] = { 0u, SS_DISABLE, 0u, 0u };
    CHECK(sys2(SYS_RT_SIGALTSTACK, (long)disable, 0) == 0);
}

static void check_signal_frame(void) {
    u32 action[4] = {
        (u32)(unsigned long)&abi_sig_handler, SA_SIGINFO, 0u, 0u,
    };
    u32 sigint_mask[2] = { 2u, 0u }; // SIGINT bit is 1 << (2 - 1).
    u32 zero_mask[2] = { 0u, 0u };
    u32 restored[2] = { 0xFFFFFFFFu, 0xFFFFFFFFu };

    CHECK(sys4(SYS_RT_SIGACTION, SIGUSR1, (long)action, 0, 8) == 0);
    CHECK(sys4(SYS_RT_SIGPROCMASK, SIG_SETMASK,
               (long)sigint_mask, 0, 8) == 0);

    long pid = sys0(SYS_GETPID);
    CHECK(pid > 0);
    CHECK(sys2(SYS_KILL, pid, SIGUSR1) == 0);

    // rt_sigreturn must have resumed this code with the original mask.
    CHECK(sys4(SYS_RT_SIGPROCMASK, SIG_SETMASK, 0,
               (long)restored, 8) == 0);
    CHECK(restored[0] == 2u && restored[1] == 0u);

    CHECK(abi_handler_ran == 1u);
    CHECK(abi_handler_sig == SIGUSR1);
    CHECK(abi_handler_info_signo == SIGUSR1);
    CHECK(abi_handler_info_code == 0u);
    // Linux RISC-V rt_sigframe: siginfo first, then ucontext at +128.
    CHECK(abi_handler_uc - abi_handler_info == 128u);
    // uc_sigmask at offset 20 (follows the 12-byte uc_stack at offset 8).
    CHECK(abi_handler_sigmask_lo == 2u);
    CHECK(abi_handler_sigmask_hi == 0u);
    // sc_regs.sp is at uc_mcontext(160) + 8; the frame size is 1104 bytes
    // (siginfo 128 + ucontext 816 + internal uctx 144 + 16), aligned to 16.
    CHECK(abi_handler_saved_sp != 0u);
    CHECK(abi_handler_sp != 0u);
    CHECK((abi_handler_sp & 15u) == 0u);
    u32 diff = abi_handler_saved_sp - abi_handler_sp;
    CHECK(diff >= 1104u && diff <= 1119u);

    CHECK(sys4(SYS_RT_SIGPROCMASK, SIG_SETMASK, (long)zero_mask, 0, 8) == 0);
}

static void check_high_offset_vectors(void) {
    const char name[] = "rv32-abi";
    u8 data = 0x5Au;
    u8 read_back = 0u;
    u8 write_byte = 0x33u;

    long fd = sys2(SYS_MEMFD_CREATE, (long)name, MFD_ALLOW_SEALING);
    CHECK(fd >= 0);
    CHECK(sys4(SYS_WRITE, fd, (long)&data, 1, 0) == 1);

    struct iovec32 riov = { &read_back, 1u };
    struct iovec32 wiov = { &write_byte, 1u };

    // Unsealed reads at 0x1_0000_0000 must observe EOF instead of wrapping to 0.
    CHECK(sys5(SYS_PREADV, fd, (long)&riov, 1, 0, 1) == 0);
    CHECK(sys6(SYS_PREADV2, fd, (long)&riov, 1, 0, 1, 0) == 0);

    // Seal growth: writes at 4 GiB must be rejected, never wrap to offset 0.
    CHECK(sys4(SYS_FCNTL64, fd, F_ADD_SEALS, F_SEAL_GROW, 0) == 0);
    CHECK(sys5(SYS_PWRITEV, fd, (long)&wiov, 1, 0, 1) == -1);
    CHECK(sys6(SYS_PWRITEV2, fd, (long)&wiov, 1, 0, 1, 0) == -1);

    // Negative offsets encoded in the high word must still be rejected.
    CHECK(sys5(SYS_PREADV, fd, (long)&riov, 1, 0, 0x80000000u) == -22);
    CHECK(sys6(SYS_PREADV2, fd, (long)&riov, 1, 0, 0x80000000u, 0) == -22);

    read_back = 0u;
    CHECK(sys5(SYS_PREADV, fd, (long)&riov, 1, 0, 0) == 1);
    CHECK(read_back == 0x5Au);
    CHECK(sys1(SYS_CLOSE, fd) == 0);
}

struct abi_statfs64 {
    u32 f_type;
    u32 f_bsize;
    u64 f_blocks;
    u64 f_bfree;
    u64 f_bavail;
    u64 f_files;
    u64 f_ffree;
    u32 f_fsid[2];
    u32 f_namelen;
    u32 f_frsize;
    u32 f_flags;
    u32 f_spare[4];
};

_Static_assert(sizeof(struct abi_statfs64) == 88, "RV32 statfs64 ABI size");

static void check_high_offset_mmap(void) {
    const char name[] = "rv32-mmap2";
    long fd = sys2(SYS_MEMFD_CREATE, (long)name, 0);
    CHECK(fd >= 0);

    // pgoff 0x100000 is 4 GiB, the first page offset whose byte count no
    // longer fits in 32 bits; the kernel must keep the file offset 64-bit.
    long just_below = sys6(SYS_MMAP2, 0, 4096, PROT_READ, MAP_PRIVATE, fd, 0xFFFFF);
    CHECK(just_below > 0);
    CHECK(sys2(SYS_MUNMAP, just_below, 4096) == 0);
    long at_4gib = sys6(SYS_MMAP2, 0, 4096, PROT_READ, MAP_PRIVATE, fd, 0x100000);
    CHECK(at_4gib > 0);
    CHECK(sys2(SYS_MUNMAP, at_4gib, 4096) == 0);
    CHECK(sys1(SYS_CLOSE, fd) == 0);
}

static void check_statfs64(void) {
    struct abi_statfs64 buf;
    struct abi_statfs64 fbuf;
    const u32 words = sizeof(buf) / 4;
    u32 *raw = (u32 *)&buf;

    // Linux RV32 statfs64(path, size, buf) and fstatfs64(fd, size, buf) take
    // the structure size in a1. A wrong size must return EINVAL before the
    // path or fd is resolved and must not touch the output buffer.
    for (u32 i = 0; i < words; i++) {
        raw[i] = 0xA5A5A5A5u;
    }
    CHECK(sys3(SYS_STATFS64, (long)"/definitely-missing", 4, (long)&buf) == -22);
    CHECK(sys3(SYS_STATFS64, (long)"/", sizeof(buf) + 4, (long)&buf) == -22);
    CHECK(sys3(SYS_FSTATFS64, -1, sizeof(buf) + 4, (long)&buf) == -22);
    for (u32 i = 0; i < words; i++) {
        CHECK(raw[i] == 0xA5A5A5A5u);
    }

    CHECK(sys3(SYS_STATFS64, (long)"/", sizeof(buf), (long)&buf) == 0);
    CHECK(buf.f_type != 0u);
    CHECK(buf.f_bsize != 0u);

    long fd = sys4(SYS_OPENAT, AT_FDCWD, (long)"/", O_RDONLY | O_DIRECTORY, 0);
    CHECK(fd >= 0);
    u32 *fraw = (u32 *)&fbuf;
    for (u32 i = 0; i < words; i++) {
        fraw[i] = 0xA5A5A5A5u;
    }
    CHECK(sys3(SYS_FSTATFS64, fd, sizeof(fbuf), (long)&fbuf) == 0);
    CHECK(fbuf.f_type == buf.f_type);
    CHECK(fbuf.f_bsize == buf.f_bsize);

    // llseek error priority: an fd error wins over a null result pointer.
    CHECK(sys5(SYS_LLSEEK, fd, 0, 0, 0, SEEK_SET) == -14);
    CHECK(sys5(SYS_LLSEEK, -1, 0, 0, 0, SEEK_SET) == -9);
    CHECK(sys5(SYS_LLSEEK, -1, 0, 0, (long)&buf, SEEK_SET) == -9);
    CHECK(sys1(SYS_CLOSE, fd) == 0);
}

static void check_riscv_probes(void) {
    CHECK(sys3(SYS_RISCV_FLUSH_ICACHE, 0, 0, 0) == 0);

    struct hwprobe_pair pair = { 3u, 0u };
    CHECK(sys5(SYS_RISCV_HWPROBE, (long)&pair, 1, 0, 0, 0) == 0);
    CHECK(pair.key == 3u);
    CHECK((pair.value & 1u) != 0u);

    struct hwprobe_pair unknown = { 0x1234u, 0xDEADBEEFu };
    CHECK(sys5(SYS_RISCV_HWPROBE, (long)&unknown, 1, 0, 0, 0) == 0);
    CHECK(unknown.key == 0xFFFFFFFFFFFFFFFFULL);
    CHECK(unknown.value == 0u);
}

static const struct sock_filter seccomp_filter[7] = {
    { BPF_LD_W_ABS, 0, 0, 4u }, // load seccomp_data.arch
    { BPF_JMP_JEQ_K, 1, 0, 0x400000F3u }, // AUDIT_ARCH_RISCV32
    { BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW }, // wrong arch -> allow
    { BPF_LD_W_ABS, 0, 0, 0u }, // load seccomp_data.nr
    { BPF_JMP_JEQ_K, 0, 1, SYS_GETPID }, // getpid -> errno 90
    { BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO | 90u },
    { BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW },
};

static void check_seccomp_audit_arch(void) {
    struct sock_fprog prog;
    prog.len = 7u;
    prog.filter = (struct sock_filter *)seccomp_filter;

    CHECK(sys5(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0);
    CHECK(sys4(SYS_SECCOMP, SECCOMP_SET_MODE_FILTER, 0, (long)&prog, 0) == 0);
    // The audit arch must match 0x400000f3 so the filter reaches getpid.
    CHECK(sys0(SYS_GETPID) == -90);
}

void __attribute__((noreturn)) _start(void) {
    u32 ds[24];

    check_sigaltstack_layout();
    check_signal_frame();

    // Create a segment at 6_000_000_000 s so shm_ctime records that epoch.
    set_realtime(TIME_CTIME_LO);
    long shmid = sys4(SYS_SHMGET, (long)SHM_KEY, SHM_SIZE,
                      IPC_CREAT | SHM_MODE, 0);
    CHECK(shmid >= 0);

    fill_sentinel(ds);
    CHECK(sys4(SYS_SHMCTL, shmid, IPC_STAT, (long)ds, 0) == 0);
    check_tail_sentinel(ds);
    CHECK(ds[0] == SHM_KEY);
    CHECK(ds[1] == 0u && ds[2] == 0u);
    CHECK(ds[3] == 0u && ds[4] == 0u);
    CHECK(ds[5] == SHM_MODE);
    CHECK(ds[6] == 0u);
    CHECK(ds[7] == 0u && ds[8] == 0u);
    CHECK(ds[9] == SHM_SIZE);
    CHECK(ds[10] == 0u && ds[11] == 0u);
    CHECK(ds[12] == 0u && ds[13] == 0u);
    CHECK(ds[14] >= TIME_CTIME_LO && ds[14] <= TIME_CTIME_LO + TIME_TOLERANCE);
    CHECK(ds[15] == TIME_HI);
    CHECK(ds[16] == 1u);
    CHECK(ds[17] == 0u);
    CHECK(ds[18] == 0u);
    CHECK(ds[19] == 0u && ds[20] == 0u);

    // Attach at 6_500_000_000 s; shm_atime must be wall-clock seconds.
    set_realtime(TIME_ATIME_LO);
    long addr = sys4(SYS_SHMAT, shmid, 0, 0, 0);
    CHECK(addr > 0);

    fill_sentinel(ds);
    CHECK(sys4(SYS_SHMCTL, shmid, IPC_STAT, (long)ds, 0) == 0);
    check_tail_sentinel(ds);
    CHECK(ds[10] >= TIME_ATIME_LO && ds[10] <= TIME_ATIME_LO + TIME_TOLERANCE);
    CHECK(ds[11] == TIME_HI);
    CHECK(ds[12] == 0u && ds[13] == 0u);
    CHECK(ds[14] >= TIME_CTIME_LO && ds[14] <= TIME_CTIME_LO + TIME_TOLERANCE);
    CHECK(ds[15] == TIME_HI);
    CHECK(ds[17] == 1u);
    CHECK(ds[18] == 1u);

    // Detach at 7_000_000_000 s; shm_dtime must be wall-clock seconds.
    set_realtime(TIME_DTIME_LO);
    CHECK(sys4(SYS_SHMDT, (long)addr, 0, 0, 0) == 0);

    fill_sentinel(ds);
    CHECK(sys4(SYS_SHMCTL, shmid, IPC_STAT, (long)ds, 0) == 0);
    check_tail_sentinel(ds);
    CHECK(ds[10] >= TIME_ATIME_LO && ds[10] <= TIME_ATIME_LO + TIME_TOLERANCE);
    CHECK(ds[11] == TIME_HI);
    CHECK(ds[12] >= TIME_DTIME_LO && ds[12] <= TIME_DTIME_LO + TIME_TOLERANCE);
    CHECK(ds[13] == TIME_HI);
    CHECK(ds[17] == 1u);
    CHECK(ds[18] == 0u);

    // SHM_STAT returns the segment id and the same 84-byte ABI record.
    fill_sentinel(ds);
    CHECK(sys4(SYS_SHMCTL, 0, SHM_STAT, (long)ds, 0) == shmid);
    check_tail_sentinel(ds);
    CHECK(ds[0] == SHM_KEY);
    CHECK(ds[9] == SHM_SIZE);

    check_high_offset_vectors();
    check_high_offset_mmap();
    check_statfs64();
    check_riscv_probes();

    // Numbers omitted from the RISC-V32 Linux syscall table return ENOSYS.
    CHECK(sys4(4, 0, 0, 0, 0) == -38);
    CHECK(sys4(38, 0, 0, 0, 0) == -38);
    CHECK(sys4(79, 0, 0, 0, 0) == -38);
    CHECK(sys4(80, 0, 0, 0, 0) == -38);
    CHECK(sys4(163, 0, 0, 0, 0) == -38);
    CHECK(sys4(164, 0, 0, 0, 0) == -38);
    CHECK(sys4(169, 0, 0, 0, 0) == -38);
    CHECK(sys4(260, 0, 0, 0, 0) == -38);

    // Keep the seccomp filter last so its behavioural probe covers only the
    // final getpid() call while still running every remaining syscall safely.
    check_seccomp_audit_arch();

    write_text("STARRY_RV32_ABI_PASSED\n");
    sleep_forever();
}
