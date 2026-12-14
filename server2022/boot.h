/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Chainload Windows from the guest ESP while retaining the Q35 framebuffer. */
#include <string.h>
#include "efi/Protocol/GraphicsOutput.h"
#include "efipath.h"
#include "vga-gop.h"

static void boot_system_disk ( void ) {
    EFI_BOOT_SERVICES *bs = efi_systab->BootServices;
    EFI_HANDLE *handles = NULL;
    EFI_HANDLE child;
    UINTN count = 0, i;
    EFI_STATUS rc;
    static const CHAR16 name[] = L"\\EFI\\Microsoft\\Boot\\bootmgfw.efi";
    const size_t len = sizeof ( EFI_DEVICE_PATH_PROTOCOL ) + sizeof ( name );

    rc = bs->LocateHandleBuffer ( ByProtocol, &efi_simple_file_system_protocol_guid,
                                  NULL, &count, &handles );
    if ( rc )
        die ( "No EFI filesystems: %#lx", (unsigned long) rc );
    for ( i = 0 ; i < count ; i++ ) {
        void *interface = NULL, *path = NULL;
        EFI_DEVICE_PATH_PROTOCOL *file;
        size_t prefix;
        if ( bs->HandleProtocol ( handles[i], &efi_device_path_protocol_guid,
                                  &interface ) )
            continue;
        prefix = ( (void *) efi_devpath_end ( interface ) - interface );
        if ( bs->AllocatePool ( EfiBootServicesData,
                                prefix + len + sizeof ( *file ), &path ) )
            die ( "Could not allocate Windows boot path" );
        memcpy ( path, interface, prefix );
        file = path + prefix;
        efi_devpath_init ( file, MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP, len );
        memcpy ( file + 1, name, sizeof ( name ) );
        efi_devpath_end_init ( path + prefix + len );
        rc = bs->LoadImage ( FALSE, efi_image_handle, path, NULL, 0, &child );
        if ( ! rc ) {
            install_vga_gop();
            rc = bs->StartImage ( child, NULL, NULL );
            die ( "Windows Boot Manager returned: %#lx", (unsigned long) rc );
        }
        bs->FreePool ( path );
    }
    die ( "Could not load Windows Boot Manager: %#lx", (unsigned long) rc );
}
