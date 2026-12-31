cmake_minimum_required(VERSION 3.20)
project(starry-kexec-load-boot C)

if(NOT AXBUILD_HOST_ASSETS)
    message(FATAL_ERROR "kexec-load-boot requires axbuild host assets")
endif()

add_executable(starry-kexec-load-boot src/main.c)
target_link_options(starry-kexec-load-boot PRIVATE -static)
target_compile_options(starry-kexec-load-boot PRIVATE -Wall -Wextra -Werror)
set_target_properties(starry-kexec-load-boot PROPERTIES OUTPUT_NAME kexec-load-boot)
install(TARGETS starry-kexec-load-boot RUNTIME DESTINATION usr/bin)
install(FILES $<TARGET_FILE:starry-kexec-load-boot> DESTINATION sbin RENAME init PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
install(FILES "${AXBUILD_HOST_ASSETS}/target.bin" DESTINATION usr/share/kexec-load-boot)
