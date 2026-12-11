cmake_minimum_required(VERSION 3.20)
project(starry-kexec-abi C)

find_program(PYTHON3 NAMES python3 REQUIRED)

if(CMAKE_C_COMPILER_TARGET MATCHES "aarch64")
    set(KEXEC_FIXTURE_ARCH aarch64)
elseif(CMAKE_C_COMPILER_TARGET MATCHES "riscv64")
    set(KEXEC_FIXTURE_ARCH riscv64)
else()
    message(FATAL_ERROR "kexec-abi only supports aarch64 and riscv64")
endif()

set(KEXEC_TARGET_ELF "${CMAKE_CURRENT_BINARY_DIR}/target.elf")
add_custom_command(
    OUTPUT "${KEXEC_TARGET_ELF}"
    COMMAND "${PYTHON3}" "${CMAKE_CURRENT_SOURCE_DIR}/tools/make_target.py"
            "${KEXEC_FIXTURE_ARCH}" "${KEXEC_TARGET_ELF}"
    DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/tools/make_target.py"
    VERBATIM
)
add_custom_target(kexec-target ALL DEPENDS "${KEXEC_TARGET_ELF}")

add_executable(starry-kexec-abi src/main.c)
target_link_options(starry-kexec-abi PRIVATE -static)
target_compile_options(starry-kexec-abi PRIVATE -Wall -Wextra -Werror)
target_link_libraries(starry-kexec-abi PRIVATE)
add_dependencies(starry-kexec-abi kexec-target)
set_target_properties(starry-kexec-abi PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-abi RUNTIME DESTINATION usr/bin)
install(FILES "${KEXEC_TARGET_ELF}" DESTINATION usr/share/kexec RENAME target.elf)
