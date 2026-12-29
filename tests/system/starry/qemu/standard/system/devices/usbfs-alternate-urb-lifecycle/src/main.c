#define _GNU_SOURCE
#include "test_framework.h"

#include <limits.h>

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <libusb.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <unistd.h>

#define USB_AUDIO_CLASS 0x01
#define USB_AUDIO_SUBCLASS_STREAMING 0x02
/* QEMU usb-audio is full-speed, so 2048 ISO packets span more than usbfs's
 * one-second cancellation deadline and remain in flight at SETINTERFACE. */
#define LONG_RUNNING_URB_PACKETS 2048
#define BARRIER_URB_PACKETS 8

#define USBFS_URB_TYPE_ISO 0
#define USBFS_URB_ISO_ASAP 0x02

/* Keep the Linux USBDEVFS_CONTROL UAPI layout for the cross libc. */
struct usbfs_control {
    uint8_t request_type, request;
    uint16_t value, index, length;
    uint32_t timeout;
    void *data;
};

struct usbfs_setinterface {
    unsigned int interface;
    unsigned int altsetting;
};

struct usbfs_iso_packet_desc {
    unsigned int length;
    unsigned int actual_length;
    unsigned int status;
};

struct usbfs_urb {
    unsigned char type;
    unsigned char endpoint;
    int status;
    unsigned int flags;
    void *buffer;
    int buffer_length;
    int actual_length;
    int start_frame;
    int number_of_packets;
    int error_count;
    unsigned int signr;
    void *usercontext;
    struct usbfs_iso_packet_desc iso_frame_desc[];
};

#define USBFS_CONTROL _IOWR('U', 0, struct usbfs_control)
#define USBFS_SETINTERFACE _IOR('U', 4, struct usbfs_setinterface)
#define USBFS_SUBMITURB _IOR('U', 10, struct usbfs_urb)
#define USBFS_DISCARDURB _IO('U', 11)
#define USBFS_REAPURB _IOW('U', 12, void *)
#define USBFS_REAPURBNDELAY _IOW('U', 13, void *)
#define USBFS_CLAIMINTERFACE _IOR('U', 15, unsigned int)
#define USBFS_RELEASEINTERFACE _IOR('U', 16, unsigned int)

typedef struct audio_endpoint {
    uint8_t bus_number;
    uint8_t device_address;
    uint8_t configuration;
    uint8_t interface_number;
    uint8_t alternate;
    uint8_t endpoint;
    int packet_size;
} audio_endpoint_t;

typedef struct iso_urb {
    struct usbfs_urb *urb;
    unsigned char *buffer;
} iso_urb_t;

static int failf(const char *format, ...) {
    va_list args;
    va_start(args, format);
    fputs("usbfs alternate URB lifecycle failed: ", stdout);
    vprintf(format, args);
    fputc('\n', stdout);
    va_end(args);
    return 1;
}

static bool is_audio_iso_out(
    libusb_device *device,
    const struct libusb_interface_descriptor *interface,
    uint8_t *endpoint,
    int *packet_size
) {
    if (interface->bInterfaceClass != USB_AUDIO_CLASS ||
        interface->bInterfaceSubClass != USB_AUDIO_SUBCLASS_STREAMING ||
        interface->bAlternateSetting == 0) {
        return false;
    }

    for (int index = 0; index < interface->bNumEndpoints; index++) {
        const struct libusb_endpoint_descriptor *descriptor = &interface->endpoint[index];
        if ((descriptor->bmAttributes & LIBUSB_TRANSFER_TYPE_MASK) !=
                LIBUSB_TRANSFER_TYPE_ISOCHRONOUS ||
            (descriptor->bEndpointAddress & LIBUSB_ENDPOINT_DIR_MASK) != LIBUSB_ENDPOINT_OUT) {
            continue;
        }
        int size = libusb_get_max_iso_packet_size(device, descriptor->bEndpointAddress);
        if (size > 0) {
            *endpoint = descriptor->bEndpointAddress;
            *packet_size = size;
            return true;
        }
    }
    return false;
}

