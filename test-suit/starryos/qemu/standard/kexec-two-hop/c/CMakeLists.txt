cmake_minimum_required(VERSION 3.20)
project(starry-kexec-two-hop C)

# The runner hashes the case tree, so a new pair of ELFs cannot hit an old overlay.
set(fixture "${CMAKE_CURRENT_SOURCE_DIR}/fixture")
foreach(asset first.elf second.elf first.cpio)
    if(NOT EXISTS "${fixture}/${asset}")
        message(FATAL_ERROR "Missing ${asset}; invoke the case with kexec-two-hop/run.sh <arch>")
    endif()
endforeach()

add_executable(starry-kexec-two-hop src/main.c)
target_link_options(starry-kexec-two-hop PRIVATE -static)
target_compile_options(starry-kexec-two-hop PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-two-hop PROPERTIES OUTPUT_NAME kexec-two-hop)
install(TARGETS starry-kexec-two-hop RUNTIME DESTINATION usr/bin)
install(FILES $<TARGET_FILE:starry-kexec-two-hop> DESTINATION sbin RENAME init PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
install(FILES "${fixture}/first.elf" "${fixture}/second.elf" "${fixture}/first.cpio"
        DESTINATION usr/share/kexec-two-hop)
