cmake_minimum_required(VERSION 3.20)
project(test-inotify-retire C)

set(APP_NAME test-inotify-retire)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(${APP_NAME} src/main.c)
target_include_directories(${APP_NAME} PRIVATE src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(${APP_NAME} PRIVATE -Wall -Wextra -Werror)

# Regression probe for watch retirement: a deleted object must retire its watch
# and queue IN_IGNORED, and a duplicate add_watch must reuse the descriptor.
install(TARGETS ${APP_NAME} RUNTIME DESTINATION usr/bin/starry-test-suit)
