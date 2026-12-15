cmake_minimum_required(VERSION 3.20.0)

get_filename_component(
  TGOSKITS_ROOT
  "${CMAKE_CURRENT_SOURCE_DIR}/../../../../../../"
  ABSOLUTE
)
set(TGOS_IVSHMEM_MODULE "${TGOSKITS_ROOT}/apps/zephyr/ivshmem")
if(NOT "${TGOS_IVSHMEM_MODULE}" IN_LIST ZEPHYR_EXTRA_MODULES)
  list(APPEND ZEPHYR_EXTRA_MODULES "${TGOS_IVSHMEM_MODULE}")
endif()

find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(ivshmem_pairwise)

target_compile_definitions(app PRIVATE IVSHMEM_LOCAL_PEER_ID=1)
target_sources(app PRIVATE pairwise.c)
