cmake_minimum_required(VERSION 3.20)
project(test-tty-canon-switch C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-tty-canon-switch src/main.c)
target_compile_options(test-tty-canon-switch PRIVATE -Wall -Wextra -Werror)
target_link_libraries(test-tty-canon-switch PRIVATE pthread)
install(TARGETS test-tty-canon-switch RUNTIME DESTINATION usr/bin/starry-test-suit)
