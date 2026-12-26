#define _GNU_SOURCE
#include "test_framework.h"

#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Well past the 16 devpts indexes, so a leak cannot hide behind a larger table. */
#define ROUNDS 40

int main(void)
{
    TEST_START("closing a pty returns its devpts index");

    int opened = 0;
    for (int i = 0; i < ROUNDS; i++) {
        int master = posix_openpt(O_RDWR | O_NOCTTY);
        if (master < 0)
            break;
        CHECK_CLEANUP(close(master) == 0, "close PTY master");
        if (__cleanup_failure)
            break;
        opened++;
    }
    CHECK_RET(opened, ROUNDS, "a master opened and closed 40 times never runs out of indexes");
    if (__cleanup_failure)
        goto done;

    opened = 0;
    for (int i = 0; i < ROUNDS; i++) {
        int master = -1;
        int slave = -1;
        if (openpty(&master, &slave, NULL, NULL, NULL) != 0)
            break;
        CHECK_CLEANUP(close(slave) == 0, "close PTY slave");
        CHECK_CLEANUP(close(master) == 0, "close PTY master");
        if (__cleanup_failure)
            break;
        opened++;
    }
    CHECK_RET(opened, ROUNDS, "a pty pair opened and closed 40 times never runs out of indexes");
    if (__cleanup_failure)
        goto done;

    int master = -1;
    int slave = -1;
    char name[64];
    int opened_pair = openpty(&master, &slave, name, NULL, NULL) == 0;
    CHECK(opened_pair, "openpty");
    if (!opened_pair)
        goto done;
    int master_closed = close(master) == 0;
    CHECK_CLEANUP(master_closed, "close the master while the slave stays open");
    if (!master_closed)
        goto close_old_slave;
    CHECK_ERR(access(name, F_OK), ENOENT, "the slave node disappears with the master");

    int other_master = -1;
    int other_slave = -1;
    char other_name[64];
    opened_pair = openpty(&other_master, &other_slave, other_name, NULL, NULL) == 0;
    CHECK(opened_pair, "open another pty while the old slave is still open");
    if (!opened_pair)
        goto close_old_slave;
    CHECK(strcmp(name, other_name) != 0, "an index whose slave is still open is not handed out again");
    CHECK_CLEANUP(close(other_slave) == 0, "close PTY other_slave");
    CHECK_CLEANUP(close(other_master) == 0, "close PTY other_master");
close_old_slave:
    CHECK_CLEANUP(close(slave) == 0, "close the old slave");
    if (!opened_pair || !master_closed || __cleanup_failure)
        goto done;

    opened = 0;
    for (int i = 0; i < ROUNDS; i++) {
        int m = -1;
        int s = -1;
        if (openpty(&m, &s, NULL, NULL, NULL) != 0)
            break;
        CHECK_CLEANUP(close(s) == 0, "close PTY s");
        CHECK_CLEANUP(close(m) == 0, "close PTY m");
        if (__cleanup_failure)
            break;
        opened++;
    }
    CHECK_RET(opened, ROUNDS, "indexes stay available after a slave outlived its master");
    if (__cleanup_failure)
        goto done;

    /* A freed index goes to the next pty, and its name must reach that pty rather than the old one. */
    int first_master = -1;
    int first_slave = -1;
    char first_name[64];
    opened_pair = openpty(&first_master, &first_slave, first_name, NULL, NULL) == 0;
    CHECK(opened_pair, "open a pty");
    if (!opened_pair)
        goto done;
    CHECK_CLEANUP(close(first_slave) == 0, "close PTY first_slave");
    CHECK_CLEANUP(close(first_master) == 0, "close PTY first master");
    if (__cleanup_failure)
        goto done;
    int next_master = -1;
    int next_slave = -1;
    char next_name[64];
    opened_pair = openpty(&next_master, &next_slave, next_name, NULL, NULL) == 0;
    CHECK(opened_pair, "open the next pty");
    if (!opened_pair)
        goto done;
    CHECK(strcmp(first_name, next_name) == 0, "the freed index is handed out again");
    CHECK_RET(write(next_slave, "x", 1), 1, "write through the slave openpty opened by name");
    struct pollfd pfd = {.fd = next_master, .events = POLLIN};
    CHECK_RET(poll(&pfd, 1, 1000), 1, "the byte reaches the new master");
    char byte = 0;
    CHECK(read(next_master, &byte, 1) == 1 && byte == 'x', "the new master reads it");
    CHECK_CLEANUP(close(next_slave) == 0, "close PTY next_slave");
    CHECK_CLEANUP(close(next_master) == 0, "close PTY next_master");

done:
    TEST_DONE();
}
