/*
 * Sysfs discovery of AxVisor ivshmem PCI functions.
 *
 * Discovery reads the standard PCI sysfs attributes (vendor, device, class),
 * the revision byte, and the AxVisor 0x09 capability from config space, then
 * verifies the complete transport profile before handing out a device handle.
 * Only class 0xff0000 revision 3 with capability version 2 is admitted; the
 * capability protocol word alone selects the BAR2 cache policy.
 * The devices root is a parameter so host-side tests can exercise the same
 * code against a fixture tree; ivshmem_find_device() always passes the real
 * sysfs mount.
 */
#define _POSIX_C_SOURCE 200809L

#include "ivshmem_internal.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define IVSHMEM_SYSFS_DEVICES "/sys/bus/pci/devices"

static int attr_hex_value(const char *dir, const char *name,
                          unsigned long *value)
{
    char path[IVSHMEM_PATH_MAX];
    char line[64];
    FILE *file;

    snprintf(path, sizeof(path), "%s/%s", dir, name);
    file = fopen(path, "r");
    if (file == NULL) {
        return IVSHMEM_ERR_IO;
    }
    if (fgets(line, sizeof(line), file) == NULL) {
        fclose(file);
        return IVSHMEM_ERR_IO;
    }
    fclose(file);

    errno = 0;
    *value = strtoul(line, NULL, 0);
    if (errno != 0) {
        return IVSHMEM_ERR_IO;
    }
    return IVSHMEM_OK;
}

static uint16_t read_le16(const uint8_t *bytes)
{
    return (uint16_t)(bytes[0] | ((uint16_t)bytes[1] << 8));
}

static uint32_t read_le32(const uint8_t *bytes)
{
    return (uint32_t)bytes[0] | ((uint32_t)bytes[1] << 8) |
           ((uint32_t)bytes[2] << 16) | ((uint32_t)bytes[3] << 24);
}

static int hex_digit(char value)
{
    if (value >= '0' && value <= '9') {
        return value - '0';
    }
    if (value >= 'a' && value <= 'f') {
        return value - 'a' + 10;
    }
    if (value >= 'A' && value <= 'F') {
        return value - 'A' + 10;
    }
    return -1;
}

static int parse_bdf_digits(const char *text, size_t digits,
                            unsigned *value)
{
    unsigned parsed = 0;

    for (size_t index = 0; index < digits; index++) {
        int digit = hex_digit(text[index]);

        if (digit < 0) {
            return IVSHMEM_ERR_ARGS;
        }
        parsed = (parsed << 4) | (unsigned)digit;
    }
    *value = parsed;
    return IVSHMEM_OK;
}

/**
 * Canonicalizes one PCI address and rejects path separators or malformed
 * fields before the value can be interpolated into sysfs or /dev paths.
 */
static int canonical_bdf(const char *bdf, char out[16])
{
    unsigned domain;
    unsigned bus;
    unsigned device;
    unsigned function;
    int result;
    int written;

    if (bdf == NULL || strlen(bdf) != 12 || bdf[4] != ':' || bdf[7] != ':' ||
        bdf[10] != '.') {
        return IVSHMEM_ERR_ARGS;
    }
    result = parse_bdf_digits(bdf, 4, &domain);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = parse_bdf_digits(bdf + 5, 2, &bus);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = parse_bdf_digits(bdf + 8, 2, &device);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = parse_bdf_digits(bdf + 11, 1, &function);
    if (result != IVSHMEM_OK) {
        return result;
    }
    if (device > 0x1f || function > 0x7) {
        return IVSHMEM_ERR_ARGS;
    }
    written = snprintf(out, 16, "%04x:%02x:%02x.%x", domain, bus, device,
                       function);
    return written == 12 ? IVSHMEM_OK : IVSHMEM_ERR_ARGS;
}

/*
 * Maps the transport protocol to the BAR2 cache policy. The revision no longer
 * participates: discovery already required revision 3, and the capability
 * protocol word alone decides whether BAR2 is Normal non-cacheable (0x4000) or
 * Normal write-back (0x4001).
 */
