#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Init for the KVM test's host: a small Linux in QEMU (with EL2) that runs
# Innkeep's ARM64 test guest on KVM, then powers off.
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev 2>/dev/null
mount -t tmpfs tmp /tmp
echo "KVMTEST: host up, $(ls /dev/kvm)"
INNKEEP_DEBUG_ARM=1 /bin/innkeep boot --backend kvm --arch arm64 --cpus 2 --gic 3 \
    --kernel /guest/Image --initrd /guest/initramfs.cpio --memory-mib 256 --no-reboot < /dev/null
echo "KVMTEST: innkeep exit $?"
mkdir -p /tmp/share && echo HELLO-FROM-THE-HOST > /tmp/share/hello.txt
truncate -s 64M /tmp/nvme.img
printf INNKEEP-NVME-SEC0 | dd of=/tmp/nvme.img conv=notrunc 2>/dev/null
INNKEEP_DEBUG_ARM=1 /bin/innkeep boot --backend kvm --arch arm64 --cpus 2 --gic 3 --virtio pci \
    --kernel /guest/Image --initrd /guest/devices.cpio --memory-mib 256 --no-reboot \
    --nvme-disk /tmp/nvme.img --net user \
    --audio file:/tmp/sound.wav --share hostshare=/tmp/share --agent < /dev/null
echo "KVMTEST: devices exit $?"
echo "KVMTEST: share has $(cat /tmp/share/from-guest.txt)"
poweroff -f
