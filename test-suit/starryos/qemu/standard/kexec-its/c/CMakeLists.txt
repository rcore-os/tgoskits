cmake_minimum_required(VERSION 3.20)
project(starry-kexec-its C)

if(NOT CMAKE_C_COMPILER_TARGET MATCHES "aarch64")
    message(FATAL_ERROR "kexec-its only supports aarch64")
endif()

add_executable(starry-kexec-its "${AXBUILD_HOST_ASSETS}/main.c")
target_link_options(starry-kexec-its PRIVATE -static)
target_compile_options(starry-kexec-its PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-its PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-its RUNTIME DESTINATION usr/bin)
install(FILES "${AXBUILD_HOST_ASSETS}/target.elf" DESTINATION usr/share/kexec)
