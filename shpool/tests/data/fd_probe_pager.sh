#!/bin/sh

# A fake pager that reports the highest open fd in its process
# instead of displaying the message it was given. Used to check
# that the daemon does not leak fds into pager processes.
echo "PAGERMAXFD=$(ls /dev/fd | sort -n | tail -1)"
