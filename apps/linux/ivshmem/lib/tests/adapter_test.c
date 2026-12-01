/*
 * Host-side unit tests for the ivshmem adapter.
 *
 * The tests run the real discovery, mapping, and backend code against a
 * synthetic sysfs tree, so profile matching, BAR-size parsing, and backend
 * explicitness are verified without a guest. They are host-side tests and are
 * not currently registered with xtask or CI; run them manually from the
 * repository root:
 *
 *   cc -std=c11 -Wall -Wextra -Werror -Iapps/linux/ivshmem/lib \
 *     apps/linux/ivshmem/lib/tests/adapter_test.c \
 *     apps/linux/ivshmem/lib/discovery.c \
 *     apps/linux/ivshmem/lib/backend_polling.c \
 *     apps/linux/ivshmem/lib/errors.c -o /tmp/ivshmem-adapter-test &&
 *   /tmp/ivshmem-adapter-test
 */
#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include "ivshmem_pci.h"
#include "ivshmem_internal.h"

static int checks_run;
static int checks_failed;

#define CHECK(condition)                                                     \
    do {                                                                     \
        checks_run++;                                                        \
        if (!(condition)) {                                                  \
            checks_failed++;                                                 \
            fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__,        \
                    __LINE__, #condition);                                   \
        }                                                                    \
    } while (0)

#define CHECK_EQ(actual, expected)                                           \
    do {                                                                     \
        long long actual_value = (long long)(actual);                        \
        long long expected_value = (long long)(expected);                    \
        checks_run++;                                                        \
        if (actual_value != expected_value) {                                \
            checks_failed++;                                                 \
            fprintf(stderr, "CHECK failed at %s:%d: %s == %s (%lld != %lld)\n", \
                    __FILE__, __LINE__, #actual, #expected, actual_value,   \
                    expected_value);                                         \
        }                                                                    \
    } while (0)

static void write_file(const char *path, const char *contents)
{
    FILE *file = fopen(path, "w");

    if (file == NULL) {
        perror(path);
        exit(2);
    }
    fputs(contents, file);
    fclose(file);
}

static void put_le16(uint8_t *bytes, size_t offset, uint16_t value)
{
    bytes[offset] = (uint8_t)value;
    bytes[offset + 1] = (uint8_t)(value >> 8);
}

static void put_le32(uint8_t *bytes, size_t offset, uint32_t value)
{
    bytes[offset] = (uint8_t)value;
    bytes[offset + 1] = (uint8_t)(value >> 8);
    bytes[offset + 2] = (uint8_t)(value >> 16);
    bytes[offset + 3] = (uint8_t)(value >> 24);
}

/* Offsets inside the fixture config image. */
#define CONFIG_REVISION_OFFSET 0x08
#define CONFIG_MSIX_CAPABILITY 0x40
#define CONFIG_TRANSPORT_CAPABILITY 0x4c
#define CONFIG_TRANSPORT_BODY (CONFIG_TRANSPORT_CAPABILITY + 2)
/* MSI-X capability fields, relative to the capability header. */
#define MSIX_MESSAGE_CONTROL 0x02
#define MSIX_TABLE 0x04
#define MSIX_PBA 0x08
/* Fixture MSI-X geometry: two vectors in a 4 KiB BAR1, table then PBA. */
#define FIXTURE_MSIX_ENTRIES 2u
#define FIXTURE_MSIX_TABLE_OFFSET 0x000u
#define FIXTURE_MSIX_PBA_OFFSET 0x800u
#define FIXTURE_BAR1_SIZE 0x1000u
/* Body-relative offsets of the transport capability fields. */
#define BODY_LENGTH 0x00
#define BODY_VERSION 0x01
#define BODY_MAGIC 0x02
#define BODY_PROTOCOL 0x06
#define BODY_FEATURES 0x0a
#define BODY_EPOCH_OFFSET 0x0e
#define BODY_EPOCH_STRIDE 0x12
#define BODY_COMMON_SIZE 0x16
#define BODY_OUTPUT_SIZE 0x1a
#define BODY_MAX_PEERS 0x1e

/* Builds a Type-0 config image with MSI-X first and the AxVisor transport
 * capability second. The VID:DID is intentionally the QEMU alias, so these
 * fixtures also prove that discovery requires the full AxVisor signature.
 * The MSI-X capability declares its two windows inside BAR1: the table at
 * FIXTURE_MSIX_TABLE_OFFSET and the PBA at FIXTURE_MSIX_PBA_OFFSET. */
