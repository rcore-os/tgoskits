#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef __NR_pidfd_open
#error "__NR_pidfd_open required"
#endif
#ifndef __NR_pidfd_send_signal
#error "__NR_pidfd_send_signal required"
#endif

#ifndef PIDFD_THREAD
#define PIDFD_THREAD O_EXCL
#endif
#ifndef PIDFD_SIGNAL_THREAD
#define PIDFD_SIGNAL_THREAD (1U << 0)
#define PIDFD_SIGNAL_THREAD_GROUP (1U << 1)
#define PIDFD_SIGNAL_PROCESS_GROUP (1U << 2)
#endif

#ifndef SI_USER
#define SI_USER 0
#endif
#ifndef SI_TKILL
#define SI_TKILL -6
#endif

static volatile int g_usr1_count;
static volatile pid_t g_usr1_tid;
static volatile siginfo_t g_last_si;
static sigset_t g_usr1_mask;

static void block_usr1(void)
{
    sigemptyset(&g_usr1_mask);
    sigaddset(&g_usr1_mask, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &g_usr1_mask, NULL);
}

static void unblock_usr1(void)
{
    pthread_sigmask(SIG_UNBLOCK, &g_usr1_mask, NULL);
}

static int x_pidfd_open(pid_t pid, unsigned int flags)
{
    return (int)syscall(__NR_pidfd_open, pid, flags);
}

static int x_pidfd_send_signal(int pidfd, int sig, void *info, unsigned int flags)
{
    return (int)syscall(__NR_pidfd_send_signal, pidfd, sig, info, flags);
}

static int epoll_pidfd(int pidfd, unsigned int interests,
                       unsigned int *ready_events)
{
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0) {
        return -1;
    }

    struct epoll_event event = {
        .events = interests,
        .data.fd = pidfd,
    };
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, pidfd, &event) != 0) {
        close(epfd);
        return -1;
    }

    int ready = epoll_wait(epfd, &event, 1, 0);
    if (ready == 1) {
        *ready_events = event.events;
    }
    close(epfd);
    return ready;
}

struct pidfd_hup_wait {
    int pidfd;
    int ready_pipe[2];
    int result;
    unsigned int ready_events;
};

static void *wait_for_pidfd_hup(void *arg)
{
    struct pidfd_hup_wait *wait = arg;
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0) {
        wait->result = -1;
        return NULL;
    }

    struct epoll_event event = {
        .events = EPOLLHUP,
        .data.fd = wait->pidfd,
    };
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, wait->pidfd, &event) != 0) {
        close(epfd);
        wait->result = -1;
        return NULL;
    }

    if (write(wait->ready_pipe[1], "x", 1) != 1) {
        close(epfd);
        wait->result = -1;
        return NULL;
    }

    wait->result = epoll_wait(epfd, &event, 1, 2000);
    if (wait->result == 1) {
        wait->ready_events = event.events;
    }
    close(epfd);
    return NULL;
}

static int wait_for_zombie_without_reaping(pid_t child, int expected_status)
{
    siginfo_t info;

    for (int i = 0; i < 3000; i++) {
        memset(&info, 0, sizeof(info));
        if (syscall(SYS_waitid, P_PID, child, &info,
                    WEXITED | WNOWAIT | WNOHANG, NULL) != 0) {
            return -1;
        }
        if (info.si_pid == child) {
            if (info.si_code != CLD_EXITED || info.si_status != expected_status) {
                errno = EPROTO;
                return -1;
            }
            return 0;
        }
        usleep(1000);
    }

    errno = ETIMEDOUT;
    return -1;
}

/* Child blocks on sync[0] until parent writes one byte to sync[1]. */
static int open_pidfd_before_child_exit(pid_t child, int sync[2], int *out_pfd)
{
    char ch = 0;

    *out_pfd = x_pidfd_open(child, 0);
    if (*out_pfd < 0) {
        return -1;
    }
    if (write(sync[1], &ch, 1) != 1) {
        close(*out_pfd);
        return -1;
    }
    return 0;
}

static void usr1_handler(int signo)
{
    (void)signo;
    g_usr1_count++;
}

static void usr1_sigaction_handler(int signo, siginfo_t *si, void *ctx)
{
    (void)signo;
    (void)ctx;
    if (si) {
        g_last_si = *si;
    }
    g_usr1_tid = (pid_t)syscall(SYS_gettid);
    g_usr1_count++;
}

static void test_send_signal_bad_pidfd(void)
{
    printf("--- pidfd_send_signal 无效 pidfd ---\n");

    CHECK_ERR(x_pidfd_send_signal(-1, SIGUSR1, NULL, 0), EBADF, "pidfd=-1 -> EBADF");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        close(pfd);
        CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), EBADF,
                  "已 close pidfd -> EBADF");
    }

    int pipe_fds[2];
    CHECK_RET(pipe(pipe_fds), 0, "pipe 创建成功");
    errno = 0;
    if (x_pidfd_send_signal(pipe_fds[0], SIGUSR1, NULL, 0) == -1 &&
        (errno == EINVAL || errno == EBADF)) {
        CHECK(1, "普通 fd 作 pidfd -> EINVAL/EBADF");
    } else {
        CHECK(0, "普通 fd 作 pidfd -> EINVAL/EBADF");
    }
    close(pipe_fds[0]);
    close(pipe_fds[1]);
}

