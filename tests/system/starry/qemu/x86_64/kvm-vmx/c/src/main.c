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

/* Starry exposes one four-level address model. Linux may offer other widths. */
static void check_cpuid_widths(int kvm, int cpu)
{
    enum { capacity = 256, widths = (48U << 8) | 36U };
    const size_t size = sizeof(struct kvm_cpuid2) + capacity * sizeof(struct kvm_cpuid_entry2);
    struct kvm_cpuid2 *original = calloc(1, size), *table = calloc(1, size);
    CHECK(original && table);
    original->nent = capacity;
    CHECK(ioctl(kvm, KVM_GET_SUPPORTED_CPUID, original) == 0);
    CHECK(original->nent <= capacity);
    uint32_t leaf = 0;
    while (leaf < original->nent && original->entries[leaf].function != 0x80000008) ++leaf;
    CHECK(leaf < original->nent);
    CHECK((original->entries[leaf].eax & 0xffff) == widths);
    CHECK(ioctl(cpu, KVM_SET_CPUID2, original) == 0);

    const uint32_t conflicts[] = {(48U << 8) | 40U, (48U << 8) | 32U, (57U << 8) | 36U};
    for (size_t i = 0; i < sizeof(conflicts) / sizeof(conflicts[0]); ++i) {
        memcpy(table, original, size);
        table->entries[leaf].eax = conflicts[i];
        CHECK(ioctl(cpu, KVM_SET_CPUID2, table) == -1);
        CHECK(errno == EINVAL);
        memset(table, 0, size);
        table->nent = capacity;
        CHECK(ioctl(cpu, KVM_GET_CPUID2, table) == 0 && table->nent == original->nent);
        CHECK(!memcmp(table->entries, original->entries, table->nent * sizeof(table->entries[0])));
    }
    /* A valid first address leaf must not hide a conflicting duplicate. */
    CHECK(original->nent < capacity);
    memcpy(table, original, size);
    table->entries[table->nent] = original->entries[leaf];
    table->entries[table->nent++].eax = conflicts[0];
    CHECK(ioctl(cpu, KVM_SET_CPUID2, table) == -1 && errno == EINVAL);

    /* A partial table must round-trip without a synthesized address leaf. */
    --original->nent;
    original->entries[leaf] = original->entries[original->nent];
    CHECK(ioctl(cpu, KVM_SET_CPUID2, original) == 0);
    memset(table, 0, size);
    table->nent = capacity;
    CHECK(ioctl(cpu, KVM_GET_CPUID2, table) == 0 && table->nent == original->nent);
    CHECK(!memcmp(table->entries, original->entries, table->nent * sizeof(table->entries[0])));
    free(table);
    free(original);
    puts("KVM_CPUID_WIDTHS_PASSED");
}

