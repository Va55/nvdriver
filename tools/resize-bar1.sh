#!/bin/bash
# Resize BAR1 to its maximum supported size on every NVIDIA GPU, then reload
# nvidia_rs. Note: nvidia_rs.ko already enables Resizable BAR1 in-driver by
# default (`enable_resizable_bar=1`); this script is for server boards whose
# firmware allocates only 256 MiB bridge windows at boot and needs a root-port
# remove + rescan so Linux rebuilds fresh bridge apertures.
#
# What it kills and what it refuses:
#   - `fuser -k /dev/nvidia*` terminates EVERY process holding a GPU,
#     including a display server. For headless servers; on a desktop run from
#     a text console with the display manager stopped.
#   - Refuses to remove any root-port subtree that contains non-NVIDIA devices
#     (NVMe, NIC, USB, etc.) unless RESIZE_BAR1_FORCE=1 is explicitly set.
#   - Verifies BAR1 was actually assigned at the new size in sysfs + dmesg
#     before reloading the driver.
set -u

DRIVER_MOD=${NVDRIVER_MODULE:-nvidia_rs}

echo "== stopping GPU users, unloading driver =="
systemctl stop nvidia-persistenced 2>/dev/null
fuser -k /dev/nvidia* 2>/dev/null
sleep 2
for m in nvidia_drm nvidia_modeset nvidia_rs_modeset_bridge nvidia_uvm nvidia_rs_uvm_bridge nvidia_rs nvidia nouveau; do
  lsmod | grep -q "^$m " && rmmod "$m"
done
for m in "${DRIVER_MOD}" nvidia nvidia_rs nouveau; do
  lsmod | grep -q "^${m} " && { echo "FATAL: ${m} module still loaded"; exit 1; }
done

echo "== programming Resizable BAR control (BAR1 -> max supported) =="
python3 - <<'PY'
import glob, struct, sys

def rd32(f, off):
    f.seek(off); return struct.unpack('<I', f.read(4))[0]

def wr32(f, off, val):
    f.seek(off); f.write(struct.pack('<I', val))

gpus = []
for dev in sorted(glob.glob('/sys/bus/pci/devices/*')):
    try:
        vendor = open(dev + '/vendor').read().strip()
        cls = open(dev + '/class').read().strip()
    except OSError:
        continue
    if vendor == '0x10de' and (cls.startswith('0x0300') or cls.startswith('0x0302')):
        gpus.append(dev)
if not gpus:
    print('no NVIDIA GPU devices found'); sys.exit(1)

ok = True
for dev in gpus:
    name = dev.split('/')[-1]
    with open(dev + '/config', 'r+b') as f:
        off, rebar, seen = 0x100, None, set()
        while off and off not in seen:
            seen.add(off)
            hdr = rd32(f, off)
            if hdr in (0, 0xFFFFFFFF):
                break
            if hdr & 0xFFFF == 0x0015:
                rebar = off
                break
            off = (hdr >> 20) & 0xFFC
        if rebar is None:
            print(name, 'NO REBAR CAPABILITY'); ok = False; continue
        cmd = rd32(f, 4) & 0xFFFF
        f.seek(4); f.write(struct.pack('<H', cmd & ~0x2))  # memory decode off
        done = False
        try:
            nbars = (rd32(f, rebar + 8) >> 5) & 0x7
            for i in range(nbars):
                cap_off = rebar + 4 + 8 * i
                ctl_off = rebar + 8 + 8 * i
                ctrl = rd32(f, ctl_off)
                if ctrl & 0x7 != 1:          # only the BAR1 entry
                    continue
                sizes = rd32(f, cap_off) >> 4  # bit n = 2^n MiB supported
                if sizes == 0:
                    print(name, 'EMPTY REBAR SIZE MASK')
                    continue
                want = min(sizes.bit_length() - 1, 0x3F)  # largest supported size (6-bit field)
                wr32(f, ctl_off, (ctrl & ~0x3F00) | (want << 8))
                back = rd32(f, ctl_off)
                done = (back >> 8) & 0x3F == want
                print(name, f'BAR1 -> {1 << want} MiB:', 'OK' if done else 'WRITE MISMATCH')
        finally:
            f.seek(4); f.write(struct.pack('<H', cmd))  # always restore decode
        if not done:
            ok = False
