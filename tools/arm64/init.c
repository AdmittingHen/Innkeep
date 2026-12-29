// SPDX-License-Identifier: GPL-2.0-or-later
//
// /init for Innkeep's ARM64 emulator test: prints what the guest sees,
// one "INNKEEP-TEST:" line each, then powers off (PSCI SYSTEM_OFF).
// Built against the kernel's nolibc, without floating point:
//   aarch64-linux-gnu-gcc -static -nostdlib -mgeneral-regs-only -Os \
//     -include tools/include/nolibc/nolibc.h -o init init.c -lgcc

static void say(const char *s) { write(1, s, strlen(s)); }

static void say_num(const char *label, long v) {
    char buf[32];
    int i = sizeof buf;
    int neg = v < 0;
    unsigned long u = neg ? -v : v;
    buf[--i] = 0;
    do { buf[--i] = '0' + u % 10; u /= 10; } while (u);
    if (neg) buf[--i] = '-';
    say(label);
    say(buf + i);
    say("\n");
}

static void show_first_line(const char *label, const char *path) {
    char buf[256];
    int fd = open(path, O_RDONLY);
    if (fd < 0) { say(label); say("(missing)\n"); return; }
    int n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n < 0) n = 0;
    buf[n] = 0;
    for (int i = 0; i < n; i++) if (buf[i] == '\n') { buf[i] = 0; break; }
    say(label);
    say(buf);
    say("\n");
}

int main(void) {
    say("\nINNKEEP-TEST: hello from ARM64 userspace\n");
    mkdir("/proc", 0555);
    mkdir("/sys", 0555);
    mkdir("/dev", 0755);
    mount("proc", "/proc", "proc", 0, 0);
    mount("sysfs", "/sys", "sysfs", 0, 0);
    mount("devtmpfs", "/dev", "devtmpfs", 0, 0);
    show_first_line("INNKEEP-TEST: ", "/proc/version");
    show_first_line("INNKEEP-TEST: uptime ", "/proc/uptime");

    // fork/exec/wait: the scheduler and process machinery.
    pid_t pid = fork();
    if (pid == 0) exit(42);
    int status = 0;
    waitpid(pid, &status, 0);
    say_num("INNKEEP-TEST: child exit status: ", WEXITSTATUS(status));

    // The differential CPU tests, if they're here: their output lines
    // are compared with QEMU's.
    const char *tests[] = {"/cputest", "/fptest", "/insnfuzz"};
    for (int k = 0; k < 3; k++) {
        struct stat st;
        if (stat(tests[k], &st) != 0) continue;
        pid_t t = fork();
        if (t == 0) {
            char *argv[] = {(char *)tests[k], 0};
            char *envp[] = {0};
            execve(tests[k], argv, envp);
            exit(127);
        }
        waitpid(t, &status, 0);
        say(tests[k]);
        say_num(" exit: ", WEXITSTATUS(status));
    }

    // SMP stress: four processes (on as many CPUs as there are) add to a
    // shared atomic counter and to a counter under a spinlock built from
    // exclusive loads/stores. Lost updates would show.
    struct shared { volatile unsigned long atomic, locked; volatile int lock; };
    struct shared *sh = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (sh != MAP_FAILED) {
        sh->atomic = 0;
        sh->locked = 0;
        sh->lock = 0;
        for (int k = 0; k < 4; k++) {
            if (fork() == 0) {
                for (int n = 0; n < 200000; n++) {
                    __atomic_fetch_add(&sh->atomic, 1, __ATOMIC_RELAXED);
                    while (__atomic_exchange_n(&sh->lock, 1, __ATOMIC_ACQUIRE))
                        ;
                    sh->locked = sh->locked + 1;
                    __atomic_store_n(&sh->lock, 0, __ATOMIC_RELEASE);
                }
                exit(0);
            }
        }
        for (int k = 0; k < 4; k++) wait(&status);
        say_num("INNKEEP-TEST: smp atomic counter: ", (long)sh->atomic);
        say_num("INNKEEP-TEST: smp locked counter: ", (long)sh->locked);
    }

    // Some arithmetic the compiler can't fold away.
    volatile unsigned long a = 1234567, b = 7654321;
    unsigned long p = a * b, q = p / 13, r = p % 13;
    say_num("INNKEEP-TEST: arithmetic: ", (long)(q * 13 + r == p));

    // A virtio disk, if there is one.
    int fd = open("/dev/vda", O_RDWR);
    if (fd >= 0) {
        char sector[21] = {0};
        read(fd, sector, 20);
        say("INNKEEP-TEST: disk sector 0: ");
        say(sector);
        say("\n");
        lseek(fd, 512, SEEK_SET);
        write(fd, "ARM64-WROTE-THIS", 16);
        fsync(fd);
        close(fd);
    }
    // A timed sleep: timer interrupts and the scheduler.
    struct timespec ts = {0, 200 * 1000 * 1000};
    my_syscall2(__NR_nanosleep, &ts, 0);
    say("INNKEEP-TEST: slept\n");
    say("INNKEEP-TEST: powering off\n");
    my_syscall0(__NR_sync);
    reboot(LINUX_REBOOT_CMD_POWER_OFF);
    return 0;
}
