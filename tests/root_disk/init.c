/*
 * The only program on the root disk of a test guest: copies /from-host to /from-guest, reports on
 * the console how that went, and reboots.
 *
 * Empty files on the disk ask for more:
 *   /echo    first repeats what is typed on the console, up to a line that says "exit"
 *   /rescan  first removes the second disk and finds it again
 *   /spin    writes to the disk forever instead of rebooting
 *   /verify  first writes to the disk many times, and checks each time what is read back
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <termios.h>
#include <unistd.h>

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

int main(void) {
    mount("devtmpfs", "/dev", "devtmpfs", 0, 0);
    int console = open("/dev/console", O_RDWR);
    dup2(console, 0);
    dup2(console, 1);
    if (access("/echo", F_OK) == 0)
        echo();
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
