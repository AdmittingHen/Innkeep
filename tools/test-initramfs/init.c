// SPDX-License-Identifier: GPL-2.0-or-later
//
// Tiny /init for Innkeep's Linux boot test. It checks what the VM gives it,
// prints one "INNKEEP-TEST:" line per result, then powers the VM off
// through Innkeep's exit device (port 0x504) with exit code 0.
//
//   - CPUs online (from /proc/cpuinfo)
//   - /dev/vda: prints the start of sector 0, writes a marker to sector 1
//   - eth0: sets 10.0.2.15/24, sends a UDP datagram to 10.0.2.1:5555 and
//     waits for the reply
//   - console: waits up to 15 s for a line typed on the serial console
//   - display (if /bochs.ko is present): loads the driver, checks fb0
//   - SATA (if /ahci.ko is present): reads /dev/sda sector 0 and the ISO
//     volume descriptor from the CD drive (/dev/sr0)
//   - TPM (if /dev/tpm0 exists): version, and TPM2_GetRandom answers
//   - VNC input (with innkeep_vnc_test on the command line): reads keys
//     typed on the PS/2 keyboard from tty1 and a click from the tablet
//
// Built static, so the initramfs needs nothing else:
//   gcc -static -Os -o init init.c

#include <arpa/inet.h>
#include <dirent.h>
#include <linux/input.h>
#include <fcntl.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/io.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <termios.h>
#include <unistd.h>

#define INNKEEP_EXIT_PORT 0x504

static int con = 1;

static void say(const char *fmt, const char *a, const char *b) {
    char line[512];
    snprintf(line, sizeof line, fmt, a ? a : "", b ? b : "");
    (void)!write(con, line, strlen(line));
}

static void first_line(const char *path, char *out, size_t n) {
    out[0] = 0;
    int fd = open(path, O_RDONLY);
    if (fd < 0) return;
    ssize_t r = read(fd, out, n - 1);
    close(fd);
    out[r > 0 ? r : 0] = 0;
    char *eol = strchr(out, '\n');
    if (eol) *eol = 0;
}

static void test_cpus(void) {
    char buf[65536];
    int fd = open("/proc/cpuinfo", O_RDONLY);
    if (fd < 0) return;
    ssize_t total = 0, r;
    while ((r = read(fd, buf + total, sizeof buf - 1 - total)) > 0) total += r;
    close(fd);
    buf[total] = 0;
    int cpus = 0;
    for (char *p = buf; (p = strstr(p, "processor\t:")); p++) cpus++;
    char n[16];
    snprintf(n, sizeof n, "%d", cpus);
    say("INNKEEP-TEST: cpus online: %s\n", n, 0);
}

static void test_pci(void) {
    DIR *d = opendir("/sys/bus/pci/devices");
    if (!d) return;
    int n = 0;
    for (struct dirent *e; (e = readdir(d));)
        if (e->d_name[0] != '.') n++;
    closedir(d);
    char num[16];
    snprintf(num, sizeof num, "%d", n);
    say("INNKEEP-TEST: pci devices: %s\n", num, 0);

    char buf[16384] = {0};
    int fd = open("/proc/interrupts", O_RDONLY);
    if (fd < 0) return;
    ssize_t total = 0, r;
    while ((r = read(fd, buf + total, sizeof buf - 1 - total)) > 0) total += r;
    close(fd);
    if (strstr(buf, "PCI-MSIX") && strstr(buf, "virtio"))
        say("INNKEEP-TEST: virtio uses MSI-X\n", 0, 0);
}

// Loads /bochs.ko (if present) and reports the display it drives.
static int load_module(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    long rc = syscall(SYS_finit_module, fd, "", 0);
    close(fd);
    return rc == 0 ? 0 : -1;
}