static int find_audio_endpoint(libusb_context *context, audio_endpoint_t *candidate) {
    libusb_device **devices = NULL;
    ssize_t count = libusb_get_device_list(context, &devices);
    if (count < 0) {
        return failf("libusb_get_device_list: %s", libusb_error_name((int)count));
    }

    memset(candidate, 0, sizeof(*candidate));
    for (ssize_t device_index = 0; device_index < count && candidate->packet_size == 0;
         device_index++) {
        libusb_device *device = devices[device_index];
        struct libusb_device_descriptor device_descriptor;
        if (libusb_get_device_descriptor(device, &device_descriptor) != 0) {
            continue;
        }
        for (uint8_t config_index = 0;
             config_index < device_descriptor.bNumConfigurations && candidate->packet_size == 0;
             config_index++) {
            struct libusb_config_descriptor *configuration = NULL;
            if (libusb_get_config_descriptor(device, config_index, &configuration) != 0 ||
                configuration == NULL) {
                continue;
            }
            for (int interface_index = 0;
                 interface_index < configuration->bNumInterfaces && candidate->packet_size == 0;
                 interface_index++) {
                const struct libusb_interface *interface =
                    &configuration->interface[interface_index];
                for (int alternate_index = 0; alternate_index < interface->num_altsetting;
                     alternate_index++) {
                    const struct libusb_interface_descriptor *alternate =
                        &interface->altsetting[alternate_index];
                    uint8_t endpoint = 0;
                    int packet_size = 0;
                    if (!is_audio_iso_out(device, alternate, &endpoint, &packet_size)) {
                        continue;
                    }
                    candidate->bus_number = libusb_get_bus_number(device);
                    candidate->device_address = libusb_get_device_address(device);
                    candidate->configuration = configuration->bConfigurationValue;
                    candidate->interface_number = alternate->bInterfaceNumber;
                    candidate->alternate = alternate->bAlternateSetting;
                    candidate->endpoint = endpoint;
                    candidate->packet_size = packet_size;
                    break;
                }
            }
            libusb_free_config_descriptor(configuration);
        }
    }
    libusb_free_device_list(devices, 1);

    if (candidate->packet_size == 0) {
        return failf("QEMU USB audio ISO OUT endpoint not found");
    }
    return 0;
}

static libusb_device_handle *open_audio_device(libusb_context *context, const audio_endpoint_t *endpoint) {
    libusb_device_handle *handle = NULL;
    libusb_device **devices = NULL;
    ssize_t count = libusb_get_device_list(context, &devices);
    for (ssize_t index = 0; index < count; index++) {
        if (libusb_get_bus_number(devices[index]) == endpoint->bus_number &&
            libusb_get_device_address(devices[index]) == endpoint->device_address &&
            libusb_open(devices[index], &handle) == 0) {
            break;
        }
    }
    if (devices != NULL) {
        libusb_free_device_list(devices, 1);
    }
    return handle;
}

static int get_alternate(int fd, const audio_endpoint_t *endpoint, uint8_t *alternate) {
    struct usbfs_control control = {
        .request_type = LIBUSB_ENDPOINT_IN | LIBUSB_RECIPIENT_INTERFACE,
        .request = LIBUSB_REQUEST_GET_INTERFACE,
        .index = endpoint->interface_number,
        .length = 1,
        .timeout = 1000,
        .data = alternate,
    };
    return ioctl(fd, USBFS_CONTROL, &control);
}

