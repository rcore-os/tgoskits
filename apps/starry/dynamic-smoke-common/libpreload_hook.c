#define _GNU_SOURCE
#include <dlfcn.h>
#include <string.h>

typedef char *(*getenv_fn)(const char *);

char *getenv(const char *name)
{
    static getenv_fn real_getenv = NULL;
    if (!real_getenv) {
        real_getenv = (getenv_fn)dlsym(RTLD_NEXT, "getenv");
    }
    if (!real_getenv) {
        return NULL;
    }
    if (name && strcmp(name, "STARRY_PRELOAD_PROBE") == 0) {
        const char *real_val = real_getenv(name);
        if (real_val && strcmp(real_val, "real-val") == 0) {
            return (char *)"hooked-val";
        }
        return (char *)"unexpected-real-val";
    }
    return real_getenv(name);
}
