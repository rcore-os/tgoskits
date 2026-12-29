/* SPDX-License-Identifier: Apache-2.0 */

#include "loop.h"

#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include <zephyr/kernel.h>
#include <zephyr/kernel/mm.h>

#ifndef TGOS_OPENPLC_BACKEND_KVM
#error "TGOS_OPENPLC_BACKEND_KVM must be provided by the sample CMakeLists.txt"
#endif

#if TGOS_OPENPLC_BACKEND_KVM
#define OPENPLC_BACKEND "kvm"
#define OPENPLC_ECAM_BASE UINT64_C(0x3f000000)
#define OPENPLC_EXPECTED_REVISION 1U
#else
#define OPENPLC_BACKEND "axvisor"
#define OPENPLC_ECAM_BASE UINT64_C(0x0b000000)
#define OPENPLC_EXPECTED_REVISION 3U
#endif

#define OPENPLC_PCI_ECAM_SIZE UINT64_C(0x00100000)
#define OPENPLC_PCI_BAR2_SIZE UINT64_C(0x00040000)
#define OPENPLC_PCI_APERTURE_BASE UINT64_C(0x10000000)
#define OPENPLC_PCI_APERTURE_SIZE UINT64_C(0x08000000)
#define OPENPLC_PCI_APERTURE_END \
    (OPENPLC_PCI_APERTURE_BASE + OPENPLC_PCI_APERTURE_SIZE)
#define OPENPLC_PCI_32BIT_LIMIT UINT64_C(0x100000000)
#define OPENPLC_PCI_VENDOR_ID 0x1af4U
#define OPENPLC_PCI_DEVICE_ID 0x1110U
#define OPENPLC_PCI_EXPECTED_ID \
    (((uint32_t)OPENPLC_PCI_DEVICE_ID << 16) | \
     (uint32_t)OPENPLC_PCI_VENDOR_ID)
#define OPENPLC_PCI_MAX_DEVICES 32U
#define OPENPLC_PCI_MAX_FUNCTIONS 8U
#define OPENPLC_PCI_BAR_COUNT 6U
#define OPENPLC_PCI_CONFIG_COMMAND 1U
#define OPENPLC_PCI_CONFIG_CLASS_REV 2U
#define OPENPLC_PCI_CONFIG_BAR0 4U
#define OPENPLC_PCI_COMMAND_MEMORY UINT32_C(0x0002)
#define OPENPLC_PCI_COMMAND_MASK UINT32_C(0xffff)
#define OPENPLC_PCI_BAR_FLAGS_MASK UINT32_C(0x000f)
#define OPENPLC_PCI_BAR_ADDR_MASK UINT32_C(0xfffffff0)

BUILD_ASSERT(IS_ENABLED(CONFIG_ARM64),
             "industrial-tiered requires AArch64");
BUILD_ASSERT(IS_ENABLED(CONFIG_ARM_MMU),
             "industrial-tiered requires ARM MMU mappings");

struct openplc_pci_location {
    uint8_t device;
    uint8_t function;
    uint32_t class_revision;
};

struct openplc_pci_bar {
    uint8_t index;
    uint8_t width;
    uint32_t flags;
    uint64_t size;
    uint64_t address;
    bool present;
    bool initially_valid;
    bool keep;
    bool rewrite;
};

struct openplc_bar_range {
    uint64_t start;
    uint64_t end;
};

static volatile uint32_t *openplc_pci_config(uint8_t *ecam,
                                             unsigned int device,
                                             unsigned int function)
{
    uintptr_t offset = ((uintptr_t)device << 15) |
                       ((uintptr_t)function << 12);

    return (volatile uint32_t *)(ecam + offset);
}

static int openplc_find_endpoint(uint8_t *ecam,
                                 struct openplc_pci_location *location)
{
    unsigned int matches = 0U;

    memset(location, 0, sizeof(*location));
    for (unsigned int device = 0U; device < OPENPLC_PCI_MAX_DEVICES;
         device++) {
        for (unsigned int function = 0U;
             function < OPENPLC_PCI_MAX_FUNCTIONS; function++) {
            volatile uint32_t *configuration =
                openplc_pci_config(ecam, device, function);
            uint32_t identity = configuration[0];

            if (identity != OPENPLC_PCI_EXPECTED_ID) {
                continue;
            }
            if (matches == 0U) {
                location->device = (uint8_t)device;
                location->function = (uint8_t)function;
                location->class_revision =
                    configuration[OPENPLC_PCI_CONFIG_CLASS_REV];
            }
            matches++;
            if (matches > 1U) {
                return -EEXIST;
            }
        }
    }
    return matches == 0U ? -ENOENT : 0;
}

