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
}

/* Compare the configured model with both ioctl readback and guest CPUID. */
static uint32_t configure_cpuid(int kvm, int cpu)
{
    enum { capacity = 256 };
    struct kvm_cpuid2 *table = calloc(1, sizeof(*table) + capacity * sizeof(table->entries[0]));
    CHECK(table);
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
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == 0);
    slot.memory_size = 4096;
    slot.guest_phys_addr++;
    CHECK(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &slot) == -1 && errno == EINVAL);
    int cpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    CHECK(cpu >= 0);
    CHECK(fcntl(cpu, F_GETFD) == FD_CLOEXEC);
    CHECK(ioctl(vm, KVM_CREATE_VCPU, 0) == -1 && errno == EEXIST);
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
    };
    memcpy(mem + 0x400 + 13 * 4, gp_vector, sizeof(gp_vector));
    memcpy(mem + 0x200, gp_handler, sizeof(gp_handler));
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
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0 && regs.rip == 0x1111);
    CHECK(mprotect(data, 4096, PROT_READ | PROT_WRITE) == 0 && *data == 0x63);
    *data = 0x64;
    run_vcpu(cpu);
    alarm(0);
    CHECK(run->exit_reason == KVM_EXIT_HLT);
    CHECK(ioctl(cpu, KVM_GET_REGS, &regs) == 0 && (regs.rax & 255) == 0x64);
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
    int size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    CHECK(size >= (int)sizeof(struct kvm_run));
    if (argc == 2)
        check_create_permission(kvm);
    check_guest(kvm, size, 'J', 0);
    check_guest(kvm, size, 'U', argc == 2);
    puts("KVM execution: pending IN completed once, IRQ delivered on resume");
    check_memory(kvm, (size_t)size, argc == 2);
    CHECK(close(kvm) == 0);
    puts("KVM_VMX_PASSED");
    return 0;
}
