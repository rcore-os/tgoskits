cmake_minimum_required(VERSION 3.20)
project(starry-kexec-disabled C)

add_executable(starry-kexec-disabled src/main.c)
target_link_options(starry-kexec-disabled PRIVATE -static)
target_compile_options(starry-kexec-disabled PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-disabled PROPERTIES OUTPUT_NAME kexec-disabled)
install(TARGETS starry-kexec-disabled RUNTIME DESTINATION usr/bin)
