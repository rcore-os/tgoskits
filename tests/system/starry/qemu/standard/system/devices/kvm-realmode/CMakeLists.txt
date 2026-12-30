cmake_minimum_required(VERSION 3.20)
project(kvm_realmode C)
include("${AXBUILD_HOST_ASSETS}/cmake/starry_arch_filter.cmake")

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

starry_arch_filtered_executable(kvm-realmode "x86_64" "kvm-realmode requires x86_64 VMX" src/main.c)
target_include_directories(kvm-realmode PRIVATE src "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(kvm-realmode PRIVATE -Wall -Wextra -Werror)
install(TARGETS kvm-realmode RUNTIME DESTINATION usr/bin/starry-test-suit)
