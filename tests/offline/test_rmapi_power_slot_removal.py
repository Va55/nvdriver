"""Check both removal phases at the C and Rust entrypoint boundary."""

import re
import subprocess
import tempfile
import unittest

if __package__:
    from .test_drm_master_lifecycle import cc_cmd
    from .test_rmapi_workqueues import ROOT, function
else:
    from test_drm_master_lifecycle import cc_cmd
    from test_rmapi_workqueues import ROOT, function


class PowerSlotRemovalTests(unittest.TestCase):
    def test_platform_removal_releases_under_lock_after_draining_starts(self):
        remove = function("rmapi_node.c", "nv_rs_rmapi_node_gpu_remove_dev")
        release = "nv_rs_rmapi_gpu_release_power_slot(remove_gpu_id);"
        self.assertIn("if (!pdev)\n        " + release, remove)
        self.assertEqual(remove.count(release), 1)
        drain = remove.index("nv_rs_rmapi_drain_starts(minor);")
        join = remove.index("nv_rs_gpu_owner_runtime_stop_detail(owner,")
        reacquire = remove.rindex("nv_rs_rmapi_lock_acquire();", 0, remove.index(release))
        unlock = remove.index("nv_rs_rmapi_node_unlock();", reacquire)
        self.assertLess(drain, join)
        self.assertLess(join, reacquire)
        self.assertLess(remove.index(release), unlock)
        self.assertLess(remove.index(release), remove.index("if (stop_err == 0)"))

    def test_pci_removal_releases_once_after_the_final_join(self):
        remove = function("pci_driver.c", "nv_rs_remove")
        release = "nv_rs_rmapi_node_release_power_slot(gpu_id);"
        self.assertEqual(remove.count(release), 1)
        self.assertLess(remove.index("nv_rs_rmapi_node_gpu_remove(pdev,"), remove.index(release))
        self.assertLess(remove.index("nv_rs_gpu_owner_runtime_stop_detail(owner,"), remove.index(release))
        self.assertLess(remove.index(release), remove.index("if (stop_err)"))
        release_slot = function("rmapi_node.c", "nv_rs_rmapi_node_release_power_slot")
        parts = ("nv_rs_rmapi_lock_acquire();", "nv_rs_rmapi_gpu_release_power_slot(gpu_id);",
                 "nv_rs_rmapi_node_unlock();")
        self.assertEqual(release_slot.count(parts[1]), 1)
        self.assertEqual([release_slot.index(part) for part in parts],
                         sorted(release_slot.index(part) for part in parts))

    def test_failed_add_only_releases_without_a_pci_owner(self):
        rollback = function("rmapi_node.c", "nv_rs_rmapi_gpu_rollback_add_locked")
        calls = (
            "lockdep_assert_held(&nv_rs_rmapi_lock);",
            "nv_rs_rmapi_gpu_remove(",
            "if (!has_owner)\n        nv_rs_rmapi_gpu_release_power_slot(gpu_id);",
        )
        for call in calls:
            self.assertIn(call, rollback)
        positions = [rollback.index(call) for call in calls]
        self.assertEqual(positions, sorted(positions))

        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        add = re.search(r"^int nv_rs_rmapi_node_gpu_add_desc\(.*?^\}", source, re.M | re.S)
        self.assertIsNotNone(add)
        body = add.group()
        call = "nv_rs_rmapi_gpu_rollback_add_locked(&gpu, gpu_id, desc->owner);"
        self.assertEqual(body.count(call), 2)
        self.assertLess(body.index(call), body.index("node->live = true;"))
        _, late_failure = body.split("result = nv_rs_rmapi_gpu_devnode_create(node, desc->dev, minor);\n    if (result) {", 1)
        late_failure = late_failure.split("\n    }", 1)[0]
        parts = ("node->live = false;", call, "nv_rs_rmapi_node_unlock();",
                 "nv_rs_rmapi_drain_starts(minor);", "return result;")
        for part in parts:
            self.assertIn(part, late_failure)
        self.assertEqual([late_failure.index(part) for part in parts],
                         sorted(late_failure.index(part) for part in parts))
        self.assertNotIn("nv_rs_rmapi_gpu_release_power_slot", late_failure)
        drain = function("rmapi_node.c", "nv_rs_rmapi_drain_starts")
        self.assertIn("wait_event(nv_rs_rmapi_owner_wq,", drain)
        self.assertIn("atomic_read(&nv_rs_rmapi_gpu_nodes[minor].runtime_start_users) == 0", drain)

    def test_live_state_releases_with_power_slot_not_inforom_remove(self):
        inforom = (ROOT / "src/nvidia/kernel/rmapi_inforom.rs").read_text()
        inforom_rm = re.search(
            r'pub unsafe extern "C" fn nv_rs_rmapi_gpu_inforom_remove\(.*?^\}',
            inforom,
            re.M | re.S,
        )
        self.assertIsNotNone(inforom_rm)
        self.assertNotIn("release_live_state", inforom_rm.group())

        node_rs = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text()
        release_fn = re.search(
            r'pub extern "C" fn nv_rs_rmapi_gpu_release_power_slot\(.*?^\}',
            node_rs,
            re.M | re.S,
        )
        self.assertIsNotNone(release_fn)
        body = release_fn.group()
        call = "release_live_state(gpu_id);"
        self.assertEqual(body.count(call), 1)
        self.assertLess(body.index(call), body.index("power_limit_slot(gpu_id, false)"))
        production = re.sub(r"^#\[test\]\nfn .*?^\}", "", node_rs, flags=re.MULTILINE | re.DOTALL)
        self.assertEqual(production.count("release_live_state("), 2)

    def test_minor_stays_reserved_until_drain_and_teardown_finish(self):
        reserve = "nv_rs_rmapi_reserved_minors |= 1u << (unsigned int)minor;"
        release = "nv_rs_rmapi_release_minor(minor);"

        remove = function("rmapi_node.c", "nv_rs_rmapi_node_gpu_remove_dev")
        self.assertIn(
            "minor >= 0 && minor < NV_RS_RMAPI_MAX_GPUS && nv_rs_rmapi_gpu_nodes[minor].live",
            remove[: remove.index(reserve)],
        )
        self.assertEqual(remove.count(reserve), 1)
        self.assertEqual(remove.count(release), 1)
        first_unlock = remove.index("nv_rs_rmapi_node_unlock();")
        self.assertLess(remove.index(reserve), first_unlock)
        for step in (
            "nv_rs_rmapi_drain_starts(minor);",
            "nv_rs_gpu_owner_runtime_stop_detail(owner,",
            "proc_remove(nv_rs_rmapi_gpu_nodes[minor].proc_dir);",
            "device_destroy(nv_rs_compat_class,",
            "nv_rs_rmapi_gpu_devnode_destroy(&nv_rs_rmapi_gpu_nodes[minor], minor);",
        ):
            self.assertLess(remove.index(step), remove.index(release))

        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        add = re.search(r"^int nv_rs_rmapi_node_gpu_add_desc\(.*?^\}", source, re.M | re.S)
        self.assertIsNotNone(add)
        body = add.group()
        sample = body.index("gpu.reserved_minors = nv_rs_rmapi_reserved_minors;")
        self.assertLess(body.index("nv_rs_rmapi_lock_acquire();"), sample)
        self.assertLess(sample, body.index("nv_rs_rmapi_node_unlock();"))
        self.assertLess(
            sample,
            body.index("minor = nv_rs_rmapi_gpu_add(nv_rs_rmapi_state, &gpu);"),
        )
        _, late_failure = body.split("result = nv_rs_rmapi_gpu_devnode_create(node, desc->dev, minor);\n    if (result) {", 1)
        late_failure = late_failure.split("\n    }", 1)[0]
        parts = (
            reserve,
            "nv_rs_rmapi_gpu_rollback_add_locked(&gpu, gpu_id, desc->owner);",
            "nv_rs_rmapi_node_unlock();",
            "nv_rs_rmapi_drain_starts(minor);",
            release,
            "return result;",
        )
        self.assertEqual([late_failure.index(p) for p in parts],
                         sorted(late_failure.index(p) for p in parts))

        rel_fn = function("rmapi_node.c", "nv_rs_rmapi_release_minor")
        rel_parts = (
            "nv_rs_rmapi_lock_acquire();",
            "nv_rs_rmapi_reserved_minors &= ~(1u << (unsigned int)minor);",
            "nv_rs_rmapi_node_unlock();",
        )
        self.assertEqual([rel_fn.index(p) for p in rel_parts],
                         sorted(rel_fn.index(p) for p in rel_parts))

    def test_stale_generation_escapes_do_not_touch_reused_minor(self):
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        intr_fn = re.search(r"^static int nv_rs_rmapi_query_device_intr\(.*?^\}", source, re.M | re.S).group()
        numa_fn = re.search(r"^static int nv_rs_rmapi_set_numa_status\(.*?^\}", source, re.M | re.S).group()
        harness = "\n".join([
            "#include <assert.h>", "#include <stdbool.h>", "#include <stdint.h>", "#include <string.h>",
            "typedef uint8_t u8; typedef uint32_t u32; typedef int32_t s32; typedef uint64_t u64;",
            "#define EINVAL 22", "#define EPERM 1", "#define CAP_SYS_ADMIN 21", "#define NV_RS_RMAPI_MAX_GPUS 4",
            "struct file { void *private_data; };",
            "struct nv_rs_rmapi_file { int gpu; unsigned int generation; };",
            "struct nv_rs_rmapi_gpu_node { bool live; unsigned int generation;",
            "    int (*read32)(void *, u64, u32 *); void *cookie; };",
            "static int nv_rs_rmapi_lock, read_calls, numa_calls; static s32 last_numa = -1;",
            "static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];",
            "static void nv_rs_rmapi_lock_acquire(void) { assert(nv_rs_rmapi_lock++ == 0); }",
            "static void mutex_unlock(int *l) { assert(--(*l) == 0); }",
            "static bool capable(int cap) { (void)cap; return true; }",
            "static bool nv_rs_gpu_slot_is_live_gen(u32 m, u32 g) {",
            "    assert(nv_rs_rmapi_lock == 1);",
            "    return m < NV_RS_RMAPI_MAX_GPUS && nv_rs_rmapi_gpu_nodes[m].live &&",
            "           nv_rs_rmapi_gpu_nodes[m].generation == g; }",
            "static bool nv_rs_gpu_slot_set_numa(u32 m, s32 st) {",
            "    (void)m; assert(nv_rs_rmapi_lock == 1); numa_calls++; last_numa = st; return true; }",
            "static int fake_rd(void *c, u64 off, u32 *v) {",
            "    (void)c; assert(off == 0x100 && nv_rs_rmapi_lock == 1); read_calls++; *v = 0x55; return 0; }",
            "static void nv_rs_rmapi_commit_client_vram(void) { assert(nv_rs_rmapi_lock == 1); }",
            function("rmapi_node.c", "nv_rs_rmapi_node_unlock"),
            intr_fn, numa_fn,
            "int main(void) {",
            "    nv_rs_rmapi_gpu_nodes[0] = (struct nv_rs_rmapi_gpu_node){true, 2, fake_rd, NULL};",
            "    struct nv_rs_rmapi_file stale = {0, 1}, live = {0, 2};",
            "    struct file f_stale = {&stale}, f_live = {&live};",
            "    u8 intr_buf[8] = {0xff}; s32 numa = 3;",
            "    assert(nv_rs_rmapi_query_device_intr(&f_stale, intr_buf, 8) == 0);",
            "    assert(read_calls == 0 && intr_buf[0] == 0);",
            "    assert(nv_rs_rmapi_set_numa_status(&f_stale, (const u8 *)&numa, 4) == 0);",
            "    assert(numa_calls == 0 && last_numa == -1);",
            "    assert(nv_rs_rmapi_query_device_intr(&f_live, intr_buf, 8) == 0);",
            "    assert(read_calls == 1 && intr_buf[0] == 0x55);",
            "    assert(nv_rs_rmapi_set_numa_status(&f_live, (const u8 *)&numa, 4) == 0);",
            "    assert(numa_calls == 1 && last_numa == 3);",
            "    return 0; }",
        ])
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = f"{tmp}/t.c", f"{tmp}/t"
            with open(src, "w", encoding="utf-8") as fh:
                fh.write(harness)
            subprocess.run(cc_cmd() + ["-UNDEBUG", "-O2", "-Wall", "-Wextra", src, "-o", exe], check=True, timeout=60)
            subprocess.run([exe], check=True, timeout=60)
