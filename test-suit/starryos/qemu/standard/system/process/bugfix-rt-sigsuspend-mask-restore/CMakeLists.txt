cmake_minimum_required(VERSION 3.20)
project(bugfix-rt-sigsuspend-mask-restore C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-rt-sigsuspend-mask-restore src/main.c)
target_compile_options(bugfix-rt-sigsuspend-mask-restore PRIVATE -Wall -Wextra -Werror)
target_link_libraries(bugfix-rt-sigsuspend-mask-restore PRIVATE pthread)
install(TARGETS bugfix-rt-sigsuspend-mask-restore RUNTIME DESTINATION usr/bin/starry-test-suit)
