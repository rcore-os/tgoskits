/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Linux application object for the industrial-tiered benchmark.
 *
 * Required build parameters:
 *   aarch64-linux-gnu-gcc -fPIC -O2 \
 *     -Iapps/common/industrial-tiered/include \
 *     -c apps/linux/industrial-tiered/main.c -o main.o
 *
 * Link main.o and apps/common/industrial-tiered/loop.c into the OpenPLC
 * program shared object with the compiled ST application and the OpenPLC
 * v4.4.1 runtime shim.  This object defines no main(); the ST Program::run()
 * invokes bench_scan() from the OpenPLC task thread.
 */

#define _POSIX_C_SOURCE 200809L

#include "loop.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/types.h>
#include <unistd.h>

#define OPENPLC_SYSFS_PCI_DEVICES "/sys/bus/pci/devices"
#define OPENPLC_PATH_CAP 4096U
#define OPENPLC_BAR2_BYTES UINT64_C(0x40000)
#define OPENPLC_PCI_VENDOR_ID 0x1af4UL
#define OPENPLC_PCI_DEVICE_ID 0x1110UL
#define OPENPLC_QEMU_IVSHMEM_REVISION 1UL
#define OPENPLC_AXVISOR_REVISION 3UL
#define OPENPLC_PCI_RESOURCE_MEM 0x200UL
#define OPENPLC_PCI_COMMAND_OFFSET 0x04
#define OPENPLC_PCI_COMMAND_MEMORY UINT16_C(0x0002)

static void openplc_set_reason(const char **reason_out, const char *reason)
{
    if (reason_out != NULL) {
        *reason_out = reason;
    }
}

static int openplc_join_path(char *out, size_t capacity, const char *directory,
                             const char *name)
{
    int written = snprintf(out, capacity, "%s/%s", directory, name);

    if (written < 0 || (size_t)written >= capacity) {
        return -ENAMETOOLONG;
    }
    return 0;
}

static int openplc_read_hex_attribute(const char *directory, const char *name,
                                      unsigned long *value, int *error_out)
{
    char path[OPENPLC_PATH_CAP];
    char line[64];
    char *end = NULL;
    unsigned long parsed;
    FILE *file;
    int result;

    result = openplc_join_path(path, sizeof(path), directory, name);
    if (result != 0) {
        *error_out = -result;
        return -1;
    }
    file = fopen(path, "r");
    if (file == NULL) {
        *error_out = errno != 0 ? errno : EIO;
        return -1;
    }
    errno = 0;
    if (fgets(line, sizeof(line), file) == NULL) {
        *error_out = errno != 0 ? errno : EIO;
        fclose(file);
        return -1;
    }
    fclose(file);

    errno = 0;
    parsed = strtoul(line, &end, 0);
    if (errno != 0 || end == line) {
        *error_out = errno != 0 ? errno : EINVAL;
        return -1;
    }
    while (*end == ' ' || *end == '\t' || *end == '\r' || *end == '\n') {
        end++;
    }
    if (*end != '\0') {
        *error_out = EINVAL;
        return -1;
    }
    *value = parsed;
    return 0;
}

static int openplc_discover_device(unsigned long expected_revision,
                                   char device_path[OPENPLC_PATH_CAP],
                                   const char **reason_out)
{
    DIR *directory;
    struct dirent *entry;
    unsigned int matches = 0U;
    char found_path[OPENPLC_PATH_CAP] = {0};
    unsigned long found_revision = 0UL;

    directory = opendir(OPENPLC_SYSFS_PCI_DEVICES);
    if (directory == NULL) {
        int error = errno != 0 ? errno : EIO;

        openplc_set_reason(reason_out, "devices-open");
        return -error;
    }

    while ((entry = readdir(directory)) != NULL) {
        char candidate[OPENPLC_PATH_CAP];
        unsigned long vendor = 0UL;
        unsigned long device = 0UL;
        unsigned long revision = 0UL;
        int error = 0;

        if (strcmp(entry->d_name, ".") == 0 ||
            strcmp(entry->d_name, "..") == 0) {
            continue;
        }
        if (openplc_join_path(candidate, sizeof(candidate),
                              OPENPLC_SYSFS_PCI_DEVICES,
                              entry->d_name) != 0) {
            continue;
        }
        if (openplc_read_hex_attribute(candidate, "vendor", &vendor,
                                       &error) != 0 ||
            openplc_read_hex_attribute(candidate, "device", &device,
                                       &error) != 0) {
            continue;
        }
        if (vendor != OPENPLC_PCI_VENDOR_ID ||
            device != OPENPLC_PCI_DEVICE_ID) {
            continue;
        }
        if (openplc_read_hex_attribute(candidate, "revision", &revision,
                                       &error) != 0) {
            closedir(directory);
            openplc_set_reason(reason_out, "revision-read");
            return -error;
        }
        matches++;
        if (matches == 1U) {
            memcpy(found_path, candidate, strlen(candidate) + 1U);
            found_revision = revision;
        } else {
            closedir(directory);
            openplc_set_reason(reason_out, "ambiguous-device");
            return -EEXIST;
        }
    }
    closedir(directory);

    if (matches == 0U) {
        openplc_set_reason(reason_out, "device-not-found");
        return -ENOENT;
    }
    if (found_revision != expected_revision) {
        openplc_set_reason(reason_out, "revision-mismatch");
        return -EINVAL;
    }
    memcpy(device_path, found_path, strlen(found_path) + 1U);
    return 0;
}

