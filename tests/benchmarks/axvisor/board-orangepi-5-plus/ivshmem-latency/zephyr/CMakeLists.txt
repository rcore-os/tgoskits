cmake_minimum_required(VERSION 3.20.0)

set(KCONFIG_ROOT ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../../apps/zephyr/ivshmem/samples/common/Kconfig)

find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(tgos_ivshmem_latency)

target_sources(app PRIVATE src/main.c)

if(DEFINED ENV{IVSHMEM_LATENCY_ITERATIONS} AND
   NOT "$ENV{IVSHMEM_LATENCY_ITERATIONS}" STREQUAL "")
  if(NOT "$ENV{IVSHMEM_LATENCY_ITERATIONS}" MATCHES "^[1-9][0-9]*$")
    message(FATAL_ERROR "IVSHMEM_LATENCY_ITERATIONS must be a positive integer")
  endif()
  target_compile_definitions(
    app PRIVATE TGOS_IVSHMEM_LATENCY_ITERATIONS=$ENV{IVSHMEM_LATENCY_ITERATIONS})
endif()

if(DEFINED ENV{IVSHMEM_LATENCY_WARMUP} AND
   NOT "$ENV{IVSHMEM_LATENCY_WARMUP}" STREQUAL "")
  if(NOT "$ENV{IVSHMEM_LATENCY_WARMUP}" MATCHES "^[0-9]+$")
    message(FATAL_ERROR "IVSHMEM_LATENCY_WARMUP must be a non-negative integer")
  endif()
  target_compile_definitions(
    app PRIVATE TGOS_IVSHMEM_LATENCY_WARMUP=$ENV{IVSHMEM_LATENCY_WARMUP})
endif()
