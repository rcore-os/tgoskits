/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Built into wimboot. The outer OVMF already programmed this VGA mode. */
#define VGA_WIDTH 1024
#define VGA_HEIGHT 768
#define VGA_BASE 0x80000000ULL

typedef EFI_GRAPHICS_OUTPUT_PROTOCOL Gop;
typedef EFI_GRAPHICS_OUTPUT_BLT_PIXEL Pixel;
typedef EFI_GRAPHICS_OUTPUT_MODE_INFORMATION ModeInfo;

static ModeInfo vga_info = {
	.HorizontalResolution = VGA_WIDTH,
	.VerticalResolution = VGA_HEIGHT,
	.PixelFormat = PixelBlueGreenRedReserved8BitPerColor,
	.PixelsPerScanLine = VGA_WIDTH,
};

static EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE vga_mode = {
	.MaxMode = 1,
	.Info = &vga_info,
	.SizeOfInfo = sizeof ( vga_info ),
	.FrameBufferBase = VGA_BASE,
	.FrameBufferSize = VGA_WIDTH * VGA_HEIGHT * sizeof ( Pixel ),
};

static EFI_STATUS EFIAPI vga_query ( Gop *gop __unused, UINT32 mode,
				     UINTN *size, ModeInfo **info ) {
	EFI_BOOT_SERVICES *bs = efi_systab->BootServices;
	EFI_STATUS status;

	if ( ! size || ! info || mode )
		return EFI_INVALID_PARAMETER;
	*size = sizeof ( vga_info );
	status = bs->AllocatePool ( EfiBootServicesData, *size, (void **) info );
	if ( ! status )
		**info = vga_info;
	return status;
}

static EFI_STATUS EFIAPI vga_set ( Gop *gop, UINT32 mode ) {
	if ( mode )
		return EFI_UNSUPPORTED;
	memset ( (void *) (UINTN) gop->Mode->FrameBufferBase, 0,
		 gop->Mode->FrameBufferSize );
	return EFI_SUCCESS;
}

static int inside_screen ( UINTN x, UINTN y, UINTN w, UINTN h ) {
	return x < VGA_WIDTH && y < VGA_HEIGHT &&
		w <= VGA_WIDTH - x && h <= VGA_HEIGHT - y;
}

static EFI_STATUS EFIAPI vga_blt ( Gop *gop, Pixel *buffer,
				   EFI_GRAPHICS_OUTPUT_BLT_OPERATION op,
				   UINTN sx, UINTN sy, UINTN dx, UINTN dy,
				   UINTN w, UINTN h, UINTN stride ) {
	Pixel *fb = (Pixel *) (UINTN) gop->Mode->FrameBufferBase;
	UINTN row, x, i;

	if ( ! w || ! h || op >= EfiGraphicsOutputBltOperationMax ||
	     ( op != EfiBltVideoToVideo && ! buffer ) )
		return EFI_INVALID_PARAMETER;
	if ( op != EfiBltVideoToBltBuffer && ! inside_screen ( dx, dy, w, h ) )
		return EFI_INVALID_PARAMETER;
	if ( ( op == EfiBltVideoToVideo || op == EfiBltVideoToBltBuffer ) &&
	     ! inside_screen ( sx, sy, w, h ) )
		return EFI_INVALID_PARAMETER;
	if ( ! stride )
		stride = w * sizeof ( Pixel );

	for ( row = 0 ; row < h ; row++ ) {
		/* Copy overlapping rectangles in the direction that preserves source rows. */
		i = ( op == EfiBltVideoToVideo && sy < dy ) ? h - 1 - row : row;
		switch ( op ) {
		case EfiBltVideoFill:
			for ( x = 0 ; x < w ; x++ )
				fb[(dy + i) * VGA_WIDTH + dx + x] = *buffer;
			break;
		case EfiBltVideoToBltBuffer:
			memcpy ( (char *) ( buffer + dx ) + ( dy + i ) * stride,
				 fb + ( sy + i ) * VGA_WIDTH + sx, w * sizeof ( Pixel ) );
			break;
		case EfiBltBufferToVideo:
			memcpy ( fb + ( dy + i ) * VGA_WIDTH + dx,
				 (char *) ( buffer + sx ) + ( sy + i ) * stride,
				 w * sizeof ( Pixel ) );
			break;
		case EfiBltVideoToVideo:
			memmove ( fb + ( dy + i ) * VGA_WIDTH + dx,
				  fb + ( sy + i ) * VGA_WIDTH + sx, w * sizeof ( Pixel ) );
			break;
		default:
			return EFI_INVALID_PARAMETER;
		}
	}
	return EFI_SUCCESS;
}

static void install_vga_gop ( void ) {
	static Gop gop = { vga_query, vga_set, vga_blt, &vga_mode };
	/* Publish a display device path, separate from the serial console. */
	static struct {
		ACPI_HID_DEVICE_PATH root;
		PCI_DEVICE_PATH pci;
		ACPI_ADR_DEVICE_PATH display;
		EFI_DEVICE_PATH_PROTOCOL end;
	} __attribute__ (( packed )) path = {
		.root = { EFI_DEVPATH_INIT ( path.root, ACPI_DEVICE_PATH, ACPI_DP ),
			  EISA_PNP_ID ( 0x0a03 ), 0 },
		.pci = { EFI_DEVPATH_INIT ( path.pci, HARDWARE_DEVICE_PATH, HW_PCI_DP ), 0, 1 },
		.display = { EFI_DEVPATH_INIT ( path.display, ACPI_DEVICE_PATH, ACPI_ADR_DP ),
			     0x80010000 },
		.end = EFI_DEVPATH_END_INIT ( path.end ),
	};
	EFI_HANDLE handle = NULL;
	EFI_STATUS status;

	vga_set ( &gop, 0 );
	status = efi_systab->BootServices->InstallMultipleProtocolInterfaces (
		&handle, &efi_graphics_output_protocol_guid, &gop,
		&efi_device_path_protocol_guid, &path, NULL );
	if ( status )
		die ( "Could not publish VGA GOP: %#lx", (unsigned long) status );
}