static int openplc_probe_bar(volatile uint32_t *configuration,
                             unsigned int register_index,
                             struct openplc_pci_bar *bar)
{
    unsigned int bar_word = OPENPLC_PCI_CONFIG_BAR0 + register_index;
    uint32_t low = configuration[bar_word];
    uint32_t type = (low >> 1) & 0x3U;
    uint32_t original_high = 0U;
    uint32_t mask_low;
    uint32_t mask_high = 0U;
    uint32_t address_mask;
    uint64_t size_mask;
    uint64_t inverted;
    uint64_t size;
    bool is_64_bit;

    memset(bar, 0, sizeof(*bar));
    bar->index = (uint8_t)register_index;

    /* I/O and reserved BAR types are not part of the memory decode path. */
    if ((low & 1U) != 0U || type == 1U || type == 3U) {
        return 0;
    }
    is_64_bit = type == 2U;
    if (is_64_bit && register_index + 1U >= OPENPLC_PCI_BAR_COUNT) {
        return -EPROTO;
    }
    if (is_64_bit) {
        original_high = configuration[bar_word + 1U];
    }

    configuration[bar_word] = UINT32_MAX;
    if (is_64_bit) {
        configuration[bar_word + 1U] = UINT32_MAX;
    }
    mask_low = configuration[bar_word];
    if (is_64_bit) {
        mask_high = configuration[bar_word + 1U];
    }
    configuration[bar_word] = low;
    if (is_64_bit) {
        configuration[bar_word + 1U] = original_high;
    }

    address_mask = mask_low & OPENPLC_PCI_BAR_ADDR_MASK;
    if (address_mask == 0U) {
        return 0;
    }
    size_mask = address_mask;
    if (is_64_bit) {
        size_mask |= (uint64_t)mask_high << 32;
    }
    inverted = is_64_bit ? ~size_mask : (uint64_t)(~address_mask);
    if (inverted == UINT64_MAX) {
        return -EPROTO;
    }
    size = inverted + 1U;
    if (size < 16U || (size & (size - 1U)) != 0U) {
        return -EPROTO;
    }

    bar->width = is_64_bit ? 8U : 4U;
    bar->flags = low & OPENPLC_PCI_BAR_FLAGS_MASK;
    bar->size = size;
    bar->address = (uint64_t)(low & OPENPLC_PCI_BAR_ADDR_MASK);
    if (is_64_bit) {
        bar->address |= (uint64_t)original_high << 32;
    }
    bar->present = true;
    return 0;
}

static int openplc_probe_bars(
    volatile uint32_t *configuration,
    struct openplc_pci_bar bars[OPENPLC_PCI_BAR_COUNT])
{
    unsigned int index = 0U;

    memset(bars, 0, sizeof(struct openplc_pci_bar) * OPENPLC_PCI_BAR_COUNT);
    while (index < OPENPLC_PCI_BAR_COUNT) {
        int result =
            openplc_probe_bar(configuration, index, &bars[index]);

        if (result != 0) {
            return result;
        }
        index += (bars[index].present && bars[index].width == 8U) ? 2U : 1U;
    }
    return 0;
}

static bool openplc_align_up(uint64_t value, uint64_t alignment,
                             uint64_t *aligned)
{
    uint64_t mask;

    if (alignment == 0U || (alignment & (alignment - 1U)) != 0U) {
        return false;
    }
    mask = alignment - 1U;
    if (value > UINT64_MAX - mask) {
        return false;
    }
    *aligned = (value + mask) & ~mask;
    return true;
}

static bool openplc_ranges_overlap(uint64_t left_start, uint64_t left_end,
                                   uint64_t right_start, uint64_t right_end)
{
    return left_start < right_end && right_start < left_end;
}

static int openplc_find_bar_slot(const struct openplc_pci_bar *bar,
                                 const struct openplc_bar_range *used,
                                 size_t used_count, uint64_t *address)
{
    uint64_t candidate;

    if (!openplc_align_up(OPENPLC_PCI_APERTURE_BASE, bar->size,
                          &candidate)) {
        return -ENOSPC;
    }
    while (candidate < OPENPLC_PCI_APERTURE_END &&
           bar->size <= OPENPLC_PCI_APERTURE_END - candidate) {
        uint64_t end = candidate + bar->size;
        bool conflict = false;

        for (size_t index = 0U; index < used_count; index++) {
            if (openplc_ranges_overlap(candidate, end, used[index].start,
                                       used[index].end)) {
                conflict = true;
                if (!openplc_align_up(used[index].end, bar->size,
                                      &candidate)) {
                    return -ENOSPC;
                }
                break;
            }
        }
        if (!conflict) {
            *address = candidate;
            return 0;
        }
    }
    return -ENOSPC;
}

