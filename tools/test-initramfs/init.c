// SPDX-License-Identifier: GPL-2.0-or-later
//
// Tiny /init for Innkeep's Linux boot test. Prints proof that userspace is
// running, then powers the VM off through Innkeep's exit device (port 0x504)
// with exit code 0. Built static, so the initramfs needs nothing else.
//
//   gcc -static -Os -o init init.c

#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/io.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <unistd.h>

#define INNKEEP_EXIT_PORT 0x504

static void say(int fd, const char *s) { (void)!write(fd, s, strlen(s)); }

int main(void) {
    int con = open("/dev/console", O_WRONLY);
    if (con < 0) con = 1;

    struct utsname u;
    uname(&u);
    char line[512];
    snprintf(line, sizeof line, "\nINNKEEP-TEST: hello from Linux userspace (%s %s, %s)\n",
             u.sysname, u.release, u.machine);
    say(con, line);

    mkdir("/proc", 0555);
    if (mount("proc", "/proc", "proc", 0, NULL) == 0) {
        char buf[256] = {0};
        int fd = open("/proc/meminfo", O_RDONLY);
        if (fd >= 0) {
            ssize_t n = read(fd, buf, sizeof buf - 1);
            close(fd);
            char *eol = n > 0 ? strchr(buf, '\n') : NULL;
            if (eol) *eol = 0;
            snprintf(line, sizeof line, "INNKEEP-TEST: %s\n", buf);
            say(con, line);
        }
    }

    say(con, "INNKEEP-TEST: powering off\n");
    if (ioperm(INNKEEP_EXIT_PORT, 1, 1) == 0) {
        outb(0, INNKEEP_EXIT_PORT);
    }
    say(con, "INNKEEP-TEST: exit device not reachable\n");
    for (;;) pause();
}
