#!/bin/sh
# The argument travelled through the emulated UART and the interactive shell.
if [ "$#" -ne 1 ] || [ "$1" != "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_.:/0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_.:/0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_.:/" ]; then
    echo STARRY_TTY_INPUT_BURST_FAILED
    exit 1
fi
echo STARRY_TTY_INPUT_BURST_PASSED
