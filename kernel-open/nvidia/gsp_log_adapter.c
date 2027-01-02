// SPDX-License-Identifier: MIT
/*
 * debugfs view of GSP-RM's own log: /sys/kernel/debug/nvidia_rs/<bdf>/gsp_logs streams every live
 * LibOS log ring (LOGINIT, LOGRM, ...) as Rust lays it out (Ga10xGsp::log_read). GSP keeps writing
 * the rings whether or not anyone reads, so reading costs nothing until a file is opened, and the
 * kernel log stays free of per-frame records. tools/gsp_log_decode.py turns the stream into records.
 *
 * Beside it, writing 1 to end_programs ends the GPU work of every program without a reset of the GPU
 * (-ENODEV on a GPU without GSP-RM).
 */
#include <linux/debugfs.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/uaccess.h>

#include "entry_gate.h"
#include "gsp_log_adapter.h"

extern void nv_rs_rmapi_node_lock(void);
extern void nv_rs_rmapi_node_unlock(void);
extern ssize_t nv_rs_ga10x_gsp_log_read(u32 gpu_id, u64 off, u8 *dst, size_t len, u32 *layout);
extern int nv_rs_ga10x_end_programs(u32 gpu_id);

#define NV_RS_GSP_LOG_CHUNK (64u * 1024u)

static DEFINE_MUTEX(nv_rs_gsp_log_lock);
static struct dentry *nv_rs_gsp_log_root;
static unsigned int nv_rs_gsp_log_users;

struct nv_rs_log_reader {
	struct mutex lock;
	u32 gpu_id;
	u32 layout;
};

static int nv_rs_log_open(struct inode *inode, struct file *file)
{
	struct nv_rs_log_reader *reader = kzalloc(sizeof(*reader), GFP_KERNEL);

	if (!reader)
		return -ENOMEM;
	mutex_init(&reader->lock);
	reader->gpu_id = (u32)(uintptr_t)inode->i_private;
	file->private_data = reader;
	return 0;
}

static int nv_rs_log_release(struct inode *inode, struct file *file)
{
	kfree(file->private_data);
	return 0;
}

static ssize_t nv_rs_gsp_log_file_read(struct file *file, char __user *ubuf, size_t count,
				       loff_t *ppos)
{
	struct nv_rs_log_reader *reader = file->private_data;
	u32 layout;
	size_t n = min_t(size_t, count, NV_RS_GSP_LOG_CHUNK);
	ssize_t got;
	u8 *buf;

	if (*ppos < 0)
		return -EINVAL;
	if (n == 0)
		return 0;
	buf = kvmalloc(n, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	mutex_lock(&reader->lock);
	layout = reader->layout;
	nv_rs_rmapi_node_lock();
	got = nv_rs_ga10x_gsp_log_read(reader->gpu_id, (u64)*ppos, buf, n, &layout);
	nv_rs_rmapi_node_unlock();
	if (got > 0) {
		if (copy_to_user(ubuf, buf, got))
			got = -EFAULT;
		else {
			reader->layout = layout;
			*ppos += got;
		}
	}
	mutex_unlock(&reader->lock);
	kvfree(buf);
	return got;
}

static const struct file_operations nv_rs_gsp_log_fops = {
	.owner = THIS_MODULE,
	.open = nv_rs_log_open,
	.release = nv_rs_log_release,
	.read = nv_rs_gsp_log_file_read,
	.llseek = default_llseek,
};

static ssize_t nv_rs_end_programs_write(struct file *file, const char __user *ubuf, size_t count,
					loff_t *ppos)
{
	bool on;
	int ret = kstrtobool_from_user(ubuf, count, &on);

	if (ret)
		return ret;
	if (!on)
		return -EINVAL;
	/* not a sleeping enter: removing the file waits for this writer, also while the system sleeps */
	ret = nv_rs_gate_try_enter();
	if (ret)
		return ret;
	nv_rs_rmapi_node_lock();
	ret = nv_rs_ga10x_end_programs((u32)(uintptr_t)file->private_data);
	nv_rs_rmapi_node_unlock();
	nv_rs_gate_exit();
	return ret ? ret : count;
}

static const struct file_operations nv_rs_end_programs_fops = {
	.owner = THIS_MODULE,
	.open = simple_open,
	.write = nv_rs_end_programs_write,
};

void nv_rs_gsp_log_register(struct pci_dev *pdev, u32 gpu_id)
{
	struct dentry *dir;

	mutex_lock(&nv_rs_gsp_log_lock);
	nv_rs_gsp_log_users++;
	/* a failed root is not kept: the next registration tries again */
	if (!nv_rs_gsp_log_root) {
		dir = debugfs_create_dir("nvidia_rs", NULL);
		if (!IS_ERR(dir))
			nv_rs_gsp_log_root = dir;
	}
	if (nv_rs_gsp_log_root) {
		dir = debugfs_create_dir(pci_name(pdev), nv_rs_gsp_log_root);
		debugfs_create_file("gsp_logs", 0400, dir, (void *)(uintptr_t)gpu_id, &nv_rs_gsp_log_fops);
		debugfs_create_file("end_programs", 0200, dir, (void *)(uintptr_t)gpu_id,
				    &nv_rs_end_programs_fops);
	}
	mutex_unlock(&nv_rs_gsp_log_lock);
}

void nv_rs_gsp_log_unregister(struct pci_dev *pdev)
{
	mutex_lock(&nv_rs_gsp_log_lock);
	if (nv_rs_gsp_log_users == 0) {
		mutex_unlock(&nv_rs_gsp_log_lock);
		return;
	}
	if (nv_rs_gsp_log_root) {
		/* debugfs_lookup_and_remove() only exists from 6.0 (and some 5.15 stable releases) */
		struct dentry *dir = debugfs_lookup(pci_name(pdev), nv_rs_gsp_log_root);

		debugfs_remove(dir);
		dput(dir);
	}
	if (--nv_rs_gsp_log_users == 0) {
		debugfs_remove(nv_rs_gsp_log_root);
		nv_rs_gsp_log_root = NULL;
	}
	mutex_unlock(&nv_rs_gsp_log_lock);
}
