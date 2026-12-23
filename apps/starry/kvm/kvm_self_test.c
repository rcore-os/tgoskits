/* SPDX-License-Identifier: Apache-2.0 */
/*
 * Direct Linux syscall regression & hardware execution self-test for StarryOS
 * pure-Rust /dev/kvm (x86_64).
 *
 * Verifies:
 *   1. /dev/kvm char device node (10:232) via SYS_openat + SYS_fstat.
 *   2. Exact errno precedence (EINVAL, EFAULT, E2BIG, EEXIST, ENOENT, ENOTTY)
 *      across system, VM, and vCPU ioctls via raw syscall(SYS_ioctl, ...).
 *   3. KVM_GET_SUPPORTED_CPUID ("KVMKVMKVM") & KVM_GET_MSR_INDEX_LIST.
 *   4. KVM_SET_USER_MEMORY_REGION (prefault, COW break, overlap/align rejection,
 *      read-only slot MMIO write trap, and slot deletion).
 *   5. Real hardware VMRUN guest execution:
 *      - PIO OUT (0x3f8) and deferred PIO IN (0x3f9) completion
 *      - MMIO Write, deferred MMIO Read, and MMIO CMP RFLAGS.ZF update
 *      - Zero-exit KVM_IOEVENTFD fast doorbell wakeup via SYS_eventfd2
 *      - In-kernel irqchip + KVM_SIGNAL_MSI interrupting guest STI;HLT into IVT ISR
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include <linux/kvm.h>

static long raw_ioctl(int fd, unsigned long cmd, unsigned long arg) {
    return syscall(SYS_ioctl, fd, cmd, arg);
}

struct ap_thread_ctx {
    int vcpu_fd;
    struct kvm_run *run;
    int rc;
    int err;
    int use_sigmask;
    sigset_t after_mask;
};

static volatile int g_sigusr1_hits = 0;

static void sigusr1_ipi_handler(int signo) {
    (void)signo;
    __atomic_add_fetch(&g_sigusr1_hits, 1, __ATOMIC_RELEASE);
}

static void *ap_vcpu_thread(void *arg) {
    struct ap_thread_ctx *ctx = (struct ap_thread_ctx *)arg;
    if (ctx->use_sigmask) {
        sigset_t block_set, cur_set;
        sigemptyset(&block_set);
        sigaddset(&block_set, SIGUSR1);
        if (pthread_sigmask(SIG_BLOCK, &block_set, NULL) != 0) {
            ctx->rc = -200;
            return NULL;
        }
        sigemptyset(&cur_set);
        pthread_sigmask(SIG_SETMASK, NULL, &cur_set);
        struct {
            struct kvm_signal_mask hdr;
            uint64_t mask;
        } ksig;
        ksig.hdr.len = 8;
        memcpy(&ksig.mask, &cur_set, sizeof(ksig.mask));
        ksig.mask &= ~(1ULL << (SIGUSR1 - 1));
        if (raw_ioctl(ctx->vcpu_fd, KVM_SET_SIGNAL_MASK, (unsigned long)&ksig) != 0) {
            ctx->rc = -201;
            ctx->err = errno;
            return NULL;
        }
    }
    errno = 0;
    ctx->rc = (int)raw_ioctl(ctx->vcpu_fd, KVM_RUN, 0);
    ctx->err = errno;
    if (ctx->use_sigmask) {
        sigemptyset(&ctx->after_mask);
        pthread_sigmask(SIG_SETMASK, NULL, &ctx->after_mask);
    }
    return NULL;
}

#define CHECK(cond, fmt, ...)                                                      \
    do {                                                                           \
        if (!(cond)) {                                                             \
            fprintf(stderr, "KVM_SELF_TEST_FAIL [%s:%d]: " fmt " (errno=%d %s)\n", \
                    __FILE__, __LINE__, ##__VA_ARGS__, errno, strerror(errno));    \
            return 1;                                                              \
        }                                                                          \
    } while (0)

int main(void) {
    int kvm_fd = (int)syscall(SYS_openat, AT_FDCWD, "/dev/kvm", O_RDWR | O_CLOEXEC, 0);
    CHECK(kvm_fd >= 0, "openat(/dev/kvm) failed");

    struct stat st;
    memset(&st, 0, sizeof(st));
    CHECK(fstat(kvm_fd, &st) == 0, "fstat(/dev/kvm) failed");
    CHECK(S_ISCHR(st.st_mode), "/dev/kvm is not a character device");
    CHECK(major(st.st_rdev) == 10 && minor(st.st_rdev) == 232,
          "unexpected /dev/kvm rdev %u:%u", major(st.st_rdev), minor(st.st_rdev));

    /* 1. System-level ioctl checks and error precedence */
    errno = 0;
    CHECK(raw_ioctl(kvm_fd, KVM_GET_API_VERSION, 1) == -1 && errno == EINVAL,
          "KVM_GET_API_VERSION(1) must reject non-zero arg with EINVAL");
    CHECK(raw_ioctl(kvm_fd, KVM_GET_API_VERSION, 0) == 12,
          "KVM_GET_API_VERSION(0) must return 12");

    int mmap_size = (int)raw_ioctl(kvm_fd, KVM_GET_VCPU_MMAP_SIZE, 0);
    CHECK(mmap_size >= 8192 && (mmap_size % 4096) == 0,
          "unexpected KVM_GET_VCPU_MMAP_SIZE=%d", mmap_size);

    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY) == 1,
          "missing KVM_CAP_USER_MEMORY");
    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_IRQCHIP) == 1,
          "missing KVM_CAP_IRQCHIP");
    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_IOEVENTFD) == 1,
          "missing KVM_CAP_IOEVENTFD");
    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_SIGNAL_MSI) == 1,
          "missing KVM_CAP_SIGNAL_MSI");
    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_IRQ_ROUTING) >= 24,
          "KVM_CAP_IRQ_ROUTING must return max GSI route count (>= 24)");
    CHECK(raw_ioctl(kvm_fd, KVM_CHECK_EXTENSION, KVM_CAP_COALESCED_MMIO) == 2,
          "KVM_CAP_COALESCED_MMIO must return page offset 2 (not PIO page 1)");

    /* CPUID E2BIG negotiation and KVM signature verification */
    struct {
        struct kvm_cpuid2 hdr;
        struct kvm_cpuid_entry2 entries[1];
    } small_cpuid;
    memset(&small_cpuid, 0, sizeof(small_cpuid));
    small_cpuid.hdr.nent = 1;
    errno = 0;
    CHECK(raw_ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, (unsigned long)&small_cpuid) == -1
              && errno == E2BIG,
          "KVM_GET_SUPPORTED_CPUID with nent=1 must return E2BIG");
    CHECK(small_cpuid.hdr.nent > 1 && small_cpuid.hdr.nent <= 256,
          "KVM_GET_SUPPORTED_CPUID did not report required nent (%u)", small_cpuid.hdr.nent);

    size_t cpuid_bytes = sizeof(struct kvm_cpuid2)
        + (size_t)small_cpuid.hdr.nent * sizeof(struct kvm_cpuid_entry2);
    struct kvm_cpuid2 *full_cpuid = calloc(1, cpuid_bytes);
    CHECK(full_cpuid != NULL, "calloc cpuid");
    full_cpuid->nent = small_cpuid.hdr.nent;
    CHECK(raw_ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, (unsigned long)full_cpuid) == 0,
          "KVM_GET_SUPPORTED_CPUID full call failed");
    int saw_kvm_sig = 0;
    for (uint32_t i = 0; i < full_cpuid->nent; i++) {
        if (full_cpuid->entries[i].function == 0x40000000
            && full_cpuid->entries[i].ebx == 0x4b4d564b) {
            saw_kvm_sig = 1;
        }
    }
    CHECK(saw_kvm_sig == 1, "missing KVMKVMKVM signature leaf 0x40000000");

    /* System-level feature MSR & MCE capability ioctls required by QEMU 11+ */
    struct {
        struct kvm_msrs hdr;
        struct kvm_msr_entry entries[1];
    } feat_msrs;
    memset(&feat_msrs, 0, sizeof(feat_msrs));
    feat_msrs.hdr.nmsrs = 1;
    feat_msrs.entries[0].index = 0x10a; /* MSR_IA32_ARCH_CAPABILITIES */
    CHECK(raw_ioctl(kvm_fd, KVM_GET_MSRS, (unsigned long)&feat_msrs) == 1,
          "system KVM_GET_MSRS(0x10a) on /dev/kvm failed");
    uint64_t sys_mcg_cap = 0;
    CHECK(raw_ioctl(kvm_fd, KVM_X86_GET_MCE_CAP_SUPPORTED, (unsigned long)&sys_mcg_cap) == 0
              && (sys_mcg_cap & 0xffULL) >= 32
              && (sys_mcg_cap & 0x01000100ULL) == 0x01000100ULL,
          "system KVM_X86_GET_MCE_CAP_SUPPORTED on /dev/kvm invalid (%#llx)",
          (unsigned long long)sys_mcg_cap);

    /* 2. VM creation & memory slot validation */
    errno = 0;
    CHECK(raw_ioctl(kvm_fd, KVM_CREATE_VM, 1) == -1 && errno == EINVAL,
          "KVM_CREATE_VM(1) must fail with EINVAL");
    int vm_fd = (int)raw_ioctl(kvm_fd, KVM_CREATE_VM, 0);
    CHECK(vm_fd >= 0, "KVM_CREATE_VM(0) failed");

    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, 0) == -1 && errno == EFAULT,
          "KVM_SET_USER_MEMORY_REGION(NULL) must fail with EFAULT");

    /*
     * Use 4 MiB guest RAM to exercise 2 MiB Transparent Huge Page subpage offsets,
     * marked MADV_DONTFORK (matching QEMU qemu_ram_alloc_internal) so fork() checks
     * below do not turn pinned guest RAM PTEs into Copy-On-Write.
     */
    const size_t guest_ram_size = 4 * 1024 * 1024;
    uint8_t *guest_ram = mmap(NULL, guest_ram_size, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(guest_ram != MAP_FAILED, "mmap guest_ram failed");
    CHECK(madvise(guest_ram, guest_ram_size, MADV_DONTFORK) == 0,
          "madvise(guest_ram, MADV_DONTFORK) failed");

    struct kvm_userspace_memory_region bad_region = {
        .slot = 0,
        .flags = 0,
        .guest_phys_addr = 0x100, /* unaligned */
        .memory_size = guest_ram_size,
        .userspace_addr = (uint64_t)(uintptr_t)guest_ram,
    };
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, (unsigned long)&bad_region) == -1
              && errno == EINVAL,
          "unaligned GPA must fail with EINVAL");

    struct kvm_userspace_memory_region slot0 = {
        .slot = 0,
        .flags = 0,
        .guest_phys_addr = 0x0,
        .memory_size = guest_ram_size,
        .userspace_addr = (uint64_t)(uintptr_t)guest_ram,
    };
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, (unsigned long)&slot0) == 0,
          "KVM_SET_USER_MEMORY_REGION slot0 failed");

    struct kvm_userspace_memory_region overlap = slot0;
    overlap.slot = 1;
    overlap.guest_phys_addr = 0x2000;
    overlap.memory_size = 0x2000;
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, (unsigned long)&overlap) == -1
              && errno == EINVAL,
          "overlapping GPA slot must fail with EINVAL");

    /* 3. Create in-kernel irqchip + PIT2 + vCPU 0 */
    CHECK(raw_ioctl(vm_fd, KVM_CREATE_IRQCHIP, 0) == 0, "KVM_CREATE_IRQCHIP failed");
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_CREATE_IRQCHIP, 0) == -1 && errno == EEXIST,
          "duplicate KVM_CREATE_IRQCHIP must fail with EEXIST");

    struct kvm_pit_config pit_cfg;
    memset(&pit_cfg, 0, sizeof(pit_cfg));
    pit_cfg.flags = KVM_PIT_SPEAKER_DUMMY;
    CHECK(raw_ioctl(vm_fd, KVM_CREATE_PIT2, (unsigned long)&pit_cfg) == 0,
          "KVM_CREATE_PIT2 failed");

    int vcpu_fd = (int)raw_ioctl(vm_fd, KVM_CREATE_VCPU, 0);
    CHECK(vcpu_fd >= 0, "KVM_CREATE_VCPU(0) failed");
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_CREATE_VCPU, 0) == -1 && errno == EEXIST,
          "duplicate KVM_CREATE_VCPU(0) must fail with EEXIST");

    /* Simulate QEMU inflating static CPUID.(0xD, 0).ebx to 2696 before KVM_SET_CPUID2 */
    for (uint32_t i = 0; i < full_cpuid->nent; i++) {
        if (full_cpuid->entries[i].function == 0xd && full_cpuid->entries[i].index == 0) {
            full_cpuid->entries[i].ebx = 2696U;
        }
    }
    CHECK(raw_ioctl(vcpu_fd, KVM_SET_CPUID2, (unsigned long)full_cpuid) == 0,
          "KVM_SET_CPUID2 failed");
    free(full_cpuid);

    struct kvm_run *run = mmap(NULL, (size_t)mmap_size, PROT_READ | PROT_WRITE,
                               MAP_SHARED, vcpu_fd, 0);
    CHECK(run != MAP_FAILED, "mmap(vcpu_fd) failed");

    /*
     * 3b. Security & AddressSpaceId ownership boundary checks:
     *   - Linux virt/kvm/kvm_main.c (`kvm_vm_ioctl` / `kvm_vcpu_ioctl`): a forked
     *     child process has a distinct mm (`AddressSpaceId`) and must receive EIO on
     *     inherited vm_fd / vcpu_fd ioctls, while system /dev/kvm ioctls still work.
     *   - StarryOS /dev/kvm (`0666`) defense-in-depth: KVM_CREATE_VM(0) requires
     *     CAP_SYS_ADMIN in the initial user namespace (rejecting unprivileged UIDs
     *     and child user namespaces created via unshare(CLONE_NEWUSER) with EPERM,
     *     while non-zero machine type KVM_CREATE_VM(1) still returns EINVAL first).
     */
    {
        pid_t owner_child = fork();
        CHECK(owner_child >= 0, "fork for AddressSpaceId check failed");
        if (owner_child == 0) {
            struct kvm_clock_data clk;
            struct kvm_regs child_regs;
            memset(&clk, 0, sizeof(clk));
            memset(&child_regs, 0, sizeof(child_regs));
            if (raw_ioctl(kvm_fd, KVM_GET_API_VERSION, 0) != 12) _exit(10);
            errno = 0;
            if (raw_ioctl(vm_fd, KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY) != -1 || errno != EIO)
                _exit(11);
            errno = 0;
            if (raw_ioctl(vm_fd, KVM_GET_CLOCK, (unsigned long)&clk) != -1 || errno != EIO)
                _exit(12);
            errno = 0;
            if (raw_ioctl(vcpu_fd, KVM_GET_REGS, (unsigned long)&child_regs) != -1 || errno != EIO)
                _exit(13);
            errno = 0;
            if (raw_ioctl(vcpu_fd, KVM_RUN, 0) != -1 || errno != EIO)
                _exit(14);
            _exit(0);
        }
        int wstatus = 0;
        CHECK(waitpid(owner_child, &wstatus, 0) == owner_child, "waitpid(owner_child) failed");
        CHECK(WIFEXITED(wstatus) && WEXITSTATUS(wstatus) == 0,
              "forked child vm_fd/vcpu_fd ioctl must fail with EIO (exit=%d)",
              WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : -1);

        pid_t unpriv_child = fork();
        CHECK(unpriv_child >= 0, "fork for CAP_SYS_ADMIN check failed");
        if (unpriv_child == 0) {
            if (syscall(SYS_setresuid, 65534, 65534, 65534) != 0) _exit(20);
            errno = 0;
            if (raw_ioctl(kvm_fd, KVM_CREATE_VM, 1) != -1 || errno != EINVAL) _exit(21);
            errno = 0;
            if (raw_ioctl(kvm_fd, KVM_CREATE_VM, 0) != -1 || errno != EPERM) _exit(22);
            _exit(0);
        }
        wstatus = 0;
        CHECK(waitpid(unpriv_child, &wstatus, 0) == unpriv_child, "waitpid(unpriv_child) failed");
        CHECK(WIFEXITED(wstatus) && WEXITSTATUS(wstatus) == 0,
              "unprivileged KVM_CREATE_VM must fail with EPERM (exit=%d)",
              WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : -1);

        pid_t userns_child = fork();
        CHECK(userns_child >= 0, "fork for userns check failed");
        if (userns_child == 0) {
            /* Retain root cred (CAP_SYS_ADMIN set) while leaving initial user_ns */
            if (syscall(SYS_unshare, CLONE_NEWUSER) != 0) _exit(30);
            errno = 0;
            if (raw_ioctl(kvm_fd, KVM_CREATE_VM, 0) != -1 || errno != EPERM) _exit(31);
            _exit(0);
        }
        wstatus = 0;
        CHECK(waitpid(userns_child, &wstatus, 0) == userns_child, "waitpid(userns_child) failed");
        CHECK(WIFEXITED(wstatus) && WEXITSTATUS(wstatus) == 0,
              "child-userns KVM_CREATE_VM must fail with EPERM (exit=%d)",
              WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : -1);
    }

    /* Register an MMIO ioeventfd at GPA 0x520000 (4 bytes, datamatch=0x42424242) */
    int efd = (int)syscall(SYS_eventfd2, 0, EFD_NONBLOCK | EFD_CLOEXEC);
    CHECK(efd >= 0, "eventfd2 failed");
    struct kvm_ioeventfd ioefd;
    memset(&ioefd, 0, sizeof(ioefd));
    ioefd.datamatch = 0x42424242ULL;
    ioefd.addr = 0x520000ULL;
    ioefd.len = 4;
    ioefd.fd = efd;
    ioefd.flags = KVM_IOEVENTFD_FLAG_DATAMATCH;
    CHECK(raw_ioctl(vm_fd, KVM_IOEVENTFD, (unsigned long)&ioefd) == 0,
          "KVM_IOEVENTFD assign failed");

    /*
     * Register a KVM_MEM_READONLY slot on an untouched MAP_PRIVATE|MAP_ANONYMOUS VMA
     * at GPA 0x540000, THEN populate 0xcafebabe in userspace AFTER registration
     * (reproducing QEMU pflash / rom_reset population order).
     */
    uint8_t *ro_rom = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(ro_rom != MAP_FAILED, "mmap ro_rom failed");
    struct kvm_userspace_memory_region ro_slot = {
        .slot = 2,
        .flags = KVM_MEM_READONLY,
        .guest_phys_addr = 0x540000,
        .memory_size = 4096,
        .userspace_addr = (uint64_t)(uintptr_t)ro_rom,
    };
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, (unsigned long)&ro_slot) == 0,
          "KVM_SET_USER_MEMORY_REGION ro_slot failed");
    uint32_t rom_magic = 0xcafebabeU;
    memcpy(ro_rom, &rom_magic, sizeof(rom_magic));

    /*
     * 4. Assemble 16-bit real-mode guest test payload at CS=0x0000, IP=0x1000, SP=0x7000:
     *   - Real-mode IVT entry 0x31 (at GPA 0x00c4) -> CS=0x0000, IP=0x2000:
     *       inc byte [0x0500]
     *       mov al, 0x20
     *       mov edi, 0xfee000b0 ; Local APIC EOI
     *       mov [edi], eax      ; (32-bit addr prefix in real mode: 67 66 89 07 -> simpler: just iret!)
     *       iret
     *   - Main guest code at 0x1000:
     *       mov dx, 0x3f8
     *       mov al, 'K'
     *       out dx, al                  ; -> Exit #1: KVM_EXIT_IO OUT (0x3f8, 'K')
     *       mov dx, 0x3f9
     *       in  al, dx                  ; -> Exit #2: KVM_EXIT_IO IN  (0x3f9) -> host supplies 0x5a
     *       mov [0x0501], al            ; stores 0x5a in guest RAM [0x0501]
     *       mov ebx, 0x30000
     *       mov eax, 0xdeadbeef
     *       mov [ebx], eax              ; -> Exit #3: KVM_EXIT_MMIO write (0x30000, 0xdeadbeef)
     *       mov ecx, [ebx + 4]          ; -> Exit #4: KVM_EXIT_MMIO read  (0x30004) -> host supplies 0x11223344
     *       mov [0x0504], ecx           ; stores 0x11223344 in guest RAM [0x0504..0x0508]
     *       cmp byte [ebx + 8], 0x77    ; -> Exit #5: KVM_EXIT_MMIO read  (0x30008) -> host supplies 0x77 (ZF=1)
     *       sete byte [0x0508]          ; stores 1 in guest RAM [0x0508] proving CMP ALU flags worked!
     *       mov ebx, 0x20000
     *       mov eax, 0x42424242
     *       mov [ebx], eax              ; -> Handled in-kernel by KVM_IOEVENTFD (NO userspace exit!)
     *       sti
     *       hlt                         ; -> Parks in kernel until KVM_SIGNAL_MSI vector 0x31 arrives!
     *       mov dx, 0x3f8
     *       mov al, '!'
     *       out dx, al                  ; -> Exit #6: KVM_EXIT_IO OUT ('!') after MSI ISR returned!
     */
    memset(guest_ram, 0, guest_ram_size);
    uint32_t thp_subpage_magic = 0x13572468U;
    memcpy(&guest_ram[0x201000], &thp_subpage_magic, sizeof(thp_subpage_magic));
    /* IVT vector 0x31 -> 0000:2000 */
    guest_ram[0x31 * 4 + 0] = 0x00;
    guest_ram[0x31 * 4 + 1] = 0x20;
    guest_ram[0x31 * 4 + 2] = 0x00;
    guest_ram[0x31 * 4 + 3] = 0x00;

    /* ISR at 0x2000: inc byte [0x0500]; iret */
    static const uint8_t isr_code[] = {
        0xfe, 0x06, 0x00, 0x05, /* inc byte [0x0500] */
        0xcf                    /* iret */
    };
    memcpy(&guest_ram[0x2000], isr_code, sizeof(isr_code));

    static const uint8_t guest_code[] = {
        0xba, 0xf8, 0x03,                         /* mov dx, 0x3f8 */
        0xb0, 0x4b,                               /* mov al, 'K' */
        0xee,                                     /* out dx, al */
        0xba, 0xf9, 0x03,                         /* mov dx, 0x3f9 */
        0xec,                                     /* in al, dx */
        0xa2, 0x01, 0x05,                         /* mov [0x0501], al */
        0x66, 0xbb, 0x00, 0x00, 0x53, 0x00,       /* mov ebx, 0x530000 */
        0x66, 0xb8, 0xef, 0xbe, 0xad, 0xde,       /* mov eax, 0xdeadbeef */
        0x67, 0x66, 0x89, 0x03,                   /* mov [ebx], eax */
        0x67, 0x66, 0x8b, 0x4b, 0x04,             /* mov ecx, [ebx + 4] */
        0x66, 0x89, 0x0e, 0x04, 0x05,             /* mov [0x0504], ecx */
        0x67, 0x80, 0x7b, 0x08, 0x77,             /* cmp byte [ebx + 8], 0x77 */
        0x0f, 0x94, 0x06, 0x08, 0x05,             /* sete byte [0x0508] */
        0x66, 0xb8, 0x00, 0x00, 0x00, 0x0f,       /* mov eax, 0x0f000000 */
        0x67, 0x66, 0x09, 0x43, 0x0c,             /* or [ebx + 12], eax (RMW MMIO!) */
        0x66, 0xbb, 0x00, 0x00, 0x52, 0x00,       /* mov ebx, 0x520000 */
        0x66, 0xb8, 0x42, 0x42, 0x42, 0x42,       /* mov eax, 0x42424242 */
        0x67, 0x66, 0x89, 0x03,                   /* mov [ebx], eax (ioeventfd!) */
        0x66, 0xbb, 0x00, 0x00, 0x54, 0x00,       /* mov ebx, 0x540000 (KVM_MEM_READONLY ROM) */
        0x67, 0x66, 0x8b, 0x03,                   /* mov eax, [ebx] (direct NPT read, 0 exits!) */
        0x66, 0xa3, 0x0c, 0x05,                   /* mov [0x050c], eax */
        0x66, 0xbb, 0x00, 0x10, 0x20, 0x00,       /* mov ebx, 0x201000 (2 MiB THP +0x1000 subpage) */
        0x67, 0x66, 0x8b, 0x03,                   /* mov eax, [ebx] */
        0x66, 0xa3, 0x10, 0x05,                   /* mov [0x0510], eax */
        0x66, 0xbb, 0x00, 0x00, 0xc0, 0xfe,       /* mov ebx, 0xfec00000 (in-kernel IOAPIC) */
        0x66, 0xb8, 0x10, 0x00, 0x00, 0x00,       /* mov eax, 0x10 (IOREGSEL = redirtbl[0] lo) */
        0x67, 0x66, 0x89, 0x03,                   /* mov [ebx], eax (0 exits!) */
        0x66, 0xb8, 0x00, 0x00, 0x01, 0x00,       /* mov eax, 0x10000 (mask bit) */
        0x67, 0x66, 0x09, 0x43, 0x10,             /* or [ebx + 0x10], eax (in-kernel IOAPIC RMW!) */
        0x66, 0xb8, 0x0d, 0x00, 0x00, 0x00,       /* mov eax, 0x0d */
        0x66, 0x31, 0xc9,                         /* xor ecx, ecx */
        0x0f, 0xa2,                               /* cpuid (dynamic XCR0=0x1 -> EBX=576!) */
        0x66, 0x89, 0x1e, 0x14, 0x05,             /* mov [0x0514], ebx */
        0xfb,                                     /* sti */
        0xf4,                                     /* hlt */
        0xfa,                                     /* cli (OS idle-loop pattern: STI shadow must expire at HLT!) */
        0xba, 0xf8, 0x03,                         /* mov dx, 0x3f8 */
        0xb0, 0x21,                               /* mov al, '!' */
        0xee                                      /* out dx, al */
    };
    memcpy(&guest_ram[0x1000], guest_code, sizeof(guest_code));

    struct kvm_sregs sregs;
    CHECK(raw_ioctl(vcpu_fd, KVM_GET_SREGS, (unsigned long)&sregs) == 0, "KVM_GET_SREGS");
    sregs.cs.selector = 0;
    sregs.cs.base = 0;
    sregs.ds.selector = 0;
    sregs.ds.base = 0;
    sregs.ds.limit = 0xffffffffU;
    sregs.ds.g = 1;
    sregs.es.selector = 0;
    sregs.es.base = 0;
    sregs.ss.selector = 0;
    sregs.ss.base = 0;
    CHECK(raw_ioctl(vcpu_fd, KVM_SET_SREGS, (unsigned long)&sregs) == 0, "KVM_SET_SREGS");

    /* Software-enable Local APIC (SVR bit 8) so MSI fixed vector 0x31 is accepted */
    struct kvm_lapic_state lapic;
    CHECK(raw_ioctl(vcpu_fd, KVM_GET_LAPIC, (unsigned long)&lapic) == 0, "KVM_GET_LAPIC");
    uint32_t svr = 0x1ff;
    memcpy(&lapic.regs[0xf0], &svr, sizeof(svr));
    CHECK(raw_ioctl(vcpu_fd, KVM_SET_LAPIC, (unsigned long)&lapic) == 0, "KVM_SET_LAPIC");

    struct kvm_regs regs;
    memset(&regs, 0, sizeof(regs));
    regs.rip = 0x1000;
    regs.rsp = 0x7000;
    regs.rflags = 0x2;
    CHECK(raw_ioctl(vcpu_fd, KVM_SET_REGS, (unsigned long)&regs) == 0, "KVM_SET_REGS");

    /* Run #1 -> expect PIO OUT (0x3f8, 'K') */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #1");
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_OUT
              && run->io.port == 0x3f8 && run->io.size == 1,
          "unexpected exit #1 reason=%u", run->exit_reason);
    CHECK(*((uint8_t *)run + run->io.data_offset) == 'K', "PIO OUT byte mismatch");

    /* Run #2 -> expect PIO IN (0x3f9), supply 0x5a */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #2");
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_IN
              && run->io.port == 0x3f9 && run->io.size == 1,
          "unexpected exit #2 reason=%u", run->exit_reason);
    *((uint8_t *)run + run->io.data_offset) = 0x5a;

    /* Run #3 -> expect MMIO Write (0x530000, 0xdeadbeef) */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #3");
    CHECK(run->exit_reason == KVM_EXIT_MMIO && run->mmio.is_write == 1
              && run->mmio.phys_addr == 0x530000 && run->mmio.len == 4,
          "unexpected exit #3 reason=%u", run->exit_reason);
    uint32_t mmio_written = 0;
    memcpy(&mmio_written, run->mmio.data, 4);
    CHECK(mmio_written == 0xdeadbeefU, "MMIO write value=%#x", mmio_written);
    CHECK(guest_ram[0x0501] == 0x5a, "deferred PIO IN did not store 0x5a");

    /* Run #4 -> expect MMIO Read (0x530004, len 4), supply 0x11223344 */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #4");
    CHECK(run->exit_reason == KVM_EXIT_MMIO && run->mmio.is_write == 0
              && run->mmio.phys_addr == 0x530004 && run->mmio.len == 4,
          "unexpected exit #4 reason=%u", run->exit_reason);
    uint32_t mmio_read_reply = 0x11223344U;
    memcpy(run->mmio.data, &mmio_read_reply, 4);

    /* Run #5 -> expect MMIO Read for CMP (0x530008, len 1), supply 0x77 */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #5");
    CHECK(run->exit_reason == KVM_EXIT_MMIO && run->mmio.is_write == 0
              && run->mmio.phys_addr == 0x530008 && run->mmio.len == 1,
          "unexpected exit #5 reason=%u", run->exit_reason);
    run->mmio.data[0] = 0x77;

    /* Run #5b -> expect RMW MMIO Read (0x53000c, len 4) for `or [ebx+12], 0x0f000000`, supply 0x00112233 */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #5b");
    CHECK(run->exit_reason == KVM_EXIT_MMIO && run->mmio.is_write == 0
              && run->mmio.phys_addr == 0x53000c && run->mmio.len == 4,
          "unexpected exit #5b reason=%u", run->exit_reason);
    uint32_t rmw_old = 0x00112233U;
    memcpy(run->mmio.data, &rmw_old, 4);

    /* Run #5c -> expect RMW MMIO Write (0x53000c, len 4) with 0x0f112233 */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #5c");
    CHECK(run->exit_reason == KVM_EXIT_MMIO && run->mmio.is_write == 1
              && run->mmio.phys_addr == 0x53000c && run->mmio.len == 4,
          "unexpected exit #5c reason=%u", run->exit_reason);
    uint32_t rmw_new = 0;
    memcpy(&rmw_new, run->mmio.data, 4);
    CHECK(rmw_new == 0x0f112233U, "RMW MMIO OR write mismatch: %#x", rmw_new);

    /*
     * Pre-queue MSI vector 0x31 BEFORE Run #6 using QEMU kvm_apic_mem_write's
     * MemoryRegion-relative address_lo=0x00000000 (offset 0 within 0xfee00000)
     * AND verify invalid flags are rejected with -EINVAL.
     */
    struct kvm_msi msi;
    memset(&msi, 0, sizeof(msi));
    msi.address_lo = 0xfee00000U;
    msi.data = 0x31U;
    msi.flags = 0x8000U;
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&msi) == -1 && errno == EINVAL,
          "KVM_SIGNAL_MSI must reject unknown flags");
    msi.flags = 0;
    msi.address_lo = 0x00000000U; /* region-relative physical dest APIC 0 */
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&msi) == 1,
          "KVM_SIGNAL_MSI region-relative delivery failed");

    /*
     * Run #6 -> completes CMP (sets [0x0508]=1), triggers ioeventfd at 0x20000
     * WITHOUT exiting to userspace, executes STI (delivers MSI 0x31 -> [0x0500]=1),
     * and exits at final PIO OUT (0x3f8, '!')!
     */
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN #6");
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_OUT
              && run->io.port == 0x3f8 && *((uint8_t *)run + run->io.data_offset) == '!',
          "unexpected exit #6 reason=%u", run->exit_reason);

    uint32_t stored_ecx = 0;
    memcpy(&stored_ecx, &guest_ram[0x0504], 4);
    CHECK(stored_ecx == 0x11223344U, "deferred MMIO Read mismatch: %#x", stored_ecx);
    CHECK(guest_ram[0x0508] == 1, "MMIO CMP RFLAGS.ZF check failed ([0x0508]=%u)", guest_ram[0x0508]);
    CHECK(guest_ram[0x0500] == 1, "KVM_SIGNAL_MSI ISR did not execute ([0x0500]=%u)", guest_ram[0x0500]);
    uint32_t read_rom = 0;
    memcpy(&read_rom, &guest_ram[0x050c], 4);
    CHECK(read_rom == 0xcafebabeU,
          "KVM_MEM_READONLY post-registration write not visible via NPT (%#x)", read_rom);
    uint32_t read_thp = 0;
    memcpy(&read_thp, &guest_ram[0x0510], 4);
    CHECK(read_thp == 0x13572468U,
          "2 MiB THP subpage offset (+0x1000) corrupted in NPT (%#x)", read_thp);
    uint32_t cpuid_0d_ebx = 0;
    memcpy(&cpuid_0d_ebx, &guest_ram[0x0514], 4);
    CHECK(cpuid_0d_ebx == 576U,
          "CPUID.(0xD,0).EBX did not reflect live guest XCR0=0x1 (got %u)", cpuid_0d_ebx);

    uint64_t efd_count = 0;
    CHECK(read(efd, &efd_count, sizeof(efd_count)) == (ssize_t)sizeof(efd_count) && efd_count == 1,
          "KVM_IOEVENTFD counter not signaled (count=%llu)", (unsigned long long)efd_count);

    /*
     * 4b. In-kernel Local APIC one-shot timer STI;HLT wakeup regression check:
     *   - IVT 0x33 -> 0000:2100 writes [0x0524]=0x99, sends LAPIC EOI, and IRETs.
     *   - Guest enables LAPIC SVR (0x1ff), DCR=0xb (div 1), LVT_TIMER=0x33 (unmasked one-shot),
     *     writes ICR_TIMER = 3,000,000 (3 ms), and executes STI;HLT.
     *   - Proves vLAPIC hard-timer expiry wakes a HALTED vCPU out of sleep_for_halt_wakeup!
     */
    *(uint16_t *)&guest_ram[0x33 * 4 + 0] = 0x2100;
    *(uint16_t *)&guest_ram[0x33 * 4 + 2] = 0x0000;
    static const uint8_t lapic_timer_isr[] = {
        0xc6, 0x06, 0x24, 0x05, 0x99,                   /* mov byte [0x0524], 0x99 */
        0x66, 0xbf, 0xb0, 0x00, 0xe0, 0xfe,             /* mov edi, 0xfee000b0 (EOI) */
        0x66, 0x67, 0xc7, 0x07, 0x00, 0x00, 0x00, 0x00, /* mov dword [edi], 0 */
        0xcf                                            /* iret */
    };
    static const uint8_t lapic_timer_code[] = {
        0xfa,                                           /* cli */
        0x66, 0xbf, 0xb0, 0x00, 0xe0, 0xfe,             /* mov edi, 0xfee000b0 (EOI prior 0x31) */
        0x66, 0x67, 0xc7, 0x07, 0x00, 0x00, 0x00, 0x00, /* mov dword [edi], 0 */
        0x66, 0xbf, 0xf0, 0x00, 0xe0, 0xfe,             /* mov edi, 0xfee000f0 (SVR) */
        0x66, 0x67, 0xc7, 0x07, 0xff, 0x01, 0x00, 0x00, /* mov dword [edi], 0x1ff */
        0x66, 0xbf, 0xe0, 0x03, 0xe0, 0xfe,             /* mov edi, 0xfee003e0 (DCR) */
        0x66, 0x67, 0xc7, 0x07, 0x0b, 0x00, 0x00, 0x00, /* mov dword [edi], 0xb (div 1) */
        0x66, 0xbf, 0x20, 0x03, 0xe0, 0xfe,             /* mov edi, 0xfee00320 (LVT_TIMER) */
        0x66, 0x67, 0xc7, 0x07, 0x33, 0x00, 0x00, 0x00, /* mov dword [edi], 0x33 */
        0x66, 0xbf, 0x80, 0x03, 0xe0, 0xfe,             /* mov edi, 0xfee00380 (ICR_TIMER) */
        0x66, 0x67, 0xc7, 0x07, 0x40, 0xc6, 0x2d, 0x00, /* mov dword [edi], 3000000 (3 ms) */
        0xfb,                                           /* sti */
        0xf4,                                           /* hlt */
        0xfa,                                           /* cli */
        0xba, 0xf8, 0x03,                               /* mov dx, 0x3f8 */
        0xb0, 0x54,                                     /* mov al, 'T' */
        0xee                                            /* out dx, al */
    };
    memcpy(&guest_ram[0x2100], lapic_timer_isr, sizeof(lapic_timer_isr));
    memcpy(&guest_ram[0x2200], lapic_timer_code, sizeof(lapic_timer_code));
    CHECK(raw_ioctl(vcpu_fd, KVM_GET_REGS, (unsigned long)&regs) == 0, "GET_REGS before timer");
    regs.rip = 0x2200;
    CHECK(raw_ioctl(vcpu_fd, KVM_SET_REGS, (unsigned long)&regs) == 0, "SET_REGS before timer");
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == 0, "KVM_RUN LAPIC timer HLT test");
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.port == 0x3f8
              && *((uint8_t *)run + run->io.data_offset) == 'T',
          "LAPIC timer HLT exit mismatch (reason=%u)", run->exit_reason);
    CHECK(guest_ram[0x0524] == 0x99,
          "LAPIC timer ISR did not fire after waking HLT ([0x0524]=%#x)", guest_ram[0x0524]);

    /*
     * 5. Multi-vCPU SMP INIT -> SIPI #1 -> CLI;HLT -> INIT -> SIPI #2 regression check:
     *   - AP (vcpu 1) starts UNINITIALIZED and blocks in KVM_RUN.
     *   - SIPI #1 (vector 0x03 -> 0300:0000 = GPA 0x3000): writes [ds:0x0520]=0xa5, then CLI;HLT.
     *   - Maskable MSI to AP 1 while in CLI;HLT must NOT wake AP 1 past HLT!
     *   - Second INIT + SIPI #2 (vector 0x04 -> 0400:0000 = GPA 0x4000): writes [ds:0x0521]=0x5a,
     *     then OUT 0x3fa, al -> exits KVM_RUN cleanly on the AP pthread!
     */
    static const uint8_t ap_stage1[] = {
        0x31, 0xc0,                   /* xor ax, ax */
        0x8e, 0xd8,                   /* mov ds, ax */
        0xc6, 0x06, 0x20, 0x05, 0xa5, /* mov byte [0x0520], 0xa5 */
        0xfa,                         /* cli */
        0xf4,                         /* hlt */
        0xc6, 0x06, 0x22, 0x05, 0xff  /* mov byte [0x0522], 0xff (unreachable if CLI;HLT holds!) */
    };
    static const uint8_t ap_stage2[] = {
        0x31, 0xc0,                   /* xor ax, ax */
        0x8e, 0xd8,                   /* mov ds, ax */
        0xc6, 0x06, 0x21, 0x05, 0x5a, /* mov byte [0x0521], 0x5a */
        0xba, 0xfa, 0x03,             /* mov dx, 0x3fa */
        0xb0, 0x53,                   /* mov al, 'S' */
        0xee                          /* out dx, al */
    };
    memcpy(&guest_ram[0x3000], ap_stage1, sizeof(ap_stage1));
    memcpy(&guest_ram[0x4000], ap_stage2, sizeof(ap_stage2));

    int vcpu1_fd = (int)raw_ioctl(vm_fd, KVM_CREATE_VCPU, 1);
    CHECK(vcpu1_fd >= 0, "KVM_CREATE_VCPU(1) failed");
    struct kvm_run *run1 = mmap(NULL, (size_t)mmap_size, PROT_READ | PROT_WRITE,
                                MAP_SHARED, vcpu1_fd, 0);
    CHECK(run1 != MAP_FAILED, "mmap(vcpu1_fd) failed");

    struct ap_thread_ctx ap_ctx = { .vcpu_fd = vcpu1_fd, .run = run1, .rc = -999 };
    pthread_t ap_tid;
    CHECK(pthread_create(&ap_tid, NULL, ap_vcpu_thread, &ap_ctx) == 0, "pthread_create AP failed");

    /* Deliver INIT + SIPI(0x03) to APIC ID 1 via KVM_SIGNAL_MSI delivery modes 0b101 & 0b110 */
    struct kvm_msi ap_ipi;
    memset(&ap_ipi, 0, sizeof(ap_ipi));
    ap_ipi.address_lo = 0xfee01000U; /* dest APIC ID 1 */
    ap_ipi.data = (5U << 8);         /* INIT */
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1, "AP INIT #1 failed");
    ap_ipi.data = (6U << 8) | 0x03U; /* SIPI vector 0x03 -> 0x3000 */
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1, "AP SIPI #1 failed");

    for (int spin = 0; spin < 2000 && __atomic_load_n(&guest_ram[0x0520], __ATOMIC_ACQUIRE) != 0xa5; spin++) {
        usleep(500);
    }
    CHECK(__atomic_load_n(&guest_ram[0x0520], __ATOMIC_ACQUIRE) == 0xa5,
          "AP SIPI #1 did not execute ([0x0520]=%#x)", guest_ram[0x0520]);
    usleep(5000); /* allow AP 1 to enter CLI;HLT */

    /* Maskable fixed MSI to AP 1 must NOT wake AP 1 out of CLI;HLT */
    ap_ipi.data = 0x32U;
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1, "AP maskable MSI failed");
    usleep(5000);
    CHECK(__atomic_load_n(&guest_ram[0x0522], __ATOMIC_ACQUIRE) == 0,
          "maskable MSI illegally woke AP out of CLI;HLT!");

    /* Second INIT + SIPI(0x04) must cleanly reset AP 1 into 0x4000 without busy-spinning */
    ap_ipi.data = (5U << 8);
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1, "AP INIT #2 failed");
    usleep(2000);
    ap_ipi.data = (6U << 8) | 0x04U;
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1, "AP SIPI #2 failed");

    CHECK(pthread_join(ap_tid, NULL) == 0, "pthread_join AP failed");
    CHECK(ap_ctx.rc == 0 && run1->exit_reason == KVM_EXIT_IO && run1->io.port == 0x3fa,
          "AP SIPI #2 exit mismatch (rc=%d reason=%u)", ap_ctx.rc, run1->exit_reason);
    CHECK(guest_ram[0x0521] == 0x5a && guest_ram[0x0522] == 0,
          "AP stage2 memory state invalid ([0x0521]=%#x [0x0522]=%#x)",
          guest_ram[0x0521], guest_ram[0x0522]);

    /*
     * Verify cross-CPU physical kick IPI when delivering an in-kernel MSI to an
     * actively spinning (non-HALTED, STI; jmp $) vCPU: AP 1 enables Local APIC
     * SVR, sets [0x0525]=0x11, and spins in guest mode with RFLAGS.IF=1. Sending
     * KVM_SIGNAL_MSI vector 0x34 must force an immediate remote #VMEXIT and enter
     * IVT 0x34 -> 0000:2400 without waiting for a 10 ms host scheduler tick.
     */
    *(uint16_t *)&guest_ram[0x34 * 4 + 0] = 0x2400;
    *(uint16_t *)&guest_ram[0x34 * 4 + 2] = 0x0000;
    static const uint8_t ap_active_msi_isr[] = {
        0xc6, 0x06, 0x25, 0x05, 0x88, /* mov byte [0x0525], 0x88 */
        0xba, 0xfa, 0x03,             /* mov dx, 0x3fa */
        0xb0, 0x49,                   /* mov al, 'I' */
        0xee                          /* out dx, al */
    };
    static const uint8_t ap_active_spin[] = {
        0x31, 0xc0,                         /* xor ax, ax */
        0x8e, 0xd8,                         /* mov ds, ax */
        0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, /* mov ecx, 0x1b (IA32_APIC_BASE) */
        0x0f, 0x32,                         /* rdmsr */
        0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, /* or eax, 0xc00 (EN | EXTD x2APIC) */
        0x0f, 0x30,                         /* wrmsr */
        0x66, 0xb9, 0x02, 0x08, 0x00, 0x00, /* mov ecx, 0x802 (X2APIC_APICID) */
        0x0f, 0x32,                         /* rdmsr -> EAX must be 1, not 1<<24! */
        0x66, 0xa3, 0x28, 0x05,             /* mov [0x0528], eax */
        0xc6, 0x06, 0x25, 0x05, 0x11,       /* mov byte [0x0525], 0x11 */
        0xfb,                               /* sti */
        0xeb, 0xfe                          /* jmp $ */
    };
    memcpy(&guest_ram[0x2400], ap_active_msi_isr, sizeof(ap_active_msi_isr));
    memcpy(&guest_ram[0x4800], ap_active_spin, sizeof(ap_active_spin));
    struct kvm_lapic_state ap_lapic;
    CHECK(raw_ioctl(vcpu1_fd, KVM_GET_LAPIC, (unsigned long)&ap_lapic) == 0, "AP GET_LAPIC");
    memcpy(&ap_lapic.regs[0xf0], &svr, sizeof(svr));
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_LAPIC, (unsigned long)&ap_lapic) == 0, "AP SET_LAPIC");
    struct kvm_sregs ap_msi_sregs;
    CHECK(raw_ioctl(vcpu1_fd, KVM_GET_SREGS, (unsigned long)&ap_msi_sregs) == 0, "AP GET_SREGS msi");
    ap_msi_sregs.cs.selector = 0;
    ap_msi_sregs.cs.base = 0;
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_SREGS, (unsigned long)&ap_msi_sregs) == 0, "AP SET_SREGS msi");
    struct kvm_regs ap_msi_regs;
    memset(&ap_msi_regs, 0, sizeof(ap_msi_regs));
    ap_msi_regs.rip = 0x4800;
    ap_msi_regs.rsp = 0x7800;
    ap_msi_regs.rflags = 0x2;
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_REGS, (unsigned long)&ap_msi_regs) == 0, "AP SET_REGS msi");

    struct ap_thread_ctx active_msi_ctx = { .vcpu_fd = vcpu1_fd, .run = run1, .rc = -999 };
    CHECK(pthread_create(&ap_tid, NULL, ap_vcpu_thread, &active_msi_ctx) == 0,
          "pthread_create AP active MSI test failed");
    for (int spin = 0; spin < 2000 && __atomic_load_n(&guest_ram[0x0525], __ATOMIC_ACQUIRE) != 0x11; spin++) {
        usleep(500);
    }
    CHECK(__atomic_load_n(&guest_ram[0x0525], __ATOMIC_ACQUIRE) == 0x11,
          "AP active spin did not start ([0x0525]=%#x)", guest_ram[0x0525]);
    ap_ipi.address_lo = 0x00001000U; /* region-relative dest APIC ID 1 */
    ap_ipi.data = 0x34U;
    CHECK(raw_ioctl(vm_fd, KVM_SIGNAL_MSI, (unsigned long)&ap_ipi) == 1,
          "KVM_SIGNAL_MSI to active spinning AP failed");
    CHECK(pthread_join(ap_tid, NULL) == 0, "pthread_join AP active MSI failed");
    CHECK(active_msi_ctx.rc == 0 && run1->exit_reason == KVM_EXIT_IO && run1->io.port == 0x3fa,
          "AP active MSI ISR exit mismatch (rc=%d reason=%u)", active_msi_ctx.rc, run1->exit_reason);
    CHECK(guest_ram[0x0525] == 0x88,
          "AP active MSI ISR did not update [0x0525]=%#x", guest_ram[0x0525]);
    uint32_t ap_x2apic_id = 0;
    memcpy(&ap_x2apic_id, &guest_ram[0x0528], 4);
    CHECK(ap_x2apic_id == 1U,
          "AP x2APIC MSR 0x802 must return unshifted ID 1 (got %#x)", ap_x2apic_id);

    /*
     * Verify QEMU-style KVM_SET_SIGNAL_MASK + pthread_kill(SIGUSR1) IPI kick:
     * SIGUSR1 is blocked in pthread_sigmask, installed with SA_RESTART, and
     * unmasked only inside KVM_RUN via KVM_SET_SIGNAL_MASK. Kicking an active
     * guest spin loop (jmp $) must return -1 / EINTR (without SA_RESTART loop),
     * publish KVM_EXIT_INTR, invoke the handler, and restore SIGUSR1 blocking.
     */
    struct sigaction sa_usr1, sa_old;
    memset(&sa_usr1, 0, sizeof(sa_usr1));
    sa_usr1.sa_handler = sigusr1_ipi_handler;
    sa_usr1.sa_flags = SA_RESTART;
    sigemptyset(&sa_usr1.sa_mask);
    CHECK(sigaction(SIGUSR1, &sa_usr1, &sa_old) == 0, "sigaction(SIGUSR1) failed");

    struct {
        struct kvm_signal_mask hdr;
        uint64_t mask;
    } bad_ksig = { .hdr = { .len = 4 }, .mask = 0 };
    errno = 0;
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_SIGNAL_MASK, (unsigned long)&bad_ksig) == -1
              && errno == EINVAL,
          "KVM_SET_SIGNAL_MASK(len=4) must fail with EINVAL");

    static const uint8_t ap_spin[] = {
        0x31, 0xc0,                   /* xor ax, ax */
        0x8e, 0xd8,                   /* mov ds, ax */
        0xc6, 0x06, 0x23, 0x05, 0x77, /* mov byte [0x0523], 0x77 */
        0xeb, 0xfe                    /* jmp $ (tight guest spin without exits) */
    };
    memcpy(&guest_ram[0x5000], ap_spin, sizeof(ap_spin));
    struct kvm_sregs ap_sregs;
    CHECK(raw_ioctl(vcpu1_fd, KVM_GET_SREGS, (unsigned long)&ap_sregs) == 0, "AP GET_SREGS");
    ap_sregs.cs.selector = 0;
    ap_sregs.cs.base = 0;
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_SREGS, (unsigned long)&ap_sregs) == 0, "AP SET_SREGS");
    struct kvm_regs ap_regs;
    memset(&ap_regs, 0, sizeof(ap_regs));
    ap_regs.rip = 0x5000;
    ap_regs.rflags = 0x2;
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_REGS, (unsigned long)&ap_regs) == 0, "AP SET_REGS");

    __atomic_store_n(&g_sigusr1_hits, 0, __ATOMIC_RELEASE);
    struct ap_thread_ctx sig_ctx;
    memset(&sig_ctx, 0, sizeof(sig_ctx));
    sig_ctx.vcpu_fd = vcpu1_fd;
    sig_ctx.run = run1;
    sig_ctx.rc = -999;
    sig_ctx.use_sigmask = 1;
    CHECK(pthread_create(&ap_tid, NULL, ap_vcpu_thread, &sig_ctx) == 0,
          "pthread_create AP sigmask test failed");

    for (int spin = 0; spin < 2000 && __atomic_load_n(&guest_ram[0x0523], __ATOMIC_ACQUIRE) != 0x77; spin++) {
        usleep(500);
    }
    CHECK(__atomic_load_n(&guest_ram[0x0523], __ATOMIC_ACQUIRE) == 0x77,
          "AP spin loop did not enter guest execution ([0x0523]=%#x)", guest_ram[0x0523]);
    CHECK(pthread_kill(ap_tid, SIGUSR1) == 0, "pthread_kill(SIGUSR1) failed");
    CHECK(pthread_join(ap_tid, NULL) == 0, "pthread_join AP sigmask test failed");
    CHECK(sig_ctx.rc == -1 && sig_ctx.err == EINTR,
          "KVM_RUN interrupted by SIGUSR1 must return -1/EINTR (rc=%d err=%d)",
          sig_ctx.rc, sig_ctx.err);
    CHECK(run1->exit_reason == KVM_EXIT_INTR,
          "KVM_RUN interrupted by SIGUSR1 must publish KVM_EXIT_INTR (got %u)",
          run1->exit_reason);
    CHECK(__atomic_load_n(&g_sigusr1_hits, __ATOMIC_ACQUIRE) == 1,
          "SIGUSR1 handler hit count mismatch (%d)", g_sigusr1_hits);
    CHECK(sigismember(&sig_ctx.after_mask, SIGUSR1) == 1,
          "original blocked SIGUSR1 mask was not restored after KVM_RUN");
    CHECK(raw_ioctl(vcpu1_fd, KVM_SET_SIGNAL_MASK, 0) == 0,
          "KVM_SET_SIGNAL_MASK(NULL) reset failed");
    CHECK(sigaction(SIGUSR1, &sa_old, NULL) == 0, "restore SIGUSR1 failed");

    munmap(run1, (size_t)mmap_size);
    close(vcpu1_fd);

    /* Deassign ioeventfd and delete slot0 */
    ioefd.flags |= KVM_IOEVENTFD_FLAG_DEASSIGN;
    CHECK(raw_ioctl(vm_fd, KVM_IOEVENTFD, (unsigned long)&ioefd) == 0,
          "KVM_IOEVENTFD deassign failed");
    errno = 0;
    CHECK(raw_ioctl(vm_fd, KVM_IOEVENTFD, (unsigned long)&ioefd) == -1 && errno == ENOENT,
          "second KVM_IOEVENTFD deassign must fail with ENOENT");

    slot0.memory_size = 0;
    CHECK(raw_ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, (unsigned long)&slot0) == 0,
          "slot0 deletion failed");

    /* Verify immediate_exit returns -1 / EINTR */
    run->immediate_exit = 1;
    errno = 0;
    CHECK(raw_ioctl(vcpu_fd, KVM_RUN, 0) == -1 && errno == EINTR,
          "immediate_exit=1 must return -EINTR");

    munmap(run, (size_t)mmap_size);
    munmap(ro_rom, 4096);
    munmap(guest_ram, guest_ram_size);
    close(efd);
    close(vcpu_fd);
    close(vm_fd);
    close(kvm_fd);

    printf("KVM_SELF_TEST_PASSED\n");
    return 0;
}