static void check_cpuid_tables(int kvm, int starry)
{
    /* QEMU 6.2 submits these deprecated flags even for a single leaf 2 entry. */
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
    puts("KVM_CPUID_LEAF2_PASSED");
    if (starry)
        check_cpuid_widths(kvm, cpu);
    CHECK(close(cpu) == 0);
    CHECK(close(vm) == 0);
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
    uint32_t features = 0, widths = 0;
    for (uint32_t i = 0; i < table->nent; ++i) {
        const struct kvm_cpuid_entry2 *e = &table->entries[i];
        if (e->function == 0x80000001) features = e->edx;
        if (e->function == 0x80000008) widths = e->eax;
    }
    const uint32_t need = (1U << 29) | (1U << 20) | (1U << 11); /* LM, NX, SYSCALL */
    CHECK((features & need) == need);
    CHECK((widths & 0xff) >= 36 && ((widths >> 8) & 0xff) >= 48);
    /* QEMU marks the cache descriptor leaf STATEFUL_FUNC | STATE_READ_NEXT. */
    uint32_t leaf = 0;
    while (leaf < table->nent && table->entries[leaf].function != 2) ++leaf;
    CHECK(leaf < capacity);
    if (leaf == table->nent) {
        table->entries[leaf].function = 2;
        ++table->nent;
    }
    table->entries[leaf].flags |= 6;
    CHECK(ioctl(cpu, KVM_SET_CPUID2, table) == 0);
    table->entries[leaf].flags = 0;
    table->entries[0].eax = 0;
    table->nent = capacity;
    CHECK(ioctl(cpu, KVM_GET_CPUID2, table) == 0);
    CHECK(table->nent > leaf && table->entries[0].eax == max_leaf);
    CHECK(table->entries[leaf].function == 2 && (table->entries[leaf].flags & 6) == 6);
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

/* Enter through LSTAR, then use SWAPGS and CR2 across userspace MMIO. */
static void check_long_syscall(struct guest g, uint64_t entry, int starry)
{
    const uint8_t handler[] = {
        0x44, 0x89, 0x87, 0, 0x20, 0, 0,       /* mov %r8d, 0x2000(%rdi): ROM */
        0x41, 0xc7, 0x04, 0x24, 1, 0, 0, 0,   /* movl $1, (%r12): IOAPIC selector */
        0x45, 0x8b, 0x4c, 0x24, 0x10,          /* mov 0x10(%r12), %r9d: IOAPIC window */
        0x41, 0x0f, 0x92, 0xc6,                /* setc %r14b before logical operations */
        0x45, 0x09, 0x4c, 0x24, 0x10,          /* or %r9d, 0x10(%r12) */
        0x41, 0x0b, 0x44, 0x24, 0x10,          /* or 0x10(%r12), %eax */
        0x41, 0x23, 0x54, 0x24, 0x10,          /* and 0x10(%r12), %edx */
        0x45, 0x21, 0x44, 0x24, 0x10,          /* and %r8d, 0x10(%r12) */
        0x0f, 0x01, 0xf8,                      /* swapgs */
        0x65, 0x4c, 0x8b, 0x24, 0x25, 0, 0, 0, 0, /* mov %gs:0, %r12 */
        0x41, 0x0f, 0x20, 0xd5,                /* mov %cr2, %r13 */
        0x0f, 0x22, 0xd6,                      /* mov %rsi, %cr2 */
        0x45, 0x0f, 0x22, 0xc0,                /* mov %r8, %cr8 */
        0x44, 0x8b, 0x7f, 0x50,                /* mov 0x50(%rdi), %r15d */
        0x44, 0x89, 0xbf, 0x50, 1, 0, 0,       /* mov %r15d, 0x150(%rdi) */
        0xf7, 0x87, 0, 3, 0, 0, 0, 0x10, 0, 0, /* testl $0x1000, 0x300(%rdi) */
        0x0f, 0x94, 0xc3,                      /* setz %bl */
        0x46, 0x85, 0x84, 0x97, 0, 2, 0, 0,    /* test %r8d, 0x200(%rdi,%r10,4) */
        0x41, 0x0f, 0x95, 0xc0,                /* setnz %r8b */
        0x81, 0x8f, 0x20, 3, 0, 0, 0, 0, 1, 0, /* orl $0x10000, 0x320(%rdi) */
        0x81, 0xa7, 0x20, 3, 0, 0, 0xff, 0xff, 0xfe, 0xff, /* andl $~0x10000, 0x320(%rdi) */
        0x45, 0x0f, 0x20, 0xc2,                /* mov %cr8, %r10 */
        0x45, 0x0f, 0x22, 0xc0,                /* mov %r8, %cr8: lower TPR from 3 to 1 */
        0xf4,
    };
    uint32_t *rom = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(rom != MAP_FAILED);
    *rom = 0x12345678;
    struct kvm_userspace_memory_region slot = {
        .slot = 2, .flags = KVM_MEM_READONLY, .guest_phys_addr = 0x8000,
        .memory_size = 4096, .userspace_addr = (uintptr_t)rom,
    };
    CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    uint64_t marker = UINT64_C(0x8877665544332211);
    memcpy(g.ram + 0x280, (uint8_t[]){0x0f, 0x05}, 2); /* syscall */
    memcpy(g.ram + 0x300, handler, sizeof(handler));
    memcpy(g.ram + 0x500, &marker, sizeof(marker));
    struct kvm_msrs *m = calloc(1, sizeof(*m) + 6 * sizeof(m->entries[0]));
    CHECK(m);
    m->nmsrs = 6;
    m->entries[0] = (struct kvm_msr_entry){.index = 0xc0000080, .data = 0x501}; /* SCE */
    m->entries[1] = (struct kvm_msr_entry){.index = 0xc0000081, .data = 8ULL << 32};
    m->entries[2] = (struct kvm_msr_entry){.index = 0xc0000082, .data = entry + 0x100};
    m->entries[3] = (struct kvm_msr_entry){.index = 0xc0000084, .data = 1}; /* mask CF */
    m->entries[4] = (struct kvm_msr_entry){.index = 0xc0000102, .data = entry + 0x300};
    m->entries[5] = (struct kvm_msr_entry){.index = 0xc0000082, .data = 1ULL << 60};
    CHECK(ioctl(g.cpu, KVM_SET_MSRS, m) == 5); /* noncanonical LSTAR */

    struct kvm_regs r = {.rip = entry + 0x80, .rflags = 3, .rsi = entry,
                         .rax = UINT64_C(0xffffffff40000000), .rdx = UINT64_C(0xffffffff0000ffff),
                         .rdi = entry + 0x4e00, .r8 = 3, .r10 = 4, .r12 = entry + 0x5e00,
                         .r15 = UINT64_MAX};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    const uint32_t version = 0x170011, reply = 0x89abcdef;
    const struct {
        uint64_t addr;
        enum { READ32, WRITE32 } direction;
        uint32_t value;
    } accesses[] = {
        {0x8000, WRITE32, 3},           /* read-only slot */
        {0x7000, WRITE32, 1},           /* I/O APIC selector */
        {0x7010, READ32, version},      /* data window via R12 */
        {0x7010, READ32, 0x80000000},   /* OR into memory */
        {0x7010, WRITE32, 0x80170011},
        {0x7010, READ32, 0x80170011},   /* OR into EAX */
        {0x7010, READ32, 0x80170011},   /* AND into EDX */
        {0x7010, READ32, 0x80170011},   /* AND into memory */
        {0x7010, WRITE32, 1},
        {0x6050, READ32, reply},        /* MOV through R15D */
        {0x6150, WRITE32, reply},
        {0x6300, READ32, 0},            /* TEST immediate */
        {0x6210, READ32, 2},            /* TEST indexed interrupt bitmap */
        {0x6320, READ32, 0},            /* mask the timer */
        {0x6320, WRITE32, 0x10000},
        {0x6320, READ32, 0x10000},      /* unmask the timer */
        {0x6320, WRITE32, 0},
    };
    const size_t count = sizeof(accesses) / sizeof(accesses[0]);
    const uint64_t logic_flags = 0x8c5; /* OF, SF, ZF, PF, CF */
    const uint64_t zf = UINT64_C(1) << 6;
    struct kvm_regs before = {0};
    for (size_t i = 0; i < count; ++i) {
        run_vcpu(g.cpu);
        CHECK(g.run->exit_reason == KVM_EXIT_MMIO && g.run->mmio.len == 4);
        CHECK(g.run->mmio.phys_addr == accesses[i].addr);
        CHECK(g.run->mmio.is_write == (accesses[i].direction == WRITE32));
        /* The final AND reads the masked timer and writes back zero. */
        if (starry && i + 2 == count) {
            CHECK(ioctl(g.cpu, KVM_GET_REGS, &before) == 0);
            CHECK(!(before.rflags & zf));
        }
        if (g.run->mmio.is_write)
            CHECK(!memcmp(g.run->mmio.data, &accesses[i].value, sizeof(uint32_t)));
        else
            memcpy(g.run->mmio.data, &accesses[i].value, sizeof(uint32_t));
    }
    CHECK(g.run->cr8 == 3);
    if (starry) {
        /* Linux may already write back registers on the MMIO write exit. */
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == before.rip);
        CHECK((r.rflags & logic_flags) == (before.rflags & logic_flags));

        /* Complete the write without executing the following MOV from CR8. */
        g.run->immediate_exit = 1;
        CHECK(ioctl(g.cpu, KVM_RUN, 0) == -1 && errno == EINTR);
        CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0);
        CHECK(r.rip == before.rip + 10); /* andl imm32, disp32(%rdi) */
        CHECK(r.rflags & zf);
        g.run->immediate_exit = 0;
    }
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_SET_TPR && g.run->cr8 == 1);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rip == entry + 0x100 + sizeof(handler) - 1);
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rip == entry + 0x100 + sizeof(handler));
    CHECK((r.r11 & 1) && !r.r14 && (r.rflags & logic_flags) == 0x44 && r.rcx == entry + 0x82);
    CHECK(r.rax == 0xc0170011 && r.rdx == 0x11);
    CHECK(r.rbx == 1 && r.r8 == 1 && r.r9 == version && r.r10 == 3 && g.run->cr8 == 1);
    CHECK(r.r12 == marker && r.r13 == 0x12345678 && r.r15 == reply);
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.cr2 == entry && s.gs.base == entry + 0x300);
    CHECK(ioctl(g.cpu, KVM_GET_MSRS, m) == 6);
    CHECK(m->entries[0].data == s.efer && m->entries[4].data == 0 && m->entries[5].data == entry + 0x100);
    free(m);
    CHECK(*rom == 0x12345678);
    slot.memory_size = 0;
    CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    CHECK(munmap(rom, 4096) == 0);
    puts("KVM long mode: read-only slot write exited as MMIO and preserved backing memory");
    puts("KVM long mode: SYSCALL, SWAPGS, CR2, CR8, SET_TPR and 32-bit MMIO passed");
}

