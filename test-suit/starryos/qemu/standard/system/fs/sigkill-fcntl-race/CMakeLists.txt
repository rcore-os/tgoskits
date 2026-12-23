cmake_minimum_required(VERSION 3.20)
project(sigkill-fcntl-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(sigkill-fcntl-race src/main.c)
target_include_directories(
    sigkill-fcntl-race
    PRIVATE
    src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include
)
target_compile_options(sigkill-fcntl-race PRIVATE -Wall -Wextra -Werror)

install(TARGETS sigkill-fcntl-race RUNTIME DESTINATION usr/bin/starry-test-suit)
