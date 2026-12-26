#ifndef KVM_REALMODE_UAPI_H
#define KVM_REALMODE_UAPI_H

#if defined(__has_include)
#if __has_include(<linux/kvm.h>)
#include <linux/kvm.h>
#define KVM_UAPI_HAVE_SYSTEM_HEADER 1
#endif
#endif

#ifndef KVM_UAPI_HAVE_SYSTEM_HEADER
#include <stdint.h>

#define KVM_API_VERSION 12
#define KVM_CAP_USER_MEMORY 3
#define KVM_EXIT_IO 2
#define KVM_EXIT_HLT 5
#define KVM_EXIT_IO_IN 0
#define KVM_EXIT_IO_OUT 1

#define KVM_GET_API_VERSION 0x0000AE00U
#define KVM_CREATE_VM 0x0000AE01U
#define KVM_CHECK_EXTENSION 0x0000AE03U
#define KVM_GET_VCPU_MMAP_SIZE 0x0000AE04U
#define KVM_CREATE_VCPU 0x0000AE41U
#define KVM_SET_USER_MEMORY_REGION 0x4020AE46U
#define KVM_RUN 0x0000AE80U
#define KVM_GET_REGS 0x8090AE81U
#define KVM_SET_REGS 0x4090AE82U
#define KVM_GET_SREGS 0x8138AE83U
#define KVM_SET_SREGS 0x4138AE84U

struct kvm_userspace_memory_region {
    uint32_t slot;
    uint32_t flags;
    uint64_t guest_phys_addr;
    uint64_t memory_size;
    uint64_t userspace_addr;
};

struct kvm_regs {
    uint64_t rax, rbx, rcx, rdx;
    uint64_t rsi, rdi, rsp, rbp;
    uint64_t r8, r9, r10, r11;
    uint64_t r12, r13, r14, r15;
    uint64_t rip, rflags;
};

struct kvm_segment {
    uint64_t base;
    uint32_t limit;
    uint16_t selector;
    uint8_t type;
    uint8_t present, dpl, db, s, l, g, avl;
    uint8_t unusable;
    uint8_t padding;
};

struct kvm_dtable {
    uint64_t base;
    uint16_t limit;
    uint16_t padding[3];
};

struct kvm_sregs {
    struct kvm_segment cs, ds, es, fs, gs, ss;
    struct kvm_segment tr, ldt;
    struct kvm_dtable gdt, idt;
    uint64_t cr0, cr2, cr3, cr4;
    uint64_t cr8, efer, apic_base;
    uint64_t interrupt_bitmap[4];
};

struct kvm_run {
    uint8_t request_interrupt_window;
    uint8_t immediate_exit;
    uint8_t padding1[6];
    uint32_t exit_reason;
    uint8_t ready_for_interrupt_injection;
    uint8_t if_flag;
    uint16_t flags;
    uint64_t cr8;
    uint64_t apic_base;
    union {
        struct {
            uint8_t direction;
            uint8_t size;
            uint16_t port;
            uint32_t count;
            uint64_t data_offset;
        } io;
        struct {
            uint64_t hardware_entry_failure_reason;
            uint32_t cpu;
        } fail_entry;
        char padding[256];
    };
    uint64_t kvm_valid_regs;
    uint64_t kvm_dirty_regs;
    union {
        char padding[2048];
    } s;
};

_Static_assert(sizeof(struct kvm_userspace_memory_region) == 32, "region size");
_Static_assert(sizeof(struct kvm_regs) == 144, "regs size");
_Static_assert(sizeof(struct kvm_sregs) == 312, "sregs size");
_Static_assert(sizeof(struct kvm_run) == 2352, "run size");
#endif

#endif