static int openplc_check_bar2_resource(const char *device_path,
                                      const char **reason_out)
{
    char path[OPENPLC_PATH_CAP];
    char line[160];
    unsigned long long start = 0ULL;
    unsigned long long end = 0ULL;
    unsigned long long flags = 0ULL;
    unsigned long long bytes;
    FILE *file;
    int result;

    result = openplc_join_path(path, sizeof(path), device_path, "resource");
    if (result != 0) {
        openplc_set_reason(reason_out, "resource-path-too-long");
        return result;
    }
    file = fopen(path, "r");
    if (file == NULL) {
        int error = errno != 0 ? errno : EIO;

        openplc_set_reason(reason_out, "resource-open-failed");
        return -error;
    }
    for (unsigned int row = 0U; row <= 2U; row++) {
        errno = 0;
        if (fgets(line, sizeof(line), file) == NULL) {
            int error = errno != 0 ? errno : EIO;

            fclose(file);
            openplc_set_reason(reason_out, "resource-read-failed");
            return -error;
        }
        if (row == 2U &&
            sscanf(line, "%llx %llx %llx", &start, &end, &flags) != 3) {
            fclose(file);
            openplc_set_reason(reason_out, "resource-parse-failed");
            return -EINVAL;
        }
    }
    fclose(file);

    if (start == 0ULL && end == 0ULL) {
        openplc_set_reason(reason_out, "bar2-unassigned");
        return -ENODEV;
    }
    if ((flags & OPENPLC_PCI_RESOURCE_MEM) == 0ULL) {
        openplc_set_reason(reason_out, "bar2-not-memory");
        return -EINVAL;
    }
    if (end < start) {
        openplc_set_reason(reason_out, "bar2-invalid-range");
        return -EINVAL;
    }
    bytes = end - start + 1ULL;
    if (bytes != OPENPLC_BAR2_BYTES) {
        openplc_set_reason(reason_out, "bar2-size-mismatch");
        return -EINVAL;
    }
    return 0;
}

static int openplc_write_all(int descriptor, const void *data, size_t length)
{
    const uint8_t *bytes = data;
    size_t written = 0U;

    while (written < length) {
        ssize_t count =
            write(descriptor, bytes + written, length - written);

        if (count > 0) {
            written += (size_t)count;
        } else if (count == 0) {
            return EIO;
        } else if (errno == EINTR) {
            continue;
        } else {
            return errno != 0 ? errno : EIO;
        }
    }
    return 0;
}

static int openplc_pread_exact(int descriptor, void *buffer, size_t length,
                               off_t offset)
{
    uint8_t *bytes = buffer;
    size_t received = 0U;

    while (received < length) {
        ssize_t count =
            pread(descriptor, bytes + received, length - received,
                  offset + (off_t)received);

        if (count > 0) {
            received += (size_t)count;
        } else if (count == 0) {
            return EIO;
        } else if (errno == EINTR) {
            continue;
        } else {
            return errno != 0 ? errno : EIO;
        }
    }
    return 0;
}

static int openplc_pwrite_exact(int descriptor, const void *buffer,
                                size_t length, off_t offset)
{
    const uint8_t *bytes = buffer;
    size_t written = 0U;

    while (written < length) {
        ssize_t count =
            pwrite(descriptor, bytes + written, length - written,
                   offset + (off_t)written);

        if (count > 0) {
            written += (size_t)count;
        } else if (count == 0) {
            return EIO;
        } else if (errno == EINTR) {
            continue;
        } else {
            return errno != 0 ? errno : EIO;
        }
    }
    return 0;
}

static uint16_t openplc_decode_le16(const uint8_t bytes[2])
{
    return (uint16_t)((uint16_t)bytes[0] |
                      ((uint16_t)bytes[1] << 8));
}

static void openplc_encode_le16(uint8_t bytes[2], uint16_t value)
{
    bytes[0] = (uint8_t)(value & UINT16_C(0x00ff));
    bytes[1] = (uint8_t)(value >> 8);
}

