#pragma once

#include <stddef.h>

/* Prepare the boot-wide cgroup baseline if any selected binary needs it. */
int prepare_cgroup_fixture(char *const *names, size_t count);
