/* Standalone C probe for stock nvidia-uvm.ko UVM_INITIALIZE + UVM_REGISTER_GPU
 * on top of nvidia_rs.ko + nvidia_rs_uvm_bridge.ko.
 *
 * Build: cc -O2 -Wall -Wextra tools/stock_uvm_register_probe.c -o target/hardware-hello/stock-uvm-register-probe
 * Run:   target/hardware-hello/stock-uvm-register-probe [/dev/stock-nvidia-uvm]
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define NV_IOCTL_MAGIC 'F'
#define NV_ESC_RM_ALLOC    0x2b
#define NV_ESC_RM_CONTROL  0x2a
#define NV_ESC_RM_FREE     0x29

#define UVM_INITIALIZE     0x30000001U
#define UVM_REGISTER_GPU   37U
#define UVM_UNREGISTER_GPU 38U

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectNew;
    uint32_t hClass;
    uint64_t pAllocParms;
    uint32_t paramsSize;
    uint32_t status;
} nv_rm_alloc_t;

typedef struct {
    uint32_t hClient;
    uint32_t hObject;
    uint32_t cmd;
    uint32_t flags;
    uint64_t params;
    uint32_t paramsSize;
    uint32_t status;
} nv_rm_control_t;

typedef struct {
    uint32_t hRoot;
    uint32_t hObjectParent;
    uint32_t hObjectOld;
    uint32_t status;
} nv_rm_free_t;

typedef struct {
    uint32_t deviceId;
    uint32_t hClientShare;
    uint32_t hTargetClient;
    uint32_t hTargetDevice;
    uint32_t flags;
    uint32_t pad;
    uint64_t vaSpaceSize;
    uint64_t vaStartInternal;
    uint64_t vaLimitInternal;
    uint32_t vaMode;
    uint32_t pad2;
} nv0080_alloc_t;

typedef struct {
    uint32_t subDeviceId;
} nv2080_alloc_t;

typedef struct {
    uint32_t index;
    uint32_t flags;
    uint32_t length;
    uint8_t  data[256];
} nv2080_gid_info_t;

typedef struct {
    uint64_t flags;
    uint32_t rmStatus;
    uint32_t pad;
} uvm_init_params_t;

typedef struct {
    uint8_t  gpu_uuid[16];
    uint8_t  numaEnabled;
    uint8_t  pad0[3];
    int32_t  numaNodeId;
    int32_t  rmCtrlFd;
    uint32_t hClient;
    uint32_t hSmcPartRef;
    uint32_t rmStatus;
} uvm_register_gpu_params_t;

typedef struct {
    uint8_t  gpu_uuid[16];
    uint32_t rmStatus;
} uvm_unregister_gpu_params_t;

static int rm_alloc(int ctl, uint32_t root, uint32_t parent, uint32_t obj,
                    uint32_t cls, void *parms, uint32_t sz, uint32_t *out_obj)
{
    nv_rm_alloc_t req;
    memset(&req, 0, sizeof(req));
    req.hRoot = root;
    req.hObjectParent = parent;
    req.hObjectNew = obj;
    req.hClass = cls;
    req.pAllocParms = (uint64_t)(uintptr_t)parms;
    req.paramsSize = sz;
    if (ioctl(ctl, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_ALLOC, nv_rm_alloc_t), &req) < 0) {
        fprintf(stderr, "RM_ALLOC(0x%x) ioctl failed: %s\n", cls, strerror(errno));
        return -1;
    }
    if (req.status != 0) {
        fprintf(stderr, "RM_ALLOC(0x%x) status=0x%x\n", cls, req.status);
        return -1;
    }
    if (out_obj)
        *out_obj = req.hObjectNew;
    return 0;
}

static int hex_nibble(unsigned char c)
{
    if (c >= '0' && c <= '9') return (int)(c - '0');
    if (c >= 'a' && c <= 'f') return (int)(c - 'a' + 10);
    if (c >= 'A' && c <= 'F') return (int)(c - 'A' + 10);
    return -1;
}

static int parse_gid_uuid(const uint8_t *data, size_t data_len, uint8_t out_uuid[16])
{
    memset(out_uuid, 0, 16);
    if (data_len >= 4 && memcmp(data, "GPU-", 4) == 0) {
        size_t pos = 4;
        int out_i = 0;
        while (pos < data_len && data[pos] != '\0' && out_i < 16) {
            if (data[pos] == '-') {
                pos++;
                continue;
            }
            if (pos + 1 >= data_len || data[pos + 1] == '\0')
                return -1;
            int hi = hex_nibble(data[pos]);
            int lo = hex_nibble(data[pos + 1]);
            if (hi < 0 || lo < 0)
                return -1;
            out_uuid[out_i++] = (uint8_t)((hi << 4) | lo);
            pos += 2;
        }
        return (out_i == 16 && (pos == data_len || data[pos] == '\0')) ? 0 : -1;
    }
    if (data_len < 16)
        return -1;
    memcpy(out_uuid, data, 16);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc > 2 || (argc == 2 && (argv[1][0] == '-' || argv[1][0] == '\0'))) {
        fprintf(stderr, "usage: %s [/dev/stock-nvidia-uvm]\n", argv[0]);
        return 2;
    }
    const char *uvm_path = (argc > 1) ? argv[1] : "/dev/stock-nvidia-uvm";
    int ctl = -1, gpu_fd = -1, uvm = -1;
    uint32_t hClient = 0;
    int ret = 0;

    ctl = open("/dev/nvidiactl", O_RDWR);
    if (ctl < 0) {
        perror("open /dev/nvidiactl");
        return 1;
    }
    /* Opening /dev/nvidia0 activates GV100 and registers its fuse-derived UUID. */
    gpu_fd = open("/dev/nvidia0", O_RDWR);
    if (gpu_fd < 0) {
        perror("open /dev/nvidia0");
        ret = 1;
        goto cleanup;
    }

    if (rm_alloc(ctl, 0, 0, 0, 0x0041, NULL, 0, &hClient) != 0) {
        ret = 2;
        goto cleanup;
    }

    nv0080_alloc_t dev_p;
    memset(&dev_p, 0, sizeof(dev_p));
    dev_p.deviceId = 0;
    uint32_t hDevice = 0x80000001U;
    if (rm_alloc(ctl, hClient, hClient, hDevice, 0x0080, &dev_p, sizeof(dev_p), NULL) != 0) {
        ret = 3;
        goto cleanup;
    }

    nv2080_alloc_t sub_p;
    memset(&sub_p, 0, sizeof(sub_p));
    sub_p.subDeviceId = 0;
    uint32_t hSubdev = 0x20800001U;
    if (rm_alloc(ctl, hClient, hDevice, hSubdev, 0x2080, &sub_p, sizeof(sub_p), NULL) != 0) {
        ret = 4;
        goto cleanup;
    }

    nv2080_gid_info_t gid;
    memset(&gid, 0, sizeof(gid));
    gid.index = 0;
    gid.flags = 0x0; /* ASCII "GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx" or binary */
    gid.length = sizeof(gid.data);
    nv_rm_control_t ctrl;
    memset(&ctrl, 0, sizeof(ctrl));
    ctrl.hClient = hClient;
    ctrl.hObject = hSubdev;
    ctrl.cmd = 0x2080014aU; /* NV2080_CTRL_CMD_GPU_GET_GID_INFO */
    ctrl.params = (uint64_t)(uintptr_t)&gid;
    ctrl.paramsSize = sizeof(gid);
    int gid_io_rc = ioctl(ctl, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_CONTROL, nv_rm_control_t), &ctrl);
    if (gid_io_rc < 0 || ctrl.status != 0) {
        fprintf(stderr, "GET_GID_INFO failed: errno=%d status=0x%x\n",
                (gid_io_rc < 0 ? errno : 0), ctrl.status);
        ret = 5;
        goto cleanup;
    }

    uint8_t uuid_bin[16];
    size_t gid_len = gid.length < sizeof(gid.data) ? (size_t)gid.length : sizeof(gid.data);
    if (parse_gid_uuid(gid.data, gid_len, uuid_bin) != 0) {
        fprintf(stderr, "GET_GID_INFO returned malformed/truncated UUID (length=%u)\n", gid.length);
        ret = 5;
        goto cleanup;
    }

    printf("GPU0 UUID (bin): ");
    for (int i = 0; i < 16; i++)
        printf("%02x", uuid_bin[i]);
    printf("\n");
    fflush(stdout);

    uvm = open(uvm_path, O_RDWR);
    if (uvm < 0) {
        fprintf(stderr, "open %s failed: %s\n", uvm_path, strerror(errno));
        ret = 6;
        goto cleanup;
    }

    uvm_init_params_t init_p;
    memset(&init_p, 0, sizeof(init_p));
    int rc = ioctl(uvm, UVM_INITIALIZE, &init_p);
    printf("UVM_INITIALIZE: rc=%d errno=%d rmStatus=0x%x\n", rc, (rc < 0 ? errno : 0), init_p.rmStatus);
    fflush(stdout);
    if (rc < 0 || init_p.rmStatus != 0) {
        ret = 7;
        goto cleanup;
    }

    uvm_register_gpu_params_t reg_p;
    memset(&reg_p, 0, sizeof(reg_p));
    memcpy(reg_p.gpu_uuid, uuid_bin, 16);
    reg_p.rmCtrlFd = -1;
    rc = ioctl(uvm, UVM_REGISTER_GPU, &reg_p);
    printf("UVM_REGISTER_GPU: rc=%d errno=%d rmStatus=0x%x numaEnabled=%u numaNodeId=%d\n",
           rc, (rc < 0 ? errno : 0), reg_p.rmStatus, reg_p.numaEnabled, reg_p.numaNodeId);
    fflush(stdout);

    if (rc != 0 || reg_p.rmStatus != 0) {
        ret = 8;
        goto cleanup;
    }

    uvm_unregister_gpu_params_t unreg_p;
    memset(&unreg_p, 0, sizeof(unreg_p));
    memcpy(unreg_p.gpu_uuid, uuid_bin, 16);
    int urc = ioctl(uvm, UVM_UNREGISTER_GPU, &unreg_p);
    printf("UVM_UNREGISTER_GPU: rc=%d errno=%d rmStatus=0x%x\n",
           urc, (urc < 0 ? errno : 0), unreg_p.rmStatus);
    fflush(stdout);
    if (urc != 0 || unreg_p.rmStatus != 0)
        ret = 9;

cleanup:
    if (uvm >= 0)
        close(uvm);
    if (hClient != 0) {
        nv_rm_free_t fr;
        memset(&fr, 0, sizeof(fr));
        fr.hRoot = hClient;
        fr.hObjectParent = hClient;
        fr.hObjectOld = hClient;
        int frc = ioctl(ctl, _IOWR(NV_IOCTL_MAGIC, NV_ESC_RM_FREE, nv_rm_free_t), &fr);
        if (frc < 0 || fr.status != 0) {
            fprintf(stderr, "RM_FREE(0x%x) failed: errno=%d status=0x%x\n",
                    hClient, (frc < 0 ? errno : 0), fr.status);
            if (ret == 0)
                ret = 10;
        }
    }
    if (gpu_fd >= 0)
        close(gpu_fd);
    if (ctl >= 0)
        close(ctl);
    return ret;
}
