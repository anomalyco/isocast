#ifndef BLOOD_RECV_BYTES_H
#define BLOOD_RECV_BYTES_H

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

// Darwin installs SCM_RIGHTS even for read() or recvmsg() without a
// control buffer. Byte-only protocols must collect and close every fd.
// XNU's UIPC_MAX_CMSG_FD is 512. Never parse control data on MSG_PEEK.
static inline ssize_t blood_recv_bytes(int fd, void *dst, size_t cap, int flags) {
    union { struct cmsghdr align; unsigned char bytes[CMSG_SPACE(512 * sizeof(int))]; } control;
    struct iovec v = {dst, cap};
    struct msghdr msg = {.msg_iov = &v, .msg_iovlen = 1,
                         .msg_control = control.bytes, .msg_controllen = sizeof control.bytes};
    ssize_t n = recvmsg(fd, &msg, flags);
    if (n < 0 || (flags & MSG_PEEK)) return n;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_len < CMSG_LEN(0)) { errno = EPROTO; return -1; }
        if (c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS) continue;
        size_t size = c->cmsg_len - CMSG_LEN(0);
        size_t left = (size_t)(control.bytes + msg.msg_controllen - CMSG_DATA(c));
        if (size > left) size = left;
        for (size_t i = 0; i + sizeof(int) <= size; i += sizeof(int)) {
            int received;
            memcpy(&received, CMSG_DATA(c) + i, sizeof received);
            if (received >= 0) {
                // A lingering socket or tty must not block close on the reactor.
                (void)fcntl(received, F_SETFL, O_NONBLOCK);
                close(received);
            }
        }
    }
    if (msg.msg_flags & (MSG_CTRUNC | MSG_TRUNC)) { errno = EMSGSIZE; return -1; }
    return n;
}

#endif