/* A guest cannot clear CR4.PAE while IA-32e mode is active. Check the
 * exception frame, since a userspace error cannot stand in for a guest #GP. */
static void check_long_fault(struct guest g, uint64_t entry)
{
    const uint64_t gate[] = {UINT64_C(0x00008e0000081400), 0}; /* CS=8, RIP=0x1400 */
    const uint8_t handler[] = {
        0x48, 0x8b, 0x14, 0x24,       /* mov (%rsp), %rdx: error code */
        0x48, 0x8b, 0x5c, 0x24, 0x08, /* mov 8(%rsp), %rbx: fault RIP */
        0xf4,
    };
    memcpy(g.ram + 0x600 + 13 * 16, gate, sizeof(gate));
    memcpy(g.ram + 0x400, handler, sizeof(handler));
    memcpy(g.ram + 0x280, (uint8_t[]){0x0f, 0x22, 0xe0, 0xf4}, 4); /* mov %rax, %cr4 */
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    s.idt.base = 0x1600;
    s.idt.limit = 14 * 16 - 1;
    CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
    struct kvm_regs r = {.rip = entry + 0x80, .rsp = 0x1800, .rflags = 2, .rdx = UINT64_MAX};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rip == 0x1400 + sizeof(handler));
    CHECK(r.rdx == 0 && r.rbx == entry + 0x80);
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.cr4 == 0x20 && s.efer == 0x500);
    puts("KVM long mode: invalid MOV CR4 delivered #GP(0) at the faulting RIP");
}

