cmake_minimum_required(VERSION 3.20)
project(test-io-getevents C)
set(APP_NAME test-io-getevents)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)
add_executable(${APP_NAME} src/main.c)
target_include_directories(${APP_NAME} PRIVATE src ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(${APP_NAME} PRIVATE -Wall -Wextra -Werror)
# The historical negative-count checks are present in aio.rs:do_io_getevents.
# Keep the existing placement until the full probe passes on Starry guests.
# Separately, Starry validates ctx/counts before reading timeout; Linux v6.12
# reads timeout first. This probe does not test that combined-error case.
install(TARGETS ${APP_NAME} RUNTIME DESTINATION usr/bin/starry-known-fail)
