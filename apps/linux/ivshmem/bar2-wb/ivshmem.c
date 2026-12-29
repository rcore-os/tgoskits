// SPDX-License-Identifier: GPL-2.0-only
/*
 * Managed-guest write-back BAR2 mapping for the AxVisor ivshmem device.
 *
 * The misc node exposes exactly one mapping: the complete, PCI-allocated BAR2
 * range at offset zero.  On arm64 the normal MAP_SHARED VM_WRITE protection
 * selects Normal Inner Shareable write-back memory through vm_page_prot.
 */

#ifndef CONFIG_ARM64
#error "ivshmem supports AArch64 only"
#endif

#include <linux/errno.h>
#include <linux/fs.h>
#include <linux/kernel.h>
#include <linux/list.h>
#include <linux/log2.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/refcount.h>
#include <linux/slab.h>
#include <linux/types.h>
#include <linux/version.h>

#define TGOS_IVSHMEM_VENDOR_ID 0x1af4
#define TGOS_IVSHMEM_DEVICE_ID 0x1110
#define TGOS_IVSHMEM_CLASS 0xff0000
/* Revision 3 is the only admitted profile; the protocol selects BAR2 policy. */
#define TGOS_IVSHMEM_REVISION 3

#define TGOS_IVSHMEM_BAR2 2
#define TGOS_IVSHMEM_MSIX_BAR 1
#define TGOS_IVSHMEM_PAGE_SIZE 0x1000ULL
#define TGOS_IVSHMEM_MIN_BAR2_SIZE 0x10000ULL
#define TGOS_IVSHMEM_MAX_PAIR_BAR2_SIZE 0x02000000ULL
#define TGOS_IVSHMEM_MAX_LANES_BAR2_SIZE 0x10000000ULL
#define TGOS_IVSHMEM_MAX_PEERS 100

#define TGOS_IVSHMEM_CAP_LENGTH 36
#define TGOS_IVSHMEM_CAP_VERSION 2
/* Little-endian bytes "AXIV". */
#define TGOS_IVSHMEM_CAP_MAGIC 0x56495841U
#define TGOS_IVSHMEM_PROTOCOL_WB 0x4001U
#define TGOS_IVSHMEM_FEATURE_PEER_EPOCH BIT(0)
#define TGOS_IVSHMEM_FEATURE_MESSAGE_LANES BIT(1)
#define TGOS_IVSHMEM_FEATURE_DOORBELL_BITMAP BIT(2)
/* Features every client must observe before admitting the endpoint. */
#define TGOS_IVSHMEM_REQUIRED_FEATURES                                       \
	(TGOS_IVSHMEM_FEATURE_PEER_EPOCH | TGOS_IVSHMEM_FEATURE_DOORBELL_BITMAP)
/* Fixed BAR2-relative base of the host-owned peer epoch table. */
#define TGOS_IVSHMEM_EPOCH_OFFSET 0x200U
/* Smallest page-multiple stride of one message lane, in bytes. */
#define TGOS_IVSHMEM_MIN_LANE_STRIDE 0x2000U
/*
 * MSI-X capability fields relative to the capability header: the message
 * control word, the table window dword, and the PBA window dword. The message
 * control word encodes the vector count as `vectors - 1`, and each window
 * dword holds a BAR-relative offset plus the BAR indicator (BIR).
 */
#define TGOS_IVSHMEM_MSIX_MESSAGE_CONTROL 2
#define TGOS_IVSHMEM_MSIX_TABLE 4
#define TGOS_IVSHMEM_MSIX_PBA 8
#define TGOS_IVSHMEM_MSIX_TABLE_SIZE_MASK 0x7ffU
#define TGOS_IVSHMEM_MSIX_BIR_MASK 0x7U
#define TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK 0xfffffff8U
#define TGOS_IVSHMEM_MSIX_TABLE_ENTRY_SIZE 16U

struct tgos_ivshmem_transport {
	u32 features;
	u32 epoch_offset;
	u32 epoch_stride;
	u32 common_size;
	u32 output_size;
	u32 max_peers;
};

struct tgos_ivshmem_dev;

