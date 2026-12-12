cmake_minimum_required(VERSION 3.20)
project(starry-kexec-unsupported C)

find_program(PYTHON3 NAMES python3 REQUIRED)

if(CMAKE_C_COMPILER_TARGET MATCHES "aarch64")
    set(KEXEC_FIXTURE_ARCH aarch64)
elseif(CMAKE_C_COMPILER_TARGET MATCHES "riscv64")
    set(KEXEC_FIXTURE_ARCH riscv64)
else()
    message(FATAL_ERROR "kexec-unsupported only supports aarch64 and riscv64")
endif()

set(KEXEC_TARGET_ELF "${CMAKE_CURRENT_BINARY_DIR}/target.elf")
add_custom_command(
    OUTPUT "${KEXEC_TARGET_ELF}"
    COMMAND "${PYTHON3}" "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/tools/make_target.py"
            "${KEXEC_FIXTURE_ARCH}" "${KEXEC_TARGET_ELF}"
    DEPENDS "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/tools/make_target.py"
    VERBATIM
)
add_custom_target(kexec-unsupported-target ALL DEPENDS "${KEXEC_TARGET_ELF}")

add_executable(starry-kexec-unsupported
    "${CMAKE_CURRENT_LIST_DIR}/../../kexec-abi/c/src/main.c")
target_link_options(starry-kexec-unsupported PRIVATE -static)
target_compile_options(starry-kexec-unsupported PRIVATE -Wall -Wextra -Werror)
add_dependencies(starry-kexec-unsupported kexec-unsupported-target)
set_target_properties(starry-kexec-unsupported PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-unsupported RUNTIME DESTINATION usr/bin)
install(FILES "${KEXEC_TARGET_ELF}" DESTINATION usr/share/kexec RENAME target.elf)
