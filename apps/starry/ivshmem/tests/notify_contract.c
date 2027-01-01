/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Host contract for the StarryOS IVSHMEM client's unsupported notification
 * switch.
 *
 * The Linux message-peer Rust host test compiles this file together with
 * starry_ivshmem.c, remapping exported symbols and pointing the automatic
 * device paths at /dev/null so ivshmem_open returns a real connection handle.
 */
#include <errno.h>
#include <stdio.h>

#include <ivshmem.h>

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
    struct ivshmem *connection = NULL;
    int failed = 0;
    int result = ivshmem_open(&connection);

    if (result != 0 || connection == NULL) {
        fprintf(stderr, "ivshmem_open returned %d, handle=%p\n", result,
                (void *)connection);
        return 1;
    }

    failed |= expect(ivshmem_set_notify(connection, 0), -EOPNOTSUPP,
                     "Starry ivshmem_set_notify(connection, 0)");
    failed |= expect(ivshmem_set_notify(connection, 1), -EOPNOTSUPP,
                     "Starry ivshmem_set_notify(connection, 1)");
    failed |= expect(ivshmem_close(connection), 0,
                     "Starry ivshmem_close(connection)");

    if (failed)
        return 1;

    puts("ivshmem Starry notify contract pass");
    return 0;
}
