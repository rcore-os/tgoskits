cmake_minimum_required(VERSION 3.20)
project(futex-requeue C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(futex-requeue src/main.c)
target_include_directories(futex-requeue PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(futex-requeue PRIVATE -Wall -Wextra -Werror)
target_link_libraries(futex-requeue PRIVATE pthread)

install(TARGETS futex-requeue RUNTIME DESTINATION usr/bin/starry-test-suit)