static void write_config(const char *dir, uint16_t protocol)
{
    char path[512];
    FILE *file;
    uint8_t config[256] = { 0 };
    const size_t body = CONFIG_TRANSPORT_BODY;

    config[CONFIG_REVISION_OFFSET] = IVSHMEM_REVISION;
    config[IVSHMEM_CONFIG_STATUS_OFFSET] |=
        (uint8_t)IVSHMEM_CONFIG_STATUS_CAPABILITY_LIST;
    config[IVSHMEM_CONFIG_CAPABILITY_POINTER_OFFSET] = CONFIG_MSIX_CAPABILITY;
    config[CONFIG_MSIX_CAPABILITY] = 0x11;
    config[CONFIG_MSIX_CAPABILITY + 1] = (uint8_t)CONFIG_TRANSPORT_CAPABILITY;
    put_le16(config, CONFIG_MSIX_CAPABILITY + MSIX_MESSAGE_CONTROL,
             FIXTURE_MSIX_ENTRIES - 1u);
    put_le32(config, CONFIG_MSIX_CAPABILITY + MSIX_TABLE,
             FIXTURE_MSIX_TABLE_OFFSET | IVSHMEM_BAR_MSIX);
    put_le32(config, CONFIG_MSIX_CAPABILITY + MSIX_PBA,
             FIXTURE_MSIX_PBA_OFFSET | IVSHMEM_BAR_MSIX);
    config[CONFIG_TRANSPORT_CAPABILITY] = IVSHMEM_CAP_ID_VENDOR;
    config[body + BODY_LENGTH] = IVSHMEM_TRANSPORT_CAP_LENGTH;
    config[body + BODY_VERSION] = IVSHMEM_TRANSPORT_CAP_VERSION;
    put_le32(config, body + BODY_MAGIC, IVSHMEM_TRANSPORT_CAP_MAGIC);
    put_le16(config, body + BODY_PROTOCOL, protocol);
    put_le32(config, body + BODY_FEATURES, IVSHMEM_TRANSPORT_REQUIRED_FEATURES);
    put_le32(config, body + BODY_EPOCH_OFFSET, IVSHMEM_STATE_EPOCH_OFFSET);
    put_le32(config, body + BODY_EPOCH_STRIDE, IVSHMEM_STATE_EPOCH_STRIDE);
    put_le32(config, body + BODY_COMMON_SIZE, 0);
    put_le32(config, body + BODY_OUTPUT_SIZE, 0x7000);
    put_le32(config, body + BODY_MAX_PEERS, 2);
    snprintf(path, sizeof(path), "%s/config", dir);
    file = fopen(path, "wb");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    fwrite(config, 1, sizeof(config), file);
    fclose(file);
}

static void patch_config(const char *dir, long offset, const uint8_t *bytes,
                         size_t len)
{
    char path[512];
    FILE *file;

    snprintf(path, sizeof(path), "%s/config", dir);
    file = fopen(path, "r+b");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    if (fseek(file, offset, SEEK_SET) != 0 ||
        fwrite(bytes, 1, len, file) != len) {
        fprintf(stderr, "cannot patch %s\n", path);
        exit(2);
    }
    fclose(file);
}

static void patch_config_u8(const char *dir, long offset, uint8_t value)
{
    patch_config(dir, offset, &value, sizeof(value));
}

static void patch_config_u32(const char *dir, long offset, uint32_t value)
{
    const uint8_t bytes[4] = {
        (uint8_t)value,
        (uint8_t)(value >> 8),
        (uint8_t)(value >> 16),
        (uint8_t)(value >> 24),
    };

    patch_config(dir, offset, bytes, sizeof(bytes));
}

static void patch_config_u16(const char *dir, long offset, uint16_t value)
{
    const uint8_t bytes[2] = {
        (uint8_t)value,
        (uint8_t)(value >> 8),
    };

    patch_config(dir, offset, bytes, sizeof(bytes));
}

static void write_resource(const char *dir, const unsigned long bars[6][3]);

/* Default BAR layout of one fixture: BAR0 registers, the BAR1 MSI-X window
 * declared by write_config(), and a prefetchable BAR2 shared window. */
static const unsigned long fixture_bars[6][3] = {
    { 0x0c000000, 0x0c000fff, 0x200 }, /* BAR0: 4 KiB register page */
    { 0x0c080000, 0x0c080000 + FIXTURE_BAR1_SIZE - 1u, 0x200 }, /* BAR1 */
    { 0x0c100000, 0x0c10ffff, 0x2200 }, /* BAR2: prefetchable shared RAM */
    { 0, 0, 0 },
    { 0, 0, 0 },
    { 0, 0, 0 },
};

static void make_device(const char *root, const char *bdf, uint16_t protocol,
                        uint16_t vendor, uint16_t device, unsigned long class)
{
    char dir[256];
    char path[512];
    char value[32];

    snprintf(dir, sizeof(dir), "%s/%s", root, bdf);
    if (mkdir(dir, 0755) != 0 && errno != EEXIST) {
        perror(dir);
        exit(2);
    }
    snprintf(path, sizeof(path), "%s/vendor", dir);
    snprintf(value, sizeof(value), "0x%04x\n", vendor);
    write_file(path, value);
    snprintf(path, sizeof(path), "%s/device", dir);
    snprintf(value, sizeof(value), "0x%04x\n", device);
    write_file(path, value);
    snprintf(path, sizeof(path), "%s/class", dir);
    snprintf(value, sizeof(value), "0x%06lx\n", class);
    write_file(path, value);
    write_config(dir, protocol);
    write_resource(dir, fixture_bars);
}

/* Writes the six-line sysfs resource table: start end flags per BAR. */
static void write_resource(const char *dir, const unsigned long bars[6][3])
{
    char path[512];
    FILE *file;

    snprintf(path, sizeof(path), "%s/resource", dir);
    file = fopen(path, "w");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    for (int bar = 0; bar < 6; bar++) {
        fprintf(file, "0x%016lx 0x%016lx 0x%016lx\n", bars[bar][0],
                bars[bar][1], bars[bar][2]);
    }
    fclose(file);
}

/* Creates one resource backing file large enough to mmap at the BAR size. */
static void make_resource_file(const char *dir, const char *name,
                               unsigned long size)
{
    char path[512];
    FILE *file;

    snprintf(path, sizeof(path), "%s/%s", dir, name);
    file = fopen(path, "w");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    if (fseek(file, (long)size - 1, SEEK_SET) != 0 ||
        fputc(0, file) == EOF) {
        fprintf(stderr, "cannot size %s\n", path);
        exit(2);
    }
    fclose(file);
}

