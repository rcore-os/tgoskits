#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

int main(void)
{
    char directory[] = "/dev/starry-devtmpfs-XXXXXX";
    if (mkdtemp(directory) == NULL) {
        perror("mkdtemp /dev");
        return 1;
    }

    int parent = open(directory, O_DIRECTORY | O_RDONLY);
    if (parent < 0) {
        perror("open test directory");
        rmdir(directory);
        return 1;
    }

    int status = 1;
    if (symlinkat("../zero", parent, "provisional") < 0 ||
        renameat(parent, "provisional", parent, "device") < 0) {
        perror("publish relative device link");
        goto cleanup;
    }

    int device = openat(parent, "device", O_RDONLY);
    if (device < 0) {
        perror("open device through link");
        goto cleanup;
    }
    struct stat link_info;
    struct stat native_info;
    unsigned char byte = 1;
    if (fstat(device, &link_info) == 0 && stat("/dev/zero", &native_info) == 0 &&
        S_ISCHR(link_info.st_mode) && link_info.st_rdev == native_info.st_rdev &&
        link_info.st_ino == native_info.st_ino && read(device, &byte, 1) == 1 && byte == 0) {
        puts("DEVTMPFS_NAMESPACE_PASS");
        status = 0;
    } else {
        fputs("relative link did not open the original device inode\n", stderr);
    }
    close(device);

cleanup:
    unlinkat(parent, "device", 0);
    unlinkat(parent, "provisional", 0);
    close(parent);
    rmdir(directory);
    return status;
}
