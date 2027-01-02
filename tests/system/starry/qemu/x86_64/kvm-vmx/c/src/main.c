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
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

#if __has_include(<linux/kvm.h>)
#include <linux/kvm.h>
#else
#include "kvm-abi.h"
#endif

#define CHECK(test) do {                                                   \
    if (!(test)) {                                                         \
        fprintf(stderr, "line %d: %s (errno=%d)\n", __LINE__, #test, errno); \
        exit(EXIT_FAILURE);                                                \
    }                                                                      \
} while (0)

static void run_vcpu(int cpu)
{
    int rc;
    do {
        rc = ioctl(cpu, KVM_RUN, 0);
    } while (rc < 0 && errno == EINTR);
    CHECK(rc == 0);
}

static volatile sig_atomic_t alarm_seen;

static void on_alarm(int signo)
{
    alarm_seen = signo;
}

static void check_msr_state(int cpu)
{
    struct kvm_msrs *msrs = calloc(1, sizeof(*msrs) + 2 * sizeof(msrs->entries[0]));
    CHECK(msrs);
    msrs->nmsrs = 2;
    msrs->entries[0].index = 0x174; /* IA32_SYSENTER_CS written by the guest */
    msrs->entries[1].index = 0x277; /* IA32_PAT */
    CHECK(ioctl(cpu, KVM_GET_MSRS, msrs) == 2 && msrs->entries[0].data == 0x20);
    uint64_t pat = msrs->entries[1].data;

    /* An invalid PAT stops the batch without rolling back earlier entries. */
    msrs->entries[0].data = 0x28;
    msrs->entries[1].data = 2; /* reserved memory type */
    CHECK(ioctl(cpu, KVM_SET_MSRS, msrs) == 1);
    msrs->entries[0].data = 0;
    CHECK(ioctl(cpu, KVM_GET_MSRS, msrs) == 2);
    CHECK(msrs->entries[0].data == 0x28 && msrs->entries[1].data == pat);
    free(msrs);
}

/* No in-kernel LAPIC. The VMM receives HLT and can resume at the next IP. */
static void check_resume(int cpu, struct kvm_run *run, uint64_t fault_ip)
{
    struct kvm_mp_state mp = {.mp_state = KVM_MP_STATE_HALTED};
    CHECK(ioctl(cpu, KVM_GET_MP_STATE, &mp) == 0 && mp.mp_state == KVM_MP_STATE_RUNNABLE);
    mp.mp_state = KVM_MP_STATE_HALTED;
    CHECK(ioctl(cpu, KVM_SET_MP_STATE, &mp) == -1 && errno == EINVAL);
    mp.mp_state = KVM_MP_STATE_RUNNABLE;
    CHECK(ioctl(cpu, KVM_SET_MP_STATE, &mp) == 0);

    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    struct kvm_regs regs;
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rax == 0x20 && regs.rdx == 0 && regs.rdi == fault_ip);
    CHECK(regs.rip == 0x1202);
    check_msr_state(cpu);

    /* SIGALRM must interrupt KVM_RUN even though the guest has IF clear.
     * Do not use run_vcpu here: it retries EINTR. */
    struct sigaction action = {.sa_handler = on_alarm}, old;
    CHECK(sigemptyset(&action.sa_mask) == 0);
    CHECK(sigaction(SIGALRM, &action, &old) == 0);
    alarm_seen = 0;
    struct itimerval timer = {.it_value.tv_usec = 100000};
    CHECK(setitimer(ITIMER_REAL, &timer, NULL) == 0);
    CHECK(ioctl(cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    CHECK(alarm_seen == SIGALRM);
    CHECK(sigaction(SIGALRM, &old, NULL) == 0);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rip == 0x1209 && !(regs.rflags & 0x200));
    regs.rcx = 1; /* Finish the loop on the next entry. */
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rip == 0x1302 && regs.rsi == 0x120d);
}

/* QEMU 6.2 submits these deprecated flags even for a single leaf 2 entry. */
static void check_legacy_cpuid_leaf2(int kvm)
{
    const uint32_t legacy_flags = (1U << 1) | (1U << 2);
    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    CHECK(vm >= 0);
    int cpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    CHECK(cpu >= 0);
    struct kvm_cpuid2 *table = calloc(1, sizeof(*table) + sizeof(table->entries[0]));
    CHECK(table);
    const struct kvm_cpuid_entry2 leaf2 = {.function = 2, .flags = legacy_flags, .eax = 1};

    table->nent = 1;
    table->entries[0] = leaf2;
    CHECK(ioctl(cpu, KVM_SET_CPUID2, table) == 0);
    memset(table->entries, 0, sizeof(table->entries[0]));
    table->nent = 1;
    CHECK(ioctl(cpu, KVM_GET_CPUID2, table) == 0 && table->nent == 1);
    CHECK(table->entries[0].function == 2 && table->entries[0].index == 0 &&
          table->entries[0].flags == legacy_flags && table->entries[0].eax == 1);
    free(table);
    CHECK(close(cpu) == 0);
    CHECK(close(vm) == 0);
    puts("KVM_CPUID_LEAF2_PASSED");
}

/* Compare the configured model with both ioctl readback and guest CPUID. */
static uint32_t configure_cpuid(int kvm, int cpu)
{
    enum { capacity = 256 };
    struct kvm_cpuid2 *table = calloc(1, sizeof(*table) + capacity * sizeof(table->entries[0]));
    CHECK(table);
    table->nent = 1;
    CHECK(ioctl(kvm, KVM_GET_SUPPORTED_CPUID, table) == -1 && errno == E2BIG);
    CHECK(table->nent == 1);
    table->nent = capacity;
    CHECK(ioctl(kvm, KVM_GET_SUPPORTED_CPUID, table) == 0);
    CHECK(table->nent > 0 && table->nent <= capacity && !table->entries[0].function);
    uint32_t max_leaf = table->entries[0].eax;
    CHECK(max_leaf > 0);
    CHECK(ioctl(cpu, KVM_SET_CPUID2, table) == 0);
    table->entries[0].eax = 0;
    table->nent = capacity;
    CHECK(ioctl(cpu, KVM_GET_CPUID2, table) == 0);
    CHECK(table->nent > 0 && table->entries[0].eax == max_leaf);
    free(table);
    return max_leaf;
}