struct tgos_ivshmem_open {
	struct tgos_ivshmem_dev *dev;
	struct inode *inode;
	struct list_head node;
	bool mapping_revoked;
};

struct tgos_ivshmem_dev {
	struct pci_dev *pdev;
	struct miscdevice misc;
	struct mutex lock;
	struct list_head opens;
	refcount_t refs;
	resource_size_t bar2_start;
	resource_size_t bar2_len;
	char *node_name;
	bool removed;
};

static int tgos_ivshmem_read_le32(struct pci_dev *pdev, int offset, u32 *value)
{
	int ret;

	ret = pci_read_config_dword(pdev, offset, value);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;
	return 0;
}

static bool tgos_ivshmem_epoch_layout_valid(u32 max_peers, u32 offset,
					    u32 stride)
{
	u64 expected_offset;
	u64 state_end;
	u64 epoch_end;

	if (max_peers == 0 || max_peers > TGOS_IVSHMEM_MAX_PEERS)
		return false;

	expected_offset = TGOS_IVSHMEM_EPOCH_OFFSET;
	state_end = (u64)max_peers * sizeof(u32);
	epoch_end = (u64)offset + (u64)(max_peers - 1) * stride + sizeof(u64);

	return offset == expected_offset && stride == sizeof(u64) &&
	       (offset % sizeof(u64)) == 0 && state_end <= offset &&
	       epoch_end <= TGOS_IVSHMEM_PAGE_SIZE;
}

static bool tgos_ivshmem_message_lanes_valid(u32 max_peers, u32 output_size)
{
	u32 peer_lanes;
	u32 lane_stride;

	if (max_peers < 3 || max_peers > TGOS_IVSHMEM_MAX_PEERS)
		return false;
	peer_lanes = max_peers - 1;
	lane_stride = (output_size / peer_lanes) &
		      ~((u32)TGOS_IVSHMEM_PAGE_SIZE - 1);
	if (lane_stride < TGOS_IVSHMEM_MIN_LANE_STRIDE)
		return false;

	/*
	 * The page-multiple stride rule above already implies the advertised
	 * `(max_peers - 1) * 8192 <= output_size` bound, but stating it keeps this
	 * module and the userspace adapter on the same admission rule.
	 */
	return (u64)peer_lanes * TGOS_IVSHMEM_MIN_LANE_STRIDE <= output_size;
}

static bool
tgos_ivshmem_profile_valid(const struct tgos_ivshmem_transport *transport)
{
	u32 features = transport->features;
	u32 max_peers = transport->max_peers;

	if ((features & TGOS_IVSHMEM_REQUIRED_FEATURES) !=
		    TGOS_IVSHMEM_REQUIRED_FEATURES ||
	    max_peers == 0 ||
	    max_peers > TGOS_IVSHMEM_MAX_PEERS ||
	    transport->common_size % TGOS_IVSHMEM_PAGE_SIZE ||
	    transport->output_size == 0 ||
	    transport->output_size % TGOS_IVSHMEM_PAGE_SIZE ||
	    !tgos_ivshmem_epoch_layout_valid(max_peers, transport->epoch_offset,
					     transport->epoch_stride))
		return false;

	if (transport->common_size != 0)
		return false;

	if (max_peers == 2)
		return !(features & TGOS_IVSHMEM_FEATURE_MESSAGE_LANES);

	return (features & TGOS_IVSHMEM_FEATURE_MESSAGE_LANES) &&
	       tgos_ivshmem_message_lanes_valid(max_peers,
						transport->output_size);
}

static int
tgos_ivshmem_transport_capability(struct pci_dev *pdev,
				  struct tgos_ivshmem_transport *transport)
{
	int offset;
	u8 length;
	u8 version;
	u32 magic;
	u32 protocol_and_padding;
	int ret;

	/* The helper performs the bounded standard capability-list walk. */
	offset = pci_find_capability(pdev, PCI_CAP_ID_VNDR);
	if (offset == 0)
		return -ENODEV;
	if (offset + TGOS_IVSHMEM_CAP_LENGTH > PCI_CFG_SPACE_SIZE)
		return -EINVAL;
	ret = pci_read_config_byte(pdev, offset + 2, &length);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;
	ret = pci_read_config_byte(pdev, offset + 3, &version);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;
	if (length != TGOS_IVSHMEM_CAP_LENGTH ||
	    version != TGOS_IVSHMEM_CAP_VERSION)
		return -EINVAL;

