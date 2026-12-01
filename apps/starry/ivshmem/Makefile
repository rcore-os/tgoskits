SPDX-License-Identifier := Apache-2.0

.DEFAULT_GOAL := all

APP_DIR := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))
BUILD_DIR := $(strip $(BUILD_DIR))
ifeq ($(BUILD_DIR),)
BUILD_DIR := $(APP_DIR)/build
endif
OBJ_DIR := $(BUILD_DIR)/obj

ifeq ($(origin CC),default)
CC := aarch64-linux-musl-gcc
endif
IVSHMEM_BENCH_ITERATIONS := $(or $(strip $(IVSHMEM_BENCH_ITERATIONS)),100)
IVSHMEM_BENCH_PREPARED := $(or $(strip $(IVSHMEM_BENCH_PREPARED)),1)
ifneq ($(IVSHMEM_BENCH_PREPARED),0)
ifneq ($(IVSHMEM_BENCH_PREPARED),1)
$(error IVSHMEM_BENCH_PREPARED must be 0 or 1)
endif
endif

# The IVSHMEM geometry and application frame headers live with the protocol in the
# shared include directory, so the StarryOS client never reaches into the Zephyr
# sample tree for them.
IVSHMEM_DIR := $(abspath $(APP_DIR)/../../common/ivshmem/include)
IVSHMEM_HEADER := $(IVSHMEM_DIR)/ivshmem.h
LANE_HEADER := $(IVSHMEM_DIR)/ivshmem_lane_internal.h
APP_FRAME_HEADER := $(IVSHMEM_DIR)/tgos_ivshmem_app.h
DEVICE_HEADER := $(APP_DIR)/src/starry_ivshmem.h

CPPFLAGS += -D_POSIX_C_SOURCE=200809L
CPPFLAGS += -I$(APP_DIR)/src -I$(IVSHMEM_DIR)
CPPFLAGS += -DIVSHMEM_BENCH_ITERATIONS=$(IVSHMEM_BENCH_ITERATIONS)
CFLAGS ?= -std=c11 -O2 -Wall -Wextra -Wpedantic -fno-common
LDFLAGS ?= -static -no-pie -Wl,--gc-sections

DEVICE_OBJ := $(OBJ_DIR)/starry_ivshmem.o
DEMO_OBJ := $(OBJ_DIR)/ivshmem_demo.o
BENCH_OBJ := $(OBJ_DIR)/ivshmem_starry_bench.o
DEMO_BIN := $(BUILD_DIR)/ivshmem-demo
BENCH_BIN := $(BUILD_DIR)/ivshmem-starry-bench

$(BENCH_OBJ): CPPFLAGS += -DIVSHMEM_BENCH_PREPARED=$(IVSHMEM_BENCH_PREPARED)
$(BENCH_OBJ): FORCE

.PHONY: all clean FORCE

all: $(DEMO_BIN) $(BENCH_BIN)

$(DEMO_BIN): $(DEMO_OBJ) $(DEVICE_OBJ)
	$(CC) $(LDFLAGS) -o $@ $^

$(BENCH_BIN): $(BENCH_OBJ) $(DEVICE_OBJ)
	$(CC) $(LDFLAGS) -o $@ $^

$(OBJ_DIR)/%.o: $(APP_DIR)/src/%.c $(APP_FRAME_HEADER) $(IVSHMEM_HEADER) $(LANE_HEADER) $(DEVICE_HEADER)
	@mkdir -p $(OBJ_DIR)
	$(CC) $(CPPFLAGS) $(CFLAGS) -c $< -o $@

clean:
	rm -f "$(DEMO_BIN)" "$(BENCH_BIN)" "$(DEMO_OBJ)" "$(BENCH_OBJ)" "$(DEVICE_OBJ)"
	@rmdir "$(OBJ_DIR)" "$(BUILD_DIR)" 2>/dev/null || true
