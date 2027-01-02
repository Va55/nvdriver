#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct device { int unused; };
struct firmware { size_t size; const unsigned char *data; };
static const char *root;
static int private_calls, standard_calls, stock_error, private_error;
static struct firmware storage;

static int load(const struct firmware **firmware, const char *name)
{
    char path[4096];
    FILE *stream;
    long size;
    unsigned char *data;
    int length = snprintf(path, sizeof(path), "%s/%s", root, name);
    if (length < 0 || (size_t)length >= sizeof(path))
        return -ENAMETOOLONG;
    stream = fopen(path, "rb");
    if (!stream)
        return -errno;
    if (fseek(stream, 0, SEEK_END) || (size = ftell(stream)) < 0 ||
        fseek(stream, 0, SEEK_SET)) {
        fclose(stream);
        return -EIO;
    }
    data = malloc(size ? (size_t)size : 1);
    if (!data) {
        fclose(stream);
        return -ENOMEM;
    }
    if (fread(data, 1, (size_t)size, stream) != (size_t)size) {
        free(data);
        fclose(stream);
        return -EIO;
    }
    fclose(stream);
    storage.size = (size_t)size;
    storage.data = data;
    *firmware = &storage;
    return 0;
}

static int request_firmware(const struct firmware **firmware,
                            const char *name, struct device *device)
{
    char helper_name[1024];
    int error, length;
    (void)device;
    standard_calls++;
    /* The private store is requested through the same API as stock firmware. */
    if (!strncmp(name, "nvdriver/", 9)) {
        private_calls++;
        return private_error ? private_error : load(firmware, name);
    }
    if (stock_error)
        return stock_error;
    error = load(firmware, name);
    if (error != -ENOENT)
        return error;
    /* Model a helper that can supply stock bytes absent from the search path. */
    length = snprintf(helper_name, sizeof(helper_name), "helper/%s", name);
    if (length < 0 || (size_t)length >= sizeof(helper_name))
        return -ENAMETOOLONG;
    return load(firmware, helper_name);
}

#include "../../kernel-open/nvidia/firmware_store.h"

int main(int argc, char **argv)
{
    const struct firmware *firmware = NULL;
    struct device device = {0};
    int error;
    if (argc != 5)
        return 2;
    root = argv[1];
    stock_error = atoi(argv[3]);
    private_error = atoi(argv[4]);
    error = nv_rs_request_gsp_firmware(&firmware, argv[2], &device);
    printf("%d %d %d %zu %d\n", error, private_calls, standard_calls,
           firmware ? firmware->size : 0,
           firmware && firmware->size ? firmware->data[0] : -1);
    if (firmware)
        free((void *)firmware->data);
    return 0;
}
