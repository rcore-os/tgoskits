// RV32 userspace ABI probe: SysV shm status layout, wall-clock timestamps,
// and ENOSYS for syscall numbers absent from the RISC-V32 Linux table.
//
// Build with clang + lld from the repository root:
//   clang --target=riscv32-unknown-elf -march=rv32imac -mabi=ilp32 -O2 \
//     -ffreestanding -fno-builtin -fno-stack-protector -fno-pic -nostdlib \
//     -static -fuse-ld=lld -mno-relax -Wl,--no-relax \
//     -Wl,-T,test-suit/starryos/qemu/standard/rv32-abi/linker.ld \
//     -Wl,--build-id=none \
//     -o test-suit/starryos/qemu/standard/rv32-abi/root/init \
//     test-suit/starryos/qemu/standard/rv32-abi/src/main.c

typedef unsigned int u32;

#define SYS_WRITE 64
#define SYS_SHMGET 194
#define SYS_SHMCTL 195
#define SYS_SHMAT 196
#define SYS_SHMDT 197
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

void __attribute__((noreturn)) _start(void) {
    u32 ds[24];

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

    // Numbers omitted from the RISC-V32 Linux syscall table return ENOSYS.
    CHECK(sys4(4, 0, 0, 0, 0) == -38);
    CHECK(sys4(38, 0, 0, 0, 0) == -38);
    CHECK(sys4(79, 0, 0, 0, 0) == -38);
    CHECK(sys4(80, 0, 0, 0, 0) == -38);
    CHECK(sys4(169, 0, 0, 0, 0) == -38);
    CHECK(sys4(260, 0, 0, 0, 0) == -38);

    write_text("STARRY_RV32_ABI_PASSED\n");
    sleep_forever();
}
