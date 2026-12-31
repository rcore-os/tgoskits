#!/bin/sh
# SPDX-License-Identifier: MIT
ip link set eth0 up &&
    ip addr add 10.0.2.15/24 dev eth0 &&
    ip -6 addr add fd73:6773::15/64 dev eth0 &&
    /usr/bin/net-mq || {
        echo NET_MQ_FAILURE_QUEUES
        cat /sys/kernel/debug/net_queue
        echo NET_MQ_FAILED
        exit 1
    }
