#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>
#include <sound/asound.h>

#define PLAYBACK "/dev/snd/pcmC0D0p"
#define CAPTURE "/dev/snd/pcmC0D0c"
#define REQUIRE(test) do { \
    if (!(test)) { \
        fprintf(stderr, "ALSA PCM line %d: %s (errno=%d)\n", __LINE__, #test, errno); \
        exit(1); \
    } \
} while (0)

static long command(int fd, unsigned long request, void *arg)
{
    return syscall(SYS_ioctl, fd, request, arg);
}

static int open_pcm(const char *path, int flags)
{
    return (int)syscall(SYS_openat, AT_FDCWD, path, flags | O_CLOEXEC, 0);
}

static struct snd_interval *interval(struct snd_pcm_hw_params *params, int index)
{
    return &params->intervals[index - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
}

static struct snd_pcm_hw_params constraints(void)
{
    struct snd_pcm_hw_params params = { .rmask = UINT_MAX };
    params.masks[SNDRV_PCM_HW_PARAM_ACCESS].bits[0] = 1U << SNDRV_PCM_ACCESS_RW_INTERLEAVED;
    params.masks[SNDRV_PCM_HW_PARAM_FORMAT].bits[0] = 1U << SNDRV_PCM_FORMAT_S16_LE;
    params.masks[SNDRV_PCM_HW_PARAM_SUBFORMAT].bits[0] = 1U << SNDRV_PCM_SUBFORMAT_STD;
    for (unsigned int i = 0; i < sizeof(params.intervals) / sizeof(params.intervals[0]); ++i)
        params.intervals[i].max = UINT_MAX;
    return params;
}

static void status_is(int fd, int state, unsigned long frames)
{
    struct snd_pcm_status status = {0};
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_STATUS, &status) == 0);
    REQUIRE(status.state == state && status.appl_ptr == frames);
}

static unsigned int prepare(int fd)
{
    struct snd_pcm_hw_params params = constraints();
    struct snd_pcm_hw_params invalid = params;
    *interval(&invalid, SNDRV_PCM_HW_PARAM_RATE) = (struct snd_interval) {
        .min = 22050, .max = 22050, .integer = 1,
    };
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_HW_REFINE, &invalid) == -1 && errno == EINVAL);
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_HW_REFINE, &params) == 0);
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &params) == 0);
    const unsigned int period = interval(&params, SNDRV_PCM_HW_PARAM_PERIOD_SIZE)->min;
    const unsigned int buffer = interval(&params, SNDRV_PCM_HW_PARAM_BUFFER_SIZE)->min;
    REQUIRE(period > 0 && period < buffer && buffer <= 16384);
    REQUIRE(interval(&params, SNDRV_PCM_HW_PARAM_FRAME_BITS)->min == 32);
    REQUIRE(interval(&params, SNDRV_PCM_HW_PARAM_RATE)->min == 48000);
    struct snd_pcm_sw_params sw = {
        .period_step = 1, .avail_min = period, .start_threshold = buffer + 1,
        .stop_threshold = ULONG_MAX,
    };
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_SW_PARAMS, &sw) == 0);
    REQUIRE(command(fd, SNDRV_PCM_IOCTL_PREPARE, NULL) == 0);
    status_is(fd, SNDRV_PCM_STATE_PREPARED, 0);
    return period;
}

static void ready(int fd, short event)
{
    struct pollfd wait = { .fd = fd, .events = event };
    struct timespec timeout = { .tv_sec = 3 };
    REQUIRE(syscall(SYS_ppoll, &wait, 1, &timeout, NULL, 0) == 1);
    REQUIRE(wait.revents == event);
}

static void interrupt(int signal)
{
    (void)signal;
}

