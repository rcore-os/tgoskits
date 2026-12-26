cmake_minimum_required(VERSION 3.20)
project(test-credential-scope C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(test-credential-scope src/main.c src/exec_capabilities.c)
target_compile_options(test-credential-scope PRIVATE -Wall -Wextra -Werror -pthread)
target_link_options(test-credential-scope PRIVATE -pthread)

install(TARGETS test-credential-scope RUNTIME DESTINATION usr/lib/starry-test-suit)
install(PROGRAMS run-capabilities.sh DESTINATION usr/bin/starry-test-suit
        RENAME test-credential-scope)
