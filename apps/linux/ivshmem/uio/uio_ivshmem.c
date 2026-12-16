/*
 * UIO interrupt driver for the AxVisor NC ivshmem PCI profile.
 *
 * Derived from uio_ivshmem/uio_ivshmem.c in axvisor-tools
 * (https://github.com/arceos-hypervisor/axvisor-tools), commit
 * f8233ca9fb5bc915d7d19976073d651b1d792bee, blob
 * 16614d6e953f6a20b1a2a4a078a39845df47b918. The upstream driver's GPL
 * declaration is carried forward. LICENSE contains the GPL version 2 text.
 */

#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/spinlock.h>
#include <linux/uio_driver.h>

#define IVSHMEM_VENDOR_ID 0x1af4
#define IVSHMEM_DEVICE_ID 0x1110
#define IVSHMEM_CLASS 0xff0000
#define IVSHMEM_REVISION 3

#define IVSHMEM_CAP_LENGTH 36
#define IVSHMEM_CAP_VERSION 2
#define IVSHMEM_CAP_MAGIC 0x56495841U /* Little-endian "AXIV". */
#define IVSHMEM_PROTOCOL_NC 0x4000U

#define IVSHMEM_BAR_REGISTERS 0
#define IVSHMEM_BAR_MSIX 1
#define IVSHMEM_IRQ_BARS (BIT(IVSHMEM_BAR_REGISTERS) | BIT(IVSHMEM_BAR_MSIX))
#define IVSHMEM_REG_PAGE_SIZE 0x1000
#define IVSHMEM_REG_INTERRUPT_CTRL 0x08
#define IVSHMEM_INTERRUPT_ENABLE BIT(0)

struct ivshmem_uio {
	struct uio_info info;
	void __iomem *registers;
	spinlock_t irq_lock;
	bool irq_disabled;
	/* Serialized by the UIO core's info_lock. */
	bool listener_open;
};

static irqreturn_t ivshmem_uio_irq_handler(int irq, struct uio_info *info)
{
	struct ivshmem_uio *device = info->priv;
	unsigned long flags;

	/*
	 * The dedicated vector carries both doorbell and peer epoch events.
	 * A queued MSI-X may arrive after userspace has cleared Event Status.
	 */
	spin_lock_irqsave(&device->irq_lock, flags);
	if (!device->irq_disabled) {
		disable_irq_nosync(irq);
		device->irq_disabled = true;
	}
	spin_unlock_irqrestore(&device->irq_lock, flags);
	return IRQ_HANDLED;
}

static int ivshmem_uio_irqcontrol(struct uio_info *info, s32 irq_on)
{
	struct ivshmem_uio *device = info->priv;
	unsigned long flags;
	bool enable = false;

	spin_lock_irqsave(&device->irq_lock, flags);
	if (irq_on && device->irq_disabled) {
		device->irq_disabled = false;
		enable = true;
	} else if (!irq_on && !device->irq_disabled) {
		disable_irq_nosync(info->irq);
		device->irq_disabled = true;
	}
	spin_unlock_irqrestore(&device->irq_lock, flags);

	if (enable)
		enable_irq(info->irq);
	return 0;
}

static int ivshmem_uio_open(struct uio_info *info, struct inode *inode)
{
	struct ivshmem_uio *device = info->priv;

	if (device->listener_open)
		return -EBUSY;
	device->listener_open = true;

	/*
	 * UIO has taken the listener's count snapshot. Enable delivery only
	 * now so an interrupt arriving before open can still wake the listener.
	 */
	ivshmem_uio_irqcontrol(info, 1);
	writel(IVSHMEM_INTERRUPT_ENABLE,
	       device->registers + IVSHMEM_REG_INTERRUPT_CTRL);
	return 0;
}

static int ivshmem_uio_release(struct uio_info *info, struct inode *inode)
{
	struct ivshmem_uio *device = info->priv;

	writel(0, device->registers + IVSHMEM_REG_INTERRUPT_CTRL);
	device->listener_open = false;
	return 0;
}

static bool ivshmem_uio_is_nc(struct pci_dev *pdev)
{
	u32 magic, protocol;
	u8 length, version;
	int cap;

	cap = pci_find_capability(pdev, PCI_CAP_ID_VNDR);
	if (!cap || cap + IVSHMEM_CAP_LENGTH > PCI_CFG_SPACE_SIZE)
		return false;

	if (pci_read_config_byte(pdev, cap + 2, &length) ||
	    pci_read_config_byte(pdev, cap + 3, &version) ||
	    pci_read_config_dword(pdev, cap + 4, &magic) ||
	    pci_read_config_dword(pdev, cap + 8, &protocol))
		return false;

	/* The high half of the protocol dword is reserved and must be zero. */
	return length == IVSHMEM_CAP_LENGTH && version == IVSHMEM_CAP_VERSION &&
	       magic == IVSHMEM_CAP_MAGIC && protocol == IVSHMEM_PROTOCOL_NC;
}