static void check_guest(int kvm, size_t run_size, unsigned char input, int msi)
{
    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    CHECK(vm >= 0);
    CHECK(fcntl(vm, F_GETFD) == FD_CLOEXEC);
    /* The last three pages fit exactly below 4 GiB. */
    CHECK(ioctl(vm, KVM_SET_TSS_ADDR, 0xffffe000UL) == -1 && errno == EINVAL);
    CHECK(ioctl(vm, KVM_SET_TSS_ADDR, 0xffffd000UL) == 0);
    uint8_t *mem = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mem != MAP_FAILED);
    struct kvm_userspace_memory_region slot = {
        .guest_phys_addr = 0x1000, .memory_size = 4096,
        .userspace_addr = (uintptr_t)mem,
    };
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.slot = 1;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == -1 && errno == EEXIST);
    slot.guest_phys_addr += 4096;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.memory_size = 0;
    slot.userspace_addr++;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == -1 && errno == EINVAL);
    slot.userspace_addr--;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.memory_size = 4096;
    slot.guest_phys_addr++;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == -1 && errno == EINVAL);
    int cpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    CHECK(cpu >= 0);
    CHECK(fcntl(cpu, F_GETFD) == FD_CLOEXEC);
    CHECK(ioctl(vm, KVM_CREATE_VCPU, 0) == -1 && errno == EEXIST);
    struct kvm_enable_cap unsupported = {.cap = 0x7fffffff};
    CHECK(ioctl(vm, KVM_CHECK_EXTENSION, unsupported.cap) == 0);
    CHECK(ioctl(vm, KVM_ENABLE_CAP, NULL) == -1 && errno == EFAULT);
    CHECK(ioctl(cpu, KVM_ENABLE_CAP, NULL) == -1 && errno == EFAULT);
    CHECK(ioctl(vm, KVM_ENABLE_CAP, &unsupported) == -1 && errno == EINVAL);
    CHECK(ioctl(cpu, KVM_ENABLE_CAP, &unsupported) == -1 && errno == EINVAL);
    uint32_t max_leaf = configure_cpuid(kvm, cpu);
    struct kvm_run *run = mmap(NULL, run_size, PROT_READ | PROT_WRITE,
                               MAP_SHARED, cpu, 0);
    CHECK(run != MAP_FAILED);
    struct kvm_sregs sregs;
    CHECK(ioctl(cpu, KVM_GET_SREGS, &sregs) == 0);
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    sregs.idt.base = 0x1400;
    CHECK(ioctl(cpu, KVM_SET_SREGS, &sregs) == 0);
    struct kvm_regs regs = {.rax = input, .rip = 0x1000, .rsp = 0x2000, .rflags = 2};
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        int rc = ioctl(cpu, KVM_GET_REGS, &regs);
        _exit(rc == -1 && errno == EIO ? 0 : 1);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    /* Change guest code after registration. The first exit must precede HLT. */
    const uint8_t code[] = {
        0x04, 0x01,       /* add al, 1 */
        0xa2, 0x80, 0x10, /* mov [0x1080], al */
        0xe6, 0xe9,       /* out 0xe9, al */
        0x66, 0x31, 0xc0, /* xor eax, eax */
        0x0f, 0xa2,       /* cpuid */
        0x66, 0x89, 0xc6, /* mov esi, eax */
        0x66, 0x31, 0xc0, /* xor eax, eax */
        0x66, 0x31, 0xdb, /* xor ebx, ebx */
        0xfb, 0x90,       /* sti; nop: open the interrupt window */
        0xe4, 0xe9,       /* in al, 0xe9 */
        0xf4,             /* hlt */
    };
    memcpy(mem, code, sizeof(code));
    const uint8_t msr_code[] = {
        0x66, 0xb9, 0x74, 1, 0, 0, /* mov ecx, IA32_SYSENTER_CS */
        0x66, 0xb8, 0x20, 0, 0, 0, /* mov eax, 0x20 */
        0x66, 0x31, 0xd2,          /* xor edx, edx */
        0x0f, 0x30,                /* wrmsr */
        0x66, 0x31, 0xc0,          /* xor eax, eax */
        0x0f, 0x32,                /* rdmsr */
        0x66, 0xb9, 0xff, 0xff, 0xff, 0xff,
        0x0f, 0x32,                /* reserved index must fault at this IP */
    };
    memcpy(mem + sizeof(code), msr_code, sizeof(msr_code));
    /* IVT vector 0x40 -> 0000:1504, inc bx; iret. */
    const uint8_t handler[] = {0x04, 0x15, 0, 0, 0x43, 0xcf};
    memcpy(mem + 0x500, handler, sizeof(handler));
    /* #GP -> 0000:1200. After the second HLT run a bounded loop with IF=0. */
    const uint8_t gp_vector[] = {0, 0x12, 0, 0};
    const uint8_t gp_handler[] = {
        0x5f, 0xf4,                            /* pop di (faulting IP); hlt */
        0xfa, 0x66, 0xb9, 0xff, 0xff, 0xff, 0xff, /* cli; mov ecx, -1 */
        0x67, 0xe2, 0xfd, 0xf4,                /* addr32 loop $; hlt */
        0x0f, 0x0b,                            /* ud2 at 0x120d */
    };
    memcpy(mem + 0x400 + 13 * 4, gp_vector, sizeof(gp_vector));
    memcpy(mem + 0x200, gp_handler, sizeof(gp_handler));
    /* Unlike the emulated RDMSR fault, UD2 is delivered by the CPU itself. */
    const uint8_t ud_vector[] = {0, 0x13, 0, 0};
    const uint8_t ud_handler[] = {0x5e, 0xf4}; /* pop si (faulting IP); hlt */
    memcpy(mem + 0x400 + 6 * 4, ud_vector, sizeof(ud_vector));
    memcpy(mem + 0x300, ud_handler, sizeof(ud_handler));
    run->immediate_exit = 1;
    CHECK(ioctl(cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    run->immediate_exit = 0;
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_OUT);
    CHECK(run->io.size == 1 && run->io.count == 1 && run->io.port == 0xe9);
    CHECK(run->io.data_offset < run_size);
    uint8_t output = *((uint8_t *)run + run->io.data_offset);
    CHECK(output == input + 1 && mem[0x80] == output);
    printf("KVM guest output: %c\n", output);
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_IN);
    CHECK(run->io.size == 1 && run->io.count == 1 && run->io.port == 0xe9);
    CHECK(run->io.data_offset < run_size);
    CHECK(run->ready_for_interrupt_injection);
    if (msi) {
        struct kvm_irq_routing *routes = calloc(1, sizeof(*routes) + sizeof(routes->entries[0]));
        CHECK(routes);
        routes->nr = 1;
        routes->entries[0].type = KVM_IRQ_ROUTING_MSI;
        routes->entries[0].gsi = 1;
        routes->entries[0].u.msi.address_lo = 0xfee00000;
        routes->entries[0].u.msi.data = 0x40;
        CHECK(ioctl(vm, KVM_SET_GSI_ROUTING, routes) == 0);
        routes->entries[0].u.msi.data = 0;
        CHECK(ioctl(vm, KVM_SET_GSI_ROUTING, routes) == -1 && errno == EINVAL);
        free(routes);
        struct kvm_irq_level line = {.irq = 1, .level = 1};
        CHECK(ioctl(vm, KVM_IRQ_LINE, &line) == 0);
    } else {
        struct kvm_interrupt interrupt = {.irq = 0x40};
        CHECK(ioctl(cpu, KVM_INTERRUPT, &interrupt) == 0);
    }
    CHECK(close(vm) == 0);
    /* Complete the pending IN before honoring cancellation. The queued IRQ
     * and HLT must wait until execution is allowed to resume. */
    uint8_t *reply = (uint8_t *)run + run->io.data_offset;
    run->immediate_exit = 1;
    for (int attempt = 0; attempt < 2; ++attempt) {
        /* Poison the second reply to detect a replay of the same IN. */
        *reply = attempt == 0 ? input : (input ^ 0xff);
        CHECK(ioctl(cpu, KVM_RUN, 0) == -1 && errno == EINTR);
        CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
        CHECK(regs.rax == input && regs.rip == 0x1000 + sizeof(code) - 1);
        CHECK(regs.rbx == 0 && regs.rsp == 0x2000);
    }
    run->immediate_exit = 0;
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rip == 0x1000 + sizeof(code) && regs.rax == input);
    CHECK(regs.rbx == 1 && regs.rsp == 0x2000 && regs.rsi == max_leaf);
    check_resume(cpu, run, regs.rip + sizeof(msr_code) - 2);
    CHECK(close(cpu) == 0);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(munmap(run, run_size) == 0 && munmap(mem, 4096) == 0);
}

