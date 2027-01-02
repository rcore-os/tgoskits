cmake_minimum_required(VERSION 3.20)
project(bugfix-pty-write-backpressure C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-pty-write-backpressure src/main.c)
target_compile_options(bugfix-pty-write-backpressure PRIVATE -Wall -Wextra -Werror)
target_link_libraries(bugfix-pty-write-backpressure PRIVATE pthread)
install(TARGETS bugfix-pty-write-backpressure RUNTIME DESTINATION usr/bin/starry-test-suit)