static void test_send_signal_reaped_target(void)
{
    printf("--- pidfd_send_signal reap 后目标进程 ---\n");

    int sync[2];
    if (pipe(sync) != 0) {
        return;
    }

    pid_t child = fork();
    CHECK(child >= 0, "fork 成功");
    if (child < 0) {
        close(sync[0]);
        close(sync[1]);
        return;
    }

    if (child == 0) {
        char ch;
        close(sync[1]);
        if (read(sync[0], &ch, 1) != 1) {
            _exit(1);
        }
        close(sync[0]);
        _exit(0);
    }

    close(sync[0]);
    int pfd = -1;
    CHECK(open_pidfd_before_child_exit(child, sync, &pfd) == 0, "reap 前 pidfd_open 成功");
    if (pfd < 0) {
        close(sync[1]);
        waitpid(child, NULL, 0);
        return;
    }

    int status = 0;
    CHECK_RET(waitpid(child, &status, 0), child, "waitpid reap 子进程");

    CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), ESRCH,
              "reap 后 SIGUSR1 -> ESRCH");
    CHECK_ERR(x_pidfd_send_signal(pfd, 0, NULL, 0), ESRCH, "reap 后 signo=0 -> ESRCH");
    CHECK_ERR(x_pidfd_send_signal(pfd, 256 + SIGUSR1, NULL, 0), ESRCH,
              "reap 后无效 signo -> ESRCH");
    CHECK_ERR(x_pidfd_send_signal(pfd, 256 + SIGUSR1, NULL, PIDFD_SIGNAL_THREAD), ESRCH,
              "reap 后 THREAD flag 无效 signo -> ESRCH");
    close(pfd);
    close(sync[1]);
}

static void test_send_signal_invalid_signo(void)
{
    printf("--- pidfd_send_signal 非法 signo ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        CHECK_ERR(x_pidfd_send_signal(pfd, -1, NULL, 0), EINVAL, "signo=-1 -> EINVAL");
        CHECK_ERR(x_pidfd_send_signal(pfd, 999, NULL, 0), EINVAL, "signo=999 -> EINVAL");
        CHECK_ERR(x_pidfd_send_signal(pfd, 256 + SIGUSR1, NULL, 0), EINVAL,
                  "signo=256+SIGUSR1 -> EINVAL");
        CHECK_ERR(x_pidfd_send_signal(pfd, -256 + SIGUSR1, NULL, 0), EINVAL,
                  "signo=-256+SIGUSR1 -> EINVAL");
        close(pfd);
    }
}

static void test_send_signal_bad_info_pointer(void)
{
    printf("--- pidfd_send_signal info 非法指针 ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, (void *)1, 0), EFAULT,
                  "info=(void*)1 -> EFAULT");
        CHECK_ERR(x_pidfd_send_signal(pfd, 256 + SIGUSR1, (void *)1, 0), EFAULT,
                  "signo=256+SIGUSR1 + bad info -> EFAULT");
        CHECK_ERR(x_pidfd_send_signal(pfd, -256 + SIGUSR1, (void *)1, 0), EFAULT,
                  "signo=-256+SIGUSR1 + bad info -> EFAULT");
        close(pfd);
    }
}

static void test_send_signal_sig_mismatch(void)
{
    printf("--- pidfd_send_signal sig 与 info 不一致 ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd < 0) {
        return;
    }

    siginfo_t info;
    memset(&info, 0, sizeof(info));
    info.si_signo = SIGUSR2;

    CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, &info, 0), EINVAL,
              "sig != info.si_signo -> EINVAL");
    close(pfd);
}

static void test_send_signal_flag_multi(void)
{
    printf("--- pidfd_send_signal 多个 scope flags ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        unsigned int flags = PIDFD_SIGNAL_THREAD | PIDFD_SIGNAL_THREAD_GROUP;
        CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, NULL, flags), EINVAL,
                  "两个 scope flags -> EINVAL");
        close(pfd);
    }
}

static void test_send_signal_flag_unknown(void)
{
    printf("--- pidfd_send_signal 未知 flags ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0x10000u), EINVAL,
                  "未知 flags -> EINVAL");
        close(pfd);
    }
}

struct tgid_thread_scope_sync {
    int ready_pipe[2];
    int done_pipe[2];
    int pfd;
    pid_t leader_tid;
    volatile int nonleader_siginfo_err;
};

static void wait_for_usr1_count(int target, int timeout_ms)
{
    for (int i = 0; i < timeout_ms && g_usr1_count < target; i++) {
        usleep(1000);
    }
}

static int wait_for_thread_exited(pid_t pid, pid_t tid, int timeout_ms)
{
    char path[96];
    snprintf(path, sizeof(path), "/proc/%d/task/%d/status", (int)pid, (int)tid);
    for (int i = 0; i < timeout_ms; i++) {
        FILE *fp = fopen(path, "r");
        if (!fp) {
            if (errno == ENOENT) {
                return 0;
            }
        } else {
            char line[128];
            int exited = 0;
            while (fgets(line, sizeof(line), fp) != NULL) {
                if (strncmp(line, "State:\tZ", 8) == 0 ||
                    strncmp(line, "State:\tX", 8) == 0) {
                    exited = 1;
                    break;
                }
            }
            fclose(fp);
            if (exited) {
                return 0;
            }
        }
        usleep(1000);
    }
    return -1;
}

static void *tgid_thread_scope_worker(void *arg)
{
    struct tgid_thread_scope_sync *sync = arg;

    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);

    siginfo_t info;
    memset(&info, 0, sizeof(info));
    info.si_signo = SIGUSR1;
    info.si_code = SI_USER;
    errno = 0;
    int rc = x_pidfd_send_signal(sync->pfd, SIGUSR1, &info, 0);
    sync->nonleader_siginfo_err = (rc == -1) ? errno : 0;

    if (write(sync->ready_pipe[1], "r", 1) != 1) {
        return NULL;
    }
    char ch = 0;
    if (read(sync->done_pipe[0], &ch, 1) != 1) {
        return NULL;
    }
    /* Pass through syscall exit after the signal is queued so any erroneous
     * cross-thread delivery would run here deterministically. */
    sched_yield();
    if (write(sync->ready_pipe[1], "a", 1) != 1) {
        return NULL;
    }
    (void)read(sync->done_pipe[0], &ch, 1);
    return NULL;
}