static int transport_from_protocol(uint16_t protocol,
                                   enum ivshmem_bar2_transport *transport)
{
    if (protocol == IVSHMEM_TRANSPORT_PROTOCOL_NC) {
        *transport = IVSHMEM_BAR2_NC;
        return IVSHMEM_OK;
    }
    if (protocol == IVSHMEM_TRANSPORT_PROTOCOL_WB) {
        *transport = IVSHMEM_BAR2_WB;
        return IVSHMEM_OK;
    }
    return IVSHMEM_ERR_PROFILE;
}

/*
 * A message-lane output must give every remote peer a page-multiple lane that
 * reaches at least the 8192-byte payload offset.
 */
static int validate_message_lane_geometry(uint32_t max_peers,
                                          uint32_t output_size)
{
    uint32_t peer_lanes;
    uint32_t lane_stride;

    if (max_peers < 3 || max_peers > IVSHMEM_MAX_PROFILE_PEERS) {
        return 0;
    }
    peer_lanes = max_peers - 1U;
    lane_stride =
        (output_size / peer_lanes) & ~(uint32_t)(IVSHMEM_REG_PAGE_SIZE - 1U);
    if (lane_stride < IVSHMEM_MESSAGE_LANE_MIN_STRIDE) {
        return 0;
    }
    /*
     * The page-multiple stride rule above already implies the advertised
     * `(max_peers - 1) * 8192 <= output_size` bound; checking the product
     * explicitly keeps this adapter and the machine-level driver on the same
     * admission rule.
     */
    return (uint64_t)peer_lanes * IVSHMEM_MESSAGE_LANE_MIN_STRIDE <=
           (uint64_t)output_size;
}

static int validate_epoch_layout(uint32_t max_peers, uint32_t epoch_offset,
                                 uint32_t epoch_stride)
{
    uint64_t state_bytes = (uint64_t)max_peers * sizeof(uint32_t);
    uint64_t epoch_end =
        (uint64_t)epoch_offset +
        (uint64_t)(max_peers - 1U) * epoch_stride + sizeof(uint64_t);

    return epoch_offset == IVSHMEM_STATE_EPOCH_OFFSET &&
           epoch_stride == IVSHMEM_STATE_EPOCH_STRIDE &&
           (epoch_offset % sizeof(uint64_t)) == 0U &&
           state_bytes <= epoch_offset &&
           epoch_end <= IVSHMEM_REG_PAGE_SIZE;
}

static int verify_transport_capability_body(
    const uint8_t *body, struct ivshmem_transport_metadata *metadata)
{
    uint8_t length = body[0];
    uint8_t version = body[1];
    uint32_t magic = read_le32(body + 2);
    uint32_t protocol_and_padding = read_le32(body + 6);
    uint16_t protocol = (uint16_t)protocol_and_padding;
    uint32_t features = read_le32(body + 10);
    uint32_t epoch_offset = read_le32(body + 14);
    uint32_t epoch_stride = read_le32(body + 18);
    uint32_t common_size = read_le32(body + 22);
    uint32_t output_size = read_le32(body + 26);
    uint32_t max_peers = read_le32(body + 30);
    enum ivshmem_bar2_transport transport = IVSHMEM_BAR2_NC;

    if (length != IVSHMEM_TRANSPORT_CAP_LENGTH ||
        version != IVSHMEM_TRANSPORT_CAP_VERSION ||
        magic != IVSHMEM_TRANSPORT_CAP_MAGIC ||
        (protocol_and_padding >> 16) != 0 ||
        (features & IVSHMEM_TRANSPORT_REQUIRED_FEATURES) !=
            IVSHMEM_TRANSPORT_REQUIRED_FEATURES ||
        common_size % IVSHMEM_REG_PAGE_SIZE != 0 || output_size == 0 ||
        output_size % IVSHMEM_REG_PAGE_SIZE != 0 || max_peers == 0 ||
        max_peers > IVSHMEM_MAX_PROFILE_PEERS ||
        !validate_epoch_layout(max_peers, epoch_offset, epoch_stride)) {
        return IVSHMEM_ERR_PROFILE;
    }
    if (transport_from_protocol(protocol, &transport) != IVSHMEM_OK) {
        return IVSHMEM_ERR_PROFILE;
    }
    if ((features & IVSHMEM_TRANSPORT_FEATURE_MESSAGE_LANES) != 0) {
        if (common_size != 0 ||
            !validate_message_lane_geometry(max_peers, output_size)) {
            return IVSHMEM_ERR_PROFILE;
        }
    } else if (max_peers != 2) {
        /* Without lanes the only admitted shape is the two-peer link. */
        return IVSHMEM_ERR_PROFILE;
    } else if (transport == IVSHMEM_BAR2_WB && common_size != 0) {
        /* Write-back requires a private output per peer; no shared common. */
        return IVSHMEM_ERR_PROFILE;
    }
    if (metadata != NULL) {
        metadata->features = features;
        metadata->max_peers = max_peers;
        metadata->epoch_offset = epoch_offset;
        metadata->epoch_stride = epoch_stride;
        metadata->bar2_transport = transport;
    }
    return IVSHMEM_OK;
}

