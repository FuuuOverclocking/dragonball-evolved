#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <linux/fs.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

/* Only PID 1 may mount filesystems or power off; --self-test is host-safe. */
#define RAM_SIZE (1024U * 1024U)
#define RECORD_SIZE 4096U
#define RECORD_OFFSET 4096
#define MAX_SLEEP_MS UINT64_C(10000)
#define NS_PER_MS UINT64_C(1000000)
#define NS_PER_SECOND UINT64_C(1000000000)

struct guest_state {
    uint64_t counter;
    uint64_t writes;
    uint64_t seed;
    /* This lower bound is checkpointed with the guest's execution branch. */
    uint64_t last_clock_ns;
    volatile uint8_t *ram;
    int disk;
    bool read_only;
};

static uint64_t hash_bytes(const volatile uint8_t *bytes, size_t size)
{
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t i = 0; i < size; i++) {
        hash ^= bytes[i];
        hash *= UINT64_C(1099511628211);
    }
    return hash;
}

static void fill_ram(struct guest_state *state, uint64_t seed)
{
    state->seed = seed;
    for (size_t i = 0; i < RAM_SIZE; i++)
        state->ram[i] = (uint8_t)((seed + i * UINT64_C(17)) ^ (i >> 8));
}

static bool parse_number(const char *text, uint64_t *value)
{
    char *end;
    if (!*text || *text < '0' || *text > '9')
        return false;
    errno = 0;
    unsigned long long parsed = strtoull(text, &end, 10);
    if (errno || *end)
        return false;
    *value = (uint64_t)parsed;
    return true;
}

static void make_record(uint8_t *buffer, uint64_t value)
{
    for (size_t i = 0; i < RECORD_SIZE; i++)
        buffer[i] = (uint8_t)(value + i * UINT64_C(29));
    char header[80];
    int length = snprintf(header, sizeof(header), "DBEV1 value=%" PRIu64 "\n", value);
    memcpy(buffer, header, (size_t)length);
}

static int write_record(struct guest_state *state, uint64_t value, uint64_t *hash)
{
    void *buffer = NULL;
    int error = posix_memalign(&buffer, RECORD_SIZE, RECORD_SIZE);
    if (error)
        return error;
    make_record(buffer, value);
    ssize_t size;
    do {
        size = pwrite(state->disk, buffer, RECORD_SIZE, RECORD_OFFSET);
    } while (size < 0 && errno == EINTR);
    error = size < 0 ? errno : size != RECORD_SIZE ? EIO : 0;
    if (!error && fsync(state->disk) < 0)
        error = errno;
    if (!error) {
        state->writes++;
        *hash = hash_bytes(buffer, RECORD_SIZE);
    }
    free(buffer);
    return error;
}

static int read_record(struct guest_state *state, uint64_t *value, uint64_t *hash)
{
    void *buffer = NULL;
    int error = posix_memalign(&buffer, RECORD_SIZE, RECORD_SIZE);
    if (error)
        return error;
    ssize_t size;
    do {
        size = pread(state->disk, buffer, RECORD_SIZE, RECORD_OFFSET);
    } while (size < 0 && errno == EINTR);
    error = size < 0 ? errno : size != RECORD_SIZE ? EIO : 0;
    if (!error) {
        char header[80];
        memcpy(header, buffer, sizeof(header) - 1);
        header[sizeof(header) - 1] = '\0';
        char *newline = strchr(header, '\n');
        if (!newline || strncmp(header, "DBEV1 value=", 12)) {
            error = EILSEQ;
        } else {
            *newline = '\0';
            if (!parse_number(header + 12, value))
                error = EILSEQ;
        }
        if (!error) {
            uint8_t expected[RECORD_SIZE];
            make_record(expected, *value);
            if (memcmp(buffer, expected, RECORD_SIZE))
                error = EILSEQ;
            else
                *hash = hash_bytes(buffer, RECORD_SIZE);
        }
    }
    free(buffer);
    return error;
}

