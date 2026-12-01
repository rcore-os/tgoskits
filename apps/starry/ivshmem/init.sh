#!/bin/sh

if [ "${IVSHMEM_RUN_BENCH:-0}" = "1" ]; then
	exec /usr/bin/ivshmem-starry-bench
fi

exec /usr/bin/ivshmem-demo
