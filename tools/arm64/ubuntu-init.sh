#!/busybox sh
# /init for the Ubuntu-kernel test on the ARM64 emulator (see fetch-ubuntu.sh).
/busybox mkdir -p /proc /sys /bin
/busybox mount -t proc proc /proc
/busybox mount -t sysfs sys /sys
/busybox --install -s /bin
export PATH=/bin
echo "UBUNTU-TEST: busybox shell is up"
echo "UBUNTU-TEST: $(uname -a)"
echo "UBUNTU-TEST: $(grep -c processor /proc/cpuinfo) cpu, features: $(grep -m1 Features /proc/cpuinfo)"
echo "UBUNTU-TEST: sum $(seq 1 1000 | awk '{s+=$1} END {print s}')"
echo "UBUNTU-TEST: sha256 $(echo hello | sha256sum)"
echo "UBUNTU-TEST: md5 $(seq 1 5000 | md5sum)"
echo "UBUNTU-TEST: sort $(seq 1 300 | sort -r | head -3 | tr '\n' ' ')"

poweroff -f