/* Reuse the same live slots and vCPU. A stale EPT leaf would bypass
 * PROT_NONE, reach the retired page after MAP_FIXED, or write into the child. */
static void check_revocation(int cpu, struct kvm_run *run, uint8_t *data,
                             struct kvm_regs regs, uint64_t restart)
{
    const size_t page = 4096;
    regs.rip = restart;
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    CHECK(mprotect(data, page, PROT_NONE) == 0);
    CHECK(ioctl(cpu, KVM_RUN, 0) == -1 && errno == EFAULT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0 && regs.rip == restart);
    CHECK(mmap(data, page, PROT_READ | PROT_WRITE,
               MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == data);
    *data = 0x86;
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT && *data == 0x5a);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK((regs.rbx & 255) == 0x86 && (regs.rax & 255) == 0x5a);

    /* Keep both guest aliases live across fork. Do not trigger COW from
     * userspace in the parent before the guest's first write. */
    *data = 0x27;
    int done[2];
    CHECK(pipe(done) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        close(done[1]);
        uint8_t marker;
        _exit(read(done[0], &marker, 1) == 1 && *data == 0x27 ? 0 : 1);
    }
    CHECK(close(done[0]) == 0);
    regs.rip = restart;
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT && *data == 0x5a);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    CHECK((regs.rbx & 255) == 0x27 && (regs.rax & 255) == 0x5a);
    CHECK(write(done[1], "x", 1) == 1 && close(done[1]) == 0);
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    puts("KVM memory: protection, replacement and fork COW passed");
}

/* The guest keeps IF clear. A second user thread must see both stores,
 * reply through the same page, then revoke access while the guest spins. */
struct live_access {
    uint8_t *data;
    int competing_cpu;
};

static void *revoke_running(void *ptr)
{
    const struct live_access *access = ptr;
    uint8_t *data = access->data;
    while (__atomic_load_n(data, __ATOMIC_ACQUIRE) != 0x61)
        sched_yield();
    /* StarryOS rejects a second runner. Linux may serialize the ioctl, so
     * only request this check in the StarryOS hardware case. */
    if (access->competing_cpu >= 0)
        CHECK(ioctl(access->competing_cpu, KVM_RUN, 0) == -1 && errno == EBUSY);
    __atomic_store_n(data, 0x62, __ATOMIC_RELEASE);
    while (__atomic_load_n(data, __ATOMIC_ACQUIRE) != 0x63)
        sched_yield();
    CHECK(mprotect(data, 4096, PROT_NONE) == 0);
    return NULL;
}