static void test_send_signal_tgid_with_thread_flag(void)
{
    printf("--- tgid pidfd + PIDFD_SIGNAL_THREAD ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd < 0) {
        return;
    }

    CHECK_ERR(x_pidfd_send_signal(pfd, 256 + SIGUSR1, NULL, PIDFD_SIGNAL_THREAD), EINVAL,
              "tgid pidfd + THREAD flag + 256+SIGUSR1 -> EINVAL");

    siginfo_t pg_info;
    memset(&pg_info, 0, sizeof(pg_info));
    pg_info.si_signo = SIGUSR1;
    pg_info.si_code = SI_USER;
    CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, &pg_info, PIDFD_SIGNAL_PROCESS_GROUP), EPERM,
              "PROCESS_GROUP + self SI_USER info -> EPERM");

    struct tgid_thread_scope_sync sync = {
        .pfd = pfd,
        .leader_tid = (pid_t)syscall(SYS_gettid),
        .nonleader_siginfo_err = -1,
    };
    if (pipe(sync.ready_pipe) != 0 || pipe(sync.done_pipe) != 0) {
        close(pfd);
        return;
    }

    /* Install SA_SIGINFO handler and unblock only on worker while leader blocks SIGUSR1. */
    g_usr1_count = 0;
    g_usr1_tid = 0;
    memset((void *)&g_last_si, 0, sizeof(g_last_si));
    struct sigaction sa = {0};
    sa.sa_sigaction = usr1_sigaction_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0, "sigaction 安装");
    block_usr1();

    pthread_t worker;
    CHECK(pthread_create(&worker, NULL, tgid_thread_scope_worker, &sync) == 0,
          "pthread_create 创建未屏蔽 SIGUSR1 的 worker");
    char ch = 0;
    CHECK(read(sync.ready_pipe[0], &ch, 1) == 1, "等待 worker 就绪");
    CHECK(sync.nonleader_siginfo_err == EPERM,
          "非 leader 线程对 tgid pidfd 传 SI_USER info -> EPERM");

    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, PIDFD_SIGNAL_THREAD), 0,
              "tgid pidfd + THREAD flag 返回 0");
    CHECK(write(sync.done_pipe[1], "p", 1) == 1 &&
              read(sync.ready_pipe[0], &ch, 1) == 1 && ch == 'a',
          "worker 完成信号返回路径握手");
    CHECK(g_usr1_count == 0, "leader 屏蔽期间 worker 未截胡 THREAD 信号");

    unblock_usr1();
    wait_for_usr1_count(1, 2000);
    CHECK(g_usr1_count == 1, "leader 解除屏蔽后收到 THREAD 信号");
    CHECK(g_usr1_tid == sync.leader_tid, "tgid pidfd + THREAD flag 投递到 leader 线程");
    CHECK(g_last_si.si_code == SI_TKILL, "tgid pidfd + THREAD flag 默认 si_code == SI_TKILL");

    if (write(sync.done_pipe[1], "d", 1) != 1) {
        /* ignore */
    }
    pthread_join(worker, NULL);
    block_usr1();
    signal(SIGUSR1, SIG_IGN);
    close(sync.ready_pipe[0]);
    close(sync.ready_pipe[1]);
    close(sync.done_pipe[0]);
    close(sync.done_pipe[1]);
    close(pfd);
}

static void test_send_signal_process_group(void)
{
    printf("--- pidfd_send_signal PROCESS_GROUP ---\n");

    int pg_pipe[2];
    if (pipe(pg_pipe) != 0) {
        return;
    }
    pid_t pg_child = fork();
    CHECK(pg_child >= 0, "fork PGID 探活子进程成功");
    if (pg_child == 0) {
        close(pg_pipe[0]);
        if (setpgid(0, 0) != 0 || write(pg_pipe[1], "p", 1) != 1) {
            _exit(1);
        }
        close(pg_pipe[1]);
        pause();
        _exit(0);
    }
    close(pg_pipe[1]);
    char ch = 0;
    if (read(pg_pipe[0], &ch, 1) == 1) {
        int pfd = x_pidfd_open(pg_child, 0);
        CHECK(pfd >= 0, "pidfd_open(PGID leader) 成功");
        if (pfd >= 0) {
            CHECK_RET(x_pidfd_send_signal(pfd, 0, NULL, PIDFD_SIGNAL_PROCESS_GROUP), 0,
                      "PROCESS_GROUP signo=0 探活成功");
            close(pfd);
        }
    }
    close(pg_pipe[0]);
    kill(pg_child, SIGKILL);
    waitpid(pg_child, NULL, 0);
}

static void test_send_signal_valid_info(void)
{
    printf("--- pidfd_send_signal 有效 info ---\n");

    unblock_usr1();
    g_usr1_count = 0;
    struct sigaction sa = {0};
    sa.sa_sigaction = usr1_sigaction_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0, "sigaction 安装");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd < 0) {
        return;
    }

    siginfo_t info;
    memset(&info, 0, sizeof(info));
    info.si_signo = SIGUSR1;

    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, &info, 0), 0, "send_signal 带 info 成功");
    wait_for_usr1_count(1, 2000);
    CHECK(g_usr1_count >= 1, "handler 被调用");
    close(pfd);
    block_usr1();
}

static void test_send_signal_default_self(void)
{
    printf("--- pidfd_send_signal 默认 SIGUSR1 ---\n");

    unblock_usr1();
    g_usr1_count = 0;
    signal(SIGUSR1, usr1_handler);

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd < 0) {
        return;
    }

    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), 0, "pidfd_send_signal 成功");
    wait_for_usr1_count(1, 2000);
    CHECK(g_usr1_count == 1, "SIGUSR1 handler 被调用一次");
    close(pfd);
    block_usr1();
}

