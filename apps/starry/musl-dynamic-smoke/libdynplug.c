static int ctor_calls = 0;
static __thread int plugin_tls_counter = 100;

__attribute__((constructor))
static void dynplug_init(void) {
    ctor_calls++;
}

int dynplug_ctor_count(void) {
    return ctor_calls;
}

int dynplug_add(int a, int b) {
    return a + b;
}

int dynplug_tls_bump(int delta) {
    plugin_tls_counter += delta;
    return plugin_tls_counter;
}
