cmake_minimum_required(VERSION 3.20.0)

set(KCONFIG_ROOT
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../../../../apps/zephyr/ivshmem/samples/common/Kconfig)

find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(ballpick_ivshmem_roundtrip)

target_include_directories(
  app PRIVATE
  ${CMAKE_CURRENT_SOURCE_DIR}/..
  ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../../../../apps/common/ivshmem/include)
target_sources(app PRIVATE src/main.c ../roundtrip.c)
target_compile_definitions(app PRIVATE BALLPICK_LOCAL_PEER_ID=2)
