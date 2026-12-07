cmake_minimum_required(VERSION 3.20)
project(test-tty-vmin-vtime C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-tty-vmin-vtime src/main.c)
target_compile_options(test-tty-vmin-vtime PRIVATE -Wall -Wextra -Werror)
install(TARGETS test-tty-vmin-vtime RUNTIME DESTINATION usr/bin/starry-test-suit)
