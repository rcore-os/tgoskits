include_guard(GLOBAL)

if(NOT DEFINED STARRY_STAGING_ROOT)
    message(FATAL_ERROR "STARRY_STAGING_ROOT must be provided by axbuild")
endif()
file(REAL_PATH "${STARRY_STAGING_ROOT}/sbin/mkfs.ext4" STARRY_MKFS_EXT4)
if(NOT EXISTS "${STARRY_MKFS_EXT4}")
    message(FATAL_ERROR "mkfs.ext4 is missing from the staging root")
endif()
# Install the executable itself so axbuild also discovers its shared libraries.
install(PROGRAMS "${STARRY_MKFS_EXT4}" DESTINATION sbin RENAME mkfs.ext4)
install(FILES "${STARRY_STAGING_ROOT}/etc/mke2fs.conf" DESTINATION etc)
