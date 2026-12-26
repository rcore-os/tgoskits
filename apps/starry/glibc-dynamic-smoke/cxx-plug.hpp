#ifndef CXX_PLUG_HPP
#define CXX_PLUG_HPP

#include <exception>
#include <string>

struct __attribute__((visibility("default"))) BaseError : public std::exception {
    int code;
    std::string msg;

    BaseError(int c, std::string m) : code(c), msg(std::move(m)) {}
    ~BaseError() override = default;
    const char *what() const noexcept override { return msg.c_str(); }
};

struct __attribute__((visibility("default"))) PluginError : public BaseError {
    int detail;

    PluginError(int c, int d, std::string m)
        : BaseError(c, std::move(m)), detail(d) {}
    ~PluginError() override = default;
};

#endif