static void make_full_ivshmem(const char *root, const char *bdf)
{
    char dir[256];

    make_device(root, bdf, IVSHMEM_TRANSPORT_PROTOCOL_NC, IVSHMEM_VENDOR_ID,
                IVSHMEM_DEVICE_ID, IVSHMEM_CLASS);
    snprintf(dir, sizeof(dir), "%s/%s", root, bdf);
    make_resource_file(dir, "resource0", 0x1000);
    make_resource_file(dir, "resource2_wc", 0x10000);
}

static void make_root(const char *name, char *out, size_t out_size)
{
    snprintf(out, out_size, "/tmp/ivshmem-test-%s-XXXXXX", name);
    if (mkdtemp(out) == NULL) {
        perror("mkdtemp");
        exit(2);
    }
}

static void test_single_device_is_found(char *root)
{
    struct ivshmem_device *dev = NULL;

    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, NULL, &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    if (dev != NULL) {
        int original_stdin = dup(STDIN_FILENO);
        int input = open("/dev/null", O_RDONLY);

        CHECK_EQ(strcmp(dev->bdf, "0000:00:01.0"), 0);
        CHECK_EQ(ivshmem_transport_features(dev),
                 IVSHMEM_TRANSPORT_REQUIRED_FEATURES);
        CHECK_EQ(ivshmem_transport_features(NULL), 0);
        /* The non-cacheable protocol is selected by the capability alone. */
        CHECK_EQ(ivshmem_bar2_is_write_back(dev), 0);
        CHECK_EQ(ivshmem_bar2_is_write_back(NULL), 0);
        CHECK(input >= 0);
        if (input >= 0) {
            CHECK_EQ(dup2(input, STDIN_FILENO), STDIN_FILENO);
            if (input != STDIN_FILENO) {
                close(input);
            }
        }
        ivshmem_device_close(dev);
        /* Closing an unmapped handle must not close unrelated fd 0. */
        CHECK(fcntl(STDIN_FILENO, F_GETFD) >= 0);
        if (original_stdin >= 0) {
            dup2(original_stdin, STDIN_FILENO);
            close(original_stdin);
        } else {
            close(STDIN_FILENO);
        }
    }
}

static void test_write_back_protocol_selects_the_wb_transport(char *root)
{
    struct ivshmem_device *dev = NULL;

    make_device(root, "0000:00:01.0", IVSHMEM_TRANSPORT_PROTOCOL_WB,
                IVSHMEM_VENDOR_ID, IVSHMEM_DEVICE_ID, IVSHMEM_CLASS);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    if (dev != NULL) {
        CHECK_EQ(ivshmem_bar2_is_write_back(dev), 1);
        CHECK_EQ(ivshmem_transport_features(dev),
                 IVSHMEM_TRANSPORT_REQUIRED_FEATURES);
        ivshmem_device_close(dev);
    }
}

static void test_message_lane_profile_is_discovered(char *root)
{
    struct ivshmem_device *dev = NULL;
    char dir[256];
    const uint32_t lane_features =
        IVSHMEM_TRANSPORT_REQUIRED_FEATURES |
        IVSHMEM_TRANSPORT_FEATURE_MESSAGE_LANES;

    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:01.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    /* Three peers need two lanes: 2 * 8192 fits a 16 KiB output exactly. */
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x4000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);

    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    if (dev != NULL) {
        CHECK_EQ(ivshmem_transport_features(dev), lane_features);
        ivshmem_device_close(dev);
    }
}

static void test_missing_device_reports_not_found(char *root)
{
    struct ivshmem_device *dev = (struct ivshmem_device *)1;

    CHECK_EQ(ivshmem_find_at(root, NULL, &dev), IVSHMEM_ERR_NOT_FOUND);
    CHECK(dev == NULL);
}

static void test_two_devices_require_an_explicit_bdf(char *root)
{
    struct ivshmem_device *dev = NULL;

    make_full_ivshmem(root, "0000:00:01.0");
    make_full_ivshmem(root, "0000:00:02.0");
    CHECK_EQ(ivshmem_find_at(root, NULL, &dev), IVSHMEM_ERR_AMBIGUOUS);
    CHECK(dev == NULL);

    /* The explicit BDF disambiguates. */
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    if (dev != NULL) {
        CHECK_EQ(strcmp(dev->bdf, "0000:00:02.0"), 0);
        ivshmem_device_close(dev);
    }
}

static void test_legacy_revisions_are_rejected(char *root)
{
    static const uint8_t legacy[] = { 0x01, 0x02, 0x00, 0x04 };
    struct ivshmem_device *dev = NULL;
    char dir[256];

    for (size_t index = 0; index < sizeof(legacy); index++) {
        char bdf[16];

        snprintf(bdf, sizeof(bdf), "0000:00:%02x.0", (unsigned)(index + 1));
        make_full_ivshmem(root, bdf);
        snprintf(dir, sizeof(dir), "%s/%s", root, bdf);
        patch_config_u8(dir, CONFIG_REVISION_OFFSET, legacy[index]);
        CHECK_EQ(ivshmem_find_at(root, bdf, &dev), IVSHMEM_ERR_PROFILE);
        CHECK(dev == NULL);
    }
}

