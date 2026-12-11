/*
 * Internal adapter state shared by the ivshmem library translation units.
 *
 * Nothing here is part of the public ABI: applications only see the opaque
 * handles declared in ivshmem_pci.h. The device handle owns every mapping, so
 * closing it releases all BARs at once.
 */
#ifndef IVSHMEM_INTERNAL_H
#define IVSHMEM_INTERNAL_H

#include <stddef.h>
#include <stdint.h>

#include "ivshmem_pci.h"

/* PCI config-space byte holding the device revision (PCI 3.0, offset 0x08). */
#define IVSHMEM_CONFIG_REVISION_OFFSET 0x08
/* Conventional capability list status bit, pointer, and entry fields. */
#define IVSHMEM_CONFIG_STATUS_OFFSET 0x06
#define IVSHMEM_CONFIG_CAPABILITY_POINTER_OFFSET 0x34
#define IVSHMEM_CONFIG_STATUS_CAPABILITY_LIST 0x0010u
#define IVSHMEM_CAPABILITY_HEADER_SIZE 2u
#define IVSHMEM_CAPABILITY_POINTER_MASK 0xfcu
#define IVSHMEM_TRANSPORT_CAPABILITY_BODY_SIZE 34u

/* MSI-X capability (ID 0x11). Its message control word encodes the vector
 * count as `vectors - 1`, and the two following dwords each hold a
 * BAR-relative window offset plus the BAR indicator (BIR) of the table and of
 * the pending-bit array. */
#define IVSHMEM_CAP_ID_MSIX 0x11
#define IVSHMEM_MSIX_MESSAGE_CONTROL 0x02
#define IVSHMEM_MSIX_TABLE 0x04
#define IVSHMEM_MSIX_PBA 0x08
#define IVSHMEM_MSIX_TABLE_SIZE_MASK 0x000007ffu
#define IVSHMEM_MSIX_BIR_MASK 0x00000007u
#define IVSHMEM_MSIX_WINDOW_OFFSET_MASK 0xfffffff8u
#define IVSHMEM_MSIX_TABLE_ENTRY_SIZE 16u

/* PCI config-space Command register (offset 0x04) and its Memory Space
 * Enable bit; the polling adapter turns it on explicitly. */
#define IVSHMEM_CONFIG_COMMAND_OFFSET 0x04
#define IVSHMEM_COMMAND_MEMORY_ENABLE 0x0002u

/* IORESOURCE_MEM flag published in the third column of sysfs `resource`. */
#define IVSHMEM_RESOURCE_MEM_FLAG 0x00000200

#define IVSHMEM_MAX_BARS 6

/* Maximum sysfs path length the adapter handles; snprintf keeps every path
 * truncated-but-safe, and GCC proves the copies below cannot truncate. */
#define IVSHMEM_PATH_MAX 4096

/* The device directory leaves room for a `/resourceN` suffix inside one
 * IVSHMEM_PATH_MAX buffer, which also keeps the size provable for GCC's
 * -Wformat-truncation analysis. */
#define IVSHMEM_SYSFS_DIR_MAX 4000

/* One mapped BAR: the mmap stays valid until the owning device closes. */
struct ivshmem_mapping {
    int fd;
    void *map;
    size_t size;
};

enum ivshmem_bar2_transport {
    IVSHMEM_BAR2_NC,
    IVSHMEM_BAR2_WB,
};

struct ivshmem_device {
    /* Canonical BDF, e.g. "0000:00:01.0"; also selects the WB misc node. */
    char bdf[16];
    /* sysfs device directory, e.g. "/sys/bus/pci/devices/0000:00:01.0". */
    char sysfs_dir[IVSHMEM_SYSFS_DIR_MAX];
    struct ivshmem_mapping bars[IVSHMEM_MAX_BARS];
    /* Feature word copied from the fully validated AxVisor capability. */
    uint32_t transport_features;
    uint32_t transport_max_peers;
    uint32_t transport_epoch_offset;
    uint32_t transport_epoch_stride;
    enum ivshmem_bar2_transport bar2_transport;
};

struct ivshmem_transport_metadata {
    uint32_t features;
    uint32_t max_peers;
    uint32_t epoch_offset;
    uint32_t epoch_stride;
    enum ivshmem_bar2_transport bar2_transport;
};

/**
 * Discovers one PCI function and validates its complete transport profile.
 *
 * The devices root is injectable so the host-side unit tests can run the
 * discovery logic against a fixture tree; production callers always pass
 * the real sysfs mount.
 */
int ivshmem_find_at(const char *devices_root, const char *bdf,
                    struct ivshmem_device **out);

/**
 * Reads one BAR's size from the sysfs `resource` table.
 *
 * @param dev    Verified device handle.
 * @param bar    BAR index (0-5).
 * @param size   Receives the BAR size in bytes.
 * @return IVSHMEM_OK, or a negative ivshmem_err value.
 */
int ivshmem_bar_size(const struct ivshmem_device *dev, uint8_t bar,
                     size_t *size);

/**
 * Reads one BAR's assigned size from one sysfs device directory.
 *
 * Discovery proves the MSI-X windows before a device handle exists, so the
 * directory path is the input here; ivshmem_bar_size() is the handle-based
 * wrapper over the same parsing.
 */
int ivshmem_resource_bar_size(const char *dir, uint8_t bar, size_t *size);

/**
 * Internal BAR mapping entry with an injectable WB misc-device root.
 *
 * Production callers use ivshmem_map_bar(), which always passes /dev. This
 * entry lets host tests prove fail-closed WB behavior without replacing an
 * arbitrary system directory through the environment. The root is consulted
 * only for WB BAR2; NC BAR2 continues to use the sysfs resource2_wc file.
 */
int ivshmem_map_bar_at(struct ivshmem_device *dev, uint8_t bar,
                       const char *wb_device_root, void **map, size_t *size);

/**
 * Opens an event backend through injectable UIO roots.
 *
 * Production callers use `/sys/class/uio` and `/dev`; host tests supply a
 * fixture class and an fd-backed device node while exercising the same
 * discovery and wait implementation.
 */
int ivshmem_backend_open_at(struct ivshmem_device *dev,
                            enum ivshmem_backend_kind kind,
                            const char *uio_class_root,
                            const char *device_root,
                            struct ivshmem_backend **out);

#endif /* IVSHMEM_INTERNAL_H */
