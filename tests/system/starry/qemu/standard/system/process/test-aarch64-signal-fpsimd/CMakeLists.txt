cmake_minimum_required(VERSION 3.20)
project(test-aarch64-signal-fpsimd C)
include("${AXBUILD_HOST_ASSETS}/cmake/starry_arch_filter.cmake")

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

# The FPSIMD signal frame is aarch64-specific: the sigcontext reservation there
# carries a Linux `struct fpsimd_context` record. x86_64 passes its fpstate
# through a separately aligned XSAVE payload, and riscv64/loongarch64 have their
# own reservation formats, so every other architecture builds the shared
# arch_skip program.
starry_arch_filtered_executable(
    test-aarch64-signal-fpsimd
    "aarch64"
    "test-aarch64-signal-fpsimd skipped on unsupported architecture"
    src/main.c
)
target_include_directories(
    test-aarch64-signal-fpsimd
    PRIVATE
        src
        "${AXBUILD_HOST_ASSETS}/include"
)
target_compile_options(test-aarch64-signal-fpsimd PRIVATE -Wall -Wextra -Werror)

if(CMAKE_C_COMPILER_TARGET MATCHES "aarch64")
    # Static, no interpreter: the kernel jumps straight to fp_exec_entry,
    # which snapshots V0-V31/FPCR/FPSR before CRT or libc can run. The
    # execve initial-state check must sample at the earliest assembly
    # entry, not at main, so user startup code cannot mask a missing
    # kernel reset.
    target_link_options(
        test-aarch64-signal-fpsimd
        PRIVATE
        -static
        -Wl,-e,fp_exec_entry
    )
endif()

install(TARGETS test-aarch64-signal-fpsimd RUNTIME DESTINATION usr/bin/starry-test-suit)
