// SPDX-License-Identifier: MIT
#pragma once

#include <stddef.h>
#include <sys/socket.h>

// Some musl CMSG_NXTHDR macros compare a size_t with a ptrdiff_t. Validate
// lengths before alignment and keep all remaining-space arithmetic unsigned.
static inline struct cmsghdr *next_control(const struct msghdr *msg, const struct cmsghdr *c)
{
    unsigned char *base = msg->msg_control;
    size_t offset = (const unsigned char *)c - base;
    if (offset > msg->msg_controllen || c->cmsg_len < CMSG_LEN(0))
        return NULL;
    size_t left = msg->msg_controllen - offset;
    if (c->cmsg_len > left)
        return NULL;
    size_t stride = CMSG_SPACE(c->cmsg_len - CMSG_LEN(0));
    if (stride < c->cmsg_len || stride > left || left - stride < sizeof(*c))
        return NULL;
    return (struct cmsghdr *)(base + offset + stride);
}
