#ifndef TEST_PROC_TASK_STATUS_TID_ARCH_REGS_H
#define TEST_PROC_TASK_STATUS_TID_ARCH_REGS_H

#include <errno.h>
#include <stdint.h>

#if defined(__x86_64__)
struct arch_user_regs {
    uint64_t r15, r14, r13, r12, rbp, rbx, r11, r10, r9, r8;
    uint64_t rax, rcx, rdx, rsi, rdi, orig_rax, rip, cs, eflags, rsp, ss;
    uint64_t fs_base, gs_base, ds, es, fs, gs;
};

static inline unsigned long regs_get_sp(const struct arch_user_regs *r)
{
    return (unsigned long)r->rsp;
}

static inline unsigned long regs_get_pc(const struct arch_user_regs *r)
{
    return (unsigned long)r->rip;
}

static inline long regs_get_syscall_nr(const struct arch_user_regs *r)
{
    return (long)r->orig_rax;
}

static inline void regs_get_syscall_args(const struct arch_user_regs *r, unsigned long out[6])
{
    out[0] = (unsigned long)r->rdi;
    out[1] = (unsigned long)r->rsi;
    out[2] = (unsigned long)r->rdx;
    out[3] = (unsigned long)r->r10;
    out[4] = (unsigned long)r->r8;
    out[5] = (unsigned long)r->r9;
}

static inline int regs_get_exit_orig_arg0(const struct arch_user_regs *r, unsigned long *out)
{
    *out = (unsigned long)r->rdi;
    return 1;
}

static inline int regs_check_entry_abi(const struct arch_user_regs *r)
{
    return r->rax == (uint64_t)(-(int64_t)ENOSYS);
}

static inline void regs_set_sp(struct arch_user_regs *r, unsigned long v)
{
    r->rsp = (uint64_t)v;
}

static inline void regs_set_arg0(struct arch_user_regs *r, unsigned long v)
{
    r->rdi = (uint64_t)v;
}

static inline void regs_set_arg4(struct arch_user_regs *r, unsigned long v)
{
    r->r8 = (uint64_t)v;
}

static inline void regs_set_retval(struct arch_user_regs *r, unsigned long v)
{
    r->rax = (uint64_t)v;
}

static inline void regs_set_pc(struct arch_user_regs *r, unsigned long v)
{
    r->rip = (uint64_t)v;
}

static inline unsigned long regs_get_step_val(const struct arch_user_regs *r)
{
    return (unsigned long)r->r12;
}

static inline void regs_set_step_val(struct arch_user_regs *r, unsigned long v)
{
    r->r12 = (uint64_t)v;
}

#elif defined(__aarch64__)
struct arch_user_regs {
    uint64_t regs[31];
    uint64_t sp;
    uint64_t pc;
    uint64_t pstate;
};

static inline unsigned long regs_get_sp(const struct arch_user_regs *r)
{
    return (unsigned long)r->sp;
}

static inline unsigned long regs_get_pc(const struct arch_user_regs *r)
{
    return (unsigned long)r->pc;
}

static inline long regs_get_syscall_nr(const struct arch_user_regs *r)
{
    return (long)r->regs[8];
}

static inline void regs_get_syscall_args(const struct arch_user_regs *r, unsigned long out[6])
{
    for (int i = 0; i < 6; ++i) {
        out[i] = (unsigned long)r->regs[i];
    }
}

static inline int regs_get_exit_orig_arg0(const struct arch_user_regs *r, unsigned long *out)
{
    (void)r;
    (void)out;
    return 0;
}

static inline int regs_check_entry_abi(const struct arch_user_regs *r)
{
    (void)r;
    return 1;
}

static inline void regs_set_sp(struct arch_user_regs *r, unsigned long v)
{
    r->sp = (uint64_t)v;
}

static inline void regs_set_arg0(struct arch_user_regs *r, unsigned long v)
{
    r->regs[0] = (uint64_t)v;
}

static inline void regs_set_arg4(struct arch_user_regs *r, unsigned long v)
{
    r->regs[4] = (uint64_t)v;
}

static inline void regs_set_retval(struct arch_user_regs *r, unsigned long v)
{
    r->regs[0] = (uint64_t)v;
}

static inline void regs_set_pc(struct arch_user_regs *r, unsigned long v)
{
    r->pc = (uint64_t)v;
}

static inline unsigned long regs_get_step_val(const struct arch_user_regs *r)
{
    return (unsigned long)r->regs[19];
}

