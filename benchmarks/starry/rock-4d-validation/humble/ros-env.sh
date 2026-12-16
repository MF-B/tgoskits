r=/root/r4check/humble
ros=$r/opt/ros/humble
p=/opt/ros2-loopback
u=$r/usr/lib/aarch64-linux-gnu
export PYTHONHOME=$r/usr
export PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1
export PYTHONPATH=$ros/lib/python3.10/site-packages:$ros/local/lib/python3.10/dist-packages:$r/usr/lib/python3/dist-packages
export LD_LIBRARY_PATH=$ros/lib:$u:$u/blas:$u/lapack:$r/lib/aarch64-linux-gnu:$p/lib
export PATH=$ros/bin:$r/usr/bin:$PATH
export AMENT_PREFIX_PATH=$ros:$p ROS_DISTRO=humble ROS_VERSION=2 ROS_LOCALHOST_ONLY=1 RMW_IMPLEMENTATION=rmw_fastrtps_cpp RMW_FASTRTPS_USE_QOS_FROM_XML=0
export FASTRTPS_DEFAULT_PROFILES_FILE=$p/udp-loopback.xml FASTDDS_DEFAULT_PROFILES_FILE=$p/udp-loopback.xml ROS_DOMAIN_ID=49
export ROS_LOG_DIR=/tmp/r4-logs
export OPENBLAS_NUM_THREADS=1
