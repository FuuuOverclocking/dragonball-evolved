/*
 * The only program on the root disk of a test guest: copies /from-host to /from-guest, reports on
 * the console how that went, and reboots.
 *
 * Empty files on the disk ask for more:
 *   /button  waits for the power button and powers off, and does nothing else
 *   /clocks  first watches the clocks for a while, and reports how far they jumped
 *   /echo    first repeats what is typed on the console, up to a line that says "exit"
 *   /rescan  first removes the second disk and finds it again
 *   /spin    writes to the disk forever instead of rebooting
 *   /verify  first writes to the disk many times, and checks each time what is read back
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <x86intrin.h>

static char buffer[4 << 20];

/* Writes "1" to a file of sysfs. */
static void put(const char *path) {
    int fd = open(path, O_WRONLY);
    if (write(fd, "1", 1) != 1)
        printf("init: cannot write to %s\n", path);
    close(fd);
}

/* Prints the start of the second disk, which holds a line of text. */
static void check_second_disk(const char *when) {
    char line[32] = "";
    int fd = open("/dev/vdb", O_RDONLY);
    if (read(fd, line, sizeof(line) - 1) < 0)
        strcpy(line, "nothing\n");
    close(fd);
    printf("init: second disk %s: %s", when, line);
}

/* The kernel makes the button an input device, whichever number that gets. */
static void wait_for_button(void) {
    struct pollfd inputs[8];
    char path[32];
    struct input_event event;
    for (int i = 0; i < 8; i++) {
        sprintf(path, "/dev/input/event%d", i);
        inputs[i].fd = open(path, O_RDONLY | O_NONBLOCK);
        inputs[i].events = POLLIN;
    }
    printf("init: waiting for the power button\n");
    fflush(stdout);
    for (;;) {
        poll(inputs, 8, -1);
        for (int i = 0; i < 8; i++)
            while (read(inputs[i].fd, &event, sizeof(event)) == sizeof(event))
                if (event.type == EV_KEY && event.code == KEY_POWER && event.value == 1)
                    return;
    }
}

static void echo(void) {
    char line[256];
    printf("init: listening\n");
    fflush(stdout);
    while (fgets(line, sizeof(line), stdin) && strcmp(line, "exit\n") != 0) {
        printf("init: heard %s", line);
        fflush(stdout);
    }
}

/* Writes and reads past the page cache, so that every round needs the disk. */
static void verify(void) {
    enum { ROUNDS = 4000, WORDS = 64 << 10 >> 3 };
    static uint64_t from[WORDS] __attribute__((aligned(4096)));
    static uint64_t to[WORDS] __attribute__((aligned(4096)));
    int fd = open("/verify", O_RDWR | O_DIRECT);
    printf("init: verifying\n");
    fflush(stdout);
    for (uint64_t round = 1; round <= ROUNDS; round++) {
        off_t offset = round % 16 * sizeof(from);
        for (uint64_t i = 0; i < WORDS; i++)
            from[i] = round << 32 | i;
        ssize_t written = pwrite(fd, from, sizeof(from), offset);
        ssize_t len = pread(fd, to, sizeof(to), offset);
        if (written != sizeof(from) || len != sizeof(to) || memcmp(from, to, sizeof(to)) != 0) {
            printf("init: round %d went wrong\n", (int)round);
            return;
        }
    }
    printf("init: verified %d rounds\n", ROUNDS);
}

static uint64_t now(clockid_t clock) {
    struct timespec time;
    clock_gettime(clock, &time);
    return time.tv_sec * 1000000000ull + time.tv_nsec;
}

/*
 * Reads the clocks every few milliseconds, each time on the other CPU, for a few seconds of guest
 * time. A step is what a clock moved by from one time to the next.
 */
static void watch_clocks(void) {
    enum { CLOCKS = 4, WATCH_NS = 2000000000 };
    static const char *const names[CLOCKS] = {"monotonic", "boottime", "realtime", "tsc"};
    uint64_t first[CLOCKS], last[CLOCKS] = {0}, largest[CLOCKS] = {0};
    char source[32] = "";
    int backwards = 0;

    mount("sysfs", "/sys", "sysfs", 0, 0);
    printf("init: watching the clocks\n");
    fflush(stdout);
    for (int round = 0; round == 0 || last[0] - first[0] < WATCH_NS; round++) {
        cpu_set_t cpu;
        CPU_ZERO(&cpu);
        CPU_SET(round % 2, &cpu);
        if (sched_setaffinity(0, sizeof(cpu), &cpu) != 0)
            printf("init: cannot move to CPU %d\n", round % 2);
        unsigned int aux;
        uint64_t time[CLOCKS] = {now(CLOCK_MONOTONIC), now(CLOCK_BOOTTIME), now(CLOCK_REALTIME),
                                 __rdtscp(&aux)};
        for (int i = 0; i < CLOCKS; i++) {
            if (round == 0)
                first[i] = last[i] = time[i];
            backwards += time[i] < last[i];
            if (time[i] > last[i] && time[i] - last[i] > largest[i])
                largest[i] = time[i] - last[i];
            last[i] = time[i];
        }
        usleep(5000);
    }
    /* The TSC counts cycles; all the clocks together tell how long one is. */
    largest[3] = largest[3] / ((double)(last[3] - first[3]) / (last[0] - first[0]));
    for (int i = 0; i < CLOCKS; i++)
        printf("init: largest step of %s: %d ms\n", names[i], (int)(largest[i] / 1000000));
    int fd = open("/sys/devices/system/clocksource/clocksource0/current_clocksource", O_RDONLY);
    if (read(fd, source, sizeof(source) - 1) < 0)
        strcpy(source, "unknown\n");
    close(fd);
    printf("init: clocks went backwards %d times, clock source %s", backwards, source);
}

int main(void) {
    mount("devtmpfs", "/dev", "devtmpfs", 0, 0);
    int console = open("/dev/console", O_RDWR);
    dup2(console, 0);
    dup2(console, 1);
    if (access("/button", F_OK) == 0) {
        wait_for_button();
        printf("init: powering off\n");
        fflush(stdout);
        tcdrain(1);
        reboot(RB_POWER_OFF);
    }
    if (access("/echo", F_OK) == 0)
        echo();
    if (access("/clocks", F_OK) == 0)
        watch_clocks();
    if (access("/verify", F_OK) == 0)
        verify();
    if (access("/rescan", F_OK) == 0) {
        mount("sysfs", "/sys", "sysfs", 0, 0);
        check_second_disk("at boot");
        put("/sys/block/vdb/device/../remove");
        put("/sys/bus/pci/rescan");
        check_second_disk("after its function was removed");
        put("/sys/block/vdb/device/../../remove");
        put("/sys/bus/pci/rescan");
        check_second_disk("after its port was removed");
    }
    int in = open("/from-host", O_RDONLY);
    ssize_t len = read(in, buffer, sizeof(buffer));
    int out = open("/from-guest", O_WRONLY | O_CREAT, 0644);
    ssize_t written = write(out, buffer, len);
    int synced = fsync(out);
    sync();
    printf("init: read %zd, wrote %zd, fsync %d\n", len, written, synced);
    fflush(stdout);
    tcdrain(1);
    if (access("/spin", F_OK) == 0) {
        printf("init: writing until stopped\n");
        fflush(stdout);
        for (;;) {
            pwrite(out, buffer, len, 0);
            fsync(out);
        }
    }
    reboot(RB_AUTOBOOT);
    return 0;
}