static int openplc_write_bar(volatile uint32_t *configuration,
                             const struct openplc_pci_bar *bar)
{
    unsigned int bar_word = OPENPLC_PCI_CONFIG_BAR0 + bar->index;
    uint32_t low = (uint32_t)(bar->address & OPENPLC_PCI_BAR_ADDR_MASK) |
                   (bar->flags & OPENPLC_PCI_BAR_FLAGS_MASK);
    uint32_t read_low;
    uint64_t read_address;

    configuration[bar_word] = low;
    if (bar->width == 8U) {
        configuration[bar_word + 1U] =
            (uint32_t)(bar->address >> 32);
    }

    read_low = configuration[bar_word];
    read_address = (uint64_t)(read_low & OPENPLC_PCI_BAR_ADDR_MASK);
    if (bar->width == 8U) {
        read_address |=
            (uint64_t)configuration[bar_word + 1U] << 32;
    }
    if (read_address != bar->address ||
        (read_low & OPENPLC_PCI_BAR_FLAGS_MASK) !=
            (bar->flags & OPENPLC_PCI_BAR_FLAGS_MASK)) {
        return -EIO;
    }
    return 0;
}

static int openplc_prepare_bars(
    volatile uint32_t *configuration,
    struct openplc_pci_bar bars[OPENPLC_PCI_BAR_COUNT])
{
    struct openplc_bar_range used[OPENPLC_PCI_BAR_COUNT];
    size_t used_count = 0U;

    for (size_t index = 0U; index < OPENPLC_PCI_BAR_COUNT; index++) {
        struct openplc_pci_bar *bar = &bars[index];

        if (!bar->present) {
            continue;
        }
        bar->initially_valid =
            bar->size >= 16U &&
            (bar->size & (bar->size - 1U)) == 0U &&
            bar->address != 0U &&
            (bar->address & (bar->size - 1U)) == 0U &&
            bar->address < OPENPLC_PCI_32BIT_LIMIT &&
            bar->size <= OPENPLC_PCI_32BIT_LIMIT - bar->address;
        bar->keep = bar->initially_valid;
    }

    for (size_t left = 0U; left < OPENPLC_PCI_BAR_COUNT; left++) {
        if (!bars[left].initially_valid) {
            continue;
        }
        for (size_t right = left + 1U;
             right < OPENPLC_PCI_BAR_COUNT; right++) {
            if (!bars[right].initially_valid) {
                continue;
            }
            if (openplc_ranges_overlap(
                    bars[left].address,
                    bars[left].address + bars[left].size,
                    bars[right].address,
                    bars[right].address + bars[right].size)) {
                bars[left].keep = false;
                bars[right].keep = false;
            }
        }
    }

    /*
     * Reserve every live preassigned BAR before placing any unassigned BAR,
     * so an unassigned BAR0 cannot claim a range already owned by BAR2.
     */
    for (size_t index = 0U; index < OPENPLC_PCI_BAR_COUNT; index++) {
        if (!bars[index].present || !bars[index].keep) {
            continue;
        }
        used[used_count].start = bars[index].address;
        used[used_count].end =
            bars[index].address + bars[index].size;
        used_count++;
    }

    for (size_t index = 0U; index < OPENPLC_PCI_BAR_COUNT; index++) {
        struct openplc_pci_bar *bar = &bars[index];
        uint64_t address;
        int result;

        if (!bar->present || bar->keep) {
            continue;
        }
        result = openplc_find_bar_slot(bar, used, used_count, &address);
        if (result != 0) {
            return result;
        }
        bar->address = address;
        bar->rewrite = true;
        used[used_count].start = address;
        used[used_count].end = address + bar->size;
        used_count++;
    }

    for (size_t index = 0U; index < OPENPLC_PCI_BAR_COUNT; index++) {
        int result;

        if (!bars[index].present || !bars[index].rewrite) {
            continue;
        }
        result = openplc_write_bar(configuration, &bars[index]);
        if (result != 0) {
            return result;
        }
    }
    return 0;
}

