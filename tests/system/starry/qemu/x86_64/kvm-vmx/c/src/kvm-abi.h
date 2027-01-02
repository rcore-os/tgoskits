/* Linux v6.18 x86-64 KVM UAPI subset for the minimal Starry musl sysroot. */
#pragma once
#include <stdint.h>
#include <sys/ioctl.h>

#define KVM_MEM_READONLY (1U << 1)

struct kvm_userspace_memory_region {
    uint32_t slot, flags;
    uint64_t guest_phys_addr, memory_size, userspace_addr;
};

struct kvm_regs {
    uint64_t rax, rbx, rcx, rdx, rsi, rdi, rsp, rbp;
    uint64_t r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags;
};

struct kvm_segment {
    uint64_t base;
    uint32_t limit;
    uint16_t selector;
    uint8_t type, present, dpl, db, s, l, g, avl, unusable, padding;
};

struct kvm_sregs {
    struct kvm_segment cs, ds, es, fs, gs, ss, tr, ldt;
    struct { uint64_t base; uint16_t limit, padding[3]; } gdt, idt;
    uint64_t cr0, cr2, cr3, cr4, cr8, efer, apic_base, interrupt_bitmap[4];
};

/* Linux x86 UAPI prefix for toolchains without linux/kvm.h. */
struct kvm_run {
    uint8_t request_interrupt_window, immediate_exit, padding[6];
    uint32_t exit_reason;
    uint8_t ready_for_interrupt_injection, if_flag;
    uint16_t flags;
    uint64_t cr8, apic_base;
    union {
        struct {
            uint8_t direction, size;
            uint16_t port;
            uint32_t count;
            uint64_t data_offset;
        } io;
        struct {
            uint64_t phys_addr;
            uint8_t data[8];
            uint32_t len;
            uint8_t is_write;
        } mmio;
        uint8_t payload[256];
    };
    uint64_t kvm_valid_regs, kvm_dirty_regs;
    struct { struct { struct kvm_regs regs; } regs; } s;
};

#define KVM_EXIT_MMIO 6
#define KVM_CAP_SYNC_REGS 74
#define KVM_SYNC_X86_REGS 1
#define KVM_API_VERSION 12
#define KVM_CAP_USER_MEMORY 3
#define KVM_CAP_IMMEDIATE_EXIT 136
#define KVM_EXIT_IO 2
#define KVM_EXIT_HLT 5
#define KVM_EXIT_SET_TPR 11
#define KVM_EXIT_IO_IN 0
#define KVM_EXIT_IO_OUT 1
#define KVM_GET_API_VERSION _IO(0xae, 0)
#define KVM_CREATE_VM _IO(0xae, 1)
#define KVM_CHECK_EXTENSION _IO(0xae, 3)
#define KVM_GET_VCPU_MMAP_SIZE _IO(0xae, 4)
#define KVM_CREATE_VCPU _IO(0xae, 0x41)
#define KVM_SET_USER_MEMORY_REGION _IOW(0xae, 0x46, struct kvm_userspace_memory_region)
#define KVM_SET_TSS_ADDR _IO(0xae, 0x47)
#define KVM_RUN _IO(0xae, 0x80)
#define KVM_GET_REGS _IOR(0xae, 0x81, struct kvm_regs)
#define KVM_SET_REGS _IOW(0xae, 0x82, struct kvm_regs)
#define KVM_GET_SREGS _IOR(0xae, 0x83, struct kvm_sregs)
#define KVM_SET_SREGS _IOW(0xae, 0x84, struct kvm_sregs)

struct kvm_cpuid_entry2 {
    uint32_t function, index, flags, eax, ebx, ecx, edx, padding[3];
};
struct kvm_cpuid2 {
    uint32_t nent, padding;
    struct kvm_cpuid_entry2 entries[];
};
#define KVM_GET_SUPPORTED_CPUID _IOWR(0xae, 0x05, struct kvm_cpuid2)
#define KVM_SET_CPUID2 _IOW(0xae, 0x90, struct kvm_cpuid2)
#define KVM_GET_CPUID2 _IOWR(0xae, 0x91, struct kvm_cpuid2)

struct kvm_msr_list { uint32_t nmsrs, indices[]; };
#define KVM_GET_MSR_INDEX_LIST _IOWR(0xae, 0x02, struct kvm_msr_list)
struct kvm_msr_entry { uint32_t index, reserved; uint64_t data; };
struct kvm_msrs { uint32_t nmsrs, pad; struct kvm_msr_entry entries[]; };
#define KVM_GET_MSRS _IOWR(0xae, 0x88, struct kvm_msrs)
#define KVM_SET_MSRS _IOW(0xae, 0x89, struct kvm_msrs)

struct kvm_mp_state { uint32_t mp_state; };
#define KVM_MP_STATE_RUNNABLE 0
#define KVM_MP_STATE_HALTED 3
#define KVM_GET_MP_STATE _IOR(0xae, 0x98, struct kvm_mp_state)
#define KVM_SET_MP_STATE _IOW(0xae, 0x99, struct kvm_mp_state)

struct kvm_interrupt { uint32_t irq; };
struct kvm_irq_level { uint32_t irq, level; };
struct kvm_irq_routing_entry {
    uint32_t gsi, type, flags, pad;
    union {
        struct { uint32_t address_lo, address_hi, data, pad; } msi;
        uint32_t pad[8];
    } u;
};
struct kvm_irq_routing {
    uint32_t nr, flags;
    struct kvm_irq_routing_entry entries[];
};
#define KVM_IRQ_ROUTING_MSI 2
#define KVM_SET_GSI_ROUTING _IOW(0xae, 0x6a, struct kvm_irq_routing)
#define KVM_IRQ_LINE _IOW(0xae, 0x61, struct kvm_irq_level)
#define KVM_SET_SIGNAL_MASK _IOW(0xae, 0x8b, uint32_t)
#define KVM_INTERRUPT _IOW(0xae, 0x86, struct kvm_interrupt)

struct kvm_enable_cap {
    uint32_t cap, flags;
    uint64_t args[4];
    uint8_t pad[64];
};
#define KVM_ENABLE_CAP _IOW(0xae, 0xa3, struct kvm_enable_cap)