static iso_urb_t allocate_iso_urb(const audio_endpoint_t *endpoint, int packet_count) {
    iso_urb_t allocation = {0};
    size_t urb_size =
        sizeof(struct usbfs_urb) + (size_t)packet_count * sizeof(struct usbfs_iso_packet_desc);
    allocation.urb = calloc(1, urb_size);
    allocation.buffer = calloc((size_t)packet_count, (size_t)endpoint->packet_size);
    if (allocation.urb == NULL || allocation.buffer == NULL) {
        free(allocation.urb);
        free(allocation.buffer);
        return (iso_urb_t){0};
    }

    allocation.urb->type = USBFS_URB_TYPE_ISO;
    allocation.urb->endpoint = endpoint->endpoint;
    allocation.urb->flags = USBFS_URB_ISO_ASAP;
    allocation.urb->buffer = allocation.buffer;
    allocation.urb->buffer_length = packet_count * endpoint->packet_size;
    allocation.urb->number_of_packets = packet_count;
    for (int index = 0; index < packet_count; index++) {
        allocation.urb->iso_frame_desc[index].length = (unsigned int)endpoint->packet_size;
    }
    return allocation;
}

static void free_iso_urb(iso_urb_t *allocation) {
    free(allocation->urb);
    free(allocation->buffer);
    *allocation = (iso_urb_t){0};
}

static int set_alternate(int fd, const audio_endpoint_t *endpoint, uint8_t alternate) {
    struct usbfs_setinterface setting = {
        .interface = endpoint->interface_number,
        .altsetting = alternate,
    };
    if (ioctl(fd, USBFS_SETINTERFACE, &setting) < 0) {
        int error = errno;
        failf(
            "SETINTERFACE if=%u alt=%u: errno=%d (%s)",
            endpoint->interface_number,
            alternate,
            error,
            strerror(error)
        );
        errno = error;
        return 1;
    }
    return 0;
}

static int expect_no_completion(int fd, const char *stage) {
    void *completed = NULL;
    int result = ioctl(fd, USBFS_REAPURBNDELAY, &completed);
    if (result != -1) {
        return failf("%s REAPURBNDELAY returned %d with URB %p", stage, result, completed);
    }
    if (errno != EAGAIN) {
        return failf("%s REAPURBNDELAY: errno=%d (%s)", stage, errno, strerror(errno));
    }
    return 0;
}