static void test_display(void) {
    if (access("/bochs.ko", R_OK) != 0) return;
    // Keep driver messages from interleaving with our report lines.
    syscall(SYS_syslog, 8 /* SYSLOG_ACTION_CONSOLE_LEVEL */, NULL, 1);
    say("INNKEEP-TEST: bochs driver load: %s\n", load_module("/bochs.ko") == 0 ? "ok" : "failed", 0);
    if (access("/virtio_input.ko", R_OK) == 0)
        say("INNKEEP-TEST: virtio_input load: %s\n",
            load_module("/virtio_input.ko") == 0 ? "ok" : "failed", 0);
    sleep(2);
    char size[64];
    first_line("/sys/class/graphics/fb0/virtual_size", size, sizeof size);
    say("INNKEEP-TEST: framebuffer: %s\n", size[0] ? size : "none", 0);
    // Draw something on the console so the screenshot isn't empty.
    int tty = open("/dev/tty1", O_WRONLY);
    if (tty >= 0) {
        const char *msg = "\n\n   Hello from Innkeep's virtual display!\n";
        for (int i = 0; i < 5; i++) (void)!write(tty, msg, strlen(msg));
        close(tty);
    }
    sleep(3);  // let a screenshot happen
}

static void test_disk(void) {
    int fd = open("/dev/vda", O_RDWR);
    if (fd < 0) {
        say("INNKEEP-TEST: no disk\n", 0, 0);
        return;
    }
    char sector[512] = {0};
    if (pread(fd, sector, sizeof sector, 0) == sizeof sector) {
        char text[33] = {0};
        for (int i = 0; i < 32 && sector[i] >= 32 && sector[i] < 127; i++) text[i] = sector[i];
        say("INNKEEP-TEST: disk sector 0: %s\n", text, 0);
    }
    char mark[512] = "GUEST-WROTE-THIS";
    if (pwrite(fd, mark, sizeof mark, 512) == sizeof mark && fsync(fd) == 0)
        say("INNKEEP-TEST: disk write ok\n", 0, 0);
    else
        say("INNKEEP-TEST: disk write failed\n", 0, 0);
    close(fd);
}

static int set_addr(int s, const char *ifname, unsigned long req, const char *ip) {
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strncpy(ifr.ifr_name, ifname, IFNAMSIZ - 1);
    struct sockaddr_in *sin = (struct sockaddr_in *)&ifr.ifr_addr;
    sin->sin_family = AF_INET;
    inet_pton(AF_INET, ip, &sin->sin_addr);
    return ioctl(s, req, &ifr);
}

static void test_net(void) {
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    if (s < 0 || ioctl(s, SIOCGIFFLAGS, &ifr) < 0) {
        say("INNKEEP-TEST: no network\n", 0, 0);
        if (s >= 0) close(s);
        return;
    }
    set_addr(s, "eth0", SIOCSIFADDR, "10.0.2.15");
    set_addr(s, "eth0", SIOCSIFNETMASK, "255.255.255.0");
    ifr.ifr_flags |= IFF_UP | IFF_RUNNING;
    ioctl(s, SIOCSIFFLAGS, &ifr);

    struct timeval tv = {.tv_sec = 2};
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in host = {.sin_family = AF_INET, .sin_port = htons(5555)};
    inet_pton(AF_INET, "10.0.2.1", &host.sin_addr);
    char reply[128];
    for (int attempt = 0; attempt < 5; attempt++) {
        const char *msg = "INNKEEP-NET-OK";
        sendto(s, msg, strlen(msg), 0, (struct sockaddr *)&host, sizeof host);
        ssize_t n = recv(s, reply, sizeof reply - 1, 0);
        if (n > 0) {
            reply[n] = 0;
            say("INNKEEP-TEST: net reply: %s\n", reply, 0);
            close(s);
            return;
        }
    }
    say("INNKEEP-TEST: net: no reply\n", 0, 0);
    close(s);
}

