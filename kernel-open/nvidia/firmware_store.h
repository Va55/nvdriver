#ifndef NV_RS_FIRMWARE_STORE_H
#define NV_RS_FIRMWARE_STORE_H

/* The caller supplies the Linux firmware API, or the offline fixture's API. */
static int nv_rs_request_gsp_firmware(const struct firmware **firmware,
                                    const char *name, struct device *device)
{
    const char *relative, *basename;
    char private_name[256];
    int length, error;

    if (strncmp(name, "nvidia/", 7))
        return request_firmware(firmware, name, device);
    relative = name + 7;
    basename = strchr(relative, '/');
    if (relative[0] < '0' || relative[0] > '9' || !basename ||
        (strcmp(basename + 1, "gsp_tu10x.bin") &&
         strcmp(basename + 1, "gsp_ga10x.bin")))
        return request_firmware(firmware, name, device);

    /* Preserve the complete stock lookup, including its userspace helper. */
    error = request_firmware(firmware, name, device);
    if (error != -ENOENT)
        return error;
    length = snprintf(private_name, sizeof(private_name), "nvdriver/%s", relative);
    if (length < 0 || (size_t)length >= sizeof(private_name))
        return -ENAMETOOLONG;
    return request_firmware(firmware, private_name, device);
}

#endif