static void test_send_signal_null_info_fills_pid(void)
{
    printf("--- pidfd_send_signal info=NULL si_pid ---\n");

    unblock_usr1();
    g_usr1_count = 0;
    struct sigaction sa = {0};
    sa.sa_sigaction = usr1_sigaction_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &sa, NULL), 0, "sigaction 安装");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd < 0) {
        return;
    }

    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), 0, "send_signal 成功");
    wait_for_usr1_count(1, 2000);
    CHECK(g_usr1_count >= 1, "handler 被调用");
    CHECK((int)g_last_si.si_pid == (int)getpid(), "si_pid == getpid()");
    CHECK(g_last_si.si_code == SI_USER, "si_code == SI_USER");
    close(pfd);
    block_usr1();
}

static void test_send_signal_zombie_identity(void)
{
    printf("--- pidfd_send_signal zombie identity 生命周期 ---\n");

    int pfd = x_pidfd_open(getpid(), 0);
    CHECK(pfd >= 0, "pidfd_open 成功");
    if (pfd >= 0) {
        CHECK_RET(x_pidfd_send_signal(pfd, 0, NULL, 0), 0, "存活进程 signo=0 探活");
        close(pfd);
    }

    pid_t child = fork();
    CHECK(child >= 0, "fork 成功");
    if (child < 0) {
        return;
    }
    if (child == 0) {
        _exit(23);
    }

    int zombie_wait = wait_for_zombie_without_reaping(child, 23);
    CHECK_RET(zombie_wait, 0, "waitid(WNOWAIT) 确认 zombie 且不 reap");
    if (zombie_wait != 0) {
        waitpid(child, NULL, 0);
        return;
    }

    pfd = x_pidfd_open(child, 0);
    CHECK(pfd >= 0, "未 reap zombie 的 pidfd_open 成功");
    if (pfd < 0) {
        waitpid(child, NULL, 0);
        return;
    }

    struct pollfd pollfd = {
        .fd = pfd,
        .events = POLLIN | POLLRDNORM | POLLHUP,
    };
    CHECK_RET(poll(&pollfd, 1, 0), 1, "未 reap zombie 的 pidfd 已就绪");
    CHECK((pollfd.revents & (POLLIN | POLLRDNORM)) ==
              (POLLIN | POLLRDNORM),
          "未 reap zombie 返回 POLLIN|POLLRDNORM");
    CHECK((pollfd.revents & POLLHUP) == 0, "未 reap zombie 不返回 POLLHUP");
    unsigned int epoll_events = 0;
    CHECK_RET(epoll_pidfd(pfd, EPOLLRDNORM, &epoll_events), 1,
              "EPOLLRDNORM 单独监听未 reap zombie");
    CHECK((epoll_events & EPOLLRDNORM) != 0,
          "未 reap zombie 的 epoll 结果包含 EPOLLRDNORM");

    CHECK_RET(x_pidfd_send_signal(pfd, 0, NULL, 0), 0,
              "未 reap zombie 的 signo=0 探活成功");
    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), 0,
              "未 reap zombie 接受非零信号并保持退出状态");
    CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, PIDFD_SIGNAL_THREAD), 0,
              "未 reap zombie 的 tgid pidfd + THREAD flag 返回 0");
    CHECK_RET(wait_for_zombie_without_reaping(child, 23), 0,
              "非零信号不改变 zombie 的原退出状态");

    struct pidfd_hup_wait hup_wait = {
        .pidfd = pfd,
        .result = -1,
        .ready_events = 0,
    };
    int hup_pipe = pipe(hup_wait.ready_pipe);
    CHECK_RET(hup_pipe, 0, "创建 pidfd reap 通知同步管道");
    pthread_t hup_thread;
    int hup_thread_started = -1;
    if (hup_pipe == 0) {
        hup_thread_started =
            pthread_create(&hup_thread, NULL, wait_for_pidfd_hup, &hup_wait);
        CHECK_RET(hup_thread_started, 0, "启动 EPOLLHUP 等待线程");
        if (hup_thread_started == 0) {
            char ready;
            CHECK_RET(read(hup_wait.ready_pipe[0], &ready, 1), 1,
                      "EPOLLHUP waiter 已完成注册");
        }
    }

    int status = 0;
    CHECK_RET(waitpid(child, &status, 0), child, "waitpid 唯一 reap zombie");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 23, "reap 返回原退出状态");
    if (hup_thread_started == 0) {
        CHECK_RET(pthread_join(hup_thread, NULL), 0, "等待 EPOLLHUP waiter 完成");
        CHECK_RET(hup_wait.result, 1, "reap 唤醒已有 pidfd 的 EPOLLHUP waiter");
        CHECK((hup_wait.ready_events & EPOLLHUP) != 0,
              "reap 唤醒结果包含 EPOLLHUP");
    }
    if (hup_pipe == 0) {
        close(hup_wait.ready_pipe[0]);
        close(hup_wait.ready_pipe[1]);
    }
    pollfd.revents = 0;
    CHECK_RET(poll(&pollfd, 1, 0), 1, "reap 后已有 pidfd 仍为终止态");
    CHECK((pollfd.revents & (POLLIN | POLLRDNORM | POLLHUP)) ==
              (POLLIN | POLLRDNORM | POLLHUP),
          "reap 后已有 pidfd 返回 POLLIN|POLLRDNORM|POLLHUP");
    epoll_events = 0;
    CHECK_RET(epoll_pidfd(pfd, EPOLLRDNORM, &epoll_events), 1,
              "EPOLLRDNORM 单独监听 reap 后 pidfd");
    CHECK((epoll_events & (EPOLLRDNORM | EPOLLHUP)) ==
              (EPOLLRDNORM | EPOLLHUP),
          "reap 后 pidfd 的 epoll 结果包含 EPOLLRDNORM|EPOLLHUP");
    CHECK_ERR(x_pidfd_send_signal(pfd, 0, NULL, 0), ESRCH,
              "已有 pidfd 在 reap 后 signo=0 -> ESRCH");
    CHECK_ERR(x_pidfd_send_signal(pfd, SIGUSR1, NULL, 0), ESRCH,
              "已有 pidfd 在 reap 后 SIGUSR1 -> ESRCH");
    close(pfd);

    errno = 0;
    pfd = x_pidfd_open(child, 0);
    CHECK(pfd == -1 && errno == ESRCH, "reap 后 pidfd_open -> ESRCH");
}