static void test_console_input(void) {
    struct pollfd p = {.fd = con, .events = POLLIN};
    if (poll(&p, 1, 15000) <= 0) {
        say("INNKEEP-TEST: no console input\n", 0, 0);
        return;
    }
    char line[128] = {0};
    ssize_t n = read(con, line, sizeof line - 1);
    if (n > 0) {
        line[n] = 0;
        char *eol = strpbrk(line, "\r\n");
        if (eol) *eol = 0;
        say("INNKEEP-TEST: got input: %s\n", line, 0);
    }
}

static void test_sata(void) {
    if (access("/ahci.ko", R_OK) != 0) return;
    load_module("/libahci.ko");
    say("INNKEEP-TEST: ahci driver load: %s\n", load_module("/ahci.ko") == 0 ? "ok" : "failed", 0);
    // Wait for the drives to show up.
    for (int i = 0; i < 50 && (access("/dev/sda", F_OK) != 0 || access("/dev/sr0", F_OK) != 0); i++)
        usleep(100000);
    char buf[2048];
    int fd = open("/dev/sda", O_RDONLY);
    if (fd >= 0 && read(fd, buf, 512) == 512) {
        buf[24] = 0;
        say("INNKEEP-TEST: sata disk sector 0: %s\n", buf, 0);
    } else {
        say("INNKEEP-TEST: sata disk: missing\n", 0, 0);
    }
    if (fd >= 0) close(fd);
    // The ISO 9660 primary volume descriptor is block 16: "\1CD001", then
    // the volume name at byte 40.
    fd = open("/dev/sr0", O_RDONLY);
    if (fd >= 0 && lseek(fd, 16 * 2048, SEEK_SET) >= 0 && read(fd, buf, 2048) == 2048 &&
        memcmp(buf + 1, "CD001", 5) == 0) {
        char name[33];
        memcpy(name, buf + 40, 32);
        name[32] = 0;
        for (int i = 31; i >= 0 && name[i] == ' '; i--) name[i] = 0;
        say("INNKEEP-TEST: cdrom volume: %s\n", name, 0);
    } else {
        say("INNKEEP-TEST: cdrom: unreadable\n", 0, 0);
    }
    if (fd >= 0) close(fd);
}

static void test_tpm(void) {
    char ver[16];
    first_line("/sys/class/tpm/tpm0/tpm_version_major", ver, sizeof ver);
    if (!ver[0]) return;
    say("INNKEEP-TEST: tpm version: %s\n", ver, 0);
    int fd = open("/dev/tpm0", O_RDWR);
    if (fd < 0) {
        say("INNKEEP-TEST: tpm: cannot open /dev/tpm0\n", 0, 0);
        return;
    }
    // TPM2_GetRandom(16): expect TPM_RC_SUCCESS and 16 bytes back.
    unsigned char cmd[] = {0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7B, 0, 16};
    unsigned char rsp[64];
    ssize_t n = -1;
    if (write(fd, cmd, sizeof cmd) == (ssize_t)sizeof cmd) n = read(fd, rsp, sizeof rsp);
    close(fd);
    int ok = n == 28 && rsp[6] == 0 && rsp[7] == 0 && rsp[8] == 0 && rsp[9] == 0 && rsp[11] == 16;
    say("INNKEEP-TEST: tpm GetRandom: %s\n", ok ? "ok" : "failed", 0);
}

// Finds the /dev/input/eventN whose device is called `name`.
static int open_input_named(const char *name) {
    for (int i = 0; i < 32; i++) {
        char path[96], got[96];
        snprintf(path, sizeof path, "/sys/class/input/event%d/device/name", i);
        first_line(path, got, sizeof got);
        if (strcmp(got, name) == 0) {
            snprintf(path, sizeof path, "/dev/input/event%d", i);
            return open(path, O_RDONLY);
        }
    }
    return -1;
}

