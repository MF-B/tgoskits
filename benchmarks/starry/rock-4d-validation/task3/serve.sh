#!/bin/sh
set -eu
cd /root/r4check/t3
. /root/r4check/humble/ros-env.sh
export ROS_LOCALHOST_ONLY=0 ROS_DOMAIN_ID=49
export FASTRTPS_DEFAULT_PROFILES_FILE="$PWD/board-$1.xml" FASTDDS_DEFAULT_PROFILES_FILE="$PWD/board-$1.xml"
ip addr show eth0
cat "$FASTRTPS_DEFAULT_PROFILES_FILE"
exec python3 -u probe.py server
