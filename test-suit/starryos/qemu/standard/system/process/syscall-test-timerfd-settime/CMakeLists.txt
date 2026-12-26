cmake_minimum_required(VERSION 3.20)
project(syscall-test-timerfd-settime C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(syscall-test-timerfd-settime src/main.c)
target_include_directories(syscall-test-timerfd-settime PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(syscall-test-timerfd-settime PRIVATE -Wall -Wextra -Werror)

install(TARGETS syscall-test-timerfd-settime RUNTIME DESTINATION usr/bin/starry-test-suit)
