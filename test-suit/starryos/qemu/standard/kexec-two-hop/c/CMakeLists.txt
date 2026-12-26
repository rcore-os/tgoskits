cmake_minimum_required(VERSION 3.20)
project(starry-kexec-two-hop C)

if(NOT AXBUILD_HOST_ASSETS)
    message(FATAL_ERROR "kexec-two-hop requires axbuild host assets")
endif()

add_executable(starry-kexec-two-hop src/main.c)
target_link_options(starry-kexec-two-hop PRIVATE -static)
target_compile_options(starry-kexec-two-hop PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-two-hop PROPERTIES OUTPUT_NAME kexec-two-hop)
install(TARGETS starry-kexec-two-hop RUNTIME DESTINATION usr/bin)
install(FILES $<TARGET_FILE:starry-kexec-two-hop> DESTINATION sbin RENAME init PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
install(FILES "${AXBUILD_HOST_ASSETS}/first.elf" "${AXBUILD_HOST_ASSETS}/second.elf"
        "${AXBUILD_HOST_ASSETS}/first.cpio"
        DESTINATION usr/share/kexec-two-hop)