/* Start the same 64-bit payload either via SET_SREGS or a protected-mode
 * bootstrap. The high alias and R8 survive a userspace I/O completion. */
static void check_long_mode(int kvm, size_t size, int bootstrap, int starry)
{
    static const uint8_t setup[] = {
        0xb8, 0x20, 0, 0, 0, 0x0f, 0x22, 0xe0, /* CR4.PAE */
        0xb8, 0, 0x20, 0, 0, 0x0f, 0x22, 0xd8, /* CR3 = 0x2000 */
        0xb9, 0x80, 0, 0, 0xc0, 0x0f, 0x32,   /* rdmsr EFER */
        0x0d, 0, 1, 0, 0, 0x0f, 0x30,         /* set EFER.LME */
        0x0f, 0x20, 0xc0, 0x0d, 0, 0, 0, 0x80, 0x0f, 0x22, 0xc0, /* CR0.PG */
        0xea, 0, 0x11, 0, 0, 8, 0,            /* ljmp $8, $0x1100 */
    };
    static const uint8_t payload[] = {
        0xb8, 1, 0, 0, 0x80, 0x0f, 0xa2, 0x41, 0x89, 0xd1, /* CPUID LM -> R9D */
        0xb9, 0x80, 0, 0, 0xc0, 0x0f, 0x32, 0x41, 0x89, 0xc2, /* EFER -> R10D */
        0x41, 0x0f, 0x20, 0xc3,              /* mov %cr0, %r11 */
        0x41, 0x0f, 0x20, 0xe4,              /* mov %cr4, %r12 */
        0x41, 0x0f, 0x01, 0xe5,              /* smsw %r13d */
        0x49, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8,  /* movabs $0x0807060504030201, %r8 */
        0xe4, 0xe9, 0x49, 0x01, 0xc0, 0xf4, /* in $0xe9, %al; add %rax, %r8; hlt */
    };
    struct guest g = guest_at(kvm, size, setup, sizeof(setup));
    configure_cpuid(kvm, g.cpu);
    uint64_t *pt = mmap(NULL, 3 * 4096, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(pt != MAP_FAILED);
    pt[0] = pt[256] = 0x3003; /* identity and 0xffff800000000000 */
    pt[512] = 0x4003;
    pt[1024] = 0x83; /* a 2 MiB page */
    struct kvm_userspace_memory_region slot = {
        .slot = 1, .guest_phys_addr = 0x2000, .memory_size = 3 * 4096,
        .userspace_addr = (uintptr_t)pt,
    };
    CHECK(ioctl(g.vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    const uint64_t gdt[] = {0, 0x00af9b000000ffff, 0x00cf93000000ffff, 0x00cf9b000000ffff};
    memcpy(g.ram + 0x800, gdt, sizeof(gdt));
    memcpy(g.ram + 0x100, (uint8_t[]){0xff, 0xe6}, 2); /* jmp *%rsi */
    memcpy(g.ram + 0x200, payload, sizeof(payload));
    struct kvm_sregs s;
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0);
    s.gdt.base = 0x1800;
    s.gdt.limit = sizeof(gdt) - 1;
    s.cs = (struct kvm_segment){
        .selector = bootstrap ? 24 : 8, .type = 11, .limit = UINT32_MAX,
        .present = 1, .s = 1, .g = 1, .db = bootstrap, .l = !bootstrap,
    };
    s.ds = s.es = s.ss = s.fs = s.gs = (struct kvm_segment){
        .selector = 16, .type = 3, .limit = UINT32_MAX,
        .present = 1, .s = 1, .g = 1, .db = 1,
    };
    s.cr0 = 0x31;
    s.cr2 = 0x12345678;
    if (!bootstrap) {
        s.cr0 |= 1U << 31;
        s.cr4 = 0x20;
        s.efer = 0x500;
        if (starry) {
            const uint64_t limit = 1ULL << 36;
            s.cr3 = limit - 4096;
            CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
            s.cr3 = limit;
            CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == -1 && errno == EINVAL);
            CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.cr3 == limit - 4096);
        }
        s.cr3 = 0x2000;
    }
    CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == 0);
    if (!bootstrap) {
        s.cr4 = 0;
        CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == -1 && errno == EINVAL);
        CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.cr4 == 0x20);
        s.efer &= ~(1ULL << 10); /* PG and LME require LMA. */
        CHECK(ioctl(g.cpu, KVM_SET_SREGS, &s) == -1 && errno == EINVAL);
        CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.efer == 0x500);
    }
    const uint64_t entry = UINT64_C(0xffff800000001200);
    struct kvm_regs r = {.rip = bootstrap ? 0x1000 : entry, .rsi = entry, .rflags = 2};
    CHECK(ioctl(g.cpu, KVM_SET_REGS, &r) == 0);
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_IO && g.run->io.direction == KVM_EXIT_IO_IN);
    CHECK(g.run->io.port == 0xe9 && g.run->io.size == 1 && g.run->io.count == 1);
    ((uint8_t *)g.run)[g.run->io.data_offset] = 0x42;
    run_vcpu(g.cpu);
    CHECK(g.run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(g.cpu, KVM_GET_REGS, &r) == 0 && r.rip == entry + sizeof(payload));
    CHECK((r.r9 & (1U << 29)) && r.r10 == 0x500 && r.r8 == UINT64_C(0x0807060504030743));
    CHECK(ioctl(g.cpu, KVM_GET_SREGS, &s) == 0 && s.cs.l && !s.cs.db);
    CHECK(s.cr0 == 0x80000031 && s.cr3 == 0x2000 && s.cr4 == 0x20 && s.efer == 0x500);
    CHECK(r.r11 == s.cr0 && r.r12 == s.cr4 && (uint16_t)r.r13 == (uint16_t)s.cr0);
    printf("KVM long mode: %s RIP=%#llx EFER=%#llx R8=%#llx\n",
           bootstrap ? "guest" : "SET_SREGS", (unsigned long long)r.rip,
           (unsigned long long)s.efer, (unsigned long long)r.r8);
    if (bootstrap)
        check_long_syscall(g, entry, starry);
    else
        check_long_fault(g, entry);
    release_guest(g, size);
    CHECK(munmap(pt, 3 * 4096) == 0);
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
    const uint32_t syscall_msrs[] = {0xc0000081, 0xc0000082, 0xc0000083, 0xc0000084, 0xc0000102};
    for (size_t i = 0; i < sizeof(syscall_msrs) / sizeof(*syscall_msrs); ++i) {
        uint32_t j = 0;
        while (j < msrs->nmsrs && msrs->indices[j] != syscall_msrs[i]) ++j;
        CHECK(j < msrs->nmsrs);
    }
    free(msrs);
    check_cpuid_tables(kvm, argc == 2);
    int size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    CHECK(size >= (int)sizeof(struct kvm_run));
    if (argc == 2)
        check_create_permission(kvm);
    check_guest(kvm, size, 'J', 0);
    check_guest(kvm, size, 'U', argc == 2);
    puts("KVM execution: pending IN completed once, IRQ delivered on resume");
    check_long_mode(kvm, (size_t)size, 0, argc == 2);
    check_long_mode(kvm, (size_t)size, 1, argc == 2);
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
