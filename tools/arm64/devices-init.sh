#!/busybox sh
# /init for the ARM64 device test (networking, screen, input): runs with
# Ubuntu's static busybox. The host side is tools/usernet-host-test.py.
/busybox mkdir -p /proc /sys /bin /dev
/busybox mount -t proc proc /proc
/busybox mount -t sysfs sys /sys
/busybox mount -t devtmpfs dev /dev
/busybox --install -s /bin
export PATH=/bin
echo "DEVICES-TEST: busybox is up"

# Networking (user-mode NAT): the guest is 10.0.2.15, the host 10.0.2.2.
ip link set lo up
ip link set eth0 up
ip addr add 10.0.2.15/24 dev eth0
ip route add default via 10.0.2.2
echo "DEVICES-TEST: eth0 $(cat /sys/class/net/eth0/address)"
echo "DEVICES-TEST: tcp $(printf 'ping\n' | nc -w 5 10.0.2.2 5556 | tr '\n' ' ')"
echo "DEVICES-TEST: dns $(nslookup github.com 10.0.2.3 2>&1 | grep -c '^Address')"
echo "DEVICES-TEST: internet $(wget -S -O /dev/null http://1.1.1.1/ 2>&1 | grep -m1 -o 'HTTP/1\.[01] [0-9]*')"
(echo INNKEEP-FWD-OK | nc -l -p 8080) &
sleep 1
echo "usernet listening"

# The screen and input devices.
echo "DEVICES-TEST: drm $(ls /sys/class/drm | tr '\n' ' ')"
echo "DEVICES-TEST: mode $(cat /sys/class/drm/card0-Virtual-1/modes 2>/dev/null | head -1)"
echo "DEVICES-TEST: input $(cat /sys/class/input/input*/name 2>/dev/null | tr '\n' ',')"
echo "DEVICES-TEST: msi $(grep -c MSI /proc/interrupts)"
printf '\n\n   INNKEEP ARM64 ON THE SCREEN\n' > /dev/tty1
sleep 3
echo "DEVICES-TEST: done"
poweroff -f
