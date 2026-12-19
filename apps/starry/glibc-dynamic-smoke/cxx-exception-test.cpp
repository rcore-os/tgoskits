#include "cxx-plug.hpp"

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <exception>
#include <thread>

using throw_fn_t = void (*)(int, int, int *);
using catch_fn_t = int (*)(void (*)(void));

static void host_throw_callback(void)
{
    throw PluginError(42, 7, "thrown-from-host");
}

int main()
{
    const char *lib_dir = std::getenv("ADV_LIB_DIR");
    if (!lib_dir || !lib_dir[0]) {
        lib_dir = "/usr/lib/glibc-adv";
    }
    char path[512];
    std::snprintf(path, sizeof(path), "%s/libcxxplug.so", lib_dir);

    void *handle = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
    if (!handle) {
        std::fprintf(stderr, "FAIL: dlopen(%s): %s\n", path, dlerror());
        return 1;
    }

    auto throw_fn = reinterpret_cast<throw_fn_t>(dlsym(handle, "plugin_throw_derived"));
    auto catch_fn = reinterpret_cast<catch_fn_t>(dlsym(handle, "plugin_catch_from_host"));
    if (!throw_fn || !catch_fn) {
        std::fprintf(stderr, "FAIL: dlsym failed: %s\n", dlerror());
        dlclose(handle);
        return 1;
    }

    /* 1. .so throws PluginError -> main catches BaseError, unwinds RAII guard, checks RTTI */
    int dtor_ran = 0;
    bool caught = false;
    try {
        throw_fn(77, 9, &dtor_ran);
    } catch (const BaseError &err) {
        const auto *derived = dynamic_cast<const PluginError *>(&err);
        if (!derived || derived->code != 77 || derived->detail != 9
            || std::strcmp(derived->what(), "thrown-from-so") != 0) {
            std::fprintf(stderr, "FAIL: cross-.so RTTI/exception payload mismatch\n");
            dlclose(handle);
            return 1;
        }
        caught = true;
    }
    if (!caught || dtor_ran != 1) {
        std::fprintf(stderr, "FAIL: caught=%d dtor_ran=%d\n", caught ? 1 : 0, dtor_ran);
        dlclose(handle);
        return 1;
    }
    std::printf("PASS: .so -> host exception + RAII unwind + dynamic_cast RTTI\n");

    /* 2. Host throws PluginError -> .so catches BaseError & dynamic_cast */
    int rc = catch_fn(host_throw_callback);
    if (rc != 4207) {
        std::fprintf(stderr, "FAIL: host -> .so catch returned %d (expected 4207)\n", rc);
        dlclose(handle);
        return 1;
    }
    std::printf("PASS: host -> .so exception + dynamic_cast RTTI\n");

    /* 3. Worker thread catches .so exception into std::exception_ptr and rethrows on main */
    std::exception_ptr eptr = nullptr;
    int thr_dtor = 0;
    std::thread worker([&]() {
        try {
            throw_fn(88, 3, &thr_dtor);
        } catch (...) {
            eptr = std::current_exception();
        }
    });
    worker.join();
    if (!eptr || thr_dtor != 1) {
        std::fprintf(stderr, "FAIL: worker exception_ptr capture failed (dtor=%d)\n", thr_dtor);
        dlclose(handle);
        return 1;
    }
    bool rethrown_ok = false;
    try {
        std::rethrow_exception(eptr);
    } catch (const PluginError &pe) {
        rethrown_ok = (pe.code == 88 && pe.detail == 3);
    }
    if (!rethrown_ok) {
        std::fprintf(stderr, "FAIL: cross-thread exception_ptr rethrow mismatch\n");
        dlclose(handle);
        return 1;
    }
    std::printf("PASS: cross-thread std::exception_ptr from .so\n");

    dlclose(handle);
    std::printf("CXX_EXCEPTION_TEST_OK\n");
    return 0;
}