static void print_ram(const struct guest_state *state)
{
    printf("DBEV RAM seed=%" PRIu64 " hash=%016" PRIx64 "\n",
           state->seed, hash_bytes(state->ram, RAM_SIZE));
}

static int read_clock(struct guest_state *state, uint64_t *value)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) < 0)
        return errno;
    uint64_t ns = (uint64_t)now.tv_sec * NS_PER_SECOND + (uint64_t)now.tv_nsec;
    if (ns < state->last_clock_ns)
        return ERANGE;
    state->last_clock_ns = ns;
    *value = ns;
    return 0;
}

static int sleep_milliseconds(struct guest_state *state, uint64_t milliseconds, uint64_t *elapsed)
{
    uint64_t start = 0;
    int error = read_clock(state, &start);
    if (error)
        return error;
    printf("DBEV SLEEP_BEGIN requested_ms=%" PRIu64 "\n", milliseconds);
    fflush(stdout);
    struct timespec remaining = {
        .tv_sec = (time_t)(milliseconds / 1000),
        .tv_nsec = (long)((milliseconds % 1000) * NS_PER_MS),
    };
    while (nanosleep(&remaining, &remaining) < 0) {
        if (errno != EINTR)
            return errno;
    }
    uint64_t end = 0;
    error = read_clock(state, &end);
    if (error)
        return error;
    *elapsed = end - start;
    if (*elapsed < milliseconds * NS_PER_MS)
        return ERANGE;
    printf("DBEV SLEEP_DONE requested_ms=%" PRIu64 " elapsed_ns=%" PRIu64 "\n",
           milliseconds, *elapsed);
    return 0;
}

/* Commands are synchronous. A WRITE reply implies both direct I/O and fsync. */
static bool dispatch(struct guest_state *state, const char *line, bool allow_poweroff)
{
    uint64_t value = 0;
    uint64_t hash = 0;
    int error;
    if (!strcmp(line, "PING")) {
        puts("DBEV PONG");
    } else if (!strcmp(line, "CLOCK")) {
        error = read_clock(state, &value);
        if (error)
            printf("DBEV ERROR clock errno=%d\n", error);
        else
            printf("DBEV CLOCK monotonic_ns=%" PRIu64 "\n", value);
    } else if (!strncmp(line, "SLEEP ", 6) && parse_number(line + 6, &value) &&
               value >= 1 && value <= MAX_SLEEP_MS) {
        uint64_t elapsed = 0;
        error = sleep_milliseconds(state, value, &elapsed);
        if (error)
            printf("DBEV ERROR sleep errno=%d\n", error);
    } else if (!strcmp(line, "COUNTER")) {
        state->counter++;
        printf("DBEV COUNTER value=%" PRIu64 " writes=%" PRIu64 "\n",
               state->counter, state->writes);
    } else if (!strcmp(line, "RAM")) {
        print_ram(state);
    } else if (!strncmp(line, "SETRAM ", 7) && parse_number(line + 7, &value)) {
        fill_ram(state, value);
        print_ram(state);
    } else if (!strncmp(line, "WRITE ", 6) && parse_number(line + 6, &value)) {
        error = write_record(state, value, &hash);
        if (error)
            printf("DBEV WRITE_ERR errno=%d ro=%d\n", error, state->read_only);
        else
            printf("DBEV WRITE value=%" PRIu64 " hash=%016" PRIx64 " writes=%" PRIu64 "\n",
                   value, hash, state->writes);
    } else if (!strcmp(line, "READ")) {
        error = read_record(state, &value, &hash);
        if (error)
            printf("DBEV READ_ERR errno=%d\n", error);
        else
            printf("DBEV READ value=%" PRIu64 " hash=%016" PRIx64 "\n", value, hash);
    } else if (!strcmp(line, "FLUSH")) {
        if (fsync(state->disk) < 0)
            printf("DBEV FLUSH_ERR errno=%d\n", errno);
        else
            puts("DBEV FLUSH OK");
    } else if (!strcmp(line, "POWEROFF") && allow_poweroff) {
        sync();
        puts("DBEV POWEROFF");
        fflush(stdout);
        if (reboot(RB_POWER_OFF) < 0)
            printf("DBEV POWEROFF_ERR errno=%d\n", errno);
        return false;
    } else {
        puts("DBEV ERROR bad-command");
    }
    fflush(stdout);
    return true;
}