	ret = tgos_ivshmem_read_le32(pdev, offset + 4, &magic);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 8, &protocol_and_padding);
	if (ret)
		return ret;
	if (magic != TGOS_IVSHMEM_CAP_MAGIC ||
	    protocol_and_padding != TGOS_IVSHMEM_PROTOCOL_WB)
		return -EINVAL;

	ret = tgos_ivshmem_read_le32(pdev, offset + 12, &transport->features);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 16,
				     &transport->epoch_offset);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 20,
				     &transport->epoch_stride);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 24,
				     &transport->common_size);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 28,
				     &transport->output_size);
	if (ret)
		return ret;
	ret = tgos_ivshmem_read_le32(pdev, offset + 32, &transport->max_peers);
	if (ret)
		return ret;

	return tgos_ivshmem_profile_valid(transport) ? 0 : -EINVAL;
}

static int
tgos_ivshmem_check_msix(struct pci_dev *pdev)
{
	resource_size_t bar_len = pci_resource_len(pdev, TGOS_IVSHMEM_MSIX_BAR);
	unsigned long flags = pci_resource_flags(pdev, TGOS_IVSHMEM_MSIX_BAR);
	u64 table_start;
	u64 table_end;
	u64 pba_start;
	u64 pba_end;
	u32 entries;
	u32 table;
	u32 pba;
	u16 control;
	int offset;
	int ret;

	/*
	 * The kernel owns the MSI-X table and PBA, so this module never maps
	 * BAR1. It still proves the windows the PCI/MSI-X core will program,
	 * because an endpoint whose table or PBA does not sit inside its own BAR
	 * cannot deliver the event vector that drives the doorbell. Both BAR
	 * indicators must select BAR1, the vector count encoded in the message
	 * control word sizes the table and the PBA, and both windows must stay
	 * inside the assigned BAR1 range without overlapping each other.
	 */
	offset = pci_find_capability(pdev, PCI_CAP_ID_MSIX);
	if (offset == 0)
		return -ENODEV;

	ret = pci_read_config_word(pdev,
				   offset + TGOS_IVSHMEM_MSIX_MESSAGE_CONTROL,
				   &control);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;
	ret = pci_read_config_dword(pdev, offset + TGOS_IVSHMEM_MSIX_TABLE,
				    &table);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;
	ret = pci_read_config_dword(pdev, offset + TGOS_IVSHMEM_MSIX_PBA, &pba);
	if (ret != PCIBIOS_SUCCESSFUL)
		return -EIO;

	if ((table & TGOS_IVSHMEM_MSIX_BIR_MASK) != TGOS_IVSHMEM_MSIX_BAR ||
	    (pba & TGOS_IVSHMEM_MSIX_BIR_MASK) != TGOS_IVSHMEM_MSIX_BAR)
		return -EINVAL;

	/* The encoded table size is `vectors - 1`, so the advertised vector
	 * count is always at least one and always sizes a non-empty table. */
	entries = (control & TGOS_IVSHMEM_MSIX_TABLE_SIZE_MASK) + 1U;
	table_start = table & TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK;
	table_end = table_start +
		    (u64)entries * TGOS_IVSHMEM_MSIX_TABLE_ENTRY_SIZE;
	pba_start = pba & TGOS_IVSHMEM_MSIX_WINDOW_OFFSET_MASK;
	pba_end = pba_start + DIV_ROUND_UP((u64)entries, 8U);

	if (!(flags & IORESOURCE_MEM) || (flags & IORESOURCE_UNSET) ||
	    bar_len == 0)
		return -EINVAL;
	if (table_end > (u64)bar_len || pba_end > (u64)bar_len)
		return -EINVAL;
	if (table_start < pba_end && pba_start < table_end)
		return -EINVAL;

	return 0;
}