static void check_live_access(int cpu, struct kvm_run *run, uint8_t *ram, int compete)
{
    uint8_t *data = ram + 4096;
    const uint8_t exchange[] = {
        0xc6, 0x06, 0x00, 0x20, 0x61,  /* mov byte [0x2000], 0x61 */
        0x80, 0x3e, 0x00, 0x30, 0x62,  /* cmp byte [0x3000], 0x62 */
        0x75, 0xf9,                    /* jne previous cmp */
        0xc6, 0x06, 0x00, 0x20, 0x63,  /* mov byte [0x2000], 0x63 */
        0x80, 0x3e, 0x00, 0x30, 0x64,  /* fault here until access is restored */
        0x75, 0xf9,
        0xa0, 0x00, 0x20, 0xf4,        /* mov al, [0x2000]; hlt */
    };
    memcpy(ram + 0x100, exchange, sizeof(exchange));
    struct kvm_regs regs = {.rip = 0x1100, .rflags = 2};
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    struct live_access access = {.data = data, .competing_cpu = compete ? cpu : -1};
    pthread_t worker;
    alarm(10);
    CHECK(pthread_create(&worker, NULL, revoke_running, &access) == 0);
    CHECK(ioctl(cpu, KVM_RUN, 0) == -1 && errno == EFAULT);
    CHECK(pthread_join(worker, NULL) == 0);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    /* A data fault stops on CMP. Starry can also stop at the following
     * JNE: the IPI unloaded the vCPU between instructions and restoring
     * the entire memory root failed. Only a taken back edge is valid. */
    const uint64_t zf = UINT64_C(1) << 6;
    if (compete && regs.rip == 0x1116) {
        CHECK(!(regs.rflags & zf));
    } else {
        CHECK(regs.rip == 0x1111);
    }
    CHECK(mprotect(data, 4096, PROT_READ | PROT_WRITE) == 0 && *data == 0x63);
    *data = 0x64;
    run_vcpu(cpu);
    alarm(0);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0 && (regs.rax & 255) == 0x64);
    /* MOV and HLT preserve the successful comparison after re-entry. */
    CHECK((regs.rflags & zf) && regs.rip == 0x1100 + sizeof(exchange));
    puts("KVM memory: live exchange, revocation and resume passed");
}

/* Two non-overlapping guest ranges may name the same userspace page.
 * A successful writeback after HLT alone cannot establish alias coherence. */
static void check_memory(int kvm, size_t run_size, int compete)
{
    enum { page = 4096, initial = 0x31, written = 0x5a };
    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    CHECK(vm >= 0);
    uint8_t *ram = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(ram != MAP_FAILED);
    struct kvm_userspace_memory_region slot = {
        .guest_phys_addr = 0x1000, .memory_size = page,
        .userspace_addr = (uintptr_t)ram,
    };
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.slot = 1;
    slot.guest_phys_addr = 0x2000;
    slot.userspace_addr += page;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.slot = 2;
    slot.guest_phys_addr = 0x4000;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);

    int cpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    CHECK(cpu >= 0);
    struct kvm_run *run = mmap(NULL, run_size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    CHECK(run != MAP_FAILED);
    struct kvm_sregs s;
    CHECK(ioctl(cpu, KVM_GET_SREGS, &s) == 0);
    s.cs.base = s.cs.selector = s.ds.base = s.ds.selector = 0;
    CHECK(ioctl(cpu, KVM_SET_SREGS, &s) == 0);
    struct kvm_regs regs = {.rip = 0x1000, .rflags = 2};
    CHECK(ioctl(cpu, KVM_SET_REGS, &regs) == 0);
    const uint8_t code[] = {
        0xa0, 0x00, 0x40,                /* mov al, [0x4000] */
        0xf4,                            /* hlt: update the slot */
        0x8a, 0x1e, 0x00, 0x30,          /* mov bl, [0x3000] */
        0xc6, 0x06, 0x00, 0x20, written, /* mov byte [0x2000], 0x5a */
        0x8a, 0x0e, 0x00, 0x20,          /* mov cl, [0x2000] */
        0xa0, 0x00, 0x30,                /* mov al, [0x3000] */
        0xf4,                            /* hlt */
    };
    memcpy(ram, code, sizeof(code));
    ram[page] = 0xa7;
    run_vcpu(cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0 && (regs.rax & 255) == 0xa7);

    uint64_t restart = regs.rip;
    /* Retire a live slot, reuse its ID, move it, then fail a conflicting move.
     * The second run must still reach the last successful mapping at 0x3000. */
    slot.memory_size = 0;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.memory_size = page;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.guest_phys_addr = 0x3000;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.guest_phys_addr = 0x2000;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == -1 && errno == EEXIST);
    ram[page] = initial;
    CHECK(ioctl(cpu, KVM_RUN, 0) == 0 && run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0);
    unsigned before = regs.rbx & 255, direct = regs.rcx & 255, alias = regs.rax & 255;
    printf("KVM memory: before=0x%02x direct=0x%02x alias=0x%02x after_exit=0x%02x\n",
           before, direct, alias, ram[page]);
    CHECK(before == initial && direct == written && ram[page] == written);
    CHECK(alias == written);
    check_revocation(cpu, run, ram + page, regs, restart);
    check_live_access(cpu, run, ram, compete);
    CHECK(munmap(run, run_size) == 0);
    CHECK(close(cpu) == 0 && close(vm) == 0);
    CHECK(munmap(ram, 2 * page) == 0);
}

/* StarryOS restricts VM creation even if the parent opened the device as root. */
static void check_create_permission(int kvm)
{
    for (int child_ns = 0; child_ns <= 1; ++child_ns) {
        pid_t pid = fork();
        CHECK(pid >= 0);
        if (pid == 0) {
            if (child_ns) {
                CHECK(unshare(CLONE_NEWUSER) == 0);
            } else {
                CHECK(setgid(65534) == 0 && setuid(65534) == 0);
            }
            CHECK(ioctl(kvm, KVM_GET_API_VERSION, 0) == KVM_API_VERSION);
            CHECK(ioctl(kvm, KVM_CREATE_VM, 0) == -1 && errno == EPERM);
            _exit(0);
        }
        int status;
        CHECK(waitpid(pid, &status, 0) == pid);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
    puts("KVM permissions: unprivileged and child user namespace denied");
}

/* Keep both guests live at the same GPA. A withdrawal in one MM can
 * interrupt both, but the unaffected root must remain runnable. */
struct guest {
    int vm, cpu;
    uint8_t *ram;
    struct kvm_run *run;
};

static struct guest guest_at(int kvm, size_t size, const uint8_t *code, size_t len)
{
    struct guest g;
    g.vm = ioctl(kvm, KVM_CREATE_VM, 0);
    CHECK(g.vm >= 0 && len <= 4096);
    g.ram = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(g.ram != MAP_FAILED);
    memcpy(g.ram, code, len);
    struct kvm_userspace_memory_region slot = {
        .guest_phys_addr = 0x1000, .memory_size = 4096, .userspace_addr = (uintptr_t)g.ram
    };
    CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    g.cpu = ioctl(g.vm, KVM_CREATE_VCPU, 0);
    CHECK(g.cpu >= 0);
    g.run = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, g.cpu, 0);
    CHECK(g.run != MAP_FAILED);
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    s.cs.base = s.cs.selector = s.ds.base = s.ds.selector = 0;
    CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
    struct kvm_regs regs = {.rip = 0x1000, .rflags = 2};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &regs) == 0);
    return g;
}

