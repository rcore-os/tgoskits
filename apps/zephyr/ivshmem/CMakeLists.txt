# SPDX-License-Identifier: Apache-2.0

if(CONFIG_TGOS_IVSHMEM)
  if(NOT CONFIG_ARM64)
    message(FATAL_ERROR "TGOS_IVSHMEM currently supports only AArch64 Zephyr targets")
  endif()

  get_filename_component(TGOSKITS_ROOT
    "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)
  set(TGOS_IVSHMEM_COMMON_INCLUDE_DIR
    "${TGOSKITS_ROOT}/apps/common/ivshmem/include")
  set(TGOS_IVSHMEM_RUST_MANIFEST
    "${CMAKE_CURRENT_LIST_DIR}/rust/Cargo.toml")
  set(TGOS_IVSHMEM_RUST_TARGET "aarch64-unknown-none-softfloat")
  set(TGOS_IVSHMEM_RUST_TARGET_DIR
    "${CMAKE_CURRENT_BINARY_DIR}/rust-target")
  set(TGOS_IVSHMEM_RUST_LIB
    "${TGOS_IVSHMEM_RUST_TARGET_DIR}/${TGOS_IVSHMEM_RUST_TARGET}/release/libtgos_ivshmem_zephyr.a")

  find_program(TGOS_IVSHMEM_CARGO NAMES cargo REQUIRED)

  # The root rust-toolchain.toml and root Cargo.lock are the single toolchain
  # and dependency sources: this package is a member of the TGOSKits workspace
  # and never keeps a private lock file. --locked keeps firmware builds pinned
  # to the committed root lock.
  file(GLOB_RECURSE TGOS_IVSHMEM_RUST_INPUTS CONFIGURE_DEPENDS
    "${CMAKE_CURRENT_LIST_DIR}/rust/src/*.rs"
    "${TGOSKITS_ROOT}/components/virtualization/axivshmem/src/*.rs")
  list(APPEND TGOS_IVSHMEM_RUST_INPUTS
    "${TGOS_IVSHMEM_RUST_MANIFEST}"
    "${TGOSKITS_ROOT}/Cargo.lock"
    "${TGOSKITS_ROOT}/rust-toolchain.toml"
    "${TGOSKITS_ROOT}/components/virtualization/axivshmem/Cargo.toml"
    "${TGOSKITS_ROOT}/Cargo.toml")

  add_custom_command(
    OUTPUT "${TGOS_IVSHMEM_RUST_LIB}"
    COMMAND "${TGOS_IVSHMEM_CARGO}" build
      --manifest-path "${TGOS_IVSHMEM_RUST_MANIFEST}"
      --target "${TGOS_IVSHMEM_RUST_TARGET}"
      --target-dir "${TGOS_IVSHMEM_RUST_TARGET_DIR}"
      --locked
      --release
    DEPENDS ${TGOS_IVSHMEM_RUST_INPUTS}
    WORKING_DIRECTORY "${CMAKE_CURRENT_LIST_DIR}/rust"
    COMMENT "Building TGOSKits ivshmem Message V1 Rust adapter"
    VERBATIM)

  add_custom_target(tgos_ivshmem_rust_build
    DEPENDS "${TGOS_IVSHMEM_RUST_LIB}")

  zephyr_library()
  zephyr_library_sources(src/tgos_ivshmem_zephyr.c src/ivshmem_zephyr.c)
  zephyr_library_include_directories(
    include
    "${TGOS_IVSHMEM_COMMON_INCLUDE_DIR}")
  zephyr_include_directories(
    include
    "${TGOS_IVSHMEM_COMMON_INCLUDE_DIR}")
  zephyr_library_add_dependencies(tgos_ivshmem_rust_build)

  add_library(tgos_ivshmem_rust STATIC IMPORTED GLOBAL)
  set_target_properties(tgos_ivshmem_rust PROPERTIES
    IMPORTED_LOCATION "${TGOS_IVSHMEM_RUST_LIB}")
  add_dependencies(tgos_ivshmem_rust tgos_ivshmem_rust_build)
  zephyr_library_link_libraries(tgos_ivshmem_rust)
endif()