/**
 * Walks the conventional capability list for one capability ID.
 *
 * The walk is bounded by the 256-byte config space, a 64-entry depth limit,
 * and a strictly increasing next pointer, so a malformed list can never loop
 * or be read past the end.
 *
 * @param found Receives the capability's config-space byte offset.
 * @return IVSHMEM_OK when the capability exists, otherwise
 *         IVSHMEM_ERR_PROFILE.
 */
static int find_capability(int fd, uint8_t id, size_t *found)
{
    uint8_t status_bytes[2];
    uint8_t pointer = 0;
    uint8_t header[2];
    size_t offset;

    if (pread(fd, status_bytes, sizeof(status_bytes),
              IVSHMEM_CONFIG_STATUS_OFFSET) != (ssize_t)sizeof(status_bytes) ||
        (read_le16(status_bytes) & IVSHMEM_CONFIG_STATUS_CAPABILITY_LIST) ==
            0 ||
        pread(fd, &pointer, sizeof(pointer),
              IVSHMEM_CONFIG_CAPABILITY_POINTER_OFFSET) !=
            (ssize_t)sizeof(pointer)) {
        return IVSHMEM_ERR_PROFILE;
    }
    offset = pointer & IVSHMEM_CAPABILITY_POINTER_MASK;
    for (unsigned depth = 0; depth < 64 && offset != 0; depth++) {
        size_t next;

        if (offset + IVSHMEM_CAPABILITY_HEADER_SIZE > 0x100 ||
            pread(fd, header, sizeof(header), (off_t)offset) !=
                (ssize_t)sizeof(header)) {
            return IVSHMEM_ERR_PROFILE;
        }
        if (header[0] == id) {
            *found = offset;
            return IVSHMEM_OK;
        }
        next = header[1] & IVSHMEM_CAPABILITY_POINTER_MASK;
        if (next == offset || (next != 0 && next < offset + 2)) {
            return IVSHMEM_ERR_PROFILE;
        }
        offset = next;
    }
    return IVSHMEM_ERR_PROFILE;
}

/**
 * Verifies the AxVisor 0x09 transport capability at one config-space offset.
 *
 * VID:DID 1af4:1110 is deliberately only an alias shared with classic QEMU
 * ivshmem. Binding requires this capability because the register, geometry,
 * lifecycle, and Message V1 semantics differ from that device family.
 */
static int verify_transport_capability(
    int fd, size_t capability, struct ivshmem_transport_metadata *metadata)
{
    uint8_t body[IVSHMEM_TRANSPORT_CAPABILITY_BODY_SIZE];

    if (capability + IVSHMEM_CAPABILITY_HEADER_SIZE + sizeof(body) > 0x100 ||
        pread(fd, body, sizeof(body),
              (off_t)(capability + IVSHMEM_CAPABILITY_HEADER_SIZE)) !=
            (ssize_t)sizeof(body)) {
        return IVSHMEM_ERR_PROFILE;
    }
    return verify_transport_capability_body(body, metadata);
}

/**
 * Verifies the BAR1 MSI-X table and pending-bit array windows.
 *
 * The guest never maps BAR1: the Linux kernel owns the table and the PBA, and
 * this adapter keeps polling. It still proves the windows the kernel will
 * program, because an endpoint whose table or PBA does not sit inside its own
 * BAR cannot deliver the doorbell vector. Both BAR indicators must select
 * BAR1, the vector count encoded in the message control word sizes the table
 * and the PBA, and both windows must stay inside the assigned BAR1 range
 * without overlapping each other.
 *
 * @return IVSHMEM_OK, or IVSHMEM_ERR_PROFILE when the windows cannot be
 *         proven. A missing or unassigned BAR1 is a profile outcome too: no
 *         caller argument can make such an endpoint usable.
 */
