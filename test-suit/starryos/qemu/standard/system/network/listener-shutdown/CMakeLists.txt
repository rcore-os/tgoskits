cmake_minimum_required(VERSION 3.20)
project(listener-shutdown C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(listener-shutdown src/main.c)
target_compile_options(listener-shutdown PRIVATE -Wall -Wextra -Werror)
target_link_libraries(listener-shutdown PRIVATE pthread)
install(TARGETS listener-shutdown RUNTIME DESTINATION usr/bin/starry-test-suit)