static int ivshmem_uio_probe(struct pci_dev *pdev,
			     const struct pci_device_id *id)
{
	struct ivshmem_uio *device;
	int result;

	if (pdev->vendor != IVSHMEM_VENDOR_ID || pdev->device != IVSHMEM_DEVICE_ID ||
	    pdev->class != IVSHMEM_CLASS || pdev->revision != IVSHMEM_REVISION ||
	    !ivshmem_uio_is_nc(pdev))
		return -ENODEV;
	if (!(pci_resource_flags(pdev, IVSHMEM_BAR_REGISTERS) & IORESOURCE_MEM) ||
	    pci_resource_len(pdev, IVSHMEM_BAR_REGISTERS) < IVSHMEM_REG_PAGE_SIZE)
		return -EINVAL;

	device = devm_kzalloc(&pdev->dev, sizeof(*device), GFP_KERNEL);
	if (!device)
		return -ENOMEM;
	spin_lock_init(&device->irq_lock);

	result = pci_enable_device_mem(pdev);
	if (result)
		return result;
	result = pci_request_selected_regions(pdev, IVSHMEM_IRQ_BARS, KBUILD_MODNAME);
	if (result)
		goto disable_device;
	result = pci_alloc_irq_vectors(pdev, 1, 1, PCI_IRQ_MSIX);
	if (result < 0)
		goto release_regions;
	if (result != 1) {
		result = -ENOSPC;
		goto free_vectors;
	}

	device->registers = pci_iomap(pdev, IVSHMEM_BAR_REGISTERS,
				      IVSHMEM_REG_PAGE_SIZE);
	if (!device->registers) {
		result = -ENOMEM;
		goto free_vectors;
	}

	/* Userspace maps BAR0 and NC BAR2 through PCI sysfs. */
	device->info.name = KBUILD_MODNAME;
	device->info.version = "1";
	device->info.irq = pci_irq_vector(pdev, 0);
	device->info.handler = ivshmem_uio_irq_handler;
	device->info.irqcontrol = ivshmem_uio_irqcontrol;
	device->info.open = ivshmem_uio_open;
	device->info.release = ivshmem_uio_release;
	device->info.priv = device;

	writel(0, device->registers + IVSHMEM_REG_INTERRUPT_CTRL);
	result = uio_register_device(&pdev->dev, &device->info);
	if (result)
		goto unmap_registers;
	pci_set_drvdata(pdev, device);
	return 0;

unmap_registers:
	pci_iounmap(pdev, device->registers);
free_vectors:
	pci_free_irq_vectors(pdev);
release_regions:
	pci_release_selected_regions(pdev, IVSHMEM_IRQ_BARS);
disable_device:
	pci_disable_device(pdev);
	return result;
}

static void ivshmem_uio_remove(struct pci_dev *pdev)
{
	struct ivshmem_uio *device = pci_get_drvdata(pdev);

	uio_unregister_device(&device->info);
	writel(0, device->registers + IVSHMEM_REG_INTERRUPT_CTRL);
	pci_iounmap(pdev, device->registers);
	pci_free_irq_vectors(pdev);
	pci_release_selected_regions(pdev, IVSHMEM_IRQ_BARS);
	pci_disable_device(pdev);
}

static const struct pci_device_id ivshmem_uio_ids[] = {
	{
		.vendor = IVSHMEM_VENDOR_ID,
		.device = IVSHMEM_DEVICE_ID,
		.subvendor = PCI_ANY_ID,
		.subdevice = PCI_ANY_ID,
		.class = IVSHMEM_CLASS,
		.class_mask = 0xffffff,
	},
	{ }
};
MODULE_DEVICE_TABLE(pci, ivshmem_uio_ids);

static struct pci_driver ivshmem_uio_driver = {
	.name = KBUILD_MODNAME,
	.id_table = ivshmem_uio_ids,
	.probe = ivshmem_uio_probe,
	.remove = ivshmem_uio_remove,
};
module_pci_driver(ivshmem_uio_driver);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("MSI-X UIO notification for AxVisor NC ivshmem");
