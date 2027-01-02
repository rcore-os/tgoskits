cmake_minimum_required(VERSION 3.20)
project(futex-timed-signal-eintr C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(futex-timed-signal-eintr src/main.c)
target_include_directories(futex-timed-signal-eintr PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(futex-timed-signal-eintr PRIVATE -Wall -Wextra -Werror)
target_link_libraries(futex-timed-signal-eintr PRIVATE pthread)

install(TARGETS futex-timed-signal-eintr RUNTIME DESTINATION usr/bin/starry-test-suit)
