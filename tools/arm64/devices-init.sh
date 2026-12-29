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
# eth0 (virtio-net) or usb0 (the USB adapter, which takes a moment to show).
nic=""
for i in $(seq 1 50); do
    for n in /sys/class/net/*; do
        [ -e "$n/device" ] && nic=$(basename "$n") && break
    done
    [ -n "$nic" ] && break
    sleep 0.2
done
ip link set "$nic" up
ip addr add 10.0.2.15/24 dev "$nic"
ip route add default via 10.0.2.2
echo "DEVICES-TEST: $nic $(cat /sys/class/net/$nic/address) $(basename "$(readlink /sys/class/net/$nic/device/driver)")"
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
echo "DEVICES-TEST: its msi $(grep -c ITS /proc/interrupts)"
# NVMe and USB CD/DVD, when attached: read, write back, read again.
if [ -b /dev/nvme0n1 ]; then
    echo "DEVICES-TEST: nvme $(cat /sys/block/nvme0n1/size) $(cat /sys/class/nvme/nvme0/model)"
    echo "DEVICES-TEST: nvme sector0 $(dd if=/dev/nvme0n1 bs=17 count=1 2>/dev/null)"
    echo INNKEEP-NVME-WRITE | dd of=/dev/nvme0n1 bs=512 seek=100 conv=sync 2>/dev/null
    sync
    echo 3 > /proc/sys/vm/drop_caches
    echo "DEVICES-TEST: nvme readback $(dd if=/dev/nvme0n1 bs=512 skip=100 count=1 2>/dev/null | head -c 18)"
fi
# USB devices appear a moment after boot.
if grep -qi "cd-rom" /sys/bus/usb/devices/*/product 2>/dev/null; then
    for i in 1 2 3 4 5 6 7 8 9 10; do [ -b /dev/sr0 ] && break; sleep 1; done
fi
if [ -b /dev/sr0 ]; then
    echo "DEVICES-TEST: cdrom $(dd if=/dev/sr0 bs=2048 skip=16 count=1 2>/dev/null | dd bs=1 skip=40 count=11 2>/dev/null)"
fi
# Sound, shared folders and the guest agent's port, when attached.
if [ -d /proc/asound ]; then
    for i in $(seq 1 150); do [ -e /proc/asound/card0/codec#0 ] && break; sleep 0.2; done
    echo "DEVICES-TEST: sound $(head -1 /proc/asound/card0/codec#0 2>/dev/null)"
fi
if grep -q virtiofs /proc/filesystems 2>/dev/null; then
    mkdir -p /mnt/share
    if mount -t virtiofs hostshare /mnt/share 2>/dev/null; then
        echo "DEVICES-TEST: share read $(cat /mnt/share/hello.txt)"
        echo GUEST-WROTE-THIS > /mnt/share/from-guest.txt && sync
        echo "DEVICES-TEST: share write $(cat /mnt/share/from-guest.txt)"
    fi
fi
for t in /sys/class/tty/ttyACM*; do
    [ -e "$t" ] || continue
    echo "DEVICES-TEST: acm $(cat $t/device/../product)"
    # Say hello as the agent would, and read Innkeep's answer.
    dev=/dev/$(basename $t)
    stty -F $dev raw -echo
    exec 3<>$dev
    msg='{"type":"hello","version":1,"agent":"devices-test","os":"busybox","features":[]}'
    printf "$(printf '\\%03o' ${#msg})\\000\\000\\000%s" "$msg" >&3
    echo "DEVICES-TEST: acm reply $(timeout 5 dd bs=64 count=1 <&3 2>/dev/null | tr -dc 'a-z_')"
    exec 3>&-
done
for p in /sys/class/virtio-ports/*; do
    [ -e "$p/name" ] && echo "DEVICES-TEST: port $(cat $p/name)"
done
printf '\n\n   INNKEEP ARM64 ON THE SCREEN\n' > /dev/tty1
sleep 3
echo "DEVICES-TEST: done"
poweroff -f