static int verify_msix_windows(int fd, const char *dir, size_t capability)
{
    uint8_t message_control[2];
    uint8_t table_bytes[4];
    uint8_t pba_bytes[4];
    uint32_t table;
    uint32_t pba;
    uint32_t entries;
    uint64_t table_start;
    uint64_t table_end;
    uint64_t pba_start;
    uint64_t pba_end;
    size_t bar1 = 0;
    int result;

    if (capability + IVSHMEM_MSIX_PBA + sizeof(pba_bytes) > 0x100 ||
        pread(fd, message_control, sizeof(message_control),
              (off_t)(capability + IVSHMEM_MSIX_MESSAGE_CONTROL)) !=
            (ssize_t)sizeof(message_control) ||
        pread(fd, table_bytes, sizeof(table_bytes),
              (off_t)(capability + IVSHMEM_MSIX_TABLE)) !=
            (ssize_t)sizeof(table_bytes) ||
        pread(fd, pba_bytes, sizeof(pba_bytes),
              (off_t)(capability + IVSHMEM_MSIX_PBA)) !=
            (ssize_t)sizeof(pba_bytes)) {
        return IVSHMEM_ERR_PROFILE;
    }
    table = read_le32(table_bytes);
    pba = read_le32(pba_bytes);
    if ((table & IVSHMEM_MSIX_BIR_MASK) != IVSHMEM_BAR_MSIX ||
        (pba & IVSHMEM_MSIX_BIR_MASK) != IVSHMEM_BAR_MSIX) {
        return IVSHMEM_ERR_PROFILE;
    }

    /* The encoded table size is `vectors - 1`, so an advertised vector count
     * is always at least one and always sizes a non-empty table. */
    entries = (uint32_t)(read_le16(message_control) &
                         IVSHMEM_MSIX_TABLE_SIZE_MASK) +
              1u;
    table_start = table & IVSHMEM_MSIX_WINDOW_OFFSET_MASK;
    table_end =
        table_start + (uint64_t)entries * IVSHMEM_MSIX_TABLE_ENTRY_SIZE;
    pba_start = pba & IVSHMEM_MSIX_WINDOW_OFFSET_MASK;
    pba_end = pba_start + ((uint64_t)entries + 7u) / 8u;

    result = ivshmem_resource_bar_size(dir, IVSHMEM_BAR_MSIX, &bar1);
    if (result != IVSHMEM_OK) {
        return IVSHMEM_ERR_PROFILE;
    }
    if (table_end > (uint64_t)bar1 || pba_end > (uint64_t)bar1) {
        return IVSHMEM_ERR_PROFILE;
    }
    if (table_start < pba_end && pba_start < table_end) {
        return IVSHMEM_ERR_PROFILE;
    }
    return IVSHMEM_OK;
}

/**
 * Verifies one candidate directory against the full profile.
 *
 * @return IVSHMEM_OK when the device matches the profile,
 *         IVSHMEM_ERR_PROFILE when identity, revision, or the AxVisor
 *         transport capability differ, and
 *         IVSHMEM_ERR_IO when the attributes cannot be read.
 */
static int verify_profile(const char *dir,
                          struct ivshmem_transport_metadata *metadata)
{
    unsigned long vendor = 0;
    unsigned long device = 0;
    unsigned long class = 0;
    uint8_t revision = 0;
    char path[IVSHMEM_PATH_MAX];
    size_t capability = 0;
    int written;
    int fd;
    int result;

    result = attr_hex_value(dir, "vendor", &vendor);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = attr_hex_value(dir, "device", &device);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = attr_hex_value(dir, "class", &class);
    if (result != IVSHMEM_OK) {
        return result;
    }
    if (vendor != IVSHMEM_VENDOR_ID || device != IVSHMEM_DEVICE_ID ||
        class != IVSHMEM_CLASS) {
        return IVSHMEM_ERR_PROFILE;
    }

