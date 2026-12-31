// PID 1 supervises the desktop and reaps orphaned clients.
#include <fcntl.h>
#include <linux/loop.h>
#include <signal.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <stdio.h>
#include <sys/reboot.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
    setbuf(stdout, NULL);
    puts("GUI supervisor");
    pid_t child = fork();
    if (child == 0) {
        execl("/bin/sh", "sh", "/desktop.sh", NULL);
        perror("desktop.sh");
        _exit(1);
    }
    if (child < 0)
        perror("fork");
    const unsigned limit = DESKTOP_SECONDS;
    for (unsigned i = 0; child > 0 && (!limit || i < limit); i++) {
        sleep(1);
        pid_t exited;
        while ((exited = waitpid(-1, NULL, WNOHANG)) > 0) {
            if (exited == child)
                child = -1;
        }
    }
    if (child > 0) {
        // Ask the desktop supervisor to close its X server before syncing.
        kill(child, SIGTERM);
        sleep(2);
        while (waitpid(-1, NULL, WNOHANG) > 0) {}
    }
    sync();
    if (!access("/mount-home", X_OK)) {
        if (umount("/home") == 0) {
            int loop = open("/dev/loop0", O_RDWR);
            if (loop >= 0) {
                if (ioctl(loop, LOOP_CLR_FD, 0))
                    perror("Home: release loop");
                close(loop);
            }
            sync();
        } else {
            perror("Home: unmount");
        }
        if (umount("/run/starry-disk/ubuntu"))
            perror("Home: unmount eMMC");
        else
            puts("Home: eMMC unmounted");
    }
    puts("GUI end");
    reboot(RB_AUTOBOOT);
    perror("reboot");
    for (;;)
        pause();
}
