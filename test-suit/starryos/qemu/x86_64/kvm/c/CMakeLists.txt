cmake_minimum_required(VERSION 3.20)
project(kvm-no-vmx C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(kvm-no-vmx src/main.c)
target_compile_options(kvm-no-vmx PRIVATE -Wall -Wextra -Werror)

install(TARGETS kvm-no-vmx RUNTIME DESTINATION usr/bin)
