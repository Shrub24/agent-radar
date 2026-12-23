#!/bin/sh
# A stand-in for `systemctl` that refuses every operation the way systemd does.
echo 'Job failed. See journal.' >&2
exit 1
