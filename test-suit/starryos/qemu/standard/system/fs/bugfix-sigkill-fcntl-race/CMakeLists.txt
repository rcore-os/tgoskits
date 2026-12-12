cmake_minimum_required(VERSION 3.20)
project(bugfix-sigkill-fcntl-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-sigkill-fcntl-race src/main.c)
target_include_directories(
    bugfix-sigkill-fcntl-race
    PRIVATE
    src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include
)
target_compile_options(bugfix-sigkill-fcntl-race PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-sigkill-fcntl-race RUNTIME DESTINATION usr/bin/starry-test-suit)
