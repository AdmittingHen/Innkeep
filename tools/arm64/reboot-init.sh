#!/busybox sh
# /init for the ARM64 reboot test (Ubuntu's static busybox): the first boot
# marks /dev/vdb and reboots; the second boot sees the mark and powers off.
/busybox mkdir -p /proc /sys /dev
/busybox mount -t proc proc /proc
/busybox mount -t sysfs sys /sys
/busybox mount -t devtmpfs dev /dev
echo "REBOOT-TEST: tpm $(/busybox cat /sys/class/tpm/tpm0/tpm_version_major 2>/dev/null)"
if [ "$(/busybox dd if=/dev/vdb bs=12 count=1 2>/dev/null)" = "REBOOTED-ONE" ]; then
    echo "REBOOT-TEST: second boot"
    /busybox poweroff -f
fi
printf 'REBOOTED-ONE' | /busybox dd of=/dev/vdb bs=12 count=1 conv=notrunc 2>/dev/null
/busybox sync
echo "REBOOT-TEST: first boot, rebooting"
/busybox reboot -f