static void test_capability_version_and_protocol_are_enforced(char *root)
{
    struct ivshmem_device *dev = NULL;
    char dir[256];

    /* Capability version 1 belongs to the retired profile. */
    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:01.0", root);
    patch_config_u8(dir, CONFIG_TRANSPORT_BODY + BODY_VERSION, 0x01);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* An unknown protocol word is rejected. */
    make_full_ivshmem(root, "0000:00:02.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:02.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_PROTOCOL, 0x4002);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* The protocol half-word has a reserved upper word. */
    make_full_ivshmem(root, "0000:00:03.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:03.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_PROTOCOL,
                     IVSHMEM_TRANSPORT_PROTOCOL_NC | (1u << 16));
    CHECK_EQ(ivshmem_find_at(root, "0000:00:03.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* A truncated capability length is rejected. */
    make_full_ivshmem(root, "0000:00:04.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:04.0", root);
    patch_config_u8(dir, CONFIG_TRANSPORT_BODY + BODY_LENGTH, 0x20);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:04.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);
}

static void test_required_feature_bits_are_enforced(char *root)
{
    static const uint32_t missing[] = {
        0,
        IVSHMEM_TRANSPORT_FEATURE_PEER_EPOCH,
        IVSHMEM_TRANSPORT_FEATURE_DOORBELL_BITMAP,
        IVSHMEM_TRANSPORT_FEATURE_MESSAGE_LANES,
    };
    struct ivshmem_device *dev = NULL;
    char dir[256];

    for (size_t index = 0; index < sizeof(missing) / sizeof(missing[0]);
         index++) {
        char bdf[16];

        snprintf(bdf, sizeof(bdf), "0000:00:%02x.0", (unsigned)(index + 1));
        make_full_ivshmem(root, bdf);
        snprintf(dir, sizeof(dir), "%s/%s", root, bdf);
        patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                         missing[index]);
        CHECK_EQ(ivshmem_find_at(root, bdf, &dev), IVSHMEM_ERR_PROFILE);
        CHECK(dev == NULL);
    }
}

static void test_epoch_layout_is_fixed(char *root)
{
    struct ivshmem_device *dev = NULL;
    char dir[256];

    /* The retired 0x100 base is no longer accepted. */
    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:01.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_EPOCH_OFFSET, 0x100);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* The stride is fixed at eight bytes for every peer count. */
    make_full_ivshmem(root, "0000:00:02.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:02.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_EPOCH_STRIDE, 16);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);
}

static void test_geometry_rules(char *root)
{
    const uint32_t lane_features =
        IVSHMEM_TRANSPORT_REQUIRED_FEATURES |
        IVSHMEM_TRANSPORT_FEATURE_MESSAGE_LANES;
    struct ivshmem_device *dev = NULL;
    char dir[256];

    /* Without lanes only the two-peer link is admitted. */
    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:01.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x5000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* A single peer is not an admitted shape either. */
    make_full_ivshmem(root, "0000:00:02.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:02.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 1);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* Write-back requires a private output, so no common section. */
    make_device(root, "0000:00:03.0", IVSHMEM_TRANSPORT_PROTOCOL_WB,
                IVSHMEM_VENDOR_ID, IVSHMEM_DEVICE_ID, IVSHMEM_CLASS);
    snprintf(dir, sizeof(dir), "%s/0000:00:03.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_COMMON_SIZE, 0x1000);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:03.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* Lanes require no common section. */
    make_device(root, "0000:00:04.0", IVSHMEM_TRANSPORT_PROTOCOL_WB,
                IVSHMEM_VENDOR_ID, IVSHMEM_DEVICE_ID, IVSHMEM_CLASS);
    snprintf(dir, sizeof(dir), "%s/0000:00:04.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_COMMON_SIZE, 0x1000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x4000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:04.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* Two peers cannot advertise lanes. */
    make_full_ivshmem(root, "0000:00:05.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:05.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:05.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* 101 peers exceed the profile limit. */
    make_full_ivshmem(root, "0000:00:06.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:06.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x1a1000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 101);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:06.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* 100 peers with a 4 KiB page rounded 8 KiB lane are admitted. */
    make_full_ivshmem(root, "0000:00:07.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:07.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x1a0000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 100);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:07.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    ivshmem_device_close(dev);
    dev = NULL;
}

static void test_message_lane_stride_floor_is_eight_kib(char *root)
{
    const uint32_t lane_features =
        IVSHMEM_TRANSPORT_REQUIRED_FEATURES |
        IVSHMEM_TRANSPORT_FEATURE_MESSAGE_LANES;
    struct ivshmem_device *dev = NULL;
    char dir[256];

    /* 0x3000 over two lanes is a 4 KiB stride, below the channel size. */
    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:01.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x3000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* A 16 KiB output over two lanes is exactly the 8 KiB floor. */
    make_full_ivshmem(root, "0000:00:02.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:02.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x4000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    ivshmem_device_close(dev);
    dev = NULL;

    /* A 20 KiB output over two lanes keeps an 8 KiB page-rounded stride. */
    make_full_ivshmem(root, "0000:00:03.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:03.0", root);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_FEATURES,
                     lane_features);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_OUTPUT_SIZE, 0x5000);
    patch_config_u32(dir, CONFIG_TRANSPORT_BODY + BODY_MAX_PEERS, 3);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:03.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    ivshmem_device_close(dev);
}

static void test_missing_axvisor_capability_fails_the_profile(char *root)
{
    struct ivshmem_device *dev = NULL;
    char path[512];
    FILE *file;
    uint8_t next = 0;

    make_full_ivshmem(root, "0000:00:03.0");
    snprintf(path, sizeof(path), "%s/0000:00:03.0/config", root);
    file = fopen(path, "r+b");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    /* Unlink the second capability while leaving VID:DID, class, revision,
     * and the first capability intact. */
    if (fseek(file, CONFIG_MSIX_CAPABILITY + 1, SEEK_SET) != 0 ||
        fwrite(&next, 1, sizeof(next), file) != sizeof(next)) {
        fprintf(stderr, "cannot edit %s\n", path);
        exit(2);
    }
    fclose(file);

    CHECK_EQ(ivshmem_find_at(root, NULL, &dev), IVSHMEM_ERR_PROFILE);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:03.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);
}

/*
 * BAR1 carries only the MSI-X table and PBA, and the Linux kernel owns both,
 * so the adapter never maps or enables them. Discovery still proves the
 * windows the kernel will program: both BAR indicators must select BAR1, the
 * vector count encoded in the message control word sizes the table and PBA,
 * and both windows must stay inside the assigned BAR1 range without
 * overlapping each other.
 */
static void test_msix_windows_stay_inside_bar1(char *root)
{
    const unsigned long unassigned_bar1[6][3] = {
        { 0x0c000000, 0x0c000fff, 0x200 },
        { 0, 0, 0 },
        { 0x0c100000, 0x0c10ffff, 0x2200 },
        { 0, 0, 0 },
        { 0, 0, 0 },
        { 0, 0, 0 },
    };
    struct ivshmem_device *dev = NULL;
    char dir[256];

    /* The window the default fixture declares is admitted. */
    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK(dev != NULL);
    ivshmem_device_close(dev);
    dev = NULL;

    /* A table whose BAR indicator is BAR0 is not in BAR1 at all. */
    make_full_ivshmem(root, "0000:00:02.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:02.0", root);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_TABLE,
                     FIXTURE_MSIX_TABLE_OFFSET | IVSHMEM_BAR_REGISTERS);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:02.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* The PBA BAR indicator is checked the same way. */
    make_full_ivshmem(root, "0000:00:03.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:03.0", root);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_PBA,
                     FIXTURE_MSIX_PBA_OFFSET | IVSHMEM_BAR_SHARED);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:03.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* Two 16-byte entries at 0xFF8 run past the 4 KiB BAR1 end. */
    make_full_ivshmem(root, "0000:00:04.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:04.0", root);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_TABLE,
                     0xff8u | IVSHMEM_BAR_MSIX);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:04.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* 65 vectors need nine PBA bytes, so 0xFF8 no longer ends inside BAR1
     * while the 0x410-byte table still starts at 0x800. */
    make_full_ivshmem(root, "0000:00:05.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:05.0", root);
    patch_config_u16(dir, CONFIG_MSIX_CAPABILITY + MSIX_MESSAGE_CONTROL,
                     64u);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_TABLE,
                     0x800u | IVSHMEM_BAR_MSIX);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_PBA,
                     0xff8u | IVSHMEM_BAR_MSIX);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:05.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* The table and the PBA must not describe shared bytes. */
    make_full_ivshmem(root, "0000:00:06.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:06.0", root);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_TABLE,
                     0x800u | IVSHMEM_BAR_MSIX);
    patch_config_u32(dir, CONFIG_MSIX_CAPABILITY + MSIX_PBA,
                     0x800u | IVSHMEM_BAR_MSIX);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:06.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* The vector count, not the BAR size, sizes the table: 2048 vectors need
     * 32 KiB and cannot fit any 4 KiB BAR1. */
    make_full_ivshmem(root, "0000:00:07.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:07.0", root);
    patch_config_u16(dir, CONFIG_MSIX_CAPABILITY + MSIX_MESSAGE_CONTROL,
                     0x7ffu);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:07.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* A function without an MSI-X capability cannot be this endpoint. */
    make_full_ivshmem(root, "0000:00:08.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:08.0", root);
    patch_config_u8(dir, CONFIG_MSIX_CAPABILITY, 0x10);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:08.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);

    /* An unassigned BAR1 has no range the windows could fit into. */
    make_full_ivshmem(root, "0000:00:09.0");
    snprintf(dir, sizeof(dir), "%s/0000:00:09.0", root);
    write_resource(dir, unassigned_bar1);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:09.0", &dev),
             IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);
}