int main(void)
{
    int control = open_pcm("/dev/snd/controlC0", O_RDWR);
    REQUIRE(control >= 0);
    int device = -1;
    REQUIRE(command(control, SNDRV_CTL_IOCTL_PCM_NEXT_DEVICE, &device) == 0 && device == 0);
    struct snd_pcm_info info = { .stream = SNDRV_PCM_STREAM_PLAYBACK };
    REQUIRE(command(control, SNDRV_CTL_IOCTL_PCM_INFO, &info) == 0 && info.subdevices_avail == 1);
    REQUIRE(syscall(SYS_close, control) == 0);

    int playback = open_pcm(PLAYBACK, O_WRONLY | O_NONBLOCK);
    int capture = open_pcm(CAPTURE, O_RDONLY | O_NONBLOCK);
    REQUIRE(playback >= 0 && capture >= 0);
    unsigned int frames = prepare(capture);
    REQUIRE(prepare(playback) == frames);
    size_t bytes = 2 * sizeof(int16_t) * frames;
    int16_t *samples = malloc(bytes);
    REQUIRE(samples != NULL);
    struct iovec vector = { .iov_base = samples, .iov_len = bytes };
    REQUIRE(syscall(SYS_readv, capture, &vector, 1) == -1 && errno == EINVAL);
    REQUIRE(syscall(SYS_writev, playback, &vector, 1) == -1 && errno == EINVAL);
    REQUIRE(syscall(SYS_preadv2, capture, &vector, 1, -1L, 0UL, 0U) == -1 && errno == EINVAL);
    REQUIRE(syscall(SYS_pwritev2, playback, &vector, 1, -1L, 0UL, 0U) == -1 && errno == EINVAL);
    REQUIRE(syscall(SYS_read, capture, samples, bytes) == -1 && errno == EAGAIN);

    int alias = (int)syscall(SYS_dup, capture);
    REQUIRE(alias >= 0);
    REQUIRE(syscall(SYS_fcntl, alias, F_SETFL, 0) == 0);
    REQUIRE((syscall(SYS_fcntl, capture, F_GETFL) & O_NONBLOCK) == 0);
    struct sigaction action = { .sa_handler = interrupt };
    REQUIRE(sigemptyset(&action.sa_mask) == 0);
    REQUIRE(sigaction(SIGALRM, &action, NULL) == 0);
    alarm(1);
    REQUIRE(syscall(SYS_read, capture, samples, bytes) == -1 && errno == EINTR);
    alarm(0);
    int nonblocking = 1;
    REQUIRE(command(alias, FIONBIO, &nonblocking) == 0);
    REQUIRE((syscall(SYS_fcntl, capture, F_GETFL) & O_NONBLOCK) != 0);
    REQUIRE(syscall(SYS_close, alias) == 0);
    REQUIRE(open_pcm(CAPTURE, O_RDONLY | O_NONBLOCK) == -1 && errno == EBUSY);

    memset(samples, 0x5a, bytes);
    ready(playback, POLLOUT);
    REQUIRE(syscall(SYS_write, playback, samples, bytes) == (long)bytes);
    struct snd_xferi output = { .buf = samples, .frames = frames };
    REQUIRE(command(playback, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &output) == 0 && output.result == frames);
    REQUIRE(command(playback, SNDRV_PCM_IOCTL_START, NULL) == 0);
    REQUIRE(command(capture, SNDRV_PCM_IOCTL_START, NULL) == 0);

    ready(capture, POLLIN);
    struct snd_xferi input = { .buf = samples, .frames = frames };
    REQUIRE(command(capture, SNDRV_PCM_IOCTL_READI_FRAMES, &input) == 0 && input.result == frames);
    // The QEMU null backend supplies silence. Pre-filled bytes must be replaced.
    for (size_t i = 0; i < bytes / sizeof(*samples); ++i)
        REQUIRE(samples[i] == 0);
    status_is(capture, SNDRV_PCM_STATE_RUNNING, frames);
    REQUIRE(command(capture, SNDRV_PCM_IOCTL_DROP, NULL) == 0);
    REQUIRE(syscall(SYS_read, capture, samples, bytes) == -1 && errno == EBADFD);
    REQUIRE(syscall(SYS_close, capture) == 0);
    capture = open_pcm(CAPTURE, O_RDONLY | O_NONBLOCK);
    REQUIRE(capture >= 0);
    status_is(capture, SNDRV_PCM_STATE_OPEN, 0);
    REQUIRE(syscall(SYS_close, capture) == 0);

    REQUIRE(command(playback, SNDRV_PCM_IOCTL_DRAIN, NULL) == -1 && errno == EAGAIN);
    REQUIRE(syscall(SYS_fcntl, playback, F_SETFL, 0) == 0);
    REQUIRE(command(playback, SNDRV_PCM_IOCTL_DRAIN, NULL) == 0);
    struct snd_pcm_status drained = {0};
    REQUIRE(command(playback, SNDRV_PCM_IOCTL_STATUS, &drained) == 0);
    REQUIRE(drained.state == SNDRV_PCM_STATE_SETUP && drained.hw_ptr == 2UL * frames);
    REQUIRE(syscall(SYS_close, playback) == 0);
    free(samples);
    puts("STARRY_ALSA_PCM_PASSED");
    return 0;
}