static int
tgos_ivshmem_check_bar2(struct pci_dev *pdev,
			const struct tgos_ivshmem_transport *transport,
			resource_size_t *start, resource_size_t *len)
{
	resource_size_t bar_start = pci_resource_start(pdev, TGOS_IVSHMEM_BAR2);
	resource_size_t bar_len = pci_resource_len(pdev, TGOS_IVSHMEM_BAR2);
	unsigned long flags = pci_resource_flags(pdev, TGOS_IVSHMEM_BAR2);
	u64 bar2_limit;
	u64 sections_size;

	if (!(flags & IORESOURCE_MEM) || !(flags & IORESOURCE_PREFETCH) ||
	    (flags & IORESOURCE_UNSET))
		return -EINVAL;
	if (bar_start == 0 || bar_len < TGOS_IVSHMEM_MIN_BAR2_SIZE ||
	    !is_power_of_2(bar_len) || (bar_start & (PAGE_SIZE - 1)) ||
	    (bar_len & (PAGE_SIZE - 1)))
		return -EINVAL;
	if (bar_start > (resource_size_t)-1 - (bar_len - 1))
		return -EOVERFLOW;

	bar2_limit =
		(transport->features & TGOS_IVSHMEM_FEATURE_MESSAGE_LANES) ?
			TGOS_IVSHMEM_MAX_LANES_BAR2_SIZE :
			TGOS_IVSHMEM_MAX_PAIR_BAR2_SIZE;
	if (bar_len > bar2_limit)
		return -EINVAL;

	sections_size = TGOS_IVSHMEM_PAGE_SIZE + transport->common_size;
	if (sections_size >
	    U64_MAX - (u64)transport->max_peers * transport->output_size)
		return -EOVERFLOW;
	sections_size += (u64)transport->max_peers * transport->output_size;
	if (sections_size > bar_len)
		return -EINVAL;

	*start = bar_start;
	*len = bar_len;
	return 0;
}

static void tgos_ivshmem_get_device(struct tgos_ivshmem_dev *dev)
{
	refcount_inc(&dev->refs);
}

static void tgos_ivshmem_release_device(struct tgos_ivshmem_dev *dev)
{
	pci_dev_put(dev->pdev);
	kfree(dev->node_name);
	kfree(dev);
}

static void tgos_ivshmem_put_device(struct tgos_ivshmem_dev *dev)
{
	if (refcount_dec_and_test(&dev->refs))
		tgos_ivshmem_release_device(dev);
}

static vm_fault_t tgos_ivshmem_vma_fault(struct vm_fault *vmf)
{
	struct file *file = vmf->vma->vm_file;
	struct tgos_ivshmem_open *open;
	struct tgos_ivshmem_dev *dev;
	unsigned long pfn;
	vm_fault_t ret;

	if (!file || !file->private_data)
		return VM_FAULT_SIGBUS;
	open = file->private_data;
	dev = open->dev;

	mutex_lock(&dev->lock);
	if (dev->removed || vmf->address < vmf->vma->vm_start ||
	    vmf->address >= vmf->vma->vm_end ||
	    (vmf->vma->vm_flags & VM_EXEC)) {
		ret = VM_FAULT_SIGBUS;
		goto out_unlock;
	}

	/*
	 * The VMA holds vm_file until close, which keeps this open state alive.
	 * A fault can run only after the VMA is linked, so an insertion made
	 * before remove marks the device removed is visible to
	 * unmap_mapping_range().  Keeping the default vm_page_prot selects
	 * Normal Inner Shareable write-back on arm64.
	 */
	/* vmf->pgoff stays the file-relative index across VMA splits. */
	if (vmf->pgoff >= (dev->bar2_len >> PAGE_SHIFT)) {
		ret = VM_FAULT_SIGBUS;
		goto out_unlock;
	}
	pfn = (dev->bar2_start >> PAGE_SHIFT) + vmf->pgoff;
	ret = vmf_insert_pfn(vmf->vma, vmf->address, pfn);

out_unlock:
	mutex_unlock(&dev->lock);
	return ret;
}

static const struct vm_operations_struct tgos_ivshmem_vm_ops = {
	.fault = tgos_ivshmem_vma_fault,
};

