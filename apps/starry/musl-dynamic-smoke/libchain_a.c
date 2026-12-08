#define _GNU_SOURCE
#include <pthread.h>

extern void chain_b_record_init(const char *tag);
extern int chain_b_value(void);
extern void chain_b_record_atfork(const char *tag);

__attribute__((constructor))
static void chain_a_init(void)
{
    chain_b_record_init("A_INIT;");
}

int chain_a_compute(int x)
{
    return x + chain_b_value();
}

static void a_prepare(void)
{
    chain_b_record_atfork("A_PREP;");
}

static void a_parent(void)
{
    chain_b_record_atfork("A_PAR;");
}

static void a_child(void)
{
    chain_b_record_atfork("A_CHD;");
}

int chain_a_register_atfork(void)
{
    return pthread_atfork(a_prepare, a_parent, a_child);
}
