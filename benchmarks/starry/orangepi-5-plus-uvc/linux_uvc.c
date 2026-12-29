#include "linux_uvc.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

enum { BUFFER_COUNT = 4 };

struct linux_uvc {
    int fd;
    unsigned count;
    int stop;
    pthread_t worker;
    linux_uvc_frame frame;
    void *user;
    struct {
        void *data;
        size_t length;
    } buffers[BUFFER_COUNT];
};

static int request(int fd, unsigned long op, void *arg, const char *name)
{
    int rc;
    do {
        rc = ioctl(fd, op, arg);
    } while (rc < 0 && errno == EINTR);
    if (rc < 0)
        perror(name);
    return rc;
}

#define VIDEO(op, arg) request(cam->fd, VIDIOC_##op, arg, "uvcvideo: " #op)

static void *capture(void *arg)
{
    struct linux_uvc *cam = arg;
    struct pollfd fds[] = {{cam->fd, POLLIN, 0}, {cam->stop, POLLIN, 0}};
    for (;;) {
        int ready = poll(fds, 2, 3000);
        if (ready < 0 && errno == EINTR)
            continue;
        if (ready <= 0) {
            if (!ready)
                errno = ETIMEDOUT;
            perror("uvcvideo: poll");
            return cam;
        }
        if (fds[1].revents & POLLIN)
            return NULL;
        struct v4l2_buffer buf = {.type = V4L2_BUF_TYPE_VIDEO_CAPTURE,
                                  .memory = V4L2_MEMORY_MMAP};
        if (VIDEO(DQBUF, &buf) < 0)
            return cam;
        if (buf.index >= BUFFER_COUNT || !cam->buffers[buf.index].data ||
            buf.bytesused > cam->buffers[buf.index].length ||
            !buf.bytesused || (buf.flags & V4L2_BUF_FLAG_ERROR)) {
            fprintf(stderr, "uvcvideo: invalid MJPEG buffer index=%u bytes=%u flags=%x\n",
                    buf.index, buf.bytesused, buf.flags);
            return cam;
        }
        cam->frame(cam->user, cam->buffers[buf.index].data, buf.bytesused, buf.sequence);
        if (VIDEO(QBUF, &buf) < 0)
            return cam;
    }
}

void linux_uvc_close(struct linux_uvc *cam)
{
    if (cam->fd >= 0)
        close(cam->fd);
    for (unsigned i = 0; i < BUFFER_COUNT; ++i)
        if (cam->buffers[i].length)
            munmap(cam->buffers[i].data, cam->buffers[i].length);
    if (cam->stop >= 0)
        close(cam->stop);
    free(cam);
}

struct linux_uvc *linux_uvc_open(unsigned width, unsigned height, unsigned fps)
{
    struct linux_uvc *cam = calloc(1, sizeof(*cam));
    if (!cam)
        return NULL;
    cam->stop = -1;
    cam->fd = open("/dev/video0", O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (cam->fd < 0) {
        perror("uvcvideo: open /dev/video0");
        goto fail;
    }
    struct v4l2_capability cap = {0};
    if (VIDEO(QUERYCAP, &cap) < 0)
        goto fail;
    if (strcmp((const char *)cap.driver, "uvcvideo") != 0) {
        fprintf(stderr, "uvcvideo: /dev/video0 is not a USB video camera\n");
        goto fail;
    }
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    struct v4l2_format fmt = {.type = type};
    fmt.fmt.pix.width = width;
    fmt.fmt.pix.height = height;
    fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_MJPEG;
    fmt.fmt.pix.field = V4L2_FIELD_ANY;
    struct v4l2_streamparm parm = {.type = type};
    parm.parm.capture.timeperframe = (struct v4l2_fract){1, fps};
    if (VIDEO(S_FMT, &fmt) < 0 || VIDEO(S_PARM, &parm) < 0)
        goto fail;
    struct v4l2_fract period = parm.parm.capture.timeperframe;
    if (fmt.fmt.pix.pixelformat != V4L2_PIX_FMT_MJPEG || fmt.fmt.pix.width != width ||
        fmt.fmt.pix.height != height || !period.numerator ||
        (uint64_t)period.numerator * fps != period.denominator) {
        fprintf(stderr, "uvcvideo: mode mismatch, negotiated %.4s %ux%u period=%u/%u\n",
                (char *)&fmt.fmt.pix.pixelformat, fmt.fmt.pix.width, fmt.fmt.pix.height,
                period.numerator, period.denominator);
        goto fail;
    }
    printf("uvcvideo: bus=%s MJPEG %ux%u fps=%u\n", cap.bus_info, width, height, fps);
    struct v4l2_requestbuffers req = {.count = BUFFER_COUNT, .type = type,
                                       .memory = V4L2_MEMORY_MMAP};
    if (VIDEO(REQBUFS, &req) < 0 || !req.count || req.count > BUFFER_COUNT)
        goto fail;
    for (unsigned i = 0; i < req.count; ++i) {
        struct v4l2_buffer buf = {.index = i, .type = type, .memory = req.memory};
        if (VIDEO(QUERYBUF, &buf) < 0)
            goto fail;
        void *data = mmap(NULL, buf.length, PROT_READ | PROT_WRITE, MAP_SHARED,
                          cam->fd, buf.m.offset);
        if (data == MAP_FAILED) {
            perror("uvcvideo: mmap");
            goto fail;
        }
        cam->buffers[i].data = data;
        cam->buffers[i].length = buf.length;
    }
    cam->count = req.count;
    return cam;
fail:
    linux_uvc_close(cam);
    return NULL;
}

int linux_uvc_start(struct linux_uvc *cam, linux_uvc_frame frame, void *user)
{
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    for (unsigned i = 0; i < cam->count; ++i) {
        struct v4l2_buffer buf = {.index = i, .type = type, .memory = V4L2_MEMORY_MMAP};
        if (VIDEO(QBUF, &buf) < 0)
            return -1;
    }
    cam->frame = frame;
    cam->user = user;
    cam->stop = eventfd(0, EFD_CLOEXEC);
    if (cam->stop < 0 || VIDEO(STREAMON, &type) < 0)
        return -1;
    int rc = pthread_create(&cam->worker, NULL, capture, cam);
    if (rc) {
        fprintf(stderr, "uvcvideo: pthread_create: %s\n", strerror(rc));
        VIDEO(STREAMOFF, &type);
        return -1;
    }
    return 0;
}

int linux_uvc_stop(struct linux_uvc *cam)
{
    void *error = NULL;
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    // Never release the callback context or mappings while the worker owns them.
    if (eventfd_write(cam->stop, 1) || pthread_join(cam->worker, &error))
        abort();
    close(cam->stop);
    cam->stop = -1;
    int rc = VIDEO(STREAMOFF, &type);
    return error || rc < 0 ? -1 : 0;
}