static void release_guest(struct guest g, size_t size)
{
    CHECK(close(g.vm) == 0 && close(g.cpu) == 0);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(munmap(g.run, size) == 0 && munmap(g.ram, 4096) == 0);
}

/* Linux and Starry may split one REP differently. Check the byte stream
 * and architectural progress, never the number of KVM_RUN calls on Linux. */
static unsigned collect_outsb(struct guest g, size_t size, const uint8_t *expected, size_t len)
{
    unsigned exits = 0;
    while (len) {
        run_vcpu(g.cpu);
        struct kvm_run *run = g.run;
        CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_OUT);
        CHECK(run->io.port == 0xe9 && run->io.size == 1);
        size_t count = run->io.count;
        CHECK(count && count <= len && run->io.data_offset <= size - count);
        CHECK(!memcmp((uint8_t *)run + run->io.data_offset, expected, count));
        expected += count;
        len -= count;
        exits++;
    }
    return exits;
}

static void check_rep_outsb(int kvm, size_t size, int starry)
{
    const uint8_t code[] = {0xf3, 0x6e, 0xf4}; /* rep outsb; hlt */
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    enum { bytes = 551 };
    for (unsigned i = 0; i < bytes; i++)
        g.ram[0x200 + i] = (uint8_t)(i * 37 + 11);
    struct kvm_regs r = {.rip = 0x1000, .rflags = 2, .rdx = 0xe9,
                         .rsi = 0x12341200, .rcx = 0x45670000 + bytes};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    unsigned exits = collect_outsb(g, size, g.ram + 0x200, bytes);
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
    CHECK(r.rip == 0x1003 && r.rsi == 0x12341200 + bytes && r.rcx == 0x45670000);
    if (starry)
        CHECK(exits < bytes);
    printf("KVM REP OUTSB: %d bytes in %u exits\n", bytes, exits);

    /* CX=0 skips the transfer even if DS:SI names no memory. */
    r.rip = 0x1000;
    r.rsi = 0x3000;
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rsi == 0x3000 && r.rcx == 0x45670000);

    /* Backward string operations must preserve the order of port writes. */
    r.rip = 0x1000;
    r.rflags = 0x402;
    r.rsi = 0x1002;
    r.rcx = 3;
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    const uint8_t reverse[] = {0xf4, 0x6e, 0xf3};
    collect_outsb(g, size, reverse, sizeof(reverse));
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rsi == 0xfff && !r.rcx);

    if (starry) {
        /* Only the first page exists. Complete its prefix exactly once,
         * then recover the missing page without replaying the prefix. */
        memcpy(g.ram + 4093, "abc", 3);
        r.rip = 0x1000;
        r.rflags = 2;
        r.rsi = 0x1ffd;
        r.rcx = 5;
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
        collect_outsb(g, size, g.ram + 4093, 3);
        struct kvm_regs pending;
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &pending) == 0);
        CHECK(pending.rip == 0x1000 && pending.rsi == 0x2000 - g.run->io.count);
        CHECK(pending.rcx == 2 + g.run->io.count);
        g.run->io.count = 99;
        g.run->kvm_valid_regs = UINT64_C(1) << 63;
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINVAL);
        g.run->kvm_valid_regs = 0;
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == pending.rip && r.rsi == pending.rsi && r.rcx == pending.rcx);
        g.run->immediate_exit = 1;
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
        g.run->immediate_exit = 0;
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1000 && r.rsi == 0x2000 && r.rcx == 2);
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EFAULT);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1000 && r.rsi == 0x2000 && r.rcx == 2);
        struct kvm_userspace_memory_region slot = {
            .slot = 1, .guest_phys_addr = 0x2000, .memory_size = 4096,
            .userspace_addr = (uintptr_t)g.ram,
        };
        CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
        collect_outsb(g, size, code, 2);
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_HLT);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1003 && r.rsi == 0x2002 && !r.rcx);

        /* DS is deliberately not page aligned. SI wraps in the middle
         * of a page and the next access must use DS:0000. */
        slot.guest_phys_addr = 0x11000;
        CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
        struct kvm_sregs s;
        CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
        s.ds.selector = 0x101;
        s.ds.base = 0x1010;
        CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
        memcpy(g.ram + 14, "wrap", 4);
        r.rip = 0x1000;
        r.rsi = 0x1234fffe;
        r.rcx = 4;
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
        collect_outsb(g, size, g.ram + 14, 2);
        slot.memory_size = 0;
        CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
        collect_outsb(g, size, g.ram + 16, 2);
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_HLT);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1003 && r.rsi == 0x12340002 && !r.rcx);
        s.ds.base = s.ds.selector = 0;
        CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);

        /* A segment override cannot silently select the default data segment. */
        const uint8_t override[] = {0x26, 0xf3, 0x6e};
        memcpy(g.ram, override, sizeof(override));
        r.rip = 0x1000;
        r.rsi = 0x1200;
        r.rcx = 2;
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EOPNOTSUPP);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1000 && r.rsi == 0x1200 && r.rcx == 2);
        memcpy(g.ram, code, sizeof(code));

        /* Single-stepping must never collapse multiple iterations. */
        r.rflags = 0x102;
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EOPNOTSUPP);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == 0x1000 && r.rsi == 0x1200 && r.rcx == 2);
        r.rflags = 2;
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
        collect_outsb(g, size, g.ram + 0x200, 2);
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    }
    release_guest(g, size);
    puts("KVM REP OUTSB: progress and output passed");
}

static volatile sig_atomic_t delivered;

static void mark_signal(int signo)
{
    delivered = signo;
}

/* The signal is already pending before RUN. This makes the test independent
 * of host scheduling and distinguishes an empty override from no override. */
