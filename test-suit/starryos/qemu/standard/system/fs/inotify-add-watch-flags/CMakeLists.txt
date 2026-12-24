cmake_minimum_required(VERSION 3.20)
project(inotify-add-watch-flags C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(inotify-add-watch-flags src/main.c)
target_include_directories(inotify-add-watch-flags PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(inotify-add-watch-flags PRIVATE -Wall -Wextra -Werror)
install(TARGETS inotify-add-watch-flags RUNTIME DESTINATION usr/bin/starry-test-suit)