static int openplc_enable_device(const char *device_path,
                                 const char **reason_out)
{
    char enable_path[OPENPLC_PATH_CAP];
    char config_path[OPENPLC_PATH_CAP];
    uint8_t command_bytes[2];
    uint16_t command;
    int descriptor;
    int result;

    result = openplc_join_path(enable_path, sizeof(enable_path), device_path,
                               "enable");
    if (result != 0) {
        openplc_set_reason(reason_out, "enable-path-too-long");
        return result;
    }

    /*
     * The guest is disposable, so using the sysfs enable attribute is
     * acceptable even though it raises the enable count.  Memory decoding is
     * verified separately below so older kernels without the attribute still
     * work.
     */
    descriptor = open(enable_path, O_WRONLY | O_CLOEXEC);
    if (descriptor >= 0) {
        (void)openplc_write_all(descriptor, "1\n", 2U);
        (void)close(descriptor);
    }

    result = openplc_join_path(config_path, sizeof(config_path), device_path,
                               "config");
    if (result != 0) {
        openplc_set_reason(reason_out, "config-path-too-long");
        return result;
    }
    descriptor = open(config_path, O_RDWR | O_CLOEXEC);
    if (descriptor < 0) {
        openplc_set_reason(reason_out, "config-open-failed");
        return -(errno != 0 ? errno : EIO);
    }

    result = openplc_pread_exact(descriptor, command_bytes,
                                 sizeof(command_bytes),
                                 (off_t)OPENPLC_PCI_COMMAND_OFFSET);
    if (result != 0) {
        close(descriptor);
        openplc_set_reason(reason_out, "command-read-failed");
        return -result;
    }
    command = openplc_decode_le16(command_bytes);
    if ((command & OPENPLC_PCI_COMMAND_MEMORY) == 0U) {
        command |= OPENPLC_PCI_COMMAND_MEMORY;
        openplc_encode_le16(command_bytes, command);
        result = openplc_pwrite_exact(descriptor, command_bytes,
                                      sizeof(command_bytes),
                                      (off_t)OPENPLC_PCI_COMMAND_OFFSET);
        if (result != 0) {
            close(descriptor);
            openplc_set_reason(reason_out, "command-write-failed");
            return -result;
        }
    }

    result = openplc_pread_exact(descriptor, command_bytes,
                                 sizeof(command_bytes),
                                 (off_t)OPENPLC_PCI_COMMAND_OFFSET);
    close(descriptor);
    if (result != 0) {
        openplc_set_reason(reason_out, "command-verify-read-failed");
        return -result;
    }
    command = openplc_decode_le16(command_bytes);
    if ((command & OPENPLC_PCI_COMMAND_MEMORY) == 0U) {
        openplc_set_reason(reason_out, "memory-space-not-enabled");
        return -EIO;
    }
    return 0;
}

static int openplc_map_bar2(const char *device_path,
                            volatile void **mapping_out,
                            const char **reason_out)
{
    char path[OPENPLC_PATH_CAP];
    void *mapping;
    int descriptor;
    int map_error;
    int result;

    result = openplc_join_path(path, sizeof(path), device_path,
                               "resource2_wc");
    if (result != 0) {
        openplc_set_reason(reason_out, "mmap-path-too-long");
        return result;
    }
    descriptor = open(path, O_RDWR | O_SYNC | O_CLOEXEC);
    if (descriptor < 0) {
        int error = errno != 0 ? errno : EIO;

        openplc_set_reason(reason_out, "resource2-wc-open-failed");
        return -error;
    }
    mapping = mmap(NULL, (size_t)OPENPLC_BAR2_BYTES,
                   PROT_READ | PROT_WRITE, MAP_SHARED, descriptor, 0);
    map_error = errno;
    close(descriptor);
    if (mapping == MAP_FAILED) {
        openplc_set_reason(reason_out, "resource2-wc-mmap-failed");
        return -(map_error != 0 ? map_error : EIO);
    }
    *mapping_out = (volatile void *)mapping;
    return 0;
}

int industrial_tiered_linux_map(const char *backend,
                                volatile void **mapping_out,
                                const char **reason_out)
{
    unsigned long expected_revision;
    char device_path[OPENPLC_PATH_CAP];
    int result;

    openplc_set_reason(reason_out, "internal");
    if (mapping_out == NULL) {
        return -EINVAL;
    }
    *mapping_out = NULL;
    if (backend == NULL) {
        openplc_set_reason(reason_out, "invalid-backend");
        return -EINVAL;
    }
    if (strcmp(backend, "kvm") == 0) {
        expected_revision = OPENPLC_QEMU_IVSHMEM_REVISION;
    } else if (strcmp(backend, "axvisor") == 0) {
        expected_revision = OPENPLC_AXVISOR_REVISION;
    } else {
        openplc_set_reason(reason_out, "invalid-backend");
        return -EINVAL;
    }

    result = openplc_discover_device(expected_revision, device_path,
                                     reason_out);
    if (result != 0) {
        return result;
    }
    result = openplc_check_bar2_resource(device_path, reason_out);
    if (result != 0) {
        return result;
    }
    result = openplc_enable_device(device_path, reason_out);
    if (result != 0) {
        return result;
    }
    result = openplc_map_bar2(device_path, mapping_out, reason_out);
    if (result != 0) {
        return result;
    }
    openplc_set_reason(reason_out, "ok");
    return 0;
}