struct thread_tid_sync {
    int notify_pipe[2];
    pid_t tid;
    volatile int thread_got_usr1;
};

static struct thread_tid_sync *g_thread_sync;

static void thread_usr1_handler(int signo)
{
    (void)signo;
    if (g_thread_sync) {
        g_thread_sync->thread_got_usr1 = 1;
    }
}

static void *thread_wait_usr1(void *arg)
{
    struct thread_tid_sync *sync = arg;

    g_thread_sync = sync;
    unblock_usr1();
    signal(SIGUSR1, thread_usr1_handler);
    sync->tid = (pid_t)syscall(SYS_gettid);
    if (write(sync->notify_pipe[1], "x", 1) != 1) {
        return (void *)1;
    }

    for (int i = 0; i < 3000 && !sync->thread_got_usr1; i++) {
        usleep(10000);
    }
    g_thread_sync = NULL;
    return NULL;
}

static void test_send_signal_flag_thread_with_thread_pidfd(void)
{
    printf("--- PIDFD_THREAD pidfd + PIDFD_SIGNAL_THREAD ---\n");

    struct thread_tid_sync sync = { .tid = -1, .thread_got_usr1 = 0 };
    pthread_t thread;

    if (pipe(sync.notify_pipe) != 0) {
        return;
    }

    g_usr1_count = 0;
    signal(SIGUSR1, SIG_IGN);
    unblock_usr1();

    CHECK(pthread_create(&thread, NULL, thread_wait_usr1, &sync) == 0,
          "pthread_create 成功");

    char ch;
    CHECK(read(sync.notify_pipe[0], &ch, 1) == 1, "等待子线程 tid");

    int pfd = x_pidfd_open(sync.tid, PIDFD_THREAD);
    CHECK(pfd >= 0, "pidfd_open(tid, PIDFD_THREAD) 成功");
    if (pfd >= 0) {
        CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, PIDFD_SIGNAL_THREAD),
                  0, "向线程发 SIGUSR1");
        for (int i = 0; i < 3000 && !sync.thread_got_usr1; i++) {
            usleep(10000);
        }
        CHECK(sync.thread_got_usr1 == 1, "子线程收到 SIGUSR1");
        CHECK(g_usr1_count == 0, "主线程 SIG_IGN 未收到 SIGUSR1");
        pthread_join(thread, NULL);
        close(pfd);
    }

    block_usr1();
    close(sync.notify_pipe[0]);
    close(sync.notify_pipe[1]);
}

/*
 * THREAD_GROUP on a thread-level pidfd selects ThreadGroup scope: signal goes
 * to the whole thread group. Main thread SIG_IGN; worker thread should receive.
 */
static void test_send_signal_thread_pidfd_thread_group_flag(void)
{
    printf("--- thread pidfd + PIDFD_SIGNAL_THREAD_GROUP ---\n");

    struct thread_tid_sync sync = { .tid = -1, .thread_got_usr1 = 0 };
    pthread_t thread;

    if (pipe(sync.notify_pipe) != 0) {
        return;
    }

    g_usr1_count = 0;
    signal(SIGUSR1, SIG_IGN);
    unblock_usr1();

    CHECK(pthread_create(&thread, NULL, thread_wait_usr1, &sync) == 0,
          "pthread_create 成功");

    char ch;
    CHECK(read(sync.notify_pipe[0], &ch, 1) == 1, "等待子线程 tid");

    int pfd = x_pidfd_open(sync.tid, PIDFD_THREAD);
    CHECK(pfd >= 0, "pidfd_open(tid, PIDFD_THREAD) 成功");
    if (pfd >= 0) {
        CHECK_RET(x_pidfd_send_signal(pfd, SIGUSR1, NULL, PIDFD_SIGNAL_THREAD_GROUP),
                  0, "THREAD_GROUP 向线程组发 SIGUSR1");
        for (int i = 0; i < 3000 && !sync.thread_got_usr1; i++) {
            usleep(10000);
        }
        CHECK(sync.thread_got_usr1 == 1, "子线程收到 SIGUSR1");
        CHECK(g_usr1_count == 0, "主线程 SIG_IGN 未收到 SIGUSR1");
        pthread_join(thread, NULL);
        close(pfd);
    }

    block_usr1();
    close(sync.notify_pipe[0]);
    close(sync.notify_pipe[1]);
}

static int check_child_errno(const char *what, int ret, int expected_errno)
{
    int saved = errno;
    if (ret == -1 && saved == expected_errno) {
        return 0;
    }
    printf("FAIL: %s returned %d errno=%d, expected -1 errno=%d\n",
           what, ret, saved, expected_errno);
    return 1;
}

static int check_child_zero(const char *what, int ret)
{
    int saved = errno;
    if (ret == 0) {
        return 0;
    }
    printf("FAIL: %s returned %d errno=%d, expected 0\n", what, ret, saved);
    return 1;
}

