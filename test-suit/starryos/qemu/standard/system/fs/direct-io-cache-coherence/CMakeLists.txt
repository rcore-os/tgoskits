cmake_minimum_required(VERSION 3.20)
project(direct-io-cache-coherence C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(direct-io-cache-coherence src/main.c)
target_compile_options(direct-io-cache-coherence PRIVATE -Wall -Wextra -Werror)
install(TARGETS direct-io-cache-coherence RUNTIME DESTINATION usr/bin/starry-test-suit)
