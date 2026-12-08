#include "cxx-plug.hpp"

namespace {
struct FlagGuard {
    int *flag;
    explicit FlagGuard(int *f) : flag(f) {}
    ~FlagGuard() {
        if (flag) *flag = 1;
    }
};
} // namespace

extern "C" __attribute__((visibility("default")))
void plugin_throw_derived(int code, int detail, int *dtor_flag)
{
    FlagGuard guard(dtor_flag);
    throw PluginError(code, detail, "thrown-from-so");
}

extern "C" __attribute__((visibility("default")))
int plugin_catch_from_host(void (*callback)(void))
{
    try {
        callback();
    } catch (const BaseError &err) {
        const auto *derived = dynamic_cast<const PluginError *>(&err);
        if (!derived) {
            return -10;
        }
        return derived->code * 100 + derived->detail;
    } catch (...) {
        return -20;
    }
    return -30;
}
