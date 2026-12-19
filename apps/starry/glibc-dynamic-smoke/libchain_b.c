#define _GNU_SOURCE
#include <pthread.h>
#include <stdio.h>
#include <string.h>

static int b_counter = 0;
static char init_log[128] = {0};
static char atfork_log[128] = {0};

static void append_tag(char *buf, size_t cap, const char *tag)
{
    size_t len = strlen(buf);
    if (len + strlen(tag) + 1 < cap) {
        strcat(buf, tag);
    }
}

__attribute__((constructor))
static void chain_b_init(void)
{
    append_tag(init_log, sizeof(init_log), "B_INIT;");
}

void chain_b_record_init(const char *tag)
{
    append_tag(init_log, sizeof(init_log), tag);
}

const char *chain_b_get_init_log(void)
{
    return init_log;
}

int chain_b_value(void)
{
    return 19;
}

int chain_b_bump(int delta)
{
    b_counter += delta;
    return b_counter;
}

int chain_b_get_counter(void)
{
    return b_counter;
}

void chain_b_reset_atfork_log(void)
{
    atfork_log[0] = '\0';
}

void chain_b_record_atfork(const char *tag)
{
    append_tag(atfork_log, sizeof(atfork_log), tag);
}

const char *chain_b_get_atfork_log(void)
{
    return atfork_log;
}

static void b_prepare(void)
{
    chain_b_record_atfork("B_PREP;");
}

static void b_parent(void)
{
    chain_b_record_atfork("B_PAR;");
}

static void b_child(void)
{
    chain_b_record_atfork("B_CHD;");
}

int chain_b_register_atfork(void)
{
    return pthread_atfork(b_prepare, b_parent, b_child);
}