static void check_run_mask(int kvm, size_t size)
{
    const uint8_t code[] = {0xf4}; /* HLT */
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    struct sigaction act = {.sa_handler = mark_signal}, old_action;
    sigset_t one, old, current;
    CHECK(sigemptyset(&act.sa_mask) == 0);
    CHECK(sigaction(SIGUSR1, &act, &old_action) == 0);
    CHECK(sigemptyset(&one) == 0 && sigaddset(&one, SIGUSR1) == 0);
    CHECK(sigprocmask(SIG_BLOCK, &one, &old) == 0);
    CHECK(raise(SIGUSR1) == 0 && delivered == 0);
    CHECK(sigpending(&current) == 0 && sigismember(&current, SIGUSR1) == 1);

    /* x86-64 KVM reads an eight-byte sigset immediately after the u32. */
    struct { uint32_t len; uint8_t set[8]; } mask = {.len = 8};
    CHECK(ioctl(g.cpu, KVM_SET_SIGNAL_MASK, &mask) == 0);
    mask.len = 0;
    CHECK(ioctl(g.cpu, KVM_SET_SIGNAL_MASK, &mask) == -1 && errno == EINVAL);
    mask.len = 9;
    CHECK(ioctl(g.cpu, KVM_SET_SIGNAL_MASK, &mask) == -1 && errno == EINVAL);
    CHECK(ioctl(g.cpu, KVM_SET_SIGNAL_MASK, (void *)1) == -1 && errno == EFAULT);
    /* Invalid updates must leave the previous override in effect. */
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    struct kvm_regs regs;
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0 && regs.rip == 0x1000);
    CHECK(sigprocmask(SIG_SETMASK, NULL, &current) == 0);
    CHECK(sigismember(&current, SIGUSR1) == 1 && delivered == 0);
    CHECK(ioctl(g.cpu, KVM_SET_SIGNAL_MASK, 0) == 0);
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == 0 && g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(sigprocmask(SIG_UNBLOCK, &one, NULL) == 0 && delivered == SIGUSR1);
    CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0);
    CHECK(sigaction(SIGUSR1, &old_action, NULL) == 0);
    release_guest(g, size);
    puts("KVM signal mask: pending signal, restore and clear passed");
}

static void check_irq_range(int kvm, size_t size)
{
    const uint8_t code[] = {0xf4};
    const uint32_t vectors[] = {0, 8, 15, 255};
    for (size_t i = 0; i < sizeof(vectors) / sizeof(vectors[0]); ++i) {
        struct guest g = guest_at(kvm, size, code, sizeof(code));
        run_vcpu(g.cpu);
        struct kvm_interrupt irq = {.irq = 256};
        CHECK(ioctl(g.cpu, KVM_INTERRUPT, &irq) == -1 && errno == EINVAL);
        irq.irq = vectors[i];
        CHECK(ioctl(g.cpu, KVM_INTERRUPT, &irq) == 0);
        release_guest(g, size);
    }
    puts("KVM_INTERRUPT: accepted 0, 8, 15, 255 and rejected 256");
}

/* An exit decode error must not roll back a completed interrupt or hide the
 * guest's segment change. Use separate counters to distinguish the next IRQ. */
static void check_irq_delivery(int kvm, size_t size, int starry)
{
    const uint8_t code[] = {
        0xb8, 0x23, 0x01, 0x8e, 0xc0, /* mov ax,0x123; mov es,ax */
        0x6e,                         /* outsb at 0x1005 */
        0xf4, 0xf4,                   /* stop after each IRQ */
    };
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    /* IVT entries 0x40 and 0x41 point to 0000:1600 and 0000:1605. */
    const uint8_t vectors[] = {0, 0x16, 0, 0, 5, 0x16, 0, 0};
    const uint8_t handlers[] = {
        0xfe, 0x06, 0, 0x18, 0xcf, /* inc byte [0x1800]; iret */
        0xfe, 0x06, 1, 0x18, 0xcf, /* inc byte [0x1801]; iret */
    };
    memcpy(g.ram + 0x500, vectors, sizeof(vectors));
    memcpy(g.ram + 0x600, handlers, sizeof(handlers));
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    s.idt.base = 0x1400;
    CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
    struct kvm_regs regs = {.rip = 0x1000, .rsp = 0x2000, .rflags = 0x202,
                            .rsi = 0x1800, .rdx = 0xe9};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &regs) == 0);
    struct kvm_interrupt irq = {.irq = 0x40};
    CHECK(ioctl(g.cpu, KVM_INTERRUPT, &irq) == 0);
    g.run->immediate_exit = 1;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    CHECK(g.ram[0x800] == 0);
    g.run->immediate_exit = 0;
    if (starry) {
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EOPNOTSUPP);
    } else {
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_IO && g.run->io.direction == KVM_EXIT_IO_OUT);
        CHECK(g.run->io.port == 0xe9 && g.run->io.size == 1 && g.run->io.count == 1);
    }
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    CHECK(g.ram[0x800] == 1);
    int ready = g.run->ready_for_interrupt_injection;
    if (starry) {
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0 && regs.rip == 0x1005);
        ++regs.rip; /* Starry does not emulate OUTSB. Skip just that byte. */
        CHECK(ioctl(g.cpu, KVM_SET_REGS, &regs) == 0);
    }
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    printf("KVM IRQ: ES=%x base=%llx ready=%d count=%u\n", s.es.selector,
           (unsigned long long)s.es.base, ready, g.ram[0x800]);
    CHECK(s.es.selector == 0x123 && s.es.base == 0x1230);
    CHECK(ready && g.ram[0x800] == 1);
    irq.irq = 0x41;
    CHECK(ioctl(g.cpu, KVM_INTERRUPT, &irq) == 0);
    if (starry) {
        /* Fail during root acquisition before entry, after a previous delivery. */
        CHECK(mprotect(g.ram, 4096, PROT_NONE) == 0);
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EFAULT);
        CHECK(mprotect(g.ram, 4096, PROT_READ | PROT_WRITE) == 0);
        CHECK(g.ram[0x801] == 0);
    }
    run_vcpu(g.cpu);
    CHECK(g.ram[0x800] == 1 && g.ram[0x801] == 1);
    release_guest(g, size);
}

