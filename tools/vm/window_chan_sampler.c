/* Sample the display window-channel PUT/GET registers (BAR0 + 0x690000 + win*0x1000, +0x0/+0x4) through sysfs
 * resource0 and print one line per change: "<CLOCK_MONOTONIC ns> win put get". Usage: window_chan_sampler <bdf> <seconds>
 * Guest-only (VFIO VM), NvDisplay boards (NVC37x+, Volta and later) only: on EVO or display-less GPUs this offset is not
 * the window-channel user area. It reads BAR0 in a tight loop on purpose, to catch sub-millisecond PUT != GET. */
#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/mman.h>
#include <unistd.h>

#define WIN_BASE 0x690000UL
#define BAR_MAP_BYTES 0x700000UL
#define WINS 4

static int normalize_bdf(const char *s, char out[17])
{
	size_t i, domain;
	const char *suffix;

	if (!s)
		return 0;
	domain = strspn(s, "0123456789abcdefABCDEF");
	if (domain < 4 || domain > 8)
		return 0;
	suffix = s + domain;
	if (strlen(suffix) != 8 || suffix[0] != ':' || suffix[3] != ':' || suffix[6] != '.')
		return 0;
	for (i = 0; i < domain + 8; i++) {
		if (i != domain && i != domain + 3 && i != domain + 6 &&
		    !isxdigit((unsigned char)s[i]))
			return 0;
		out[i] = (char)tolower((unsigned char)s[i]);
	}
	out[i] = '\0';
	return (suffix[4] == '0' || suffix[4] == '1') && suffix[7] >= '0' && suffix[7] <= '7';
}

int main(int argc, char **argv)
{
	char bdf[17];
	char path[128];
	struct timespec t0, t;
	uint32_t last[WINS][2];
	volatile uint32_t *bar;
	long secs, w;
	char *end;
	int fd, n, rc = 0;

	if (argc != 3) {
		fprintf(stderr, "usage: %s <bdf> <seconds>\n", argv[0]);
		return 2;
	}
	if (!normalize_bdf(argv[1], bdf)) {
		fprintf(stderr, "bad bdf: %s\n", argv[1]);
		return 2;
	}
	n = snprintf(path, sizeof(path), "/sys/bus/pci/devices/%s/resource0", bdf);
	if (n < 0 || (size_t)n >= sizeof(path)) {
		fprintf(stderr, "bdf path too long: %s\n", argv[1]);
		return 2;
	}
	errno = 0;
	secs = strtol(argv[2], &end, 10);
	if (errno != 0 || *argv[2] == '\0' || *end || secs <= 0 || secs > 86400) {
		fprintf(stderr, "bad duration: %s\n", argv[2]);
		return 2;
	}
	fd = open(path, O_RDONLY | O_SYNC);
	if (fd < 0) {
		perror(path);
		return 1;
	}
	bar = mmap(NULL, BAR_MAP_BYTES, PROT_READ, MAP_SHARED, fd, 0);
	if (bar == MAP_FAILED) {
		perror("mmap");
		close(fd);
		return 1;
	}
	clock_gettime(CLOCK_MONOTONIC, &t0);
	for (w = 0; w < WINS; w++)
		last[w][0] = last[w][1] = 0x5a5a5a5a;
	setvbuf(stdout, NULL, _IOFBF, 1 << 16);
	for (;;) {
		clock_gettime(CLOCK_MONOTONIC, &t);
		if ((t.tv_sec - t0.tv_sec) * 1000000000LL + (t.tv_nsec - t0.tv_nsec) >= secs * 1000000000LL)
			break;
		for (w = 0; w < WINS; w++) {
			uint32_t put = bar[(WIN_BASE + w * 0x1000) / 4], get = bar[(WIN_BASE + w * 0x1000 + 4) / 4];

			if (put != last[w][0] || get != last[w][1]) {
				/* stamp right after the read, not with the loop's earlier time, which a flush stall makes stale */
				clock_gettime(CLOCK_MONOTONIC, &t);
				last[w][0] = put; last[w][1] = get;
				printf("%lld %ld %08x %08x\n",
				       (long long)t.tv_sec * 1000000000LL + t.tv_nsec, w, put, get);
				if (fflush(stdout)) {
					rc = 1;
					goto out;
				}
			}
		}
	}
	if (fflush(stdout))
		rc = 1;
out:
	munmap((void *)(uintptr_t)bar, BAR_MAP_BYTES);
	close(fd);
	return rc;
}
