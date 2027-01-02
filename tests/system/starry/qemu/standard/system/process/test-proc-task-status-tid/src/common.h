#ifndef TEST_PROC_TASK_STATUS_TID_COMMON_H
#define TEST_PROC_TASK_STATUS_TID_COMMON_H

#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#include <sys/wait.h>

#define TEST_PTRACE_EVENT_STOP 128
#define TEST_WAIT_TIMEOUT_MS 5000

struct thread_sync {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    pthread_cond_t done;
    pid_t tid;
    int init_failed;
    int should_exit;
};

struct parsed_syscall {
    int is_running;
    long nr;
    unsigned long args[6];
    unsigned long sp;
    unsigned long pc;
};

void test_set_stage(const char *stage);
int64_t monotonic_ms(void);
int fail(const char *msg);
pid_t raw_gettid(void);
void close_fd(int *fd);
void close_pipe(int p[2]);

void thread_sync_init(struct thread_sync *sync);
int start_worker(struct thread_sync *sync, pthread_t *worker, void *(*fn)(void *), pid_t *out_tid);
void stop_worker(struct thread_sync *sync, pthread_t worker);
void *worker_main(void *arg);
void *keepcaps_worker_main(void *arg);

int parse_syscall_line(const char *line, struct parsed_syscall *out);
int read_syscall_snapshot_at0(int fd, char *line, size_t line_sz, struct parsed_syscall *out);
int wait_until_blocked_read(int fd, int expected_fd, unsigned long expected_buf,
                            unsigned long a3, unsigned long a4, unsigned long a5,
                            char *line, size_t line_sz, ssize_t *out_len);
int wait_for_blocked_read(pid_t child);
int wait_for_proc_sleeping(pid_t pid);
int read_byte_eintr(int fd, unsigned char *out, ssize_t *bad_n, int *bad_errno);
int read_full_bounded(int fd, void *buf, size_t len, int timeout_ms);
int waitpid_bounded(pid_t pid, int *status, int options, int timeout_ms);
int waitid_bounded(idtype_t idtype, id_t id, siginfo_t *infop, int options, int timeout_ms);
int kill_and_reap(pid_t pid, int *out_status);

int run_task_status_checks(void);
int run_syscall_snapshot_checks(void);
int run_syscall_cache_checks(int *skipped_checks);
int run_syscall_permission_checks(int *skipped_checks);
int run_ptrace_register_checks(void);

#endif
