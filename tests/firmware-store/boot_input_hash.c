/* Actual C wrapper/helper with argument, context and output-ownership checks,
 * and a known-answer digest from the production SHA-256.
 * This does not validate firmware application, kernel locking or hardware. */
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define module_param(name, type, mode) _Static_assert((mode) == 0444, "read-only option")
#define MODULE_PARM_DESC(name, description)

static bool process = true;
static bool nv_rs_clock_store_process_context(void) { return process; }

#include "boot_input_hash_production.inc"

static void reset(void)
{
    process = true;
}

static void refused(const void *input, size_t size, int expected)
{
    u8 output[34], original[34];
    memset(output, 0xa5, sizeof(output));
    memcpy(original, output, sizeof(output));
    assert(nv_rs_boot_input_sha256(input, size, output + 1) == expected);
    assert(memcmp(output, original, sizeof(output)) == 0);
}

int main(void)
{
    u8 input[32], original[32], output[34];
    /* FIPS 180-4 example vector: SHA-256("abc"). */
    static const u8 abc[3] = { 'a', 'b', 'c' };
    static const u8 abc_digest[32] = {
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea,
        0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
        0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c,
        0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
    };
    void *large;

    memset(input, 0x53, sizeof(input));
    memcpy(original, input, sizeof(input));
    assert(!nv_rs_preserve_tu106_bar1());
    preserve_tu106_bar1 = true;
    assert(nv_rs_preserve_tu106_bar1());
    preserve_tu106_bar1 = false;
    assert(!nv_rs_preserve_tu106_bar1());
    reset();
    refused(NULL, 1, -EINVAL);
    refused(input, 0, -EINVAL);
    refused(input, 64 * 1024 * 1024 + 1, -EINVAL);
    refused(input, SIZE_MAX, -EINVAL);
    assert(nv_rs_boot_input_sha256(input, sizeof(input), NULL) == -EINVAL);
    process = false;
    refused(input, sizeof(input), -EWOULDBLOCK);
    refused(NULL, 0, -EINVAL); /* Argument checks precede context. */
    reset();
    memset(output, 0xa5, sizeof(output));
    assert(nv_rs_boot_input_sha256(abc, sizeof(abc), output + 1) == 0);
    assert(output[0] == 0xa5 && output[33] == 0xa5);
    assert(memcmp(output + 1, abc_digest, sizeof(abc_digest)) == 0);
    large = calloc(1, 64 * 1024 * 1024);
    assert(large != NULL);
    assert(nv_rs_boot_input_sha256(large, 64 * 1024 * 1024, output + 1) == 0);
    free(large);
    assert(memcmp(input, original, sizeof(input)) == 0);
    puts("boot input hash: argument/context, option, output and known-answer checks pass");
    return 0;
}
