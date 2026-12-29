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
//   - guest agent (with innkeep_agent_test): runs /innkeep-agent and waits
//   - sound (if /snd.order is present): plays a tone through HD Audio
//   - shared folder (if /virtiofs.ko is present): mounts tag hostshare
//   - 3D (with innkeep_gl_test, on virtio-gpu-gl): clears a render target
//     with a virgl command and reads the colour back
//   - USB (if /usb.order is present): finds the USB tablet's input device
//     and reads sector 0 of the USB disk
//   - user networking (with innkeep_usernet_test): UDP and TCP to the host
//     through the gateway, DNS through 10.0.2.3, an HTTP request to the
//     internet, and a port forward from the host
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
#include <net/route.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <errno.h>
#include <string.h>
#include <math.h>
#include <sound/asound.h>
#include <sys/io.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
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

static int cmdline_has(const char *flag);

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
    if (cmdline_has("innkeep_usernet_test")) {
        close(s);
        return;  // test_usernet does the rest
    }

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

static int cmdline_has(const char *flag) {
    char cmdline[1024];
    first_line("/proc/cmdline", cmdline, sizeof cmdline);
    return strstr(cmdline, flag) != NULL;
}

// Connects with a timeout; returns the socket or -1.
static int tcp_connect(const char *ip, int port) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct timeval tv = {.tv_sec = 10};
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
    inet_pton(AF_INET, ip, &a.sin_addr);
    if (connect(s, (struct sockaddr *)&a, sizeof a) < 0) {
        close(s);
        return -1;
    }
    return s;
}