static void test_send_signal_cross_uid_session(void)
{
    printf("--- pidfd_send_signal 跨 UID 同/跨 session SIGCONT ---\n");

    if (getuid() != 0) {
        return;
    }

    pid_t parent_pid = getpid();
    pid_t parent_tid = (pid_t)syscall(SYS_gettid);

    int pg_pipe[2];
    if (pipe(pg_pipe) != 0) {
        return;
    }
    pid_t pg_target = fork();
    CHECK(pg_target >= 0, "fork 跨 UID PGID 目标成功");
    if (pg_target < 0) {
        close(pg_pipe[0]);
        close(pg_pipe[1]);
        return;
    }
    if (pg_target == 0) {
        close(pg_pipe[0]);
        if (setpgid(0, 0) != 0 || write(pg_pipe[1], "g", 1) != 1) {
            _exit(1);
        }
        close(pg_pipe[1]);
        pause();
        _exit(0);
    }
    close(pg_pipe[1]);
    char pg_ch = 0;
    if (read(pg_pipe[0], &pg_ch, 1) != 1) {
        close(pg_pipe[0]);
        kill(pg_target, SIGKILL);
        waitpid(pg_target, NULL, 0);
        return;
    }
    close(pg_pipe[0]);

    pid_t child = fork();
    CHECK(child >= 0, "fork 跨 UID 子进程成功");
    if (child < 0) {
        kill(pg_target, SIGKILL);
        waitpid(pg_target, NULL, 0);
        return;
    }

    if (child == 0) {
        int failed = 0;
        if (setgid(1000) != 0 || setuid(1000) != 0) {
            printf("FAIL: setgid/setuid 降权失败 errno=%d\n", errno);
            _exit(1);
        }

        int pfd_tg = x_pidfd_open(parent_pid, 0);
        int pfd_th = x_pidfd_open(parent_tid, PIDFD_THREAD);
        int pfd_pg = x_pidfd_open(pg_target, 0);
        if (pfd_tg < 0 || pfd_th < 0 || pfd_pg < 0) {
            printf("FAIL: pidfd_open parent 失败 pfd_tg=%d pfd_th=%d pfd_pg=%d errno=%d\n",
                   pfd_tg, pfd_th, pfd_pg, errno);
            if (pfd_tg >= 0) {
                close(pfd_tg);
            }
            if (pfd_th >= 0) {
                close(pfd_th);
            }
            if (pfd_pg >= 0) {
                close(pfd_pg);
            }
            _exit(1);
        }

        errno = 0;
        failed |= check_child_errno("pidfd(ThreadGroup, signo=0)",
                                    x_pidfd_send_signal(pfd_tg, 0, NULL, 0),
                                    EPERM);
        errno = 0;
        failed |= check_child_errno("pidfd(ThreadGroup, SIGUSR1)",
                                    x_pidfd_send_signal(pfd_tg, SIGUSR1, NULL, 0),
                                    EPERM);
        errno = 0;
        failed |= check_child_errno("pidfd(ThreadGroup, 256+SIGUSR1)",
                                    x_pidfd_send_signal(pfd_tg, 256 + SIGUSR1, NULL, 0),
                                    EINVAL);
        errno = 0;
        failed |= check_child_errno("pidfd(tgid+THREAD, signo=0)",
                                    x_pidfd_send_signal(pfd_tg, 0, NULL, PIDFD_SIGNAL_THREAD),
                                    EPERM);
        errno = 0;
        failed |= check_child_errno("pidfd(tgid+THREAD, SIGUSR1)",
                                    x_pidfd_send_signal(pfd_tg, SIGUSR1, NULL, PIDFD_SIGNAL_THREAD),
                                    EPERM);
        errno = 0;
        failed |= check_child_errno("pidfd(tgid+THREAD, 256+SIGUSR1)",
                                    x_pidfd_send_signal(pfd_tg, 256 + SIGUSR1, NULL,
                                                        PIDFD_SIGNAL_THREAD),
                                    EINVAL);

        errno = 0;
        failed |= check_child_zero("pidfd(ThreadGroup, same-session SIGCONT)",
                                   x_pidfd_send_signal(pfd_tg, SIGCONT, NULL, 0));
        errno = 0;
        failed |= check_child_zero("pidfd(tgid+THREAD, same-session SIGCONT)",
                                   x_pidfd_send_signal(pfd_tg, SIGCONT, NULL,
                                                       PIDFD_SIGNAL_THREAD));
        errno = 0;
        failed |= check_child_zero("pidfd(Thread, same-session SIGCONT)",
                                   x_pidfd_send_signal(pfd_th, SIGCONT, NULL,
                                                       PIDFD_SIGNAL_THREAD));
        errno = 0;
        failed |= check_child_zero("pidfd(ProcessGroup, same-session SIGCONT)",
                                   x_pidfd_send_signal(pfd_pg, SIGCONT, NULL,
                                                       PIDFD_SIGNAL_PROCESS_GROUP));

        if (setsid() == (pid_t)-1) {
            printf("FAIL: setsid 失败 errno=%d\n", errno);
            failed = 1;
        } else {
            errno = 0;
            failed |= check_child_errno("pidfd(ThreadGroup, diff-session SIGCONT)",
                                        x_pidfd_send_signal(pfd_tg, SIGCONT, NULL, 0),
                                        EPERM);
            errno = 0;
            failed |= check_child_errno("pidfd(tgid+THREAD, diff-session SIGCONT)",
                                        x_pidfd_send_signal(pfd_tg, SIGCONT, NULL,
                                                            PIDFD_SIGNAL_THREAD),
                                        EPERM);
            errno = 0;
            failed |= check_child_errno("pidfd(Thread, diff-session SIGCONT)",
                                        x_pidfd_send_signal(pfd_th, SIGCONT, NULL,
                                                            PIDFD_SIGNAL_THREAD),
                                        EPERM);
            errno = 0;
            failed |= check_child_errno("pidfd(ProcessGroup, diff-session SIGCONT)",
                                        x_pidfd_send_signal(pfd_pg, SIGCONT, NULL,
                                                            PIDFD_SIGNAL_PROCESS_GROUP),
                                        EPERM);
        }

        close(pfd_tg);
        close(pfd_th);
        close(pfd_pg);
        _exit(failed ? 1 : 0);
    }

    int status = 0;
    pid_t w = waitpid(child, &status, 0);
    kill(pg_target, SIGKILL);
    waitpid(pg_target, NULL, 0);
    CHECK(w == child, "waitpid 等待跨 UID 子进程完成");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "跨 UID 同/跨 session pidfd SIGCONT 校验全部通过");
}