static void test_wrong_identity_is_not_a_match(char *root)
{
    struct ivshmem_device *dev = NULL;

    /* Another vendor's function is skipped by auto-detect, and an explicit
     * BDF fails the profile check instead of binding. */
    make_device(root, "0000:00:04.0", IVSHMEM_TRANSPORT_PROTOCOL_NC, 0x8086,
                0x1234, 0x060000);
    CHECK_EQ(ivshmem_find_at(root, NULL, &dev), IVSHMEM_ERR_NOT_FOUND);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:04.0", &dev), IVSHMEM_ERR_PROFILE);
    CHECK(dev == NULL);
}

static void test_missing_explicit_bdf_reports_not_found(char *root)
{
    struct ivshmem_device *dev = NULL;

    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, "0000:00:09.0", &dev),
             IVSHMEM_ERR_NOT_FOUND);
    CHECK(dev == NULL);
    CHECK_EQ(ivshmem_find_at(root, "../0000:00:01.0", &dev),
             IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0/../../config", &dev),
             IVSHMEM_ERR_ARGS);
}

static void test_invalid_arguments_are_rejected(void)
{
    struct ivshmem_device *dev = NULL;

    CHECK_EQ(ivshmem_find_at(NULL, NULL, &dev), IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_find_at("/tmp", NULL, NULL), IVSHMEM_ERR_ARGS);
}