    written = snprintf(path, sizeof(path), "%s/config", dir);
    if (written < 0 || (size_t)written >= sizeof(path)) {
        return IVSHMEM_ERR_ARGS;
    }
    /* Read the revision and both capabilities from the same config file. */
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        return IVSHMEM_ERR_IO;
    }
    if (pread(fd, &revision, sizeof(revision),
              IVSHMEM_CONFIG_REVISION_OFFSET) != (ssize_t)sizeof(revision)) {
        close(fd);
        return IVSHMEM_ERR_IO;
    }
    /* A revision mismatch must surface, not silently bind. */
    if (revision != IVSHMEM_REVISION) {
        close(fd);
        return IVSHMEM_ERR_PROFILE;
    }
    result = find_capability(fd, IVSHMEM_CAP_ID_MSIX, &capability);
    if (result == IVSHMEM_OK) {
        result = verify_msix_windows(fd, dir, capability);
    }
    if (result == IVSHMEM_OK) {
        result = find_capability(fd, IVSHMEM_CAP_ID_VENDOR, &capability);
    }
    if (result == IVSHMEM_OK) {
        result = verify_transport_capability(fd, capability, metadata);
    }
    close(fd);
    return result;
}

static int device_matches_identity(const char *dir, int *matches)
{
    unsigned long vendor = 0;
    unsigned long device = 0;
    int result;

    result = attr_hex_value(dir, "vendor", &vendor);
    if (result != IVSHMEM_OK) {
        return result;
    }
    result = attr_hex_value(dir, "device", &device);
    if (result != IVSHMEM_OK) {
        return result;
    }
    *matches = vendor == IVSHMEM_VENDOR_ID && device == IVSHMEM_DEVICE_ID;
    return IVSHMEM_OK;
}

static int open_device(const char *devices_root, const char *bdf,
                       struct ivshmem_device **out)
{
    struct stat directory;
    struct ivshmem_transport_metadata transport = { 0 };
    char canonical[16];
    char path[IVSHMEM_PATH_MAX];
    struct ivshmem_device *dev;
    int written;
    int result;

    result = canonical_bdf(bdf, canonical);
    if (result != IVSHMEM_OK) {
        return result;
    }
    written =
        snprintf(path, sizeof(path), "%s/%s", devices_root, canonical);
    if (written < 0 || (size_t)written >= sizeof(path)) {
        return IVSHMEM_ERR_ARGS;
    }
    /* A missing explicit BDF is an absent device, not an IO failure. */
    if (stat(path, &directory) != 0 || !S_ISDIR(directory.st_mode)) {
        return IVSHMEM_ERR_NOT_FOUND;
    }
    /* A failed profile check must be reported, never skipped: an adapter
     * bound to an unadapted revision would silently misbehave. */
    dev = calloc(1, sizeof(*dev));
    if (dev == NULL) {
        return IVSHMEM_ERR_NOMEM;
    }
    for (size_t bar = 0; bar < IVSHMEM_MAX_BARS; bar++) {
        dev->bars[bar].fd = -1;
    }
    written = snprintf(dev->bdf, sizeof(dev->bdf), "%s", canonical);
    if (written < 0 || (size_t)written >= sizeof(dev->bdf)) {
        free(dev);
        return IVSHMEM_ERR_ARGS;
    }
    written = snprintf(dev->sysfs_dir, sizeof(dev->sysfs_dir), "%s/%s",
                       devices_root, canonical);
    if (written < 0 || (size_t)written >= sizeof(dev->sysfs_dir)) {
        free(dev);
        return IVSHMEM_ERR_ARGS;
    }

    result = verify_profile(dev->sysfs_dir, &transport);
    if (result != IVSHMEM_OK) {
        free(dev);
        return result;
    }
    dev->transport_features = transport.features;
    dev->transport_max_peers = transport.max_peers;
    dev->transport_epoch_offset = transport.epoch_offset;
    dev->transport_epoch_stride = transport.epoch_stride;
    dev->bar2_transport = transport.bar2_transport;
    *out = dev;
    return IVSHMEM_OK;
}

static int name_is_bdf(const char *name)
{
    char canonical[16];

    return canonical_bdf(name, canonical) == IVSHMEM_OK &&
           strcmp(name, canonical) == 0;
}

static int compare_names(const void *left, const void *right)
{
    const char *const *left_name = left;
    const char *const *right_name = right;

    return strcmp(*left_name, *right_name);
}

