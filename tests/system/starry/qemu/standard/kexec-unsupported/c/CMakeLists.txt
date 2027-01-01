cmake_minimum_required(VERSION 3.20)
project(starry-kexec-unsupported C)

if(NOT CMAKE_C_COMPILER_TARGET MATCHES "aarch64|riscv64")
    message(FATAL_ERROR "kexec-unsupported only supports aarch64 and riscv64")
endif()

add_executable(starry-kexec-unsupported "${AXBUILD_HOST_ASSETS}/main.c")
target_link_options(starry-kexec-unsupported PRIVATE -static)
target_compile_options(starry-kexec-unsupported PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-unsupported PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-unsupported RUNTIME DESTINATION usr/bin)
install(FILES "${AXBUILD_HOST_ASSETS}/target.elf" DESTINATION usr/share/kexec)