static void test_enable_sets_memory_decoding(char *root)
{
    struct ivshmem_device *dev = NULL;
    char path[512];
    FILE *file;
    uint8_t command[2] = { 0, 0 };

    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_enable_device(NULL), IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_enable_device(dev), IVSHMEM_OK);

    /* The Command register in config space must now carry the Memory Space
     * Enable bit (the fixture file records the raw write). */
    snprintf(path, sizeof(path), "%s/0000:00:01.0/config", root);
    file = fopen(path, "rb");
    if (file == NULL) {
        perror(path);
        exit(2);
    }
    if (fseek(file, IVSHMEM_CONFIG_COMMAND_OFFSET, SEEK_SET) != 0 ||
        fread(command, 1, sizeof(command), file) != sizeof(command)) {
        fprintf(stderr, "cannot read back %s\n", path);
        exit(2);
    }
    fclose(file);
    CHECK_EQ(command[0] & IVSHMEM_COMMAND_MEMORY_ENABLE,
             IVSHMEM_COMMAND_MEMORY_ENABLE);
    ivshmem_device_close(dev);
}

static void test_bar_mapping_and_register_access(char *root)
{
    struct ivshmem_device *dev = NULL;
    void *registers = NULL;
    void *shared = NULL;
    void *again = NULL;
    size_t register_size = 0;
    size_t shared_size = 0;
    uint32_t doorbell_sources[IVSHMEM_DOORBELL_SOURCE_WORDS];
    uint64_t epoch = 0;
    const uint64_t guest_epoch = 7;

    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_observe_peer_epoch(dev, 0, &epoch),
             IVSHMEM_ERR_BACKEND);

    /* Linux owns the MSI-X table and PBA; userspace must not map BAR1. */
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_MSIX, &registers,
                             &register_size),
             IVSHMEM_ERR_BACKEND);
    CHECK_EQ(ivshmem_map_bar(dev, 5, &registers, &register_size),
             IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_map_bar(NULL, IVSHMEM_BAR_REGISTERS, &registers,
                             &register_size),
             IVSHMEM_ERR_ARGS);

    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_REGISTERS, &registers,
                             &register_size),
             IVSHMEM_OK);
    CHECK_EQ(register_size, 0x1000);
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_SHARED, &shared, &shared_size),
             IVSHMEM_OK);
    CHECK_EQ(shared_size, 0x10000);

    /* Remapping returns the same window without a second mmap. */
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_REGISTERS, &again,
                             &register_size),
             IVSHMEM_OK);
    CHECK(again == registers);

    /* Register access is 32-bit, page-bounded, and rejects bad offsets. */
    CHECK_EQ(ivshmem_read_reg32(dev, 0x1234), 0);
    ivshmem_write_reg32(dev, 0x2, 1); /* unaligned: ignored */
    ivshmem_write_reg32(dev, IVSHMEM_REG_STATE, 0x12345678);
    CHECK_EQ(ivshmem_read_reg32(dev, IVSHMEM_REG_STATE), 0x12345678);
    CHECK_EQ(ivshmem_read_reg32(NULL, IVSHMEM_REG_STATE), 0);

    /* Both Event Status bits are readable and write-one-to-clear. */
    ivshmem_write_reg32(dev, IVSHMEM_REG_EVENT_STATUS,
                        IVSHMEM_EVENT_STATUS_DOORBELL |
                            IVSHMEM_EVENT_STATUS_PEER_EPOCH);
    CHECK_EQ(ivshmem_read_reg32(dev, IVSHMEM_REG_EVENT_STATUS),
             IVSHMEM_EVENT_STATUS_DOORBELL | IVSHMEM_EVENT_STATUS_PEER_EPOCH);
    ivshmem_write_reg32(dev, IVSHMEM_REG_EVENT_STATUS, 0);

    /* The doorbell-source bitmap covers 128 source peers in four words. */
    CHECK_EQ(IVSHMEM_DOORBELL_SOURCE_WORDS, 4u);
    ivshmem_write_reg32(dev, IVSHMEM_REG_DOORBELL_SOURCE_BITMAP, 0x1u);
    ivshmem_write_reg32(dev, IVSHMEM_REG_DOORBELL_SOURCE_BITMAP + 4, 0x80u);
    ivshmem_write_reg32(dev, IVSHMEM_REG_DOORBELL_SOURCE_BITMAP + 8, 0u);
    ivshmem_write_reg32(dev, IVSHMEM_REG_DOORBELL_SOURCE_BITMAP + 12, 0u);
    CHECK_EQ(ivshmem_take_doorbell_sources(NULL, doorbell_sources),
             IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_take_doorbell_sources(dev, NULL), IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_take_doorbell_sources(dev, doorbell_sources), IVSHMEM_OK);
    CHECK_EQ(doorbell_sources[0], 0x1u);
    CHECK_EQ(doorbell_sources[1], 0x80u);
    CHECK_EQ(doorbell_sources[2], 0u);
    CHECK_EQ(doorbell_sources[3], 0u);

    /* The shared-memory helper returns the write-combining mapping. */
    CHECK(ivshmem_shared_memory(dev, &shared_size) == shared);
    CHECK_EQ(shared_size, 0x10000);
    CHECK(ivshmem_shared_memory(NULL, &shared_size) == NULL);
    memcpy((char *)shared + IVSHMEM_STATE_EPOCH_OFFSET, &guest_epoch,
           sizeof(guest_epoch));
    CHECK_EQ(ivshmem_observe_peer_epoch(dev, 0, &epoch), IVSHMEM_OK);
    CHECK_EQ(epoch, guest_epoch);
    CHECK_EQ(ivshmem_observe_peer_epoch(dev, IVSHMEM_MAX_PROFILE_PEERS,
                                        &epoch),
             IVSHMEM_ERR_ARGS);
    CHECK_EQ(ivshmem_observe_peer_epoch(dev, 0, NULL), IVSHMEM_ERR_ARGS);

    ivshmem_device_close(dev);
}