/**
 * Scans one devices root for profile-matching functions.
 *
 * Identity matches are collected first and verified as a whole so the scan
 * is deterministic (sorted by BDF): AMBIGUOUS and PROFILE outcomes never
 * depend on readdir order.
 */
static int scan_devices(const char *devices_root, struct ivshmem_device **out)
{
    DIR *dir;
    struct dirent *entry;
    char **names = NULL;
    size_t count = 0;
    size_t capacity = 0;
    size_t index;
    size_t verified_matches = 0;
    char verified_bdf[16] = { 0 };
    int result = IVSHMEM_ERR_NOT_FOUND;

    dir = opendir(devices_root);
    if (dir == NULL) {
        return IVSHMEM_ERR_IO;
    }
    while ((entry = readdir(dir)) != NULL) {
        char **resized;
        char *name;

        if (!name_is_bdf(entry->d_name)) {
            continue;
        }
        if (count == capacity) {
            capacity = capacity == 0 ? 8 : capacity * 2;
            resized = realloc(names, capacity * sizeof(*names));
            if (resized == NULL) {
                free(names);
                closedir(dir);
                return IVSHMEM_ERR_NOMEM;
            }
            names = resized;
        }
        name = strdup(entry->d_name);
        if (name == NULL) {
            free(names);
            closedir(dir);
            return IVSHMEM_ERR_NOMEM;
        }
        names[count++] = name;
    }
    closedir(dir);

    /* Sorted order makes the AMBIGUOUS and PROFILE outcomes independent of
     * readdir order. The handle is opened only once the scan proves the
     * match is unique, so ambiguous results never leak a device. */
    qsort(names, count, sizeof(*names), compare_names);
    for (index = 0; index < count; index++) {
        char path[IVSHMEM_PATH_MAX];
        int identity_matches = 0;
        int written;

        written =
            snprintf(path, sizeof(path), "%s/%s", devices_root, names[index]);
        if (written < 0 || (size_t)written >= sizeof(path)) {
            result = IVSHMEM_ERR_ARGS;
            break;
        }
        result = device_matches_identity(path, &identity_matches);
        if (result != IVSHMEM_OK) {
            break;
        }
        if (!identity_matches) {
            continue;
        }
        /* Verify the full profile now so a revision mismatch surfaces even
         * when another matching device follows. */
        result = verify_profile(path, NULL);
        if (result != IVSHMEM_OK) {
            break;
        }
        if (verified_matches == 1) {
            result = IVSHMEM_ERR_AMBIGUOUS;
            break;
        }
        verified_matches = 1;
        snprintf(verified_bdf, sizeof(verified_bdf), "%s", names[index]);
    }
    if (result == IVSHMEM_OK && verified_matches == 1) {
        result = open_device(devices_root, verified_bdf, out);
    } else if (result == IVSHMEM_OK) {
        result = IVSHMEM_ERR_NOT_FOUND;
    }
    for (index = 0; index < count; index++) {
        free(names[index]);
    }
    free(names);
    return result;
}

int ivshmem_find_at(const char *devices_root, const char *bdf,
                    struct ivshmem_device **out)
{
    if (devices_root == NULL || out == NULL) {
        return IVSHMEM_ERR_ARGS;
    }
    *out = NULL;
    if (bdf == NULL) {
        return scan_devices(devices_root, out);
    }
    return open_device(devices_root, bdf, out);
}

int ivshmem_find_device(const char *bdf, struct ivshmem_device **out)
{
    return ivshmem_find_at(IVSHMEM_SYSFS_DEVICES, bdf, out);
}

uint32_t ivshmem_transport_features(const struct ivshmem_device *dev)
{
    return dev == NULL ? 0 : dev->transport_features;
}

int ivshmem_bar2_is_write_back(const struct ivshmem_device *dev)
{
    return dev != NULL && dev->bar2_transport == IVSHMEM_BAR2_WB;
}

void ivshmem_device_close(struct ivshmem_device *dev)
{
    size_t bar;

    if (dev == NULL) {
        return;
    }
    for (bar = 0; bar < IVSHMEM_MAX_BARS; bar++) {
        if (dev->bars[bar].map != NULL) {
            munmap(dev->bars[bar].map, dev->bars[bar].size);
        }
        if (dev->bars[bar].fd >= 0) {
            close(dev->bars[bar].fd);
        }
    }
    free(dev);
}