static int tgos_ivshmem_open(struct inode *inode, struct file *file)
{
	struct tgos_ivshmem_dev *dev =
		container_of(file->private_data, struct tgos_ivshmem_dev, misc);
	struct tgos_ivshmem_open *open;

	/*
	 * misc_open() holds misc_mtx across this callback.  Remove always
	 * deregisters first and takes dev->lock afterwards, so the lock order
	 * remains misc_mtx -> dev->lock without touching misc state here.
	 */
	open = kzalloc(sizeof(*open), GFP_KERNEL);
	if (!open)
		return -ENOMEM;

	mutex_lock(&dev->lock);
	if (dev->removed) {
		mutex_unlock(&dev->lock);
		kfree(open);
		return -ENODEV;
	}
	tgos_ivshmem_get_device(dev);
	open->dev = dev;
	open->inode = file_inode(file);
	ihold(open->inode);
	INIT_LIST_HEAD(&open->node);
	list_add_tail(&open->node, &dev->opens);
	mutex_unlock(&dev->lock);

	file->private_data = open;
	return 0;
}

static int tgos_ivshmem_release(struct inode *inode, struct file *file)
{
	struct tgos_ivshmem_open *open = file->private_data;
	struct tgos_ivshmem_dev *dev = open->dev;

	(void)inode;
	mutex_lock(&dev->lock);
	list_del(&open->node);
	mutex_unlock(&dev->lock);

	iput(open->inode);
	kfree(open);
	tgos_ivshmem_put_device(dev);
	return 0;
}

static int tgos_ivshmem_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct tgos_ivshmem_open *open = file->private_data;
	struct tgos_ivshmem_dev *dev = open->dev;
	int ret;

	if ((file->f_flags & O_ACCMODE) != O_RDWR ||
	    (file->f_mode & (FMODE_READ | FMODE_WRITE)) !=
		    (FMODE_READ | FMODE_WRITE))
		return -EACCES;
	if (!(vma->vm_flags & VM_SHARED) || !(vma->vm_flags & VM_WRITE) ||
	    (vma->vm_flags & VM_EXEC))
		return -EACCES;
	if (vma->vm_pgoff != 0 ||
	    vma_pages(vma) != (dev->bar2_len >> PAGE_SHIFT))
		return -EINVAL;

	mutex_lock(&dev->lock);
	if (dev->removed) {
		ret = -ENODEV;
		goto out_unlock;
	}

	vma->vm_ops = &tgos_ivshmem_vm_ops;
#if LINUX_VERSION_CODE < KERNEL_VERSION(6, 3, 0)
	/* The RK3588 6.1 kernel predates the VMA flag setters. */
	vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
	vma->vm_flags &= ~VM_MAYEXEC;
#else
	vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
	vm_flags_clear(vma, VM_MAYEXEC);
#endif
	ret = 0;

out_unlock:
	mutex_unlock(&dev->lock);
	return ret;
}

static const struct file_operations tgos_ivshmem_fops = {
	.owner = THIS_MODULE,
	.open = tgos_ivshmem_open,
	.release = tgos_ivshmem_release,
	.mmap = tgos_ivshmem_mmap,
};

static void tgos_ivshmem_revoke_mappings(struct tgos_ivshmem_dev *dev)
{
	for (;;) {
		struct tgos_ivshmem_open *open;
		struct inode *inode = NULL;

		mutex_lock(&dev->lock);
		list_for_each_entry(open, &dev->opens, node) {
			if (open->mapping_revoked)
				continue;
			open->mapping_revoked = true;
			inode = open->inode;
			ihold(inode);
			break;
		}
		mutex_unlock(&dev->lock);

		if (!inode)
			break;

		unmap_mapping_range(inode->i_mapping, 0, 0, 1);
		iput(inode);
	}
}