static void wait_tick(void)
{
    const struct timespec delay = { .tv_sec = 0, .tv_nsec = 100000000 };
    nanosleep(&delay, NULL);
}

static int open_device(const char *path, int flags)
{
    for (int i = 0; i < 300; i++) {
        int fd = open(path, flags);
        if (fd >= 0 || (errno != ENOENT && errno != ENXIO && errno != ENODEV))
            return fd;
        wait_tick();
    }
    return -1;
}

static bool valid_acpi_table(const char *name)
{
    char path[128];
    snprintf(path, sizeof(path), "/sys/firmware/acpi/tables/%s", name);
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return false;
    uint8_t header[36];
    if (read(fd, header, sizeof(header)) != sizeof(header) || memcmp(header, name, 4)) {
        close(fd);
        return false;
    }
    uint32_t size = (uint32_t)header[4] | ((uint32_t)header[5] << 8) |
                    ((uint32_t)header[6] << 16) | ((uint32_t)header[7] << 24);
    if (size < sizeof(header) || size > 1024U * 1024U) {
        close(fd);
        return false;
    }
    uint8_t sum = 0;
    for (size_t i = 0; i < sizeof(header); i++)
        sum = (uint8_t)(sum + header[i]);
    size -= sizeof(header);
    while (size) {
        uint8_t buffer[4096];
        ssize_t count = read(fd, buffer, size < sizeof(buffer) ? size : sizeof(buffer));
        if (count <= 0) {
            close(fd);
            return false;
        }
        for (ssize_t i = 0; i < count; i++)
            sum = (uint8_t)(sum + buffer[i]);
        size -= (uint32_t)count;
    }
    close(fd);
    return sum == 0;
}

static unsigned int read_pci_id(const char *device, const char *attribute)
{
    char path[256];
    snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/%s", device, attribute);
    FILE *file = fopen(path, "r");
    unsigned int value = 0;
    if (file) {
        if (fscanf(file, "%x", &value) != 1)
            value = 0;
        fclose(file);
    }
    return value;
}

static bool discover_ecam(void)
{
    FILE *file = fopen("/proc/iomem", "r");
    if (!file)
        return false;
    char line[512];
    bool found = false;
    while (fgets(line, sizeof(line), file)) {
        if (strstr(line, "PCI ECAM ") || strstr(line, "PCI MMCONFIG "))
            found = true;
    }
    fclose(file);
    return found;
}

static bool discover_pci(void)
{
    DIR *dir = opendir("/sys/bus/pci/devices");
    if (!dir)
        return false;
    bool block = false;
    bool console = false;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        if (entry->d_name[0] == '.' || read_pci_id(entry->d_name, "vendor") != 0x1af4)
            continue;
        unsigned int id = read_pci_id(entry->d_name, "device");
        char path[512];
        char driver[512];
        snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/driver", entry->d_name);
        ssize_t length = readlink(path, driver, sizeof(driver) - 1);
        if (length < 0)
            continue;
        driver[length] = '\0';
        char *name = strrchr(driver, '/');
        if (!name || strcmp(name + 1, "virtio-pci"))
            continue;
        block |= id == 0x1042 || id == 0x1001;
        console |= id == 0x1043 || id == 0x1003;
        printf("DBEV PCI bdf=%s vendor=1af4 device=%04x driver=virtio-pci\n",
               entry->d_name, id);
    }
    closedir(dir);
    return block && console;
}