static int run_lifecycle_test(const audio_endpoint_t *endpoint) {
    char path[32];
    snprintf(path, sizeof(path), "/dev/bus/usb/%03u/%03u", endpoint->bus_number,
             endpoint->device_address);
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        return failf("open %s: errno=%d (%s)", path, errno, strerror(errno));
    }

    int interface = endpoint->interface_number;
    int result = 1;
    iso_urb_t quiesced = {0};
    iso_urb_t barrier = {0};
    iso_urb_t discarded = {0};
    iso_urb_t terminal_barrier = {0};
    bool claimed = false;
    /* This is the dedicated QEMU audio interface. Claim establishes alt 0,
     * and GET_INTERFACE is only permitted while this file owns the claim. */
    if (ioctl(fd, USBFS_CLAIMINTERFACE, &interface) < 0) {
        failf("CLAIMINTERFACE %d: errno=%d (%s)", interface, errno, strerror(errno));
        goto cleanup;
    }
    claimed = true;
    if (set_alternate(fd, endpoint, endpoint->alternate) != 0) {
        goto cleanup;
    }

    quiesced = allocate_iso_urb(endpoint, LONG_RUNNING_URB_PACKETS);
    if (quiesced.urb == NULL) {
        failf("allocate quiesced URB");
        goto cleanup;
    }
    if (ioctl(fd, USBFS_SUBMITURB, quiesced.urb) < 0) {
        failf("SUBMITURB quiesced: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }

    if (set_alternate(fd, endpoint, 0) != 0) {
        goto cleanup;
    }
    if (expect_no_completion(fd, "after endpoint quiesce") != 0) {
        goto cleanup;
    }

    if (set_alternate(fd, endpoint, endpoint->alternate) != 0) {
        goto cleanup;
    }
    /* Completion of this request proves that xHCI has accepted work on the
     * replacement endpoint. It is an ordering barrier, not a grace period. */
    barrier = allocate_iso_urb(endpoint, BARRIER_URB_PACKETS);
    if (barrier.urb == NULL) {
        failf("allocate barrier URB");
        goto cleanup;
    }
    if (ioctl(fd, USBFS_SUBMITURB, barrier.urb) < 0) {
        failf("SUBMITURB barrier: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }

    void *completed = NULL;
    if (ioctl(fd, USBFS_REAPURB, &completed) < 0) {
        failf("REAPURB barrier: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }
    if (completed != barrier.urb) {
        failf("expected barrier URB %p, got stale completion %p", (void *)barrier.urb, completed);
        goto cleanup;
    }
    if (expect_no_completion(fd, "after barrier completion") != 0) {
        goto cleanup;
    }

    discarded = allocate_iso_urb(endpoint, LONG_RUNNING_URB_PACKETS);
    if (discarded.urb == NULL) {
        failf("allocate discarded URB");
        goto cleanup;
    }
    if (ioctl(fd, USBFS_SUBMITURB, discarded.urb) != 0) {
        failf("SUBMITURB discarded: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }
    if (ioctl(fd, USBFS_DISCARDURB, discarded.urb) != 0) {
        failf("DISCARDURB: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }

    completed = NULL;
    if (ioctl(fd, USBFS_REAPURB, &completed) != 0) {
        failf("REAPURB discarded: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }
    if (completed != discarded.urb) {
        failf("expected discarded URB %p, got completion %p", (void *)discarded.urb, completed);
        goto cleanup;
    }
    if (discarded.urb->status != -ENOENT) {
        failf("discarded URB status=%d, expected %d", discarded.urb->status, -ENOENT);
        goto cleanup;
    }

    /* The lifecycle worker preserves endpoint queue order. Completion of this
     * request proves that the discarded request reached its HCD terminal state;
     * the following nonblocking reap then checks that terminal reclaim did not
     * publish the discarded URB a second time. */
    terminal_barrier = allocate_iso_urb(endpoint, BARRIER_URB_PACKETS);
    if (terminal_barrier.urb == NULL) {
        failf("allocate post-discard barrier URB");
        goto cleanup;
    }
    if (ioctl(fd, USBFS_SUBMITURB, terminal_barrier.urb) != 0) {
        failf("SUBMITURB post-discard barrier: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }
    completed = NULL;
    if (ioctl(fd, USBFS_REAPURB, &completed) != 0) {
        failf("REAPURB post-discard barrier: errno=%d (%s)", errno, strerror(errno));
        goto cleanup;
    }
    if (completed != terminal_barrier.urb) {
        failf(
            "expected post-discard barrier URB %p, got duplicate completion %p",
            (void *)terminal_barrier.urb,
            completed
        );
        goto cleanup;
    }
    if (expect_no_completion(fd, "after discarded request terminal reclaim") != 0) {
        goto cleanup;
    }

    result = 0;

cleanup:
    if (claimed) {
        CHECK_CLEANUP(set_alternate(fd, endpoint, 0) == 0,
                      "restore the USB audio interface alternate setting");
        uint8_t restored = UINT8_MAX;
        errno = 0;
        CHECK_CLEANUP(get_alternate(fd, endpoint, &restored) == 1 && restored == 0,
                      "read back the USB audio interface alternate setting before release");
        CHECK_CLEANUP(ioctl(fd, USBFS_RELEASEINTERFACE, &interface) == 0,
                      "release the claimed USB audio interface");
    }
    CHECK_CLEANUP(close(fd) == 0, "close the USB audio device");
    free_iso_urb(&terminal_barrier);
    free_iso_urb(&discarded);
    free_iso_urb(&barrier);
    free_iso_urb(&quiesced);
    return result;
}

static int check_usb_mount_alias(const char *filesystem, const char *subtree) {
    char alias[PATH_MAX];
    if (test_workspace_path(alias, sizeof(alias), "usb-mount-XXXXXX") != 0 ||
        mkdtemp(alias) == NULL) {
        return failf("create temporary mountpoint: %s", strerror(errno));
    }
    if (mount(filesystem, alias, filesystem, 0, NULL) != 0) {
        failf("mount %s alias: %s", filesystem, strerror(errno));
        CHECK_CLEANUP(rmdir(alias) == 0, "remove unused USB alias mountpoint");
        return 1;
    }

    char path[sizeof(alias) + sizeof("/bus/usb/devices")];
    snprintf(path, sizeof(path), "%s/%s", alias, subtree);
    DIR *directory = opendir(path);
    bool found = false;
    if (directory != NULL) {
        struct dirent *entry;
        while ((entry = readdir(directory)) != NULL) {
            if (entry->d_name[0] != '.') {
                found = true;
                break;
            }
        }
        CHECK_CLEANUP(closedir(directory) == 0, "close USB alias directory");
    }
    CHECK_CLEANUP(umount(alias) == 0, "unmount owned USB alias");
    CHECK_CLEANUP(rmdir(alias) == 0, "remove USB alias mountpoint");
    if (!found) {
        return failf("%s alias has no entries in %s", filesystem, subtree);
    }
    return 0;
}

int main(void) {
#if defined(__loongarch__) || defined(__loongarch64)
    puts("usbfs alternate URB lifecycle test skipped without QEMU xHCI");
    return 0;
#endif

    TEST_START("usbfs-alternate-urb-lifecycle");
    if (check_usb_mount_alias("devtmpfs", "bus/usb") != 0 || __cleanup_failure ||
        check_usb_mount_alias("sysfs", "bus/usb/devices") != 0 || __cleanup_failure) {
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    }

    libusb_context *context = NULL;
    int result = libusb_init(&context);
    if (result != 0) {
        return failf("libusb_init: %s", libusb_error_name(result));
    }

    audio_endpoint_t endpoint;
    result = find_audio_endpoint(context, &endpoint);
    libusb_device_handle *handle = NULL;
    int original_configuration = 0;
    bool changed_configuration = false;
    if (result == 0) {
        handle = open_audio_device(context, &endpoint);
        if (handle == NULL) {
            result = failf("failed to open QEMU USB audio device");
        } else {
            int rc = libusb_get_configuration(handle, &original_configuration);
            if (rc != 0) {
                result = failf("read audio device configuration: %s", libusb_error_name(rc));
            } else if (original_configuration != endpoint.configuration) {
                /* Replacing an active configuration would also reset the other
                 * interfaces, which this scenario does not own. */
                if (original_configuration != 0) {
                    result = failf("unexpected active audio configuration %d", original_configuration);
                } else {
                    rc = libusb_set_configuration(handle, endpoint.configuration);
                    changed_configuration = rc == 0;
                    if (!changed_configuration)
                        result = failf("set audio configuration %u: %s", endpoint.configuration, libusb_error_name(rc));
                }
            }
        }
    }
    if (result == 0) {
        printf(
            "usbfs lifecycle device: bus=%u device=%u if=%u alt=%u ep=%02x packet=%d\n",
            endpoint.bus_number,
            endpoint.device_address,
            endpoint.interface_number,
            endpoint.alternate,
            endpoint.endpoint,
            endpoint.packet_size
        );
        result = run_lifecycle_test(&endpoint);
    }
    if (changed_configuration) {
        /* libusb uses -1 to restore the unconfigured state. */
        errno = 0;
        int rc = libusb_set_configuration(handle, -1);
        int saved = errno;
        if (rc != 0)
            failf("restore unconfigured USB audio device: %s", libusb_error_name(rc));
        errno = saved;
        CHECK_CLEANUP(rc == 0, "restore unconfigured USB audio device");
        int restored = -1;
        errno = 0;
        CHECK_CLEANUP(libusb_get_configuration(handle, &restored) == 0 &&
                      restored == original_configuration,
                      "read back original USB audio configuration");
    }
    if (handle != NULL)
        libusb_close(handle);
    libusb_exit(context);
    if (__cleanup_failure)
        return STARRY_TEST_STATUS_CLEANUP_FAILED;
    if (!result)
        puts("usbfs alternate URB lifecycle passed: no stale quiesce completion, discard reaped once");
    return result;
}
