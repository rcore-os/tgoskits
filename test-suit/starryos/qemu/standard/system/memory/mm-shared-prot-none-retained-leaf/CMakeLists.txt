cmake_minimum_required(VERSION 3.20)
project(mm-shared-prot-none-retained-leaf C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(mm-shared-prot-none-retained-leaf src/main.c)
target_include_directories(mm-shared-prot-none-retained-leaf PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(mm-shared-prot-none-retained-leaf PRIVATE -Wall -Wextra -Werror)

install(TARGETS mm-shared-prot-none-retained-leaf RUNTIME DESTINATION usr/bin/starry-test-suit)
