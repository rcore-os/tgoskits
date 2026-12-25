#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/mount.h>
#include <sys/types.h>
#include <errno.h>

#define TEST_FILE "/probe/testfile"
#define MOUNT_POINT "/probe"

int main(void)
{
    // Create mount point
    if (mkdir(MOUNT_POINT, 0755) != 0 && errno != EEXIST) {
        perror("mkdir " MOUNT_POINT);
        return 1;
    }

    // Mount ramfs
    if (mount("none", MOUNT_POINT, "ramfs", 0, NULL) != 0) {
        perror("mount ramfs");
        return 1;
    }

    // Test 1: Empty file should have st_blocks == 0
    int fd = open(TEST_FILE, O_CREAT | O_RDWR, 0644);
    if (fd < 0) {
        perror("open empty file");
        umount(MOUNT_POINT);
        return 1;
    }
    
    struct stat st;
    if (fstat(fd, &st) != 0) {
        perror("fstat empty file");
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (st.st_blocks != 0) {
        fprintf(stderr, "ERROR: empty file st_blocks = %ld, expected 0\n", st.st_blocks);
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    close(fd);

    // Test 2: 4096-byte file should have st_blocks >= 8
    fd = open(TEST_FILE, O_WRONLY | O_TRUNC);
    if (fd < 0) {
        perror("open for write");
        umount(MOUNT_POINT);
        return 1;
    }
    
    char buf[4096];
    memset(buf, 0x42, sizeof(buf)); // Fill with known pattern
    
    if (write(fd, buf, sizeof(buf)) != sizeof(buf)) {
        perror("write 4096 bytes");
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    close(fd);
    
    // Reopen and read back to verify content
    fd = open(TEST_FILE, O_RDONLY);
    if (fd < 0) {
        perror("open for read");
        umount(MOUNT_POINT);
        return 1;
    }
    
    char read_buf[4096];
    if (read(fd, read_buf, sizeof(read_buf)) != sizeof(read_buf)) {
        perror("read 4096 bytes");
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (memcmp(buf, read_buf, sizeof(buf)) != 0) {
        fprintf(stderr, "ERROR: content mismatch after write/read\n");
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    close(fd);
    
    // Check stat
    if (stat(TEST_FILE, &st) != 0) {
        perror("stat file");
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (st.st_size != 4096) {
        fprintf(stderr, "ERROR: st_size = %ld, expected 4096\n", st.st_size);
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (st.st_blocks < 8) {
        fprintf(stderr, "ERROR: st_blocks = %ld, expected >= 8 (4096 bytes / 512)\n", st.st_blocks);
        umount(MOUNT_POINT);
        return 1;
    }

    // Test 3: Truncate back to 0 and verify st_blocks == 0
    fd = open(TEST_FILE, O_WRONLY | O_TRUNC);
    if (fd < 0) {
        perror("open for truncate");
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (ftruncate(fd, 0) != 0) {
        perror("ftruncate to 0");
        close(fd);
        umount(MOUNT_POINT);
        return 1;
    }
    
    close(fd);
    
    if (stat(TEST_FILE, &st) != 0) {
        perror("stat after truncate");
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (st.st_blocks != 0) {
        fprintf(stderr, "ERROR: st_blocks after truncate = %ld, expected 0\n", st.st_blocks);
        umount(MOUNT_POINT);
        return 1;
    }

    // Cleanup
    if (unlink(TEST_FILE) != 0 && errno != ENOENT) {
        perror("unlink test file");
        umount(MOUNT_POINT);
        return 1;
    }
    
    if (umount(MOUNT_POINT) != 0) {
        perror("umount");
        return 1;
    }

    printf("ALL TESTS PASSED\n");
    return 0;
}