struct delayed_leader_args {
    int ready_pipe[2];
    int stop_pipe[2];
};

static void *delayed_leader_worker(void *arg)
{
    struct delayed_leader_args *args = arg;
    pid_t wtid = (pid_t)syscall(SYS_gettid);
    if (write(args->ready_pipe[1], &wtid, sizeof(wtid)) != sizeof(wtid)) {
        return NULL;
    }
    char ch = 0;
    (void)read(args->stop_pipe[0], &ch, 1);
    return NULL;
}

static void test_send_signal_scope_and_exited_targets(void)
{
    printf("--- pidfd_send_signal scope 与已退出线程/PGID/delayed leader ---\n");

    /* 1. Exited non-leader thread pidfd + THREAD_GROUP / PROCESS_GROUP -> ESRCH. */
    pthread_t th;
    struct delayed_leader_args th_sync;
    if (pipe(th_sync.ready_pipe) == 0 && pipe(th_sync.stop_pipe) == 0) {
        pid_t wtid = -1;
        if (pthread_create(&th, NULL, delayed_leader_worker, &th_sync) == 0) {
            if (read(th_sync.ready_pipe[0], &wtid, sizeof(wtid)) == sizeof(wtid)) {
                int w_pfd = x_pidfd_open(wtid, PIDFD_THREAD);
                CHECK(w_pfd >= 0, "打开存活工作线程 pidfd 成功");
                if (w_pfd >= 0) {
                    CHECK_ERR(x_pidfd_send_signal(w_pfd, SIGUSR1, NULL,
                                                  PIDFD_SIGNAL_PROCESS_GROUP),
                              ESRCH, "非组长线程 pidfd + PROCESS_GROUP -> ESRCH");
                    if (write(th_sync.stop_pipe[1], "x", 1) != 1) {
                        /* ignore */
                    }
                    pthread_join(th, NULL);
                    struct pollfd w_poll = {
                        .fd = w_pfd,
                        .events = POLLIN,
                    };
                    CHECK_RET(poll(&w_poll, 1, 2000), 1, "等待工作线程 pidfd 就绪");
                    CHECK_ERR(x_pidfd_send_signal(w_pfd, SIGUSR1, NULL,
                                                  PIDFD_SIGNAL_THREAD_GROUP),
                              ESRCH, "已退出非 leader 线程 pidfd + THREAD_GROUP -> ESRCH");
                    close(w_pfd);
                } else {
                    if (write(th_sync.stop_pipe[1], "x", 1) != 1) {
                        /* ignore */
                    }
                    pthread_join(th, NULL);
                }
            } else {
                if (write(th_sync.stop_pipe[1], "x", 1) != 1) {
                    /* ignore */
                }
                pthread_join(th, NULL);
            }
        }
        close(th_sync.ready_pipe[0]);
        close(th_sync.ready_pipe[1]);
        close(th_sync.stop_pipe[0]);
        close(th_sync.stop_pipe[1]);
    }

    if (getuid() != 0) {
        return;
    }

    /*
     * 2. Non-PGID-leader child + PROCESS_GROUP -> ESRCH, and mixed-UID PGID
     *    (PGID leader uid=0, sibling uid=1000; caller uid=1000 succeeds 0).
     */
    int pg_sync[2];
    if (pipe(pg_sync) != 0) {
        return;
    }
    pid_t leader = fork();
    CHECK(leader >= 0, "fork PGID 组长成功");
    if (leader == 0) {
        close(pg_sync[0]);
        if (setpgid(0, 0) != 0) {
            _exit(1);
        }
        pid_t pgid = getpid();

        int sib_pipe[2];
        if (pipe(sib_pipe) != 0) {
            _exit(1);
        }
        pid_t sib = fork();
        if (sib == 0) {
            close(sib_pipe[0]);
            if (setpgid(0, pgid) != 0 || setgid(1000) != 0 || setuid(1000) != 0) {
                _exit(1);
            }
            if (write(sib_pipe[1], "s", 1) != 1) {
                _exit(1);
            }
            close(sib_pipe[1]);
            pause();
            _exit(0);
        }
        close(sib_pipe[1]);
        char ch = 0;
        if (read(sib_pipe[0], &ch, 1) != 1) {
            kill(sib, SIGKILL);
            waitpid(sib, NULL, 0);
            _exit(1);
        }
        close(sib_pipe[0]);

        if (write(pg_sync[1], &sib, sizeof(sib)) != sizeof(sib)) {
            kill(sib, SIGKILL);
            waitpid(sib, NULL, 0);
            _exit(1);
        }
        close(pg_sync[1]);

        int sib_st = 0;
        waitpid(sib, &sib_st, 0);
        _exit(0);
    }

    close(pg_sync[1]);
    pid_t sib_pid = -1;
    if (read(pg_sync[0], &sib_pid, sizeof(sib_pid)) == sizeof(sib_pid) && sib_pid > 0) {
        int sib_pfd = x_pidfd_open(sib_pid, 0);
        CHECK(sib_pfd >= 0, "pidfd_open(非 PGID 组长) 成功");
        if (sib_pfd >= 0) {
            CHECK_ERR(x_pidfd_send_signal(sib_pfd, SIGUSR1, NULL, PIDFD_SIGNAL_PROCESS_GROUP),
                      ESRCH, "非 PGID 组长 pidfd + PROCESS_GROUP -> ESRCH");
            close(sib_pfd);
        }

        pid_t caller = fork();
        CHECK(caller >= 0, "fork PGID 权限检查子进程成功");
        if (caller == 0) {
            int failed = 0;
            if (setpgid(0, 0) != 0 || setgid(1000) != 0 || setuid(1000) != 0) {
                _exit(1);
            }
            int leader_pfd = x_pidfd_open(leader, 0);
            if (leader_pfd < 0) {
                _exit(1);
            }
            errno = 0;
            failed |= check_child_zero(
                "mixed-UID PGID PROCESS_GROUP(0)",
                x_pidfd_send_signal(leader_pfd, 0, NULL, PIDFD_SIGNAL_PROCESS_GROUP));
            errno = 0;
            failed |= check_child_zero(
                "mixed-UID PGID PROCESS_GROUP(SIGKILL)",
                x_pidfd_send_signal(leader_pfd, SIGKILL, NULL, PIDFD_SIGNAL_PROCESS_GROUP));
            close(leader_pfd);
            _exit(failed ? 1 : 0);
        }
        int c_st = 0;
        CHECK(waitpid(caller, &c_st, 0) == caller && WIFEXITED(c_st) && WEXITSTATUS(c_st) == 0,
              "mixed-UID PGID PROCESS_GROUP 允许同 UID 成员并成功返回 0");
    }
    close(pg_sync[0]);
    kill(leader, SIGKILL);
    waitpid(leader, NULL, 0);

    /*
     * 3. Delayed group leader: leader thread exits via pthread_exit while worker
     *    stays alive; non-root same-UID caller must NOT get spurious ESRCH.
     */
    int dl_tid_pipe[2];
    int dl_stop_pipe[2];
    if (pipe(dl_tid_pipe) != 0 || pipe(dl_stop_pipe) != 0) {
        return;
    }
    pid_t dl_proc = fork();
    CHECK(dl_proc >= 0, "fork delayed-leader 目标进程成功");
    if (dl_proc == 0) {
        close(dl_tid_pipe[0]);
        close(dl_stop_pipe[1]);
        if (setgid(1000) != 0 || setuid(1000) != 0) {
            _exit(1);
        }
        struct delayed_leader_args args = {
            .ready_pipe = { -1, dl_tid_pipe[1] },
            .stop_pipe = { dl_stop_pipe[0], -1 },
        };
        pthread_t wt;
        if (pthread_create(&wt, NULL, delayed_leader_worker, &args) != 0) {
            _exit(1);
        }
        pthread_exit(NULL);
    }
    close(dl_tid_pipe[1]);
    close(dl_stop_pipe[0]);

    pid_t dl_worker_tid = -1;
    if (read(dl_tid_pipe[0], &dl_worker_tid, sizeof(dl_worker_tid)) == sizeof(dl_worker_tid) &&
        dl_worker_tid > 0) {
        CHECK(wait_for_thread_exited(dl_proc, dl_proc, 2000) == 0,
              "等待 delayed-leader 线程完成 pthread_exit()");
        pid_t dl_caller = fork();
        CHECK(dl_caller >= 0, "fork delayed-leader 同 UID 调用方成功");
        if (dl_caller == 0) {
            int failed = 0;
            if (setgid(1000) != 0 || setuid(1000) != 0) {
                _exit(1);
            }
            int dl_pfd = x_pidfd_open(dl_proc, 0);
            if (dl_pfd < 0) {
                printf("FAIL: pidfd_open(delayed leader) errno=%d\n", errno);
                _exit(1);
            }
            errno = 0;
            failed |= check_child_errno("delayed-leader pidfd(THREAD, 65)",
                                        x_pidfd_send_signal(dl_pfd, 65, NULL, PIDFD_SIGNAL_THREAD),
                                        EINVAL);
            errno = 0;
            failed |= check_child_zero("delayed-leader pidfd(THREAD, 0)",
                                       x_pidfd_send_signal(dl_pfd, 0, NULL, PIDFD_SIGNAL_THREAD));
            errno = 0;
            failed |= check_child_zero("delayed-leader kill(0)", kill(dl_proc, 0));
            errno = 0;
            failed |= check_child_zero("delayed-leader tkill(worker, 0)",
                                       (int)syscall(SYS_tkill, dl_worker_tid, 0));
            errno = 0;
            failed |= check_child_zero("delayed-leader tgkill(proc, worker, 0)",
                                       (int)syscall(SYS_tgkill, dl_proc, dl_worker_tid, 0));
            close(dl_pfd);
            _exit(failed ? 1 : 0);
        }
        int dl_st = 0;
        CHECK(waitpid(dl_caller, &dl_st, 0) == dl_caller && WIFEXITED(dl_st) &&
                  WEXITSTATUS(dl_st) == 0,
              "delayed-leader 下 pidfd(THREAD)/kill/tkill/tgkill 均不误返 ESRCH");
    }
    close(dl_tid_pipe[0]);
    if (write(dl_stop_pipe[1], "q", 1) != 1) {
        /* ignore */
    }
    close(dl_stop_pipe[1]);
    waitpid(dl_proc, NULL, 0);
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    TEST_START("pidfd_send_signal");

    signal(SIGPIPE, SIG_IGN);
    signal(SIGUSR1, SIG_IGN);
    block_usr1();

    test_send_signal_bad_pidfd();
    test_send_signal_reaped_target();
    test_send_signal_invalid_signo();
    test_send_signal_bad_info_pointer();
    test_send_signal_sig_mismatch();
    test_send_signal_flag_multi();
    test_send_signal_flag_unknown();
    test_send_signal_tgid_with_thread_flag();
    test_send_signal_process_group();
    test_send_signal_valid_info();
    test_send_signal_default_self();
    test_send_signal_null_info_fills_pid();
    test_send_signal_zombie_identity();
    test_send_signal_flag_thread_with_thread_pidfd();
    test_send_signal_thread_pidfd_thread_group_flag();
    test_send_signal_cross_uid_session();
    test_send_signal_scope_and_exited_targets();

    TEST_DONE();
}
