cmake_minimum_required(VERSION 3.20.0)

set(KCONFIG_ROOT ${CMAKE_CURRENT_SOURCE_DIR}/../common/Kconfig)

set(IVSHMEM_BENCH_PREPARED "$ENV{IVSHMEM_BENCH_PREPARED}")
if("${IVSHMEM_BENCH_PREPARED}" STREQUAL "")
  set(IVSHMEM_BENCH_PREPARED 1)
endif()
if(NOT "${IVSHMEM_BENCH_PREPARED}" MATCHES "^(0|1)$")
  message(FATAL_ERROR "IVSHMEM_BENCH_PREPARED must be 0 or 1")
endif()
if("${IVSHMEM_BENCH_PREPARED}" STREQUAL "1")
  list(APPEND EXTRA_CONF_FILE
    "${CMAKE_CURRENT_SOURCE_DIR}/prepared.conf")
endif()

find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(tgos_ivshmem_starry_benchmark)

target_sources(app PRIVATE src/main.c)
target_compile_definitions(
  app PRIVATE IVSHMEM_BENCH_PREPARED=${IVSHMEM_BENCH_PREPARED})

if(DEFINED ENV{IVSHMEM_BENCH_ITERATIONS} AND
   NOT "$ENV{IVSHMEM_BENCH_ITERATIONS}" STREQUAL "")
  if(NOT "$ENV{IVSHMEM_BENCH_ITERATIONS}" MATCHES "^[1-9][0-9]*$")
    message(FATAL_ERROR "IVSHMEM_BENCH_ITERATIONS must be a positive integer")
  endif()
  target_compile_definitions(
    app PRIVATE IVSHMEM_BENCH_ITERATIONS=$ENV{IVSHMEM_BENCH_ITERATIONS})
endif()
