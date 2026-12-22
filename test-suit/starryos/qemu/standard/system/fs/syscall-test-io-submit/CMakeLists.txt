cmake_minimum_required(VERSION 3.20)
project(test-io-submit C)
set(APP_NAME test-io-submit)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)
add_executable(${APP_NAME} src/main.c)
target_include_directories(${APP_NAME} PRIVATE src ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(${APP_NAME} PRIVATE -Wall -Wextra -Werror)
# The historical negative-nr check is present in aio.rs:sys_io_submit.
# Full probe passes on Starry x86_64 and aarch64, so it belongs to the grouped
# suite. The NOOP fixtures exercise a Starry extension, not a Linux opcode
# guarantee.
install(TARGETS ${APP_NAME} RUNTIME DESTINATION usr/bin/starry-test-suit)
