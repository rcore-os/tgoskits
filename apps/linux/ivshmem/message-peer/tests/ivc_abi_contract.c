/*
 * Public Linux C ABI contract for the message-peer static library.
 *
 * Compile with the repository-owned common header, for example:
 * cc -std=c11 -Wall -Wextra -Werror \
 *   -Iapps/common/ivc/include tests/ivc_abi_contract.c \
 *   target/<target>/release/liblinux_ivc.a -o ivc-abi-contract
 */
#include <errno.h>
#include <stdint.h>
#include <stdio.h>

#include <ivc.h>
#include <ivc_lane_internal.h>

_Static_assert(IVC_MAX_RECORD_BYTES == 48U, "record limit changed");
_Static_assert(IVC_MAX_TIMEOUT_MS == 60000, "timeout limit changed");
_Static_assert(IVSHMEM_PCI_CLASS_REVISION_V3 == 0xff000003U,
               "PCI 32-bit CLASSREV word changed");

typedef int (*open_fn)(struct ivc **);
typedef int (*open_peer_fn)(uint16_t, struct ivc **);
typedef int (*list_peers_fn)(uint16_t *, size_t);
typedef int (*send_fn)(struct ivc *, const void *, size_t, int32_t);
typedef int (*recv_fn)(struct ivc *, void *, size_t, int32_t);
typedef void (*shared_write_fn)(void *, size_t, void *);
typedef void (*shared_read_fn)(const void *, size_t, void *);
typedef int (*write_shared_fn)(struct ivc *, uint32_t, uint32_t, int32_t,
                               shared_write_fn, void *);
typedef int (*read_shared_fn)(struct ivc *, int32_t, shared_read_fn, void *);
typedef int (*close_fn)(struct ivc *);

static const open_fn exported_open = ivc_open;
static const open_peer_fn exported_open_peer = ivc_open_peer;
static const list_peers_fn exported_list_peers = ivc_list_peers;
static const send_fn exported_send = ivc_send;
static const recv_fn exported_recv = ivc_recv;
static const write_shared_fn exported_write_shared = ivc_write_shared;
static const read_shared_fn exported_read_shared = ivc_read_shared;
static const close_fn exported_close = ivc_close;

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
    struct ivc *handle = NULL;
    unsigned char byte = 0;
    int failed = 0;

    (void)exported_open;
    (void)exported_open_peer;
    (void)exported_list_peers;
    (void)exported_send;
    (void)exported_recv;
    (void)exported_write_shared;
    (void)exported_read_shared;
    (void)exported_close;

    failed |= expect(ivc_open(NULL), -EINVAL, "ivc_open(NULL)");
    failed |= expect(ivc_open_peer(0, NULL), -EINVAL,
                     "ivc_open_peer(..., NULL)");
    failed |= expect(ivc_list_peers(NULL, 1), -EINVAL,
                     "ivc_list_peers(NULL, 1)");
    failed |= expect(ivc_send(NULL, NULL, 0, 0), -EINVAL,
                     "ivc_send(NULL, NULL, 0, 0)");
    failed |= expect(ivc_recv(NULL, NULL, 0, 0), -EINVAL,
                     "ivc_recv(NULL, NULL, 0, 0)");
    failed |= expect(ivc_recv(NULL, &byte, 0, 0), -EINVAL,
                     "ivc_recv(..., cap=0)");
    failed |= expect(ivc_write_shared(NULL, 0, 1, 0, NULL, NULL), -EINVAL,
                     "ivc_write_shared(NULL)");
    failed |= expect(ivc_read_shared(NULL, 0, NULL, NULL), -EINVAL,
                     "ivc_read_shared(NULL)");
    failed |= expect(ivc_send(NULL, &byte, 1, -1), -EINVAL,
                     "ivc_send(..., timeout=-1)");
    failed |= expect(ivc_recv(NULL, &byte, 1, IVC_MAX_TIMEOUT_MS + 1),
                     -EINVAL, "ivc_recv(..., timeout>max)");
    failed |= expect(ivc_close(NULL), -EINVAL, "ivc_close(NULL)");

    handle = (struct ivc *)(uintptr_t)1;
    {
        int result = ivc_open(&handle);
        if (result == 0) {
            failed |= expect(handle != NULL, 1, "ivc_open success handle");
            failed |= expect(ivc_close(handle), 0, "ivc_close(open handle)");
        } else {
            failed |= expect(result < 0, 1, "ivc_open failure errno");
            failed |= expect(handle == NULL, 1, "ivc_open failure clears out");
        }
    }

    if (failed)
        return 1;

    puts("ivc C ABI contract pass");
    return 0;
}
