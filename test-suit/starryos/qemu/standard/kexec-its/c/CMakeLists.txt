cmake_minimum_required(VERSION 3.20)
project(starry-kexec-its C)

find_program(PYTHON3 NAMES python3 REQUIRED)

if(CMAKE_C_COMPILER_TARGET MATCHES "aarch64")
    set(KEXEC_FIXTURE_ARCH aarch64)
else()
    message(FATAL_ERROR "kexec-its only supports aarch64")
endif()

set(KEXEC_TARGET_ELF "${CMAKE_CURRENT_BINARY_DIR}/target.elf")
add_custom_command(
    OUTPUT "${KEXEC_TARGET_ELF}"
    COMMAND "${PYTHON3}" "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/tools/make_target.py"
            "${KEXEC_FIXTURE_ARCH}" "${KEXEC_TARGET_ELF}"
    DEPENDS "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/tools/make_target.py"
    VERBATIM
)
add_custom_target(kexec-its-target ALL DEPENDS "${KEXEC_TARGET_ELF}")

add_executable(starry-kexec-its
    "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/src/main.c")
target_link_options(starry-kexec-its PRIVATE -static)
target_compile_options(starry-kexec-its PRIVATE -Wall -Wextra -Werror)
add_dependencies(starry-kexec-its kexec-its-target)
set_target_properties(starry-kexec-its PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-its RUNTIME DESTINATION usr/bin)
install(FILES "${KEXEC_TARGET_ELF}" DESTINATION usr/share/kexec RENAME target.elf)