static int self_test(void)
{
    char path[] = "/tmp/dbev-init-XXXXXX";
    int fd = mkstemp(path);
    if (fd < 0)
        return 1;
    unlink(path);
    struct guest_state state = { .disk = fd };
    state.ram = mmap(NULL, RAM_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (state.ram == MAP_FAILED || ftruncate(fd, 2 * RECORD_SIZE) < 0)
        return 1;
    uint64_t value = 0;
    uint64_t hash = 0;
    uint64_t read_hash = 0;
    bool ok = parse_number("18446744073709551615", &value) && value == UINT64_MAX;
    const char *bad[] = { "", "-1", "+1", "1x", "1 2", "18446744073709551616" };
    for (size_t i = 0; i < sizeof(bad) / sizeof(bad[0]); i++)
        ok &= !parse_number(bad[i], &value);
    fill_ram(&state, 123);
    uint64_t ram_hash = hash_bytes(state.ram, RAM_SIZE);
    fill_ram(&state, 124);
    ok &= ram_hash != hash_bytes(state.ram, RAM_SIZE);
    fill_ram(&state, 123);
    ok &= ram_hash == hash_bytes(state.ram, RAM_SIZE);
    ok &= write_record(&state, 42, &hash) == 0;
    ok &= read_record(&state, &value, &read_hash) == 0 && value == 42 && hash == read_hash;
    uint8_t corrupt = 0;
    ok &= pwrite(fd, &corrupt, 1, RECORD_OFFSET + RECORD_SIZE - 1) == 1;
    ok &= read_record(&state, &value, &read_hash) == EILSEQ;
    corrupt = (uint8_t)(42 + (RECORD_SIZE - 1) * UINT64_C(29));
    ok &= pwrite(fd, &corrupt, 1, RECORD_OFFSET + RECORD_SIZE - 1) == 1;
    ok &= state.writes == 1;
    dispatch(&state, "PING", false);
    dispatch(&state, "COUNTER", false);
    dispatch(&state, "READ", false);
    dispatch(&state, "RAM", false);
    dispatch(&state, "WRITE -1", false);
    dispatch(&state, "POWEROFF", false);
    uint64_t clock_ns = 0;
    ok &= read_clock(&state, &clock_ns) == 0 && state.last_clock_ns == clock_ns;
    state.last_clock_ns = UINT64_MAX;
    ok &= read_clock(&state, &value) == ERANGE && state.last_clock_ns == UINT64_MAX;
    state.last_clock_ns = clock_ns;
    dispatch(&state, "CLOCK", false);
    dispatch(&state, "CLOCK", false);
    uint64_t elapsed = 0;
    ok &= sleep_milliseconds(&state, 1, &elapsed) == 0 && elapsed >= NS_PER_MS;
    dispatch(&state, "CLOCK", false);
    ok &= state.last_clock_ns >= clock_ns;
    clock_ns = state.last_clock_ns;
    const char *bad_sleep[] = {
        "SLEEP", "SLEEP ", "SLEEP 0", "SLEEP 10001", "SLEEP -1", "SLEEP +1",
        "SLEEP 1x", "SLEEP 1 2", "SLEEP 18446744073709551616",
    };
    for (size_t i = 0; i < sizeof(bad_sleep) / sizeof(bad_sleep[0]); i++) {
        dispatch(&state, bad_sleep[i], false);
        ok &= state.last_clock_ns == clock_ns;
    }
    ok &= state.counter == 1 && state.writes == 1;
    close(fd);
    state.disk = -1;
    ok &= write_record(&state, 99, &hash) == EBADF && state.writes == 1;
    munmap((void *)state.ram, RAM_SIZE);
    puts(ok ? "DBEV SELF_TEST OK" : "DBEV SELF_TEST FAILED");
    return ok ? 0 : 1;
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "--self-test"))
        return self_test();
    if (getpid() != 1) {
        fputs("guest-init must run as PID 1, or with --self-test\n", stderr);
        return 1;
    }
    setvbuf(stdout, NULL, _IONBF, 0);
    mkdir("/dev", 0755);
    mkdir("/proc", 0755);
    mkdir("/sys", 0755);
    if (mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) < 0 ||
        mount("proc", "/proc", "proc", 0, NULL) < 0 ||
        mount("sysfs", "/sys", "sysfs", 0, NULL) < 0) {
        dprintf(STDERR_FILENO, "DBEV FATAL mount errno=%d\n", errno);
        goto halted;
    }
    int console = open_device("/dev/hvc0", O_RDWR | O_NOCTTY);
    if (console < 0) {
        dprintf(STDERR_FILENO, "DBEV FATAL hvc0 errno=%d\n", errno);
        goto halted;
    }
    struct termios terminal;
    if (tcgetattr(console, &terminal) < 0)
        goto halted;
    cfmakeraw(&terminal);
    terminal.c_cc[VMIN] = 1;
    terminal.c_cc[VTIME] = 0;
    if (tcsetattr(console, TCSANOW, &terminal) < 0)
        goto halted;
    if (dup2(console, STDIN_FILENO) < 0 || dup2(console, STDOUT_FILENO) < 0 ||
        dup2(console, STDERR_FILENO) < 0)
        goto halted;
    if (console > STDERR_FILENO)
        close(console);
    struct guest_state state = { .disk = open_device("/dev/vda", O_RDWR | O_DIRECT | O_SYNC) };
    if (state.disk < 0 && (errno == EROFS || errno == EACCES)) {
        state.disk = open_device("/dev/vda", O_RDONLY | O_DIRECT);
        state.read_only = true;
    }
    unsigned long long disk_size = 0;
    int read_only = 0;
    if (state.disk < 0 || ioctl(state.disk, BLKGETSIZE64, &disk_size) < 0 ||
        ioctl(state.disk, BLKROGET, &read_only) < 0 || disk_size < 2 * RECORD_SIZE) {
        printf("DBEV FATAL vda errno=%d\n", errno);
        goto halted;
    }
    state.read_only = read_only != 0;
    state.ram = mmap(NULL, RAM_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (state.ram == MAP_FAILED) {
        printf("DBEV FATAL ram errno=%d\n", errno);
        goto halted;
    }
    fill_ram(&state, 0);
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    const char *tables[] = { "DSDT", "FACP", "APIC", "MCFG" };
    for (size_t i = 0; i < sizeof(tables) / sizeof(tables[0]); i++) {
        if (!valid_acpi_table(tables[i])) {
            printf("DBEV FATAL acpi table=%s\n", tables[i]);
            goto halted;
        }
    }
    if (cpus != 2 || !discover_ecam() || !discover_pci()) {
        printf("DBEV FATAL discovery cpus=%ld\n", cpus);
        goto halted;
    }
    printf("DBEV READY cpus=%ld acpi=4 ecam=1 pci=virtio-pci disk=vda bytes=%llu ro=%d\n",
           cpus, disk_size, state.read_only);
    char line[256];
    size_t used = 0;
    bool overflow = false;
    for (;;) {
        unsigned char byte;
        ssize_t count = read(STDIN_FILENO, &byte, 1);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0) {
            wait_tick();
            continue;
        }
        if (byte == '\r')
            continue;
        if (byte == '\n') {
            line[used] = '\0';
            if (overflow)
                puts("DBEV ERROR line-too-long");
            else if (!dispatch(&state, line, true))
                break;
            used = 0;
            overflow = false;
        } else if (!byte || used == sizeof(line) - 1) {
            overflow = true;
        } else if (!overflow) {
            line[used++] = (char)byte;
        }
    }
halted:
    for (;;)
        pause();
}
