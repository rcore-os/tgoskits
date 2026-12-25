/*
 * Public Linux C ABI contract for the message-peer static library.
 *
 * Compile with the repository-owned common header, for example:
 * cc -std=c11 -Wall -Wextra -Werror \
 *   -Iapps/common/ivshmem/include tests/ivshmem_abi_contract.c \
 *   target/<target>/release/liblinux_ivshmem.a -o ivshmem-abi-contract
 */
#include <errno.h>
#include <stdint.h>
#include <stdio.h>

#include <ivshmem.h>
#include <ivshmem_lane_internal.h>

_Static_assert(IVSHMEM_MAX_RECORD_BYTES == 48U, "record limit changed");
_Static_assert(IVSHMEM_MAX_TIMEOUT_MS == 60000, "timeout limit changed");
_Static_assert(IVSHMEM_PCI_CLASS_REVISION_V3 == 0xff000003U,
               "PCI 32-bit CLASSREV word changed");

typedef int (*open_fn)(struct ivshmem **);
typedef int (*open_peer_fn)(uint16_t, struct ivshmem **);
typedef int (*list_peers_fn)(uint16_t *, size_t);
typedef int (*send_fn)(struct ivshmem *, const void *, size_t, int32_t);
typedef int (*recv_fn)(struct ivshmem *, void *, size_t, int32_t);
typedef void (*shared_write_fn)(void *, size_t, void *);
typedef void (*shared_read_fn)(const void *, size_t, void *);
typedef int (*write_shared_fn)(struct ivshmem *, uint32_t, uint32_t, int32_t,
                               shared_write_fn, void *);
typedef int (*read_shared_fn)(struct ivshmem *, int32_t, shared_read_fn, void *);
typedef int (*set_notify_fn)(struct ivshmem *, int);
typedef int (*close_fn)(struct ivshmem *);

static const open_fn exported_open = ivshmem_open;
static const open_peer_fn exported_open_peer = ivshmem_open_peer;
static const list_peers_fn exported_list_peers = ivshmem_list_peers;
static const send_fn exported_send = ivshmem_send;
static const recv_fn exported_recv = ivshmem_recv;
static const write_shared_fn exported_write_shared = ivshmem_write_shared;
static const read_shared_fn exported_read_shared = ivshmem_read_shared;
static const set_notify_fn exported_set_notify = ivshmem_set_notify;
static const close_fn exported_close = ivshmem_close;

static int expect(int actual, int expected, const char *operation)
{
    if (actual == expected)
        return 0;

    fprintf(stderr, "%s returned %d, expected %d\n", operation, actual,
            expected);
    return 1;
}

int main(void)
{
    struct ivshmem *handle = NULL;
    unsigned char byte = 0;
    int failed = 0;

    (void)exported_open;
    (void)exported_open_peer;
    (void)exported_list_peers;
    (void)exported_send;
    (void)exported_recv;
    (void)exported_write_shared;
    (void)exported_read_shared;
    (void)exported_set_notify;
    (void)exported_close;

    failed |= expect(ivshmem_open(NULL), -EINVAL, "ivshmem_open(NULL)");
    failed |= expect(ivshmem_open_peer(0, NULL), -EINVAL,
                     "ivshmem_open_peer(..., NULL)");
    failed |= expect(ivshmem_list_peers(NULL, 1), -EINVAL,
                     "ivshmem_list_peers(NULL, 1)");
    failed |= expect(ivshmem_send(NULL, NULL, 0, 0), -EINVAL,
                     "ivshmem_send(NULL, NULL, 0, 0)");
    failed |= expect(ivshmem_recv(NULL, NULL, 0, 0), -EINVAL,
                     "ivshmem_recv(NULL, NULL, 0, 0)");
    failed |= expect(ivshmem_recv(NULL, &byte, 0, 0), -EINVAL,
                     "ivshmem_recv(..., cap=0)");
    failed |= expect(ivshmem_write_shared(NULL, 0, 1, 0, NULL, NULL), -EINVAL,
                     "ivshmem_write_shared(NULL)");
    failed |= expect(ivshmem_read_shared(NULL, 0, NULL, NULL), -EINVAL,
                     "ivshmem_read_shared(NULL)");
    failed |= expect(ivshmem_send(NULL, &byte, 1, -1), -EINVAL,
                     "ivshmem_send(..., timeout=-1)");
    failed |= expect(ivshmem_recv(NULL, &byte, 1, IVSHMEM_MAX_TIMEOUT_MS + 1),
                     -EINVAL, "ivshmem_recv(..., timeout>max)");
    failed |= expect(ivshmem_set_notify(NULL, 0), -EINVAL,
                     "ivshmem_set_notify(NULL)");
    failed |= expect(ivshmem_close(NULL), -EINVAL, "ivshmem_close(NULL)");

    handle = (struct ivshmem *)(uintptr_t)1;
    {
        int result = ivshmem_open(&handle);
        if (result == 0) {
            failed |= expect(handle != NULL, 1, "ivshmem_open success handle");
            failed |= expect(ivshmem_close(handle), 0, "ivshmem_close(open handle)");
        } else {
            failed |= expect(result < 0, 1, "ivshmem_open failure errno");
            failed |= expect(handle == NULL, 1, "ivshmem_open failure clears out");
        }
    }

    if (failed)
        return 1;

    puts("ivshmem C ABI contract pass");
    return 0;
}