static void test_vnc_input(void) {
    char cmdline[1024];
    first_line("/proc/cmdline", cmdline, sizeof cmdline);
    if (!strstr(cmdline, "innkeep_vnc_test")) return;

    int tty = open("/dev/tty1", O_RDONLY | O_NOCTTY);
    struct termios t;
    if (tty >= 0 && tcgetattr(tty, &t) == 0) {
        t.c_lflag &= ~(ICANON | ECHO);
        t.c_cc[VMIN] = 1;
        t.c_cc[VTIME] = 0;
        tcsetattr(tty, TCSANOW, &t);
        tcflush(tty, TCIFLUSH);
    }
    int tablet = open_input_named("Innkeep Tablet");
    say("INNKEEP-TEST: tablet device: %s\n", tablet >= 0 ? "found" : "missing", 0);
    say("INNKEEP-TEST: ready for vnc input\n", 0, 0);

    // Keyboard: up to 30 s for a line typed through VNC.
    char typed[64] = {0};
    size_t n = 0;
    while (tty >= 0 && n < sizeof typed - 1) {
        struct pollfd p = {.fd = tty, .events = POLLIN};
        if (poll(&p, 1, 30000) <= 0) break;
        char c;
        if (read(tty, &c, 1) != 1) break;
        if (c == '\n' || c == '\r') break;
        typed[n++] = c;
    }
    say("INNKEEP-TEST: vnc keyboard: %s\n", n ? typed : "(nothing)", 0);

    // Pointer: up to 15 s for a position and a left click.
    int x = -1, y = -1, left = 0;
    while (tablet >= 0 && !left) {
        struct pollfd p = {.fd = tablet, .events = POLLIN};
        if (poll(&p, 1, 15000) <= 0) break;
        struct input_event ev;
        if (read(tablet, &ev, sizeof ev) != (ssize_t)sizeof ev) break;
        if (ev.type == EV_ABS && ev.code == ABS_X) x = ev.value;
        if (ev.type == EV_ABS && ev.code == ABS_Y) y = ev.value;
        if (ev.type == EV_KEY && ev.code == BTN_LEFT && ev.value == 1) left = 1;
    }
    char where[64];
    snprintf(where, sizeof where, "x=%d y=%d left=%d", x, y, left);
    say("INNKEEP-TEST: vnc tablet: %s\n", where, 0);
}

int main(void) {
    con = open("/dev/console", O_RDWR);
    if (con < 0) con = 1;

    struct utsname u;
    uname(&u);
    say("\nINNKEEP-TEST: hello from Linux userspace (Linux %s, %s)\n", u.release, u.machine);

    mkdir("/proc", 0555);
    mkdir("/sys", 0555);
    mount("proc", "/proc", "proc", 0, NULL);
    mount("sysfs", "/sys", "sysfs", 0, NULL);
    // devtmpfs fills /dev with nodes for the devices the kernel found.
    mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);

    char mem[128];
    first_line("/proc/meminfo", mem, sizeof mem);
    say("INNKEEP-TEST: %s\n", mem, 0);

    test_cpus();
    test_pci();
    test_display();
    test_sata();
    test_tpm();
    test_disk();
    test_net();
    test_console_input();
    test_vnc_input();

    struct stat st;
    int acpi = stat("/sys/firmware/acpi/tables/DSDT", &st) == 0;
    say("INNKEEP-TEST: acpi: %s\n", acpi ? "yes" : "no", 0);
    say("INNKEEP-TEST: powering off\n", 0, 0);
    // Let the serial port finish sending before the VM goes away.
    tcdrain(con);
    if (acpi) {
        // The kernel powers off through ACPI S5.
        sync();
        reboot(RB_POWER_OFF);
    }
    if (ioperm(INNKEEP_EXIT_PORT, 1, 1) == 0) outb(0, INNKEEP_EXIT_PORT);
    say("INNKEEP-TEST: exit device not reachable\n", 0, 0);
    for (;;) pause();
}
