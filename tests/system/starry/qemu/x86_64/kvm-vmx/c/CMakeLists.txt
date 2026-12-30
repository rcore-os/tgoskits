cmake_minimum_required(VERSION 3.20)
project(kvm-vmx C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(kvm-vmx src/main.c)
target_link_libraries(kvm-vmx PRIVATE pthread)
target_compile_options(kvm-vmx PRIVATE -Wall -Wextra -Werror)

install(TARGETS kvm-vmx RUNTIME DESTINATION usr/bin)