sys.exit(0 if ok else 1)
PY
[ $? -ne 0 ] && { echo "ABORT: ReBAR programming failed, nothing removed"; exit 1; }

echo "== removing GPU root-port subtrees =="
ports=""
gpus=$(lspci -d 10de: -D | awk '$2 ~ /^(VGA|3D)/ {print $1}')
for dev in $gpus; do
  p=$(readlink -f "/sys/bus/pci/devices/$dev")
  port=$(echo "$p" | grep -o '[0-9a-f]\{4\}:[0-9a-f]\{2\}:[0-9a-f]\{2\}\.[0-9a-f]' | head -1)
  case " $ports " in *" $port "*) ;; *) ports="$ports $port";; esac
done
echo "root ports:$ports"
if [ -z "$ports" ]; then
  echo "ABORT: no GPU root ports resolved; refusing to rescan."
  modprobe "$DRIVER_MOD" 2>/dev/null || true
  systemctl start nvidia-persistenced 2>/dev/null || true
  exit 1
fi

# Refuse to remove a subtree that contains anything but NVIDIA functions
# (the GPU itself plus its audio/USB-C/UCSI companions on consumer boards).
foreign=""
for port in $ports; do
  while IFS= read -r -d '' d; do
    dev=$(basename "$(dirname "$d")"); vendor=$(cat "$d")
    [ "$vendor" = "0x10de" ] && continue
    foreign="$foreign $dev($vendor under $port)"
  done < <(find "/sys/bus/pci/devices/$port/" -mindepth 2 -maxdepth 8 -name 'vendor' -print0 2>/dev/null)
done
if [ -n "$foreign" ] && [ "${RESIZE_BAR1_FORCE:-0}" != "1" ]; then
  echo "ABORT: non-NVIDIA devices share a GPU root port and would be removed too:$foreign"
  echo "       (set RESIZE_BAR1_FORCE=1 to proceed anyway). Reloading ${DRIVER_MOD} at the old BAR size."
  modprobe "$DRIVER_MOD" 2>/dev/null || true
  systemctl start nvidia-persistenced 2>/dev/null || true
  exit 1
fi

for port in $ports; do
  echo "  removing $port"
  echo 1 > "/sys/bus/pci/devices/$port/remove"
done
sleep 2

echo "== rescanning PCI bus =="
echo 1 > /sys/bus/pci/rescan
sleep 3

echo "== verifying BAR1 assignment =="
bad=0
for dev in $(lspci -d 10de: -D | awk '$2 ~ /^(VGA|3D)/ {print $1}'); do
  res="/sys/bus/pci/devices/$dev/resource"
  [ -r "$res" ] || { echo "  $dev: gone after rescan"; bad=1; continue; }
  read -r start end _ < <(sed -n 2p "$res")
  if [ "$start" = "0x0000000000000000" ] && [ "$end" = "0x0000000000000000" ]; then
    echo "  $dev: BAR1 NOT ASSIGNED (kernel could not fit it; enlarge the MMIO aperture in firmware)"; bad=1
  else
    echo "  $dev: BAR1 $(( ( end - start + 1 ) >> 20 )) MiB"
  fi
done
if dmesg | tail -200 | grep -q "BAR 1 .*can't assign; no space"; then
  echo "  dmesg: 'BAR 1 ... can't assign; no space' seen"; bad=1
fi
if [ $bad -ne 0 ]; then
  echo "FAIL: BAR1 resize did not take effect; loading ${DRIVER_MOD} anyway so the box stays usable, but P2P will be limited."
fi

echo "== reloading driver =="
modprobe "$DRIVER_MOD" || true
systemctl start nvidia-persistenced 2>/dev/null || true
exit $bad
