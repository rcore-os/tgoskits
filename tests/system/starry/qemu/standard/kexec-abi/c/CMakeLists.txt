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

set(KEXEC_VARIANTS target wrong-machine wrong-name duplicate-note rela-outside-file
    rela-unaligned-write entry-unaligned entry-truncated)
if(KEXEC_FIXTURE_ARCH STREQUAL "riscv64")
    list(APPEND KEXEC_VARIANTS entry-compressed entry-long)
endif()
set(KEXEC_FIXTURES)
foreach(variant IN LISTS KEXEC_VARIANTS)
    set(output "${CMAKE_CURRENT_BINARY_DIR}/${variant}.elf")
    add_custom_command(
        OUTPUT "${output}"
        COMMAND "${PYTHON3}" "${CMAKE_CURRENT_SOURCE_DIR}/tools/make_target.py"
                "${KEXEC_FIXTURE_ARCH}" "${output}" "${variant}"
        DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/tools/make_target.py"
        VERBATIM
    )
    list(APPEND KEXEC_FIXTURES "${output}")
endforeach()
add_custom_target(kexec-target ALL DEPENDS ${KEXEC_FIXTURES})

add_executable(starry-kexec-abi src/main.c)
target_link_options(starry-kexec-abi PRIVATE -static)
target_compile_options(starry-kexec-abi PRIVATE -Wall -Wextra -Werror)
target_link_libraries(starry-kexec-abi PRIVATE)
add_dependencies(starry-kexec-abi kexec-target)
set_target_properties(starry-kexec-abi PROPERTIES OUTPUT_NAME kexec-abi)
install(TARGETS starry-kexec-abi RUNTIME DESTINATION usr/bin)
install(FILES ${KEXEC_FIXTURES} DESTINATION usr/share/kexec)
