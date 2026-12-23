cmake_minimum_required(VERSION 3.20)
project(new-mount-api-credentials C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(new-mount-api-credentials src/main.c)
target_include_directories(new-mount-api-credentials PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(new-mount-api-credentials PRIVATE -Wall -Wextra -Werror)
install(TARGETS new-mount-api-credentials RUNTIME DESTINATION usr/bin/starry-test-suit)