/* The first instruction after HLT records whether the queued IRQ ran first.
 * IN completes on the next KVM_RUN, even if immediate_exit prevents entry. */
static void check_interrupt_shadow(int kvm, size_t size, int starry)
{
    const uint8_t code[] = {
        0xfb, 0xf4,             /* sti; hlt */
        0x88, 0x1e, 0, 0x18,    /* mov [0x1800], bl */
        0xfa, 0xfb, 0xec,       /* cli; sti; in al, dx */
        0x8e, 0xd1, 0xf4,       /* mov ss, cx; hlt */
    };
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    struct kvm_run *run = g.run;
    /* IVT vector 0x40 -> 0000:1504, inc bx; iret. */
    const uint8_t handler[] = {0x04, 0x15, 0, 0, 0x43, 0xcf};
    memcpy(g.ram + 0x500, handler, sizeof(handler));
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    s.idt.base = 0x1400;
    CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
    struct kvm_regs regs = {.rip = 0x1000, .rsp = 0x2000, .rflags = 2, .rdx = 0xe9};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &regs) == 0);
    run_vcpu(g.cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT && run->if_flag);
    int hlt_ready = run->ready_for_interrupt_injection;

    struct kvm_interrupt irq = {.irq = 0x40};
    CHECK(ioctl(g.cpu, KVM_INTERRUPT, &irq) == 0);
    run_vcpu(g.cpu);
    CHECK(run->exit_reason == KVM_EXIT_IO && run->io.direction == KVM_EXIT_IO_IN);
    CHECK(run->io.size == 1 && run->io.count == 1 && run->io.port == 0xe9);
    CHECK(run->io.data_offset < size);
    if (starry)
        CHECK(run->if_flag && !run->ready_for_interrupt_injection);
    *((uint8_t *)run + run->io.data_offset) = 0x5a;
    run->immediate_exit = 1;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rax == 0x5a && regs.rip == 0x1009);
    printf("KVM shadow: HLT ready=%d IRQ first=%u IN ready=%u\n",
           hlt_ready, g.ram[0x800], run->ready_for_interrupt_injection);
    CHECK(hlt_ready && g.ram[0x800] == 1 && regs.rbx == 1);
    CHECK(run->if_flag && run->ready_for_interrupt_injection);
    run->immediate_exit = 0;
    run_vcpu(g.cpu);
    CHECK(run->exit_reason == KVM_EXIT_HLT && run->if_flag && run->ready_for_interrupt_injection);
    release_guest(g, size);
}

/* Leave a read pending and the run area mapped at process exit. The next
 * caller must still be able to create a guest and use the physical CPU. */
static void check_exit(int kvm, size_t size)
{
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        const uint8_t code[] = {0xe4, 0xe9, 0xf4};
        struct guest g = guest_at(kvm, size, code, sizeof(code));
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_IO && g.run->io.direction == KVM_EXIT_IO_IN);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("KVM process: child exited with a pending read");
}

static void check_pair(int kvm, size_t size, int starry)
{
    struct guest g[2];
    for (int i = 0; i < 2; ++i) {
        const uint8_t code[] = {0xb0, "KV"[i], 0xe6, 0xe9, 0xf4};
        g[i] = guest_at(kvm, size, code, sizeof(code));
        run_vcpu(g[i].cpu);
        struct kvm_run *r = g[i].run;
        CHECK(r->exit_reason == KVM_EXIT_IO && r->io.direction == KVM_EXIT_IO_OUT);
        CHECK(r->io.data_offset < size && ((uint8_t *)r)[r->io.data_offset] == "KV"[i]);
    }
    CHECK(mprotect(g[0].ram, 4096, PROT_NONE) == 0);
    run_vcpu(g[1].cpu);
    release_guest(g[1], size);
    if (starry)
        CHECK(ioctl(g[0].cpu, KVM_RUN, 0) == -1 && errno == EFAULT);
    CHECK(mprotect(g[0].ram, 4096, PROT_READ | PROT_WRITE) == 0);
    run_vcpu(g[0].cpu);
    release_guest(g[0], size);
    puts("KVM pair: K and V resumed independently");
}

static void check_mmio(int kvm, size_t size)
{
    /* mov al,0x37; mov [6000],al; mov ax,[6fff]; hlt */
    const uint8_t code[] = {0xb0, 0x37, 0xa2, 0, 0x60, 0xa1, 0xff, 0x6f, 0xf4};
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    struct kvm_run *r = g.run;
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_SYNC_REGS) & KVM_SYNC_X86_REGS);
    struct kvm_regs start;
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &start) == 0);
    start.rbx = 0x3141;
    start.rflags |= 0x200; /* Set IF before the first hardware entry. */
    r->s.regs.regs = start;
    r->kvm_valid_regs = r->kvm_dirty_regs = KVM_SYNC_X86_REGS;
    r->immediate_exit = 1;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
    CHECK(r->if_flag && r->ready_for_interrupt_injection);
    CHECK(!r->kvm_dirty_regs && r->kvm_valid_regs == KVM_SYNC_X86_REGS);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &start) == 0);
    CHECK(start.rbx == 0x3141 && start.rip == 0x1000);
    /* Invalid CR8 is checked after applying dirty GPRs, before guest entry. */
    r->s.regs.regs.rbx = 0x2718;
    r->kvm_dirty_regs = KVM_SYNC_X86_REGS;
    r->cr8 = 16;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINVAL);
    CHECK(!r->kvm_dirty_regs && !r->cr8);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &start) == 0);
    CHECK(start.rbx == 0x2718 && start.rip == 0x1000);
    r->s.regs.regs.rbx = 0xabcd;
    r->immediate_exit = 0;
    run_vcpu(g.cpu);
    CHECK(r->s.regs.regs.rbx == 0x2718);
    CHECK(r->exit_reason == KVM_EXIT_MMIO && r->mmio.is_write && r->mmio.len == 1);
    CHECK(r->mmio.phys_addr == 0x6000 && r->mmio.data[0] == 0x37);
    run_vcpu(g.cpu);
    CHECK(r->exit_reason == KVM_EXIT_MMIO && !r->mmio.is_write && r->mmio.len == 1);
    CHECK(r->mmio.phys_addr == 0x6fff);
    r->immediate_exit = 1;
    r->kvm_valid_regs = UINT64_C(1) << 63;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINVAL);
    r->kvm_valid_regs = 0;
    r->kvm_dirty_regs = UINT64_C(1) << 63;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINVAL);
    r->kvm_dirty_regs = 0;
    /* An untrusted peer may rewrite the header. The kernel remembers
     * which byte is due and publishes the next fragment before EINTR. */
    r->exit_reason = KVM_EXIT_HLT;
    r->mmio.len = UINT32_MAX;
    r->mmio.data[0] = 0x5a;
    CHECK(ioctl(g.cpu, KVM_RUN, 0) == 0);
    CHECK(r->exit_reason == KVM_EXIT_MMIO && !r->mmio.is_write);
    CHECK(r->mmio.len == 1 && r->mmio.phys_addr == 0x7000 && r->immediate_exit);
    struct kvm_regs regs;
    for (int i = 0; i < 2; ++i) {
        r->mmio.data[0] = i ? 0xff : 0x42;
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0);
        CHECK(regs.rax == 0x425a && regs.rip == 0x1008);
    }
    r->immediate_exit = 0;
    run_vcpu(g.cpu);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0 && regs.rip == 0x1009);
    release_guest(g, size);
    puts("KVM MMIO: register sync, mask validation, split read and single completion passed");
}

