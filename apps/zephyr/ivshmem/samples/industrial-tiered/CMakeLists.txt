cmake_minimum_required(VERSION 3.20.0)

# Required Zephyr build inputs:
#   ZEPHYR_BASE=<zephyr checkout>
#   -DBOARD=qemu_cortex_a53|orangepi_5_plus_rk3588
#   -DZEPHYR_MODULES=<repo>/apps/zephyr/ivshmem
#   ZEPHYR_TOOLCHAIN_VARIANT=<configured cross-compile toolchain>
find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(tgos_industrial_tiered)

if(CONFIG_BOARD_QEMU_CORTEX_A53)
  set(TGOS_OPENPLC_BACKEND_KVM 1)
elseif(CONFIG_BOARD_ORANGEPI_5_PLUS_RK3588)
  set(TGOS_OPENPLC_BACKEND_KVM 0)
else()
  message(FATAL_ERROR
    "industrial-tiered supports only qemu_cortex_a53 and orangepi_5_plus_rk3588")
endif()

get_filename_component(TGOS_OPENPLC_COMMON_DIR
  "${CMAKE_CURRENT_SOURCE_DIR}/../../../../common/industrial-tiered" ABSOLUTE)

target_sources(app PRIVATE
  src/main.c
  "${TGOS_OPENPLC_COMMON_DIR}/loop.c"
  "${TGOS_OPENPLC_COMMON_DIR}/tier_rt.c")
target_include_directories(app PRIVATE
  "${TGOS_OPENPLC_COMMON_DIR}/include")
target_compile_definitions(app PRIVATE
  TGOS_OPENPLC_BACKEND_KVM=${TGOS_OPENPLC_BACKEND_KVM})