static inline void regs_set_step_val(struct arch_user_regs *r, unsigned long v)
{
    r->regs[19] = (uint64_t)v;
}

#elif defined(__riscv)
struct arch_user_regs {
    unsigned long pc, ra, sp, gp, tp, t0, t1, t2, s0, s1;
    unsigned long a0, a1, a2, a3, a4, a5, a6, a7;
    unsigned long s2, s3, s4, s5, s6, s7, s8, s9, s10, s11;
    unsigned long t3, t4, t5, t6;
};

static inline unsigned long regs_get_sp(const struct arch_user_regs *r)
{
    return r->sp;
}

static inline unsigned long regs_get_pc(const struct arch_user_regs *r)
{
    return r->pc;
}

static inline long regs_get_syscall_nr(const struct arch_user_regs *r)
{
    return (long)r->a7;
}

static inline void regs_get_syscall_args(const struct arch_user_regs *r, unsigned long out[6])
{
    out[0] = r->a0;
    out[1] = r->a1;
    out[2] = r->a2;
    out[3] = r->a3;
    out[4] = r->a4;
    out[5] = r->a5;
}

static inline int regs_get_exit_orig_arg0(const struct arch_user_regs *r, unsigned long *out)
{
    (void)r;
    (void)out;
    return 0;
}

static inline int regs_check_entry_abi(const struct arch_user_regs *r)
{
    (void)r;
    return 1;
}

static inline void regs_set_sp(struct arch_user_regs *r, unsigned long v)
{
    r->sp = v;
}

static inline void regs_set_arg0(struct arch_user_regs *r, unsigned long v)
{
    r->a0 = v;
}

static inline void regs_set_arg4(struct arch_user_regs *r, unsigned long v)
{
    r->a4 = v;
}

static inline void regs_set_retval(struct arch_user_regs *r, unsigned long v)
{
    r->a0 = v;
}

static inline void regs_set_pc(struct arch_user_regs *r, unsigned long v)
{
    r->pc = v;
}

static inline unsigned long regs_get_step_val(const struct arch_user_regs *r)
{
    return r->s2;
}

static inline void regs_set_step_val(struct arch_user_regs *r, unsigned long v)
{
    r->s2 = v;
}

#elif defined(__loongarch__)
struct arch_user_regs {
    uint64_t regs[32];
    uint64_t orig_a0;
    uint64_t csr_era;
    uint64_t csr_badv;
    uint64_t reserved[10];
};

static inline unsigned long regs_get_sp(const struct arch_user_regs *r)
{
    return (unsigned long)r->regs[3];
}

static inline unsigned long regs_get_pc(const struct arch_user_regs *r)
{
    return (unsigned long)r->csr_era;
}

static inline long regs_get_syscall_nr(const struct arch_user_regs *r)
{
    return (long)r->regs[11];
}

static inline void regs_get_syscall_args(const struct arch_user_regs *r, unsigned long out[6])
{
    for (int i = 0; i < 6; ++i) {
        out[i] = (unsigned long)r->regs[4 + i];
    }
}

static inline int regs_get_exit_orig_arg0(const struct arch_user_regs *r, unsigned long *out)
{
    *out = (unsigned long)r->orig_a0;
    return 1;
}

static inline int regs_check_entry_abi(const struct arch_user_regs *r)
{
    (void)r;
    return 1;
}

static inline void regs_set_sp(struct arch_user_regs *r, unsigned long v)
{
    r->regs[3] = (uint64_t)v;
}

static inline void regs_set_arg0(struct arch_user_regs *r, unsigned long v)
{
    r->regs[4] = (uint64_t)v;
    r->orig_a0 = (uint64_t)v;
}

static inline void regs_set_arg4(struct arch_user_regs *r, unsigned long v)
{
    r->regs[8] = (uint64_t)v;
}

static inline void regs_set_retval(struct arch_user_regs *r, unsigned long v)
{
    r->regs[4] = (uint64_t)v;
}

static inline void regs_set_pc(struct arch_user_regs *r, unsigned long v)
{
    r->csr_era = (uint64_t)v;
}

static inline unsigned long regs_get_step_val(const struct arch_user_regs *r)
{
    return (unsigned long)r->regs[25];
}

static inline void regs_set_step_val(struct arch_user_regs *r, unsigned long v)
{
    r->regs[25] = (uint64_t)v;
}

#else
#error "unsupported architecture for test-proc-task-status-tid"
#endif

#endif
