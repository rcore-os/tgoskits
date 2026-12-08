#!/bin/sh

TGOS_IVSHMEM_DEMO=${TGOS_IVSHMEM_DEMO:-/usr/bin/ivshmem-demo}
exec "$TGOS_IVSHMEM_DEMO"