static void test_shared_mapping_requires_write_combining_file(char *root)
{
    struct ivshmem_device *dev = NULL;
    void *shared = NULL;
    size_t shared_size = 0;
    char device_dir[256];
    char path[512];

    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(device_dir, sizeof(device_dir), "%s/0000:00:01.0", root);
    make_resource_file(device_dir, "resource2", 0x10000);
    snprintf(path, sizeof(path), "%s/resource2_wc", device_dir);
    CHECK_EQ(unlink(path), 0);

    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_SHARED, &shared, &shared_size),
             IVSHMEM_ERR_MMAP);
    CHECK(shared == NULL);
    ivshmem_device_close(dev);
}

static void test_wb_mapping_does_not_fall_back_to_nc_resource(char *root)
{
    const unsigned long bars[6][3] = {
        { 0x0c000000, 0x0c000fff, 0x200 },
        { 0x0c080000, 0x0c080fff, 0x200 },
        { 0x0c100000, 0x0c10ffff, 0x2200 },
        { 0, 0, 0 },
        { 0, 0, 0 },
        { 0, 0, 0 },
    };
    struct ivshmem_device *dev = NULL;
    void *registers = NULL;
    void *shared = NULL;
    size_t register_size = 0;
    size_t shared_size = 0;
    char device_dir[256];
    char wb_device_root[256];

    make_device(root, "0000:00:01.0", IVSHMEM_TRANSPORT_PROTOCOL_WB,
                IVSHMEM_VENDOR_ID, IVSHMEM_DEVICE_ID, IVSHMEM_CLASS);
    snprintf(device_dir, sizeof(device_dir), "%s/0000:00:01.0", root);
    snprintf(wb_device_root, sizeof(wb_device_root), "%s/wb-dev", root);
    write_resource(device_dir, bars);
    make_resource_file(device_dir, "resource0", 0x1000);
    /* The NC copy is deliberately available: WB must still fail closed when
     * its managed-guest node is absent. */
    make_resource_file(device_dir, "resource2", 0x10000);
    make_resource_file(device_dir, "resource2_wc", 0x10000);
    CHECK_EQ(mkdir(wb_device_root, 0755), 0);

    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_map_bar_at(dev, IVSHMEM_BAR_REGISTERS, wb_device_root,
                                &registers, &register_size),
             IVSHMEM_OK);
    CHECK_EQ(ivshmem_map_bar_at(dev, IVSHMEM_BAR_SHARED, wb_device_root,
                                &shared, &shared_size),
             IVSHMEM_ERR_MMAP);
    CHECK(shared == NULL);
    CHECK_EQ(shared_size, 0);
    ivshmem_device_close(dev);
}

static void test_backends_are_explicit(char *root)
{
    struct ivshmem_device *dev = NULL;
    struct ivshmem_backend *backend = NULL;
    void *registers = NULL;
    size_t register_size = 0;
    volatile uint32_t *event_status;

    make_full_ivshmem(root, "0000:00:01.0");
    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_REGISTERS, &registers,
                             &register_size),
             IVSHMEM_OK);
    event_status =
        (volatile uint32_t *)((char *)registers + IVSHMEM_REG_EVENT_STATUS);

    /* Without a matching UIO binding, interrupt mode refuses explicitly;
     * there is no silent polling fallback. */
    CHECK_EQ(ivshmem_backend_open(dev, IVSHMEM_BACKEND_INTERRUPT, &backend),
             IVSHMEM_ERR_BACKEND);
    CHECK(backend == NULL);
    CHECK_EQ(ivshmem_backend_open(NULL, IVSHMEM_BACKEND_POLLING, &backend),
             IVSHMEM_ERR_ARGS);

    /* A clear status times out. */
    CHECK_EQ(ivshmem_backend_open(dev, IVSHMEM_BACKEND_POLLING, &backend),
             IVSHMEM_OK);
    *event_status = 0;
    CHECK_EQ(ivshmem_backend_wait_event(backend, 30), 0);

    /* A pending status returns once, and the backend issues the W1C clear
     * write. The fixture file records the raw write value because it has no
     * write-one-to-clear hardware logic; the actual bit clear is covered by
     * the shared QEMU case. */
    *event_status = 0;
    CHECK_EQ(ivshmem_backend_wait_event(backend, 30), 0);
    *event_status = IVSHMEM_EVENT_STATUS_PEER_EPOCH;
    CHECK_EQ(ivshmem_backend_wait_event(backend, 100), 1);
    CHECK_EQ(*event_status, IVSHMEM_EVENT_STATUS_PEER_EPOCH);
    *event_status = IVSHMEM_EVENT_STATUS_DOORBELL |
                    IVSHMEM_EVENT_STATUS_PEER_EPOCH;
    CHECK_EQ(ivshmem_backend_wait_event(backend, 100), 1);
    CHECK_EQ(*event_status, IVSHMEM_EVENT_STATUS_DOORBELL |
                                IVSHMEM_EVENT_STATUS_PEER_EPOCH);

    CHECK_EQ(ivshmem_backend_wait_event(NULL, 100), IVSHMEM_ERR_ARGS);
    ivshmem_backend_close(backend);
    ivshmem_device_close(dev);
}

