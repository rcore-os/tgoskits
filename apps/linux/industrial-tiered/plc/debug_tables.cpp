// SPDX-License-Identifier: GPL-3.0-only
// Minimal OpenPLC Runtime v4 debug-table exports required by runtime_v4_entry.cpp.

#include "debug_table.hpp"

namespace strucpp {
namespace debug {

const Entry *const debug_arrays[1] STRUCPP_DEBUG_FLASH = {nullptr};
const uint16_t debug_array_counts[1] STRUCPP_DEBUG_FLASH = {0};
const uint8_t debug_array_count = 0;

const RetainVar retain_vars[1] STRUCPP_DEBUG_FLASH = {{0, 0}};
const uint16_t retain_var_count = 0;
const uint32_t retain_layout_hash = 0;

}  // namespace debug
}  // namespace strucpp