/* A four-byte access can produce a three-byte MMIO exit. Exercise both
 * directions with distinct bytes so a repeated or skipped fragment is visible. */
static void check_mmio_fragments(int kvm, size_t size)
{
    const uint8_t code[] = {
        0x66, 0xa1, 0xfd, 0x6f, /* mov eax,[6ffd] */
        0xfb, 0x90,             /* sti; nop */
        0x66, 0xa3, 0xfd, 0x7f, /* mov [7ffd],eax */
        0xf4,                   /* hlt */
    };
    const uint8_t value[] = {0x11, 0x22, 0x33, 0x44};
    struct guest g = guest_at(kvm, size, code, sizeof(code));
    struct kvm_run *r = g.run;

    for (unsigned write = 0; write < 2; ++write) {
        for (unsigned offset = 0; offset < sizeof(value);) {
            unsigned len = offset == 0 ? 3 : 1;
            run_vcpu(g.cpu);
            CHECK(r->exit_reason == KVM_EXIT_MMIO && r->mmio.is_write == write);
            CHECK(r->mmio.phys_addr == (write ? 0x7ffd : 0x6ffd) + offset);
            CHECK(r->mmio.len == len);
            if (write) {
                CHECK(!memcmp(r->mmio.data, value + offset, len));
                if (offset == 0) {
                    /* The next fragment returns without re-entering the CPU. */
                    CHECK(r->if_flag && r->ready_for_interrupt_injection);
                    struct kvm_regs regs;
                    CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0);
                    regs.rflags &= ~0x200ULL;
                    CHECK(ioctl(g.cpu, KVM_SET_REGS, &regs) == 0);
                } else {
                    CHECK(!r->if_flag && !r->ready_for_interrupt_injection);
                }
            } else {
                memset(r->mmio.data, 0xee, sizeof(r->mmio.data));
                memcpy(r->mmio.data, value + offset, len);
            }
            offset += len;
        }
    }
    run_vcpu(g.cpu);
    CHECK(r->exit_reason == KVM_EXIT_HLT);
    struct kvm_regs regs;
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &regs) == 0);
    CHECK(regs.rax == 0x44332211 && regs.rip == 0x1000 + sizeof(code));
    release_guest(g, size);
    puts("KVM MMIO: 3+1 byte read and write passed");
}

int main(int argc, char **argv)
{
    CHECK(argc == 1 || (argc == 2 && !strcmp(argv[1], "--starry")));
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    CHECK(kvm >= 0);
    struct stat st;
    CHECK(fstat(kvm, &st) == 0 && S_ISCHR(st.st_mode));
    int other = openat(AT_FDCWD, "/dev/kvm", O_RDWR | O_CLOEXEC);
    CHECK(other >= 0 && fcntl(other, F_GETFD) == FD_CLOEXEC);
    CHECK(ioctl(other, KVM_GET_API_VERSION, 1) == -1 && errno == EINVAL);
    CHECK(close(other) == 0);
    CHECK(ioctl(kvm, KVM_GET_API_VERSION, 0) == KVM_API_VERSION);
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY) > 0);
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_IMMEDIATE_EXIT) > 0);
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, 0x7fffffff) == 0);
    struct kvm_msr_list probe = {0};
    CHECK(ioctl(kvm, KVM_GET_MSR_INDEX_LIST, &probe) == -1 && errno == E2BIG);
    CHECK(probe.nmsrs && probe.nmsrs <= 65536);
    struct kvm_msr_list *msrs = calloc(1, sizeof(*msrs) + probe.nmsrs * sizeof(uint32_t));
    CHECK(msrs);
    msrs->nmsrs = probe.nmsrs;
    CHECK(ioctl(kvm, KVM_GET_MSR_INDEX_LIST, msrs) == 0 && msrs->nmsrs == probe.nmsrs);
    free(msrs);
    check_legacy_cpuid_leaf2(kvm);
    int size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    CHECK(size >= (int)sizeof(struct kvm_run));
    if (argc == 2)
        check_create_permission(kvm);
    check_rep_outsb(kvm, (size_t)size, argc == 2);
    check_guest(kvm, size, 'J', 0);
    check_guest(kvm, size, 'U', argc == 2);
    puts("KVM execution: pending IN completed once, IRQ delivered on resume");
    check_memory(kvm, (size_t)size, argc == 2);
    check_irq_range(kvm, (size_t)size);
    check_irq_delivery(kvm, (size_t)size, argc == 2);
    check_interrupt_shadow(kvm, (size_t)size, argc == 2);
    check_run_mask(kvm, (size_t)size);
    check_exit(kvm, (size_t)size);
    check_pair(kvm, (size_t)size, argc == 2);
    check_mmio(kvm, (size_t)size);
    check_mmio_fragments(kvm, (size_t)size);
    CHECK(close(kvm) == 0);
    puts("KVM_VMX_PASSED");
    return 0;
}
