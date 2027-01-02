cmake_minimum_required(VERSION 3.20)
project(aio-destroy-getevents-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(aio-destroy-getevents-race src/main.c)
target_include_directories(
    aio-destroy-getevents-race
    PRIVATE
    src
    "${AXBUILD_HOST_ASSETS}/include"
)
target_compile_options(aio-destroy-getevents-race PRIVATE -Wall -Wextra -Werror)
target_link_libraries(aio-destroy-getevents-race PRIVATE pthread)

install(TARGETS aio-destroy-getevents-race RUNTIME DESTINATION usr/bin/starry-test-suit)
