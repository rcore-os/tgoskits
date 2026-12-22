cmake_minimum_required(VERSION 3.20)
project(devpts-new-mount-api C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(devpts-new-mount-api src/main.c)
target_include_directories(devpts-new-mount-api PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(devpts-new-mount-api PRIVATE -Wall -Wextra -Werror)
install(TARGETS devpts-new-mount-api RUNTIME DESTINATION usr/bin/starry-test-suit)