static void test_interrupt_backend_discovers_uio_and_rearms(char *root)
{
    struct ivshmem_device *dev = NULL;
    struct ivshmem_backend *backend = NULL;
    void *registers = NULL;
    size_t register_size = 0;
    char device_dir[512];
    char class_root[128];
    char class_uio[256];
    char class_device[512];
    char device_root[256];
    char uio_node[512];
    uint32_t event_count = 7;
    uint32_t rearm = 0;
    int writer;
    int observer;

    make_full_ivshmem(root, "0000:00:01.0");
    snprintf(device_dir, sizeof(device_dir), "%s/0000:00:01.0", root);
    snprintf(class_root, sizeof(class_root), "%s/uio-class", root);
    snprintf(class_uio, sizeof(class_uio), "%s/uio0", class_root);
    snprintf(class_device, sizeof(class_device), "%s/device", class_uio);
    snprintf(device_root, sizeof(device_root), "%s/dev", root);
    snprintf(uio_node, sizeof(uio_node), "%s/uio0", device_root);
    CHECK_EQ(mkdir(class_root, 0755), 0);
    CHECK_EQ(mkdir(class_uio, 0755), 0);
    CHECK_EQ(mkdir(device_root, 0755), 0);
    CHECK_EQ(symlink(device_dir, class_device), 0);
    CHECK_EQ(mkfifo(uio_node, 0600), 0);

    CHECK_EQ(ivshmem_find_at(root, "0000:00:01.0", &dev), IVSHMEM_OK);
    CHECK_EQ(ivshmem_map_bar(dev, IVSHMEM_BAR_REGISTERS, &registers,
                             &register_size),
             IVSHMEM_OK);
    CHECK_EQ(ivshmem_backend_open_at(dev, IVSHMEM_BACKEND_INTERRUPT,
                                     class_root, device_root, &backend),
             IVSHMEM_OK);
    CHECK(backend != NULL);

    writer = open(uio_node, O_WRONLY | O_NONBLOCK);
    CHECK(writer >= 0);
    if (writer >= 0) {
        CHECK_EQ(write(writer, &event_count, sizeof(event_count)),
                 (ssize_t)sizeof(event_count));
        CHECK_EQ(ivshmem_backend_wait_event(backend, 100), 1);
        close(writer);
    }
    observer = open(uio_node, O_RDONLY | O_NONBLOCK);
    CHECK(observer >= 0);
    if (observer >= 0) {
        CHECK_EQ(read(observer, &rearm, sizeof(rearm)),
                 (ssize_t)sizeof(rearm));
        CHECK_EQ(rearm, 1);
        close(observer);
    }
    CHECK_EQ(ivshmem_backend_wait_event(backend, 10), 0);

    ivshmem_backend_close(backend);
    ivshmem_device_close(dev);
}

static void test_strerror_covers_every_code(void)
{
    int code;

    for (code = IVSHMEM_OK; code >= IVSHMEM_ERR_ARGS; code--) {
        const char *text = ivshmem_strerror(code);

        CHECK(text != NULL);
        CHECK(strlen(text) > 0);
    }
    CHECK_EQ(strcmp(ivshmem_strerror(42), "unknown ivshmem error"), 0);
}

int main(void)
{
    char root[64];

    make_root("single", root, sizeof(root));
    test_single_device_is_found(root);

    make_root("wb-protocol", root, sizeof(root));
    test_write_back_protocol_selects_the_wb_transport(root);

    make_root("lanes", root, sizeof(root));
    test_message_lane_profile_is_discovered(root);

    make_root("missing", root, sizeof(root));
    test_missing_device_reports_not_found(root);

    make_root("ambiguous", root, sizeof(root));
    test_two_devices_require_an_explicit_bdf(root);

    make_root("revisions", root, sizeof(root));
    test_legacy_revisions_are_rejected(root);

    make_root("capability-version", root, sizeof(root));
    test_capability_version_and_protocol_are_enforced(root);

    make_root("features", root, sizeof(root));
    test_required_feature_bits_are_enforced(root);

    make_root("epoch", root, sizeof(root));
    test_epoch_layout_is_fixed(root);

    make_root("geometry", root, sizeof(root));
    test_geometry_rules(root);

    make_root("stride", root, sizeof(root));
    test_message_lane_stride_floor_is_eight_kib(root);

    make_root("capability", root, sizeof(root));
    test_missing_axvisor_capability_fails_the_profile(root);

    make_root("msix", root, sizeof(root));
    test_msix_windows_stay_inside_bar1(root);

    make_root("identity", root, sizeof(root));
    test_wrong_identity_is_not_a_match(root);

    make_root("explicit", root, sizeof(root));
    test_missing_explicit_bdf_reports_not_found(root);

    test_invalid_arguments_are_rejected();

    make_root("enable", root, sizeof(root));
    test_enable_sets_memory_decoding(root);

    make_root("mapping", root, sizeof(root));
    test_bar_mapping_and_register_access(root);

    make_root("mapping-wc", root, sizeof(root));
    test_shared_mapping_requires_write_combining_file(root);

    make_root("mapping-wb", root, sizeof(root));
    test_wb_mapping_does_not_fall_back_to_nc_resource(root);

    make_root("backend", root, sizeof(root));
    test_backends_are_explicit(root);

    make_root("interrupt", root, sizeof(root));
    test_interrupt_backend_discovers_uio_and_rearms(root);

    test_strerror_covers_every_code();

    printf("adapter tests: %d checks, %d failures\n", checks_run,
           checks_failed);
    return checks_failed == 0 ? 0 : 1;
}