int main(void)
{
    uint8_t *ecam = NULL;
    uint8_t *bar2 = NULL;
    volatile uint32_t *configuration;
    struct openplc_pci_location location;
    struct openplc_pci_bar bars[OPENPLC_PCI_BAR_COUNT];
    struct openplc_pci_bar *bar2_description = NULL;
    uint32_t original_command;
    uint64_t bar2_address;
    uint8_t revision;
    int result;

    k_mem_map_phys_bare(&ecam, (uintptr_t)OPENPLC_ECAM_BASE,
                        (size_t)OPENPLC_PCI_ECAM_SIZE,
                        K_MEM_CACHE_NONE | K_MEM_PERM_RW);
    if (ecam == NULL) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=ecam-map-failed stage=ecam base=0x%llx size=0x%llx\n",
               OPENPLC_BACKEND, (unsigned long long)OPENPLC_ECAM_BASE,
               (unsigned long long)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    result = openplc_find_endpoint(ecam, &location);
    if (result == -EEXIST) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=ambiguous-device stage=pci vendor=0x%x device=0x%x\n",
               OPENPLC_BACKEND, OPENPLC_PCI_VENDOR_ID,
               OPENPLC_PCI_DEVICE_ID);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }
    if (result != 0) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=device-not-found stage=pci ecam=0x%llx bus=%u "
               "vendor=0x%x device=0x%x\n",
               OPENPLC_BACKEND, (unsigned long long)OPENPLC_ECAM_BASE, 0U,
               OPENPLC_PCI_VENDOR_ID, OPENPLC_PCI_DEVICE_ID);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    revision = (uint8_t)(location.class_revision & 0xffU);
    if (revision != OPENPLC_EXPECTED_REVISION) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=revision-mismatch stage=pci actual=%u expected=%u\n",
               OPENPLC_BACKEND, (unsigned int)revision,
               (unsigned int)OPENPLC_EXPECTED_REVISION);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    configuration =
        openplc_pci_config(ecam, location.device, location.function);
    original_command =
        configuration[OPENPLC_PCI_CONFIG_COMMAND] & OPENPLC_PCI_COMMAND_MASK;
    configuration[OPENPLC_PCI_CONFIG_COMMAND] =
        original_command & ~OPENPLC_PCI_COMMAND_MEMORY;

    result = openplc_probe_bars(configuration, bars);
    if (result == 0) {
        result = openplc_prepare_bars(configuration, bars);
    }
    if (result != 0) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=bar-layout-failed stage=bar error=%d\n",
               OPENPLC_BACKEND, result);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    for (size_t index = 0U; index < OPENPLC_PCI_BAR_COUNT; index++) {
        if (bars[index].present && bars[index].index == 2U) {
            bar2_description = &bars[index];
            break;
        }
    }
    if (bar2_description == NULL) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=bar2-missing stage=bar2\n",
               OPENPLC_BACKEND);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }
    if (bar2_description->size != OPENPLC_PCI_BAR2_SIZE) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=bar2-size-mismatch stage=bar2 actual=0x%llx "
               "expected=0x%llx\n",
               OPENPLC_BACKEND,
               (unsigned long long)bar2_description->size,
               (unsigned long long)OPENPLC_PCI_BAR2_SIZE);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    configuration[OPENPLC_PCI_CONFIG_COMMAND] =
        (original_command | OPENPLC_PCI_COMMAND_MEMORY) &
        OPENPLC_PCI_COMMAND_MASK;
    if ((configuration[OPENPLC_PCI_CONFIG_COMMAND] &
         OPENPLC_PCI_COMMAND_MEMORY) == 0U) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=memory-space-enable-failed stage=pci\n",
               OPENPLC_BACKEND);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }

    bar2_address = bar2_description->address;
    if (bar2_address > UINTPTR_MAX ||
        bar2_description->size >
            (uint64_t)UINTPTR_MAX - (uint64_t)(uintptr_t)bar2_address) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=bar2-address-out-of-range stage=bar2 address=0x%llx\n",
               OPENPLC_BACKEND, (unsigned long long)bar2_address);
        k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
        return 1;
    }
    k_mem_unmap_phys_bare(ecam, (size_t)OPENPLC_PCI_ECAM_SIZE);
    ecam = NULL;

    k_mem_map_phys_bare(&bar2, (uintptr_t)bar2_address,
                        (size_t)OPENPLC_PCI_BAR2_SIZE,
                        K_MEM_ARM_NORMAL_NC | K_MEM_PERM_RW);
    if (bar2 == NULL) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=bar2-map-failed stage=bar2 address=0x%llx "
               "size=0x%llx\n",
               OPENPLC_BACKEND, (unsigned long long)bar2_address,
               (unsigned long long)OPENPLC_PCI_BAR2_SIZE);
        return 1;
    }

    result = industrial_tiered_run((volatile void *)bar2, OPENPLC_BACKEND);
    if (result != 0) {
        printk("INDUSTRIAL_TIERED_FAIL backend=%s role=zephyr "
               "reason=loop-run-failed stage=loop result=%d\n",
               OPENPLC_BACKEND, result);
        return 1;
    }

    return 0;
}
