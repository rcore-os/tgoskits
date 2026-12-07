cmake_minimum_required(VERSION 3.20)
project(test-timer-slack C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(test-timer-slack src/main.c)
target_compile_options(test-timer-slack PRIVATE -Wall -Wextra -Werror)
target_link_libraries(test-timer-slack PRIVATE pthread)
install(TARGETS test-timer-slack RUNTIME DESTINATION usr/bin/starry-test-suit)