static void test_usernet(void) {
    if (!cmdline_has("innkeep_usernet_test")) return;
    // Default route through the gateway.
    int rs = socket(AF_INET, SOCK_DGRAM, 0);
    struct rtentry rt;
    memset(&rt, 0, sizeof rt);
    struct sockaddr_in *gw = (struct sockaddr_in *)&rt.rt_gateway;
    gw->sin_family = AF_INET;
    inet_pton(AF_INET, "10.0.2.2", &gw->sin_addr);
    ((struct sockaddr_in *)&rt.rt_dst)->sin_family = AF_INET;
    ((struct sockaddr_in *)&rt.rt_genmask)->sin_family = AF_INET;
    rt.rt_flags = RTF_UP | RTF_GATEWAY;
    say("INNKEEP-TEST: usernet route: %s\n", ioctl(rs, SIOCADDRT, &rt) == 0 ? "ok" : "failed", 0);
    close(rs);

    // UDP echo on the host (10.0.2.2 is the host).
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct timeval tv = {.tv_sec = 2};
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in host = {.sin_family = AF_INET, .sin_port = htons(5555)};
    inet_pton(AF_INET, "10.0.2.2", &host.sin_addr);
    char buf[2048];
    ssize_t n = -1;
    for (int i = 0; i < 5 && n <= 0; i++) {
        sendto(u, "INNKEEP-UDP", 11, 0, (struct sockaddr *)&host, sizeof host);
        n = recv(u, buf, sizeof buf - 1, 0);
    }
    buf[n > 0 ? n : 0] = 0;
    say("INNKEEP-TEST: usernet udp: %s\n", n > 0 ? buf : "(no reply)", 0);

    // DNS: an A query for github.com through 10.0.2.3.
    unsigned char q[] = {0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0,
                         6, 'g', 'i', 't', 'h', 'u', 'b', 3, 'c', 'o', 'm', 0, 0, 1, 0, 1};
    struct sockaddr_in dns = {.sin_family = AF_INET, .sin_port = htons(53)};
    inet_pton(AF_INET, "10.0.2.3", &dns.sin_addr);
    n = -1;
    for (int i = 0; i < 5 && n <= 0; i++) {
        sendto(u, q, sizeof q, 0, (struct sockaddr *)&dns, sizeof dns);
        n = recv(u, buf, sizeof buf, 0);
    }
    int answers = n >= 12 && buf[0] == 0x12 ? ((unsigned char)buf[6] << 8 | (unsigned char)buf[7]) : -1;
    char num[16];
    snprintf(num, sizeof num, "%d", answers);
    say("INNKEEP-TEST: usernet dns answers: %s\n", num, 0);
    close(u);

    // TCP to the host: a banner, then ping/pong.
    int t = tcp_connect("10.0.2.2", 5556);
    char line[128] = {0};
    if (t >= 0) {
        n = read(t, line, sizeof line - 1);
        if (n > 0) line[n] = 0;
        (void)!write(t, "ping\n", 5);
        char pong[16] = {0};
        n = read(t, pong, sizeof pong - 1);
        strncat(line, n > 0 ? pong : "(no pong)", sizeof line - strlen(line) - 1);
        close(t);
    }
    for (char *c = line; *c; c++) if (*c == '\n') *c = ' ';
    say("INNKEEP-TEST: usernet tcp: %s\n", t >= 0 ? line : "(connect failed)", 0);

    // The internet: an HTTP request to 1.1.1.1.
    t = tcp_connect("1.1.1.1", 80);
    char status[64] = "(connect failed)";
    if (t >= 0) {
        const char *req = "GET / HTTP/1.0\r\nHost: one.one.one.one\r\n\r\n";
        (void)!write(t, req, strlen(req));
        n = read(t, buf, sizeof buf - 1);
        if (n > 0) {
            buf[n] = 0;
            char *eol = strpbrk(buf, "\r\n");
            if (eol) *eol = 0;
            snprintf(status, sizeof status, "%.60s", buf);
        }
        close(t);
    }
    say("INNKEEP-TEST: usernet internet: %s\n", status, 0);

    // A port forward: the host connects to us on port 8080.
    int l = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in any = {.sin_family = AF_INET, .sin_port = htons(8080)};
    bind(l, (struct sockaddr *)&any, sizeof any);
    listen(l, 1);
    say("INNKEEP-TEST: usernet listening\n", 0, 0);
    struct pollfd p = {.fd = l, .events = POLLIN};
    if (poll(&p, 1, 30000) > 0) {
        int c = accept(l, NULL, NULL);
        (void)!write(c, "INNKEEP-FWD-OK\n", 15);
        close(c);
        say("INNKEEP-TEST: usernet forward: served\n", 0, 0);
    } else {
        say("INNKEEP-TEST: usernet forward: nobody came\n", 0, 0);
    }
    close(l);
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

// Shared folder (if /virtiofs.ko is present): mounts the share tagged
// "hostshare", reads hello.txt, writes, renames and lists files.
static void test_virtiofs(void) {
    if (access("/virtiofs.ko", R_OK) != 0) return;
    if (access("/fuse.ko", R_OK) == 0) load_module("/fuse.ko");
    say("INNKEEP-TEST: virtiofs driver load: %s\n", load_module("/virtiofs.ko") == 0 ? "ok" : "failed", 0);
    mkdir("/mnt", 0755);
    int rc = -1;
    for (int i = 0; i < 30 && rc != 0; i++) {
        rc = mount("hostshare", "/mnt", "virtiofs", 0, NULL);
        if (rc != 0) usleep(100000);
    }
    if (rc != 0) {
        say("INNKEEP-TEST: virtiofs mount: failed\n", 0, 0);
        return;
    }
    char buf[256];
    first_line("/mnt/hello.txt", buf, sizeof buf);
    say("INNKEEP-TEST: virtiofs read: %s\n", buf, 0);
    int fd = open("/mnt/tmp.txt", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    const char msg[] = "GUEST-WROTE-THIS-FILE\n";
    int ok = fd >= 0 && write(fd, msg, sizeof msg - 1) == (ssize_t)sizeof msg - 1;
    if (fd >= 0) ok = close(fd) == 0 && ok;
    ok = ok && mkdir("/mnt/guestdir", 0755) == 0;
    ok = ok && rename("/mnt/tmp.txt", "/mnt/guestdir/from-guest.txt") == 0;
    say("INNKEEP-TEST: virtiofs write: %s\n", ok ? "ok" : "failed", 0);
    int n = 0;
    DIR *d = opendir("/mnt");
    if (d) {
        struct dirent *e;
        while ((e = readdir(d))) n++;
        closedir(d);
    }
    char count[16];
    snprintf(count, sizeof count, "%d", n);
    say("INNKEEP-TEST: virtiofs entries: %s\n", count, 0);
    sync();
    umount("/mnt");
}

// Sound (if /snd.order lists modules): loads the HD Audio driver, then
// plays a 1 kHz tone for half a second through ALSA's kernel interface.
static void mask_set(struct snd_pcm_hw_params *p, int param, unsigned v) {
    struct snd_mask *m = &p->masks[param - SNDRV_PCM_HW_PARAM_FIRST_MASK];
    memset(m, 0, sizeof *m);
    m->bits[v >> 5] |= 1u << (v & 31);
}

static void interval_set(struct snd_pcm_hw_params *p, int param, unsigned v) {
    struct snd_interval *i = &p->intervals[param - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
    memset(i, 0, sizeof *i);
    i->min = i->max = v;
    i->integer = 1;
}

// Turns every mixer switch on and every volume up, as a desktop's sound
// server would (the kernel starts HD Audio outputs muted).
static void unmute_all(void) {
    int fd = open("/dev/snd/controlC0", O_RDWR);
    if (fd < 0) return;
    static struct snd_ctl_elem_id ids[64];
    struct snd_ctl_elem_list list;
    memset(&list, 0, sizeof list);
    list.space = 64;
    list.pids = ids;
    if (ioctl(fd, SNDRV_CTL_IOCTL_ELEM_LIST, &list) == 0) {
        for (unsigned i = 0; i < list.used; i++) {
            struct snd_ctl_elem_info info;
            memset(&info, 0, sizeof info);
            info.id = ids[i];
            if (ioctl(fd, SNDRV_CTL_IOCTL_ELEM_INFO, &info) < 0) continue;
            struct snd_ctl_elem_value v;
            memset(&v, 0, sizeof v);
            v.id = ids[i];
            for (unsigned c = 0; c < info.count && c < 128; c++) {
                if (info.type == SNDRV_CTL_ELEM_TYPE_BOOLEAN) v.value.integer.value[c] = 1;
                else if (info.type == SNDRV_CTL_ELEM_TYPE_INTEGER) v.value.integer.value[c] = info.value.integer.max;
                else goto next;
            }
            ioctl(fd, SNDRV_CTL_IOCTL_ELEM_WRITE, &v);
        next:;
        }
    }
    close(fd);
}

static void test_sound(void) {
    char list[4096];
    int lf = open("/snd.order", O_RDONLY);
    if (lf < 0) return;
    ssize_t n = read(lf, list, sizeof list - 1);
    close(lf);
    if (n <= 0) return;
    list[n] = 0;
    int failed = 0;
    for (char *name = strtok(list, "\n"); name; name = strtok(NULL, "\n")) {
        char path[128];
        snprintf(path, sizeof path, "/%s", name);
        if (load_module(path) != 0) {
            say("INNKEEP-TEST: sound module failed: %s\n", name, 0);
            failed = 1;
        }
    }
    say("INNKEEP-TEST: sound driver load: %s\n", failed ? "failed" : "ok", 0);
    /* The driver probes the codec in the background; a busy host (or a
     * verb answered late) can take a while. */
    int fd = -1;
    for (int i = 0; i < 300 && fd < 0; i++) {
        fd = open("/dev/snd/pcmC0D0p", O_RDWR);
        if (fd < 0) usleep(100000);
    }
    char line[128];
    mkdir("/proc", 0555);
    first_line("/proc/asound/card0/codec#0", line, sizeof line);
    say("INNKEEP-TEST: sound codec: %s\n", line, 0);
    if (fd < 0) {
        /* Why: the driver's messages from the kernel log. */
        static char log[1 << 16];
        long len = syscall(SYS_syslog, 3 /* SYSLOG_ACTION_READ_ALL */, log, (int)sizeof log - 1);
        if (len > 0) {
            log[len] = 0;
            for (char *l = strtok(log, "\n"); l; l = strtok(NULL, "\n"))
                if (strstr(l, "hda") || strstr(l, "snd") || strstr(l, "HDA"))
                    say("INNKEEP-TEST: sound log: %s\n", l, 0);
        }
    }
    if (fd < 0) {
        say("INNKEEP-TEST: sound: no playback device\n", 0, 0);
        return;
    }
    unmute_all();
    struct snd_pcm_hw_params p;
    memset(&p, 0, sizeof p);
    for (int i = 0; i <= SNDRV_PCM_HW_PARAM_LAST_MASK - SNDRV_PCM_HW_PARAM_FIRST_MASK; i++)
        memset(p.masks[i].bits, 0xff, sizeof p.masks[i].bits);
    for (int i = 0; i <= SNDRV_PCM_HW_PARAM_LAST_INTERVAL - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL; i++) {
        p.intervals[i].min = 0;
        p.intervals[i].max = ~0u;
    }
    p.rmask = ~0u;
    mask_set(&p, SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    mask_set(&p, SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    mask_set(&p, SNDRV_PCM_HW_PARAM_SUBFORMAT, SNDRV_PCM_SUBFORMAT_STD);
    interval_set(&p, SNDRV_PCM_HW_PARAM_CHANNELS, 2);
    interval_set(&p, SNDRV_PCM_HW_PARAM_RATE, 48000);
    if (ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &p) < 0 || ioctl(fd, SNDRV_PCM_IOCTL_PREPARE) < 0) {
        say("INNKEEP-TEST: sound: setup failed\n", 0, 0);
        close(fd);
        return;
    }
    static short tone[24000 * 2];
    for (int i = 0; i < 24000; i++) {
        short v = (short)(12000 * sin(2 * M_PI * 1000 * i / 48000.0));
        tone[2 * i] = tone[2 * i + 1] = v;
    }
    long done = 0;
    while (done < 24000) {
        struct snd_xferi x = {.buf = tone + 2 * done, .frames = 24000 - done};
        if (ioctl(fd, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &x) < 0) break;
        done += x.result;
    }
    ioctl(fd, SNDRV_PCM_IOCTL_DRAIN);
    close(fd);
    char frames[16];
    snprintf(frames, sizeof frames, "%ld", done);
    say("INNKEEP-TEST: sound played frames: %s\n", frames, 0);
}

// Loads the modules listed (one per line) in `order`; returns 0 if all load.
static int load_listed(const char *order) {
    char list[4096];
    int lf = open(order, O_RDONLY);
    if (lf < 0) return -1;
    ssize_t n = read(lf, list, sizeof list - 1);
    close(lf);
    if (n <= 0) return -1;
    list[n] = 0;
    int failed = 0;
    for (char *name = strtok(list, "\n"); name; name = strtok(NULL, "\n")) {
        char path[128];
        snprintf(path, sizeof path, "/%s", name);
        if (load_module(path) != 0) failed = 1;
    }
    return failed ? -1 : 0;
}

// The first mode of the virtio-gpu output, e.g. "1280x800" (empty if none).
static void gpu_mode(char *out, size_t len) {
    out[0] = 0;
    DIR *d = opendir("/sys/class/drm");
    if (!d) return;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strstr(e->d_name, "-Virtual-")) continue;
        char path[300];
        snprintf(path, sizeof path, "/sys/class/drm/%s/modes", e->d_name);
        first_line(path, out, len);
        if (out[0]) break;
    }
    closedir(d);
}

// virtio-gpu (if /gpu.order lists its modules): reports the mode, and with
// innkeep_gpu_resize_test waits for the host to resize it to 1024x768.
static void test_gpu(void) {
    if (access("/gpu.order", R_OK) != 0) return;
    say("INNKEEP-TEST: gpu driver load: %s\n", load_listed("/gpu.order") == 0 ? "ok" : "failed", 0);
    char mode[64];
    for (int i = 0; i < 50; i++) {
        gpu_mode(mode, sizeof mode);
        if (mode[0]) break;
        usleep(100000);
    }
    if (!mode[0]) {
        say("INNKEEP-TEST: gpu: no output\n", 0, 0);
        return;
    }
    say("INNKEEP-TEST: gpu mode: %s\n", mode, 0);
    if (!cmdline_has("innkeep_gpu_resize_test")) return;
    say("INNKEEP-TEST: gpu ready for resize\n", 0, 0);
    for (int i = 0; i < 300; i++) {
        gpu_mode(mode, sizeof mode);
        if (strcmp(mode, "1024x768") == 0) break;
        usleep(100000);
    }
    say("INNKEEP-TEST: gpu resized: %s\n", mode, 0);
    // Let fbcon redraw at the new size before the screenshot.
    sleep(1);
}

// Prints the first line of the sysfs file `name` under any directory of
// `dir` whose file `match_file` contains `match`; returns 1 if found.
static int sysfs_find(const char *dir, const char *match_file, const char *match, char *entry, size_t len) {
    DIR *d = opendir(dir);
    if (!d) return 0;
    struct dirent *e;
    int found = 0;
    while (!found && (e = readdir(d))) {
        if (e->d_name[0] == '.') continue;
        char path[512], line[128];
        snprintf(path, sizeof path, "%s/%s/%s", dir, e->d_name, match_file);
        first_line(path, line, sizeof line);
        if (strstr(line, match)) {
            snprintf(entry, len, "%s", e->d_name);
            found = 1;
        }
    }
    closedir(d);
    return found;
}

// USB (if /usb.order lists the drivers): the tablet shows up as an input
// device and the disk as a SCSI disk whose sector 0 we read.
static void test_usb(void) {
    if (access("/usb.order", R_OK) != 0) return;
    say("INNKEEP-TEST: usb driver load: %s\n", load_listed("/usb.order") == 0 ? "ok" : "failed", 0);
    char entry[256], ignore[256];
    int tablet = 0, disk = 0;
    const char *label = "usb disk";
    for (int i = 0; i < 100 && !(tablet && disk); i++) {
        if (!tablet) tablet = sysfs_find("/sys/class/input", "name", "Innkeep USB Tablet", ignore, sizeof ignore);
        if (!disk) disk = sysfs_find("/sys/block", "device/vendor", "Innkeep", entry, sizeof entry);
        // A host device passed through: the Linux mass-storage gadget.
        if (!disk && sysfs_find("/sys/block", "device/vendor", "Linux", entry, sizeof entry)) {
            disk = 1;
            label = "usb host disk";
        }
        if (!(tablet && disk)) usleep(100000);
    }
    say("INNKEEP-TEST: usb tablet: %s\n", tablet ? "found" : "missing", 0);
    if (!disk) {
        say("INNKEEP-TEST: usb disk: missing\n", 0, 0);
        return;
    }
    char dev[300], buf[32] = {0};
    snprintf(dev, sizeof dev, "/dev/%s", entry);
    int fd = -1;
    for (int i = 0; i < 30 && fd < 0; i++) {
        fd = open(dev, O_RDONLY);
        if (fd < 0) usleep(100000);
    }
    if (fd < 0 || read(fd, buf, 20) != 20) {
        say("INNKEEP-TEST: %s: unreadable\n", label, 0);
    } else {
        say("INNKEEP-TEST: %s sector 0: %s\n", label, buf);
    }
    if (fd >= 0) close(fd);
}

// ---- 3D: the virtio-gpu DRM interface (include/uapi/drm/virtgpu_drm.h),
// used directly so the test needs no Mesa.
#define DRM_IOWR_(nr, size) (int)(0xC0000000u | ((size) << 16) | ('d' << 8) | (0x40 + (nr)))
struct vgpu_getparam { uint64_t param, value; };
struct vgpu_create { uint32_t target, format, bind, width, height, depth, array_size, last_level,
                     nr_samples, flags, bo_handle, res_handle, size, stride; };
struct vgpu_exec { uint32_t flags, size; uint64_t command, bo_handles; uint32_t num_bo_handles; int32_t fence_fd; };
struct vgpu_box { uint32_t x, y, z, w, h, d; };
struct vgpu_xfer { uint32_t bo_handle; struct vgpu_box box; uint32_t level, offset, stride, layer_stride; };
struct vgpu_wait { uint32_t handle, flags; };
struct vgpu_map { uint64_t offset; uint32_t handle, pad; };

static int vgpu(int fd, int nr, void *arg, unsigned size) {
    return ioctl(fd, DRM_IOWR_(nr, size), arg);
}

static void test_gl(void) {
    if (!cmdline_has("innkeep_gl_test")) return;
    int fd = -1;
    for (int i = 0; i < 50 && fd < 0; i++) {
        fd = open("/dev/dri/card0", O_RDWR);
        if (fd < 0) usleep(100000);
    }
    if (fd < 0) {
        say("INNKEEP-TEST: gl: no /dev/dri/card0\n", 0, 0);
        return;
    }
    int has3d = 0;
    struct vgpu_getparam gp = {1, (uint64_t)(uintptr_t)&has3d}; // 3D_FEATURES
    vgpu(fd, 3, &gp, sizeof gp);
    say("INNKEEP-TEST: gl 3d features: %s\n", has3d ? "yes" : "no", 0);
    if (!has3d) return;
    // A 64x64 B8G8R8X8 render target.
    struct vgpu_create c = {.target = 2, .format = 2, .bind = 1 << 1, .width = 64, .height = 64,
                            .depth = 1, .array_size = 1, .size = 64 * 64 * 4, .stride = 64 * 4};
    if (vgpu(fd, 4, &c, sizeof c) != 0) {
        say("INNKEEP-TEST: gl: resource create failed\n", 0, 0);
        return;
    }
    // Clear it green: sub-context, surface, framebuffer, clear.
    float green[4] = {0.0f, 1.0f, 0.0f, 1.0f};
    uint32_t cmd[32], n = 0;
#define H(c, o, l) ((c) | ((o) << 8) | ((l) << 16))
    cmd[n++] = H(29, 0, 1); cmd[n++] = 1;             // create sub ctx 1
    cmd[n++] = H(28, 0, 1); cmd[n++] = 1;             // set sub ctx 1
    cmd[n++] = H(1, 8, 5);                            // create surface
    cmd[n++] = 1; cmd[n++] = c.res_handle; cmd[n++] = 2; cmd[n++] = 0; cmd[n++] = 0;
    cmd[n++] = H(5, 0, 3); cmd[n++] = 1; cmd[n++] = 0; cmd[n++] = 1; // framebuffer
    cmd[n++] = H(7, 0, 8); cmd[n++] = 1 << 2;         // clear colour 0
    memcpy(&cmd[n], green, sizeof green); n += 4;
    cmd[n++] = 0; cmd[n++] = 0; cmd[n++] = 0;         // depth, stencil
    uint32_t bos[1] = {c.bo_handle};
    struct vgpu_exec e = {.size = n * 4, .command = (uint64_t)(uintptr_t)cmd,
                          .bo_handles = (uint64_t)(uintptr_t)bos, .num_bo_handles = 1, .fence_fd = -1};
    if (vgpu(fd, 2, &e, sizeof e) != 0) {
        say("INNKEEP-TEST: gl: submit failed\n", 0, 0);
        return;
    }
    // Stride 0: the host works it out (the kernel refuses others for
    // non-blob resources).
    struct vgpu_xfer x = {.bo_handle = c.bo_handle, .box = {0, 0, 0, 64, 64, 1}};
    struct vgpu_wait w = {c.bo_handle, 0};
    struct vgpu_map m = {.handle = c.bo_handle};
    const char *step = vgpu(fd, 6, &x, sizeof x) != 0   ? "transfer"
                       : vgpu(fd, 8, &w, sizeof w) != 0 ? "wait"
                       : vgpu(fd, 1, &m, sizeof m) != 0 ? "map"
                                                        : NULL;
    if (step) {
        say("INNKEEP-TEST: gl: read back failed at %s: %s\n", step, strerror(errno));
        return;
    }
    uint8_t *p = mmap(NULL, c.size, PROT_READ, MAP_SHARED, fd, m.offset);
    if (p == MAP_FAILED) {
        say("INNKEEP-TEST: gl: map failed\n", 0, 0);
        return;
    }
    char hex[16];
    uint8_t *px = p + (10 * 64 + 10) * 4;
    snprintf(hex, sizeof hex, "%02x%02x%02x", px[2], px[1], px[0]);
    say("INNKEEP-TEST: gl clear colour: %s\n", hex, 0);
    munmap(p, c.size);
    close(fd);
}

// Reports how much RAM the kernel sees.
static void test_memory(void) {
    char line[128];
    first_line("/proc/meminfo", line, sizeof line);
    say("INNKEEP-TEST: memory: %s\n", line, 0);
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

    // Guest agent test (innkeep_agent_test): run /innkeep-agent and wait
    // for the host to finish and stop the VM.
    if (cmdline_has("innkeep_agent_test") && access("/innkeep-agent", X_OK) == 0) {
        pid_t pid = fork();
        if (pid == 0) {
            char *argv[] = {"/innkeep-agent", NULL};
            char *envp[] = {"PATH=/", NULL};
            execve("/innkeep-agent", argv, envp);
            _exit(127);
        }
        say("INNKEEP-TEST: agent started\n", 0, 0);
        for (;;) pause();
    }

    test_cpus();
    test_pci();
    test_display();
    test_gpu();
    test_gl();
    test_sata();
    test_virtiofs();
    test_sound();
    test_usb();
    test_memory();
    test_tpm();
    test_disk();
    test_net();
    test_console_input();
    test_usernet();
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