static int tgos_ivshmem_probe(struct pci_dev *pdev,
			      const struct pci_device_id *id)
{
	struct tgos_ivshmem_transport transport = {};
	struct tgos_ivshmem_dev *dev;
	resource_size_t bar2_start;
	resource_size_t bar2_len;
	int ret;

	(void)id;
	if (pdev->vendor != TGOS_IVSHMEM_VENDOR_ID ||
	    pdev->device != TGOS_IVSHMEM_DEVICE_ID ||
	    pdev->class != TGOS_IVSHMEM_CLASS ||
	    pdev->revision != TGOS_IVSHMEM_REVISION)
		return -ENODEV;

	ret = tgos_ivshmem_transport_capability(pdev, &transport);
	if (ret)
		return ret;
	ret = tgos_ivshmem_check_msix(pdev);
	if (ret)
		return ret;
	ret = tgos_ivshmem_check_bar2(pdev, &transport, &bar2_start, &bar2_len);
	if (ret)
		return ret;

	ret = pci_enable_device_mem(pdev);
	if (ret)
		return ret;
	pci_clear_master(pdev);

	ret = pci_request_region(pdev, TGOS_IVSHMEM_BAR2, KBUILD_MODNAME);
	if (ret)
		goto out_disable;

	dev = kzalloc(sizeof(*dev), GFP_KERNEL);
	if (!dev) {
		ret = -ENOMEM;
		goto out_release_region;
	}
	mutex_init(&dev->lock);
	INIT_LIST_HEAD(&dev->opens);
	refcount_set(&dev->refs, 1);
	dev->pdev = pci_dev_get(pdev);
	dev->bar2_start = bar2_start;
	dev->bar2_len = bar2_len;

	dev->node_name =
		kasprintf(GFP_KERNEL, "tgos-ivshmem-%s", pci_name(pdev));
	if (!dev->node_name) {
		ret = -ENOMEM;
		goto out_free_dev;
	}

	dev->misc.minor = MISC_DYNAMIC_MINOR;
	dev->misc.name = dev->node_name;
	dev->misc.fops = &tgos_ivshmem_fops;
	dev->misc.parent = &pdev->dev;
	dev->misc.mode = 0600;

	pci_set_drvdata(pdev, dev);
	ret = misc_register(&dev->misc);
	if (ret) {
		pci_set_drvdata(pdev, NULL);
		goto out_free_dev;
	}

	dev_info(&pdev->dev,
		 "BAR2 write-back node /dev/%s maps %#llx bytes at %#llx\n",
		 dev->node_name, (unsigned long long)dev->bar2_len,
		 (unsigned long long)dev->bar2_start);
	return 0;

out_free_dev:
	tgos_ivshmem_put_device(dev);
out_release_region:
	pci_release_region(pdev, TGOS_IVSHMEM_BAR2);
out_disable:
	pci_disable_device(pdev);
	return ret;
}

static void tgos_ivshmem_remove(struct pci_dev *pdev)
{
	struct tgos_ivshmem_dev *dev = pci_get_drvdata(pdev);

	if (!dev)
		return;
	pci_set_drvdata(pdev, NULL);

	/* Block new opens before marking the device unavailable. */
	misc_deregister(&dev->misc);

	mutex_lock(&dev->lock);
	dev->removed = true;
	mutex_unlock(&dev->lock);

	tgos_ivshmem_revoke_mappings(dev);

	pci_clear_master(pdev);
	pci_release_region(pdev, TGOS_IVSHMEM_BAR2);
	pci_disable_device(pdev);
	tgos_ivshmem_put_device(dev);
}

static const struct pci_device_id tgos_ivshmem_ids[] = {
	{
		.vendor = TGOS_IVSHMEM_VENDOR_ID,
		.device = TGOS_IVSHMEM_DEVICE_ID,
		.subvendor = PCI_ANY_ID,
		.subdevice = PCI_ANY_ID,
		.class = TGOS_IVSHMEM_CLASS,
		.class_mask = 0xffffff,
	},
	{}
};
MODULE_DEVICE_TABLE(pci, tgos_ivshmem_ids);

static struct pci_driver tgos_ivshmem_driver = {
	.name = KBUILD_MODNAME,
	.id_table = tgos_ivshmem_ids,
	.probe = tgos_ivshmem_probe,
	.remove = tgos_ivshmem_remove,
};

module_pci_driver(tgos_ivshmem_driver);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("AArch64 Normal write-back BAR2 mapping for AxVisor ivshmem");
