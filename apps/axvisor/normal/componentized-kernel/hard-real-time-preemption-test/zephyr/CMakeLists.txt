cmake_minimum_required(VERSION 3.20)
find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(ballpick_hard_real_time_preemption)
target_sources(app PRIVATE guest/main.c guest/irq_latency.c)
