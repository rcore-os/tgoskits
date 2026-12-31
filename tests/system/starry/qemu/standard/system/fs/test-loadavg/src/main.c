#define _GNU_SOURCE
#include "test_framework.h"
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>

/*
 * /proc/loadavg 真实读取回归测试。
 *
 * 触发背景 (为什么写这个测例):
 *   starry 的 /proc/loadavg 此前三列负载写死为 "0.00 0.00 0.00"，只有
 *   running/total 是真值；跑满 CPU 的机器上监控读到的仍是零负载。内核修复
 *   用开机启动的采样线程维护 Q24 定点指数滑动平均 (1/5/15 分钟窗)。
 *
 * man 5 proc:
 *   /proc/loadavg 每行: "av1 av5 av15 running/total 1"，前三个字段是
 *   两位小数的1/5/15分钟负载均值，第四段是当前可运行/总任务数，
 *   末位恒为1 (最近一次 fork 的调度实体编号的简化，Linux 恒输出1)。
 *
 * 断言:
 *   1. /proc/loadavg 可按 Linux 布局解析 (三列小数 + running/total + 恒1)。
 *   2. running >= 1 且 total >= running。
 *   3. 两个烧机子进程持续占用15秒 (至少3个5秒采样点) 后，av1 > 0.05。
 *      硬编码 "0.00" 的旧实现在此必失败；采样器若未在启动时装好，
 *      首次读取只有0起点、15秒内也应已收敛出非零值。
 */

static int read_loadavg(double *av1, double *av5, double *av15,
                        int *running, int *total, int *marker)
{
    FILE *f = fopen("/proc/loadavg", "r");
    if (!f)
        return -1;
    int n = fscanf(f, "%lf %lf %lf %d/%d %d",
                   av1, av5, av15, running, total, marker);
    fclose(f);
    return n == 6 ? 0 : -1;
}

int main(void)
{
    TEST_START("proc loadavg");

    double av1 = -1, av5 = -1, av15 = -1;
    int running = 0, total = 0, marker = -1;

    CHECK(read_loadavg(&av1, &av5, &av15, &running, &total, &marker) == 0,
          "/proc/loadavg 可按 Linux 布局解析");
    CHECK(running >= 1, "running >= 1");
    CHECK(total >= running, "total >= running");
    CHECK(marker == 1, "末位恒为1");

    pid_t kids[2];
    int spawned = 0;
    for (int i = 0; i < 2; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            while (1) {
            }
        }
        if (pid > 0)
            kids[spawned++] = pid;
    }
    CHECK(spawned == 2, "两个烧机子进程 fork 成功");

    sleep(15);

    double burn1 = -1, burn5 = -1, burn15 = -1;
    int burn_running = 0, burn_total = 0, burn_marker = -1;
    int parse_ok = read_loadavg(&burn1, &burn5, &burn15,
                                &burn_running, &burn_total, &burn_marker);
    CHECK(parse_ok == 0, "负载期间 /proc/loadavg 仍可解析");

    char msg[128];
    snprintf(msg, sizeof msg, "烧机15秒后 av1=%.2f > 0.05 (硬编码0实现必失败)",
             burn1);
    CHECK(burn1 > 0.05, msg);

    for (int i = 0; i < spawned; i++) {
        CHECK_CLEANUP(kill(kids[i], SIGKILL) == 0, "kill 烧机子进程");
        errno = 0;
        CHECK_CLEANUP(waitpid(kids[i], NULL, 0) == kids[i], "waitpid 回收烧机子进程");
    }

    TEST_DONE();
}
