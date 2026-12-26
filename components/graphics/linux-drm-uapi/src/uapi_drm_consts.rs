// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Object-like `#define` constants from the Linux 7.2.3 DRM uapi headers
//! `include/uapi/drm/drm.h`, `drm_mode.h` and `drm_fourcc.h`.
//!
//! Values were read from a host C probe compiled against the uapi headers
//! (`#define` expression evaluation, not transcription). Function-like
//! macros are in `uapi_drm_macros`. Type: `u32` when the value fits, else
//! `u64` (fourcc modifiers and the invalid-modifier sentinel).

/// Minimum allocation order in the legacy DRM memory manager, representing 2^5 bytes (32 bytes).
pub const DRM_MIN_ORDER: u32 = 5;
/// Maximum allocation order in the legacy DRM memory manager, representing 2^22 bytes (4 MiB).
pub const DRM_MAX_ORDER: u32 = 22;
/// Maximum percentage of system RAM that legacy DRM memory management may lock.
pub const DRM_RAM_PERCENT: u32 = 10;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when dumb buffers can be created with
/// `DRM_IOCTL_MODE_CREATE_DUMB`.
pub const DRM_CAP_DUMB_BUFFER: u32 = 1;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when the wait-vblank request type can encode a
/// CRTC index in its high bits.
pub const DRM_CAP_VBLANK_HIGH_CRTC: u32 = 2;
/// `DRM_IOCTL_GET_CAP` capability ID that reports the preferred dumb-buffer bit depth, excluding
/// padding, rather than bits per pixel.
pub const DRM_CAP_DUMB_PREFERRED_DEPTH: u32 = 3;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when userspace should render into a shadow
/// buffer and stream ordered copies into a dumb buffer without reading it back.
pub const DRM_CAP_DUMB_PREFER_SHADOW: u32 = 4;
/// `DRM_IOCTL_GET_CAP` capability ID that reports a bitmask of supported PRIME dma-buf sharing
/// operations.
pub const DRM_CAP_PRIME: u32 = 5;
/// Bit in the `DRM_CAP_PRIME` value indicating support for importing dma-bufs with
/// `DRM_IOCTL_PRIME_FD_TO_HANDLE`.
pub const DRM_PRIME_CAP_IMPORT: u32 = 1;
/// Bit in the `DRM_CAP_PRIME` value indicating support for exporting dma-bufs with
/// `DRM_IOCTL_PRIME_HANDLE_TO_FD`.
pub const DRM_PRIME_CAP_EXPORT: u32 = 2;
/// `DRM_IOCTL_GET_CAP` capability ID; 1 selects `CLOCK_MONOTONIC` vblank timestamps and 0 selects
/// `CLOCK_REALTIME`.
pub const DRM_CAP_TIMESTAMP_MONOTONIC: u32 = 6;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when legacy page flips accept
/// `DRM_MODE_PAGE_FLIP_ASYNC`.
pub const DRM_CAP_ASYNC_PAGE_FLIP: u32 = 7;
/// `DRM_IOCTL_GET_CAP` capability ID that reports a valid hardware cursor width in pixels, paired
/// with `DRM_CAP_CURSOR_HEIGHT`.
pub const DRM_CAP_CURSOR_WIDTH: u32 = 8;
/// `DRM_IOCTL_GET_CAP` capability ID that reports a valid hardware cursor height in pixels, paired
/// with `DRM_CAP_CURSOR_WIDTH`.
pub const DRM_CAP_CURSOR_HEIGHT: u32 = 9;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when `DRM_IOCTL_MODE_ADDFB2` accepts format
/// modifiers.
pub const DRM_CAP_ADDFB2_MODIFIERS: u32 = 16;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when `DRM_IOCTL_MODE_PAGE_FLIP` accepts
/// absolute and relative target-sequence flags.
pub const DRM_CAP_PAGE_FLIP_TARGET: u32 = 17;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when vblank and page-flip completion events
/// populate their CRTC ID field.
pub const DRM_CAP_CRTC_IN_VBLANK_EVENT: u32 = 18;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when the driver supports DRM sync objects.
pub const DRM_CAP_SYNCOBJ: u32 = 19;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when the driver supports timeline operations on
/// DRM sync objects.
pub const DRM_CAP_SYNCOBJ_TIMELINE: u32 = 20;
/// `DRM_IOCTL_GET_CAP` capability ID that reports 1 when atomic commits accept
/// `DRM_MODE_PAGE_FLIP_ASYNC`.
pub const DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP: u32 = 21;
/// Client capability ID for exposing stereo 3D layouts in mode flags; setting the value to 1
/// enables `DRM_MODE_FLAG_3D_*` reporting.
pub const DRM_CLIENT_CAP_STEREO_3D: u32 = 1;
/// Client capability ID; setting the value to 1 exposes all overlay, primary, and cursor planes to
/// userspace.
pub const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u32 = 2;
/// Client capability ID; setting the value to 1 exposes atomic KMS properties and implicitly
/// enables universal planes and aspect-ratio reporting.
pub const DRM_CLIENT_CAP_ATOMIC: u32 = 3;
/// Client capability ID; setting the value to 1 exposes picture aspect-ratio bits
/// (`DRM_MODE_FLAG_PIC_AR_*`) in mode flags.
pub const DRM_CLIENT_CAP_ASPECT_RATIO: u32 = 4;
/// Client capability ID; setting the value to 1 exposes writeback connectors and requires
/// `DRM_CLIENT_CAP_ATOMIC`.
pub const DRM_CLIENT_CAP_WRITEBACK_CONNECTORS: u32 = 5;
/// Client capability ID; setting the value to 1 exposes cursor planes on virtualized drivers that
/// require mouse-style hotspot handling. Requires `DRM_CLIENT_CAP_ATOMIC`.
pub const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u32 = 6;
/// Client capability ID; setting the value to 1 exposes a plane's color-pipeline property instead
/// of the legacy color-encoding and color-range properties.
pub const DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE: u32 = 7;
/// Read/write access flag for opening a DRM device node; matches Linux `O_RDWR` (2).
pub const DRM_RDWR: u32 = 2;
/// Close-on-exec access flag for opening a DRM device node; matches Linux `O_CLOEXEC` (`0x80000`).
pub const DRM_CLOEXEC: u32 = 524288;
/// Input flag for `DRM_IOCTL_SYNCOBJ_CREATE` that creates the sync object in the signaled state.
pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1;
/// Input flag for `DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE` that imports a `sync_file` fence instead of an
/// opaque sync-object descriptor.
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1;
/// Input flag for `DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE` selecting timeline mode; the request's points
/// field selects the destination timeline point.
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE: u32 = 2;
/// Input flag for `DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` that exports the current fence as a `sync_file`
/// descriptor.
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1;
/// Input flag for `DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` selecting timeline mode; the request's point
/// field selects the exported timeline point.
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE: u32 = 2;
/// Input flag for sync-object wait ioctls that waits until every listed fence is signaled;
/// otherwise the call succeeds when any one fence signals.
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1;
/// Input flag for sync-object wait ioctls that waits for an unsubmitted fence to materialize
/// instead of failing immediately with `-EINVAL`.
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 2;
/// Input flag for timeline wait ioctls that returns when the requested fence materializes at a
/// timeline point, without waiting for it to signal.
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 4;
/// Input flag for sync-object wait ioctls that treats `deadline_nsec` as an absolute
/// `CLOCK_MONOTONIC` deadline hint in nanoseconds for the backing fences.
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE: u32 = 8;
/// Input flag for `DRM_IOCTL_SYNCOBJ_QUERY` that reports the last submitted timeline point instead
/// of the last signaled point.
pub const DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED: u32 = 1;
/// Input flag for `DRM_IOCTL_CRTC_QUEUE_SEQUENCE` that interprets the requested sequence relative
/// to the CRTC's current sequence.
pub const DRM_CRTC_SEQUENCE_RELATIVE: u32 = 1;
/// Input flag for `DRM_IOCTL_CRTC_QUEUE_SEQUENCE` that schedules the event for the next vblank when
/// the requested sequence has already passed.
pub const DRM_CRTC_SEQUENCE_NEXT_ON_MISS: u32 = 2;
/// Maximum client-name length in bytes, excluding the terminating NUL, accepted by
/// `DRM_IOCTL_SET_CLIENT_NAME`.
pub const DRM_CLIENT_NAME_MAX_LEN: u32 = 64;
/// `'d'` (`0x64`) ioctl type identifier used as the base for generic DRM ioctl command numbers.
pub const DRM_IOCTL_BASE: u32 = 100;
/// Queries the DRM driver version and optional name, date, and description buffers
/// (`struct drm_version`).
pub const DRM_IOCTL_VERSION: u32 = 3225445376;
/// Retrieves the driver's unique bus-identifier string (`struct drm_unique`).
pub const DRM_IOCTL_GET_UNIQUE: u32 = 3222299649;
/// Returns the authentication magic value for this DRM file (`struct drm_auth`).
pub const DRM_IOCTL_GET_MAGIC: u32 = 2147771394;
/// Maps a PCI bus, device, and function tuple to its interrupt number (`struct drm_irq_busid`).
pub const DRM_IOCTL_IRQ_BUSID: u32 = 3222299651;
/// Legacy DRI1 ioctl that retrieves a memory-map descriptor (`struct drm_map`).
pub const DRM_IOCTL_GET_MAP: u32 = 3223872516;
/// Legacy DRI1 ioctl that queries per-client state (`struct drm_client`).
pub const DRM_IOCTL_GET_CLIENT: u32 = 3223872517;
/// Legacy ioctl that retrieves driver DMA, lock, and operation counters (`struct drm_stats`).
pub const DRM_IOCTL_GET_STATS: u32 = 2163762182;
/// Negotiates DRM interface and driver version numbers (`struct drm_set_version`).
pub const DRM_IOCTL_SET_VERSION: u32 = 3222299655;
/// Legacy ioctl that notifies a driver before or after a mode set (`struct drm_modeset_ctl`).
pub const DRM_IOCTL_MODESET_CTL: u32 = 1074291720;
/// Releases one GEM handle from this DRM file; handles are not reference-counted, so each unique
/// handle must be closed once.
pub const DRM_IOCTL_GEM_CLOSE: u32 = 1074291721;
/// Assigns a global name to a GEM object and returns it (`struct drm_gem_flink`); the name does not
/// hold a reference.
pub const DRM_IOCTL_GEM_FLINK: u32 = 3221775370;
/// Opens a GEM object by global name and returns a local handle and object size
/// (`struct drm_gem_open`).
pub const DRM_IOCTL_GEM_OPEN: u32 = 3222299659;
/// Queries a driver capability value by capability ID (`struct drm_get_cap`).
pub const DRM_IOCTL_GET_CAP: u32 = 3222299660;
/// Enables or disables a per-client DRM capability (`struct drm_set_client_cap`).
pub const DRM_IOCTL_SET_CLIENT_CAP: u32 = 1074816013;
/// Sets the driver's unique bus-identifier string (`struct drm_unique`).
pub const DRM_IOCTL_SET_UNIQUE: u32 = 1074816016;
/// Authenticates this DRM client with a magic value obtained from an authorized client
/// (`struct drm_auth`).
pub const DRM_IOCTL_AUTH_MAGIC: u32 = 1074029585;
/// Legacy ioctl that blocks an authenticated client from issuing commands (`struct drm_block`).
pub const DRM_IOCTL_BLOCK: u32 = 3221513234;
/// Legacy ioctl that unblocks a previously blocked client (`struct drm_block`).
pub const DRM_IOCTL_UNBLOCK: u32 = 3221513235;
/// Legacy ioctl that installs or removes DRI command and IRQ handlers (`struct drm_control`).
pub const DRM_IOCTL_CONTROL: u32 = 1074291732;
/// Legacy DRI1 ioctl that adds a memory-map descriptor (`struct drm_map`).
pub const DRM_IOCTL_ADD_MAP: u32 = 3223872533;
/// Legacy DRI1 ioctl that allocates DMA buffer descriptors (`struct drm_buf_desc`).
pub const DRM_IOCTL_ADD_BUFS: u32 = 3223348246;
/// Legacy DRI1 ioctl that updates DMA buffer usage and watermarks (`struct drm_buf_desc`).
pub const DRM_IOCTL_MARK_BUFS: u32 = 1075864599;
/// Legacy DRI1 ioctl that returns information about allocated DMA buffers (`struct drm_buf_info`).
pub const DRM_IOCTL_INFO_BUFS: u32 = 3222299672;
/// Legacy DRI1 ioctl that returns user mappings for DMA buffers (`struct drm_buf_map`).
pub const DRM_IOCTL_MAP_BUFS: u32 = 3222823961;
/// Legacy DRI1 ioctl that frees selected DMA buffers (`struct drm_buf_free`).
pub const DRM_IOCTL_FREE_BUFS: u32 = 1074816026;
/// Legacy DRI1 ioctl that removes a memory-map descriptor (`struct drm_map`).
pub const DRM_IOCTL_RM_MAP: u32 = 1076388891;
/// Legacy DRI1 ioctl that associates a rendering context with a SAREA mapping
/// (`struct drm_ctx_priv_map`).
pub const DRM_IOCTL_SET_SAREA_CTX: u32 = 1074816028;
/// Legacy DRI1 ioctl that retrieves a rendering context's SAREA mapping
/// (`struct drm_ctx_priv_map`).
pub const DRM_IOCTL_GET_SAREA_CTX: u32 = 3222299677;
/// Makes this DRM file the DRM master for its device, failing with `-EACCES` when another file is
/// already master.
pub const DRM_IOCTL_SET_MASTER: u32 = 25630;
/// Relinquishes DRM master status from this DRM file.
pub const DRM_IOCTL_DROP_MASTER: u32 = 25631;
/// Legacy DRI1 ioctl that allocates a rendering context (`struct drm_ctx`).
pub const DRM_IOCTL_ADD_CTX: u32 = 3221775392;
/// Legacy DRI1 ioctl that destroys a rendering context (`struct drm_ctx`).
pub const DRM_IOCTL_RM_CTX: u32 = 3221775393;
/// Legacy DRI1 ioctl that modifies rendering-context flags (`struct drm_ctx`).
pub const DRM_IOCTL_MOD_CTX: u32 = 1074291746;
/// Legacy DRI1 ioctl that retrieves rendering-context state (`struct drm_ctx`).
pub const DRM_IOCTL_GET_CTX: u32 = 3221775395;
/// Legacy DRI1 ioctl that makes a rendering context current (`struct drm_ctx`).
pub const DRM_IOCTL_SWITCH_CTX: u32 = 1074291748;
/// Legacy DRI1 ioctl that creates a new rendering context (`struct drm_ctx`).
pub const DRM_IOCTL_NEW_CTX: u32 = 1074291749;
/// Legacy DRI1 ioctl that reserves rendering contexts (`struct drm_ctx_res`).
pub const DRM_IOCTL_RES_CTX: u32 = 3222299686;
/// Legacy DRI1 ioctl that adds a drawable handle (`struct drm_draw`).
pub const DRM_IOCTL_ADD_DRAW: u32 = 3221513255;
/// Legacy DRI1 ioctl that removes a drawable handle (`struct drm_draw`).
pub const DRM_IOCTL_RM_DRAW: u32 = 3221513256;
/// Legacy DRI1 ioctl that dispatches and requests DMA buffers (`struct drm_dma`).
pub const DRM_IOCTL_DMA: u32 = 3225445417;
/// Legacy DRI1 ioctl that acquires the hardware lock for a rendering context (`struct drm_lock`).
pub const DRM_IOCTL_LOCK: u32 = 1074291754;
/// Legacy DRI1 ioctl that releases the hardware lock (`struct drm_lock`).
pub const DRM_IOCTL_UNLOCK: u32 = 1074291755;
/// Legacy DRI1 ioctl that waits for queued rendering work to finish (`struct drm_lock`).
pub const DRM_IOCTL_FINISH: u32 = 1074291756;
/// Exports a GEM handle as a DMA-BUF file descriptor (`struct drm_prime_handle`); support is
/// advertised by `DRM_PRIME_CAP_EXPORT`.
pub const DRM_IOCTL_PRIME_HANDLE_TO_FD: u32 = 3222037549;
/// Imports a DMA-BUF file descriptor as a GEM handle (`struct drm_prime_handle`); support is
/// advertised by `DRM_PRIME_CAP_IMPORT`.
pub const DRM_IOCTL_PRIME_FD_TO_HANDLE: u32 = 3222037550;
/// Legacy ioctl that acquires the AGP aperture.
pub const DRM_IOCTL_AGP_ACQUIRE: u32 = 25648;
/// Legacy ioctl that releases the AGP aperture.
pub const DRM_IOCTL_AGP_RELEASE: u32 = 25649;
/// Legacy ioctl that enables the requested AGP mode (`struct drm_agp_mode`).
pub const DRM_IOCTL_AGP_ENABLE: u32 = 1074291762;
/// Legacy ioctl that reports AGP aperture and memory details (`struct drm_agp_info`).
pub const DRM_IOCTL_AGP_INFO: u32 = 2151179315;
/// Legacy ioctl that allocates AGP memory (`struct drm_agp_buffer`).
pub const DRM_IOCTL_AGP_ALLOC: u32 = 3223348276;
/// Legacy ioctl that frees AGP memory (`struct drm_agp_buffer`).
pub const DRM_IOCTL_AGP_FREE: u32 = 1075864629;
/// Legacy ioctl that binds an AGP allocation at an aperture offset (`struct drm_agp_binding`).
pub const DRM_IOCTL_AGP_BIND: u32 = 1074816054;
/// Legacy ioctl that unbinds an AGP allocation (`struct drm_agp_binding`).
pub const DRM_IOCTL_AGP_UNBIND: u32 = 1074816055;
/// Legacy ioctl that allocates a scatter-gather DMA region (`struct drm_scatter_gather`).
pub const DRM_IOCTL_SG_ALLOC: u32 = 3222299704;
/// Legacy ioctl that frees a scatter-gather DMA region (`struct drm_scatter_gather`).
pub const DRM_IOCTL_SG_FREE: u32 = 1074816057;
/// Waits for, or requests an event for, a CRTC vertical-blank sequence (`union drm_wait_vblank`).
pub const DRM_IOCTL_WAIT_VBLANK: u32 = 3222823994;
/// Returns a CRTC's active state, latest vertical-blank sequence, and timestamp
/// (`struct drm_crtc_get_sequence`).
pub const DRM_IOCTL_CRTC_GET_SEQUENCE: u32 = 3222823995;
/// Queues a CRTC sequence event at an absolute or relative vertical-blank sequence
/// (`struct drm_crtc_queue_sequence`).
pub const DRM_IOCTL_CRTC_QUEUE_SEQUENCE: u32 = 3222823996;
/// Legacy DRI1 ioctl that updates clip-rectangle data for a drawable (`struct drm_update_draw`).
pub const DRM_IOCTL_UPDATE_DRAW: u32 = 1075340351;
/// Returns the CRTC, connector, encoder, and framebuffer IDs and size limits of a KMS device
/// (`struct drm_mode_card_res`).
pub const DRM_IOCTL_MODE_GETRESOURCES: u32 = 3225445536;
/// Returns a CRTC's current framebuffer, position, and display mode (`struct drm_mode_crtc`).
pub const DRM_IOCTL_MODE_GETCRTC: u32 = 3228066977;
/// Applies a CRTC framebuffer, position, and display mode (`struct drm_mode_crtc`).
pub const DRM_IOCTL_MODE_SETCRTC: u32 = 3228066978;
/// Legacy cursor ioctl that sets a cursor buffer object or moves the cursor
/// (`struct drm_mode_cursor`).
pub const DRM_IOCTL_MODE_CURSOR: u32 = 3223086243;
/// Retrieves a CRTC's gamma lookup table (`struct drm_mode_crtc_lut`).
pub const DRM_IOCTL_MODE_GETGAMMA: u32 = 3223348388;
/// Sets a CRTC's gamma lookup table (`struct drm_mode_crtc_lut`).
pub const DRM_IOCTL_MODE_SETGAMMA: u32 = 3223348389;
/// Returns an encoder's type, capabilities, and associated CRTC IDs
/// (`struct drm_mode_get_encoder`).
pub const DRM_IOCTL_MODE_GETENCODER: u32 = 3222561958;
/// Returns connector metadata, encoders, modes, and properties (`struct drm_mode_get_connector`);
/// zero `count_modes` requests a forced probe when called by master.
pub const DRM_IOCTL_MODE_GETCONNECTOR: u32 = 3226494119;
/// Deprecated KMS ioctl intended to attach a mode to a connector; it never worked and must not be
/// used.
pub const DRM_IOCTL_MODE_ATTACHMODE: u32 = 3225969832;
/// Deprecated KMS ioctl intended to detach a mode from a connector; it never worked and must not be
/// used.
pub const DRM_IOCTL_MODE_DETACHMODE: u32 = 3225969833;
/// Returns a KMS property's type, flags, name, current values, and enum data
/// (`struct drm_mode_get_property`).
pub const DRM_IOCTL_MODE_GETPROPERTY: u32 = 3225445546;
/// Legacy KMS ioctl that sets a connector property value
/// (`struct drm_mode_connector_set_property`).
pub const DRM_IOCTL_MODE_SETPROPERTY: u32 = 3222299819;
/// Reads the size and bytes of a KMS property blob (`struct drm_mode_get_blob`).
pub const DRM_IOCTL_MODE_GETPROPBLOB: u32 = 3222299820;
/// Returns width, height, pitch, depth, and handle for a KMS framebuffer
/// (`struct drm_mode_fb_cmd`).
pub const DRM_IOCTL_MODE_GETFB: u32 = 3223086253;
/// Creates a KMS framebuffer from a GEM handle (`struct drm_mode_fb_cmd`) and returns its object
/// ID.
pub const DRM_IOCTL_MODE_ADDFB: u32 = 3223086254;
/// Removes a framebuffer object ID; removing a framebuffer active on a plane disables that plane
/// and may disable its CRTC.
pub const DRM_IOCTL_MODE_RMFB: u32 = 3221513391;
/// Requests a CRTC page flip (`struct drm_mode_crtc_page_flip`), optionally delivering a completion
/// event; returns `-EBUSY` if a flip is already pending.
pub const DRM_IOCTL_MODE_PAGE_FLIP: u32 = 3222824112;
/// Notifies KMS that one or more clip rectangles in a framebuffer have changed
/// (`struct drm_mode_fb_dirty_cmd`).
pub const DRM_IOCTL_MODE_DIRTYFB: u32 = 3222824113;
/// Allocates a dumb scanout buffer and returns its handle, pitch, and size
/// (`struct drm_mode_create_dumb`); support is reported by `DRM_CAP_DUMB_BUFFER`.
pub const DRM_IOCTL_MODE_CREATE_DUMB: u32 = 3223348402;
/// Returns a fake mmap offset for mapping a dumb buffer (`struct drm_mode_map_dumb`).
pub const DRM_IOCTL_MODE_MAP_DUMB: u32 = 3222299827;
/// Destroys a dumb buffer previously created by `DRM_IOCTL_MODE_CREATE_DUMB`
/// (`struct drm_mode_destroy_dumb`).
pub const DRM_IOCTL_MODE_DESTROY_DUMB: u32 = 3221513396;
/// Returns the object IDs of KMS planes (`struct drm_mode_get_plane_res`).
pub const DRM_IOCTL_MODE_GETPLANERESOURCES: u32 = 3222299829;
/// Returns plane metadata, a compatible-CRTC bitmask, and supported formats
/// (`struct drm_mode_get_plane`).
pub const DRM_IOCTL_MODE_GETPLANE: u32 = 3223348406;
/// Configures a KMS plane's framebuffer, CRTC, and source and destination rectangles
/// (`struct drm_mode_set_plane`).
pub const DRM_IOCTL_MODE_SETPLANE: u32 = 3224396983;
/// Creates a KMS framebuffer supporting planar formats, modifiers, and up to four GEM handles
/// (`struct drm_mode_fb_cmd2`); modifiers require `DRM_CAP_ADDFB2_MODIFIERS`.
pub const DRM_IOCTL_MODE_ADDFB2: u32 = 3228067000;
/// Returns property IDs and current values for a KMS object (`struct drm_mode_obj_get_properties`).
pub const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u32 = 3223348409;
/// Sets a property value on a KMS object (`struct drm_mode_obj_set_property`).
pub const DRM_IOCTL_MODE_OBJ_SETPROPERTY: u32 = 3222824122;
/// Cursor update ioctl supporting hotspot coordinates in addition to the legacy cursor operations
/// (`struct drm_mode_cursor2`).
pub const DRM_IOCTL_MODE_CURSOR2: u32 = 3223610555;
/// Atomically applies property updates to a set of KMS objects (`struct drm_mode_atomic`),
/// including test-only and nonblocking commits.
pub const DRM_IOCTL_MODE_ATOMIC: u32 = 3224921276;
/// Creates an immutable KMS property blob from user data (`struct drm_mode_create_blob`).
pub const DRM_IOCTL_MODE_CREATEPROPBLOB: u32 = 3222299837;
/// Destroys a KMS property blob (`struct drm_mode_destroy_blob`).
pub const DRM_IOCTL_MODE_DESTROYPROPBLOB: u32 = 3221513406;
/// Creates a DRM sync object and returns its handle (`struct drm_syncobj_create`).
pub const DRM_IOCTL_SYNCOBJ_CREATE: u32 = 3221775551;
/// Destroys a DRM sync object handle (`struct drm_syncobj_destroy`).
pub const DRM_IOCTL_SYNCOBJ_DESTROY: u32 = 3221775552;
/// Exports a sync object or one timeline point as a file descriptor (`struct drm_syncobj_handle`).
pub const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: u32 = 3222824129;
/// Imports a sync-object descriptor or `sync_file` fence into a sync-object handle
/// (`struct drm_syncobj_handle`).
pub const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u32 = 3222824130;
/// Waits on an array of binary sync objects with an optional timeout and fence-deadline hint
/// (`struct drm_syncobj_wait`).
pub const DRM_IOCTL_SYNCOBJ_WAIT: u32 = 3223872707;
/// Resets an array of sync objects to their unsignaled state (`struct drm_syncobj_array`).
pub const DRM_IOCTL_SYNCOBJ_RESET: u32 = 3222299844;
/// Signals an array of sync objects (`struct drm_syncobj_array`).
pub const DRM_IOCTL_SYNCOBJ_SIGNAL: u32 = 3222299845;
/// Creates a DRM lease for a set of KMS objects and returns a lessee file descriptor
/// (`struct drm_mode_create_lease`).
pub const DRM_IOCTL_MODE_CREATE_LEASE: u32 = 3222824134;
/// Lists the IDs of unrevoked lessees created by the current DRM master
/// (`struct drm_mode_list_lessees`).
pub const DRM_IOCTL_MODE_LIST_LESSEES: u32 = 3222299847;
/// Returns the object IDs accessible through the caller's active lease, or all objects for the DRM
/// owner (`struct drm_mode_get_lease`).
pub const DRM_IOCTL_MODE_GET_LEASE: u32 = 3222299848;
/// Revokes a lessor-owned lease by lessee ID (`struct drm_mode_revoke_lease`); unknown IDs fail
/// with `-ENOENT` and foreign leases with `-EACCES`.
pub const DRM_IOCTL_MODE_REVOKE_LEASE: u32 = 3221513417;
/// Waits on arrays of sync objects and timeline points (`struct drm_syncobj_timeline_wait`).
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: u32 = 3224397002;
/// Queries signaled or last-submitted timeline points for an array of sync objects
/// (`struct drm_syncobj_timeline_array`).
pub const DRM_IOCTL_SYNCOBJ_QUERY: u32 = 3222824139;
/// Transfers a sync-object fence from one timeline point to another
/// (`struct drm_syncobj_transfer`).
pub const DRM_IOCTL_SYNCOBJ_TRANSFER: u32 = 3223348428;
/// Signals specified timeline points on an array of sync objects
/// (`struct drm_syncobj_timeline_array`).
pub const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: u32 = 3222824141;
/// Returns framebuffer metadata and fresh GEM handles for a framebuffer ID
/// (`struct drm_mode_fb_cmd2`); non-master callers without `CAP_SYS_ADMIN` receive zeroed handles.
pub const DRM_IOCTL_MODE_GETFB2: u32 = 3228067022;
/// Registers an eventfd to be signaled when a sync object or timeline point is signaled
/// (`struct drm_syncobj_eventfd`).
pub const DRM_IOCTL_SYNCOBJ_EVENTFD: u32 = 3222824143;
/// Closes a framebuffer ID without disabling active planes; the framebuffer is freed once no plane
/// references it (`struct drm_mode_closefb`).
pub const DRM_IOCTL_MODE_CLOSEFB: u32 = 3221775568;
/// Attaches a printable, whitespace-free client name of at most `DRM_CLIENT_NAME_MAX_LEN` bytes to
/// the DRM file (`struct drm_set_client_name`).
pub const DRM_IOCTL_SET_CLIENT_NAME: u32 = 3222299857;
/// Moves a GEM object from an existing handle to an unused replacement handle
/// (`struct drm_gem_change_handle`); the old handle is closed on success.
pub const DRM_IOCTL_GEM_CHANGE_HANDLE: u32 = 3221775570;
/// First device-specific DRM ioctl command number (`0x40`), marking the start of the driver-private
/// ioctl range.
pub const DRM_COMMAND_BASE: u32 = 64;
/// One past the last device-specific DRM ioctl command number (`0xA0`); generic KMS ioctl commands
/// resume at this value.
pub const DRM_COMMAND_END: u32 = 160;
/// DRM event type delivered for a vertical-blank notification (`struct drm_event_vblank`).
pub const DRM_EVENT_VBLANK: u32 = 1;
/// DRM event type delivered when a page flip completes (`struct drm_event_vblank`).
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 2;
/// DRM event type delivered when a queued CRTC sequence is reached
/// (`struct drm_event_crtc_sequence`).
pub const DRM_EVENT_CRTC_SEQUENCE: u32 = 3;
/// Size in bytes of a connector-name buffer, including the terminating NUL byte.
pub const DRM_CONNECTOR_NAME_LEN: u32 = 32;
/// Size in bytes of the mode-name array in `struct drm_mode_modeinfo`, including the terminating
/// NUL byte.
pub const DRM_DISPLAY_MODE_LEN: u32 = 32;
/// Size in bytes of a KMS property or enum-entry name buffer, including the terminating NUL byte.
pub const DRM_PROP_NAME_LEN: u32 = 32;
/// Legacy mode-type bit marking a built-in display mode (deprecated).
pub const DRM_MODE_TYPE_BUILTIN: u32 = 1;
/// Legacy mode-type bit marking a clock-chip mode; includes the `BUILTIN` bit (deprecated).
pub const DRM_MODE_TYPE_CLOCK_C: u32 = 3;
/// Legacy mode-type bit marking a CRTC-generated mode; includes the `BUILTIN` bit (deprecated).
pub const DRM_MODE_TYPE_CRTC_C: u32 = 5;
/// Mode-type bit marking the display's preferred mode.
pub const DRM_MODE_TYPE_PREFERRED: u32 = 8;
/// Legacy mode-type bit marking a default mode (deprecated).
pub const DRM_MODE_TYPE_DEFAULT: u32 = 16;
/// Mode-type bit marking a user-defined mode.
pub const DRM_MODE_TYPE_USERDEF: u32 = 32;
/// Mode-type bit marking a driver-provided mode.
pub const DRM_MODE_TYPE_DRIVER: u32 = 64;
/// Mask of the non-deprecated mode-type bits: `PREFERRED`, `USERDEF`, and `DRIVER`.
pub const DRM_MODE_TYPE_ALL: u32 = 104;
/// Video-mode flag indicating positive horizontal synchronization polarity.
pub const DRM_MODE_FLAG_PHSYNC: u32 = 1;
/// Video-mode flag indicating negative horizontal synchronization polarity.
pub const DRM_MODE_FLAG_NHSYNC: u32 = 2;
/// Video-mode flag indicating positive vertical synchronization polarity.
pub const DRM_MODE_FLAG_PVSYNC: u32 = 4;
/// Video-mode flag indicating negative vertical synchronization polarity.
pub const DRM_MODE_FLAG_NVSYNC: u32 = 8;
/// Video-mode flag indicating interlaced scanning.
pub const DRM_MODE_FLAG_INTERLACE: u32 = 16;
/// Video-mode flag indicating double-scan mode.
pub const DRM_MODE_FLAG_DBLSCAN: u32 = 32;
/// Video-mode flag indicating composite synchronization.
pub const DRM_MODE_FLAG_CSYNC: u32 = 64;
/// Video-mode flag indicating positive composite synchronization polarity.
pub const DRM_MODE_FLAG_PCSYNC: u32 = 128;
/// Video-mode flag indicating negative composite synchronization polarity.
pub const DRM_MODE_FLAG_NCSYNC: u32 = 256;
/// Video-mode flag indicating that the `hskew` timing field is provided.
pub const DRM_MODE_FLAG_HSKEW: u32 = 512;
/// Legacy video-mode flag for broadcast timing (deprecated).
pub const DRM_MODE_FLAG_BCAST: u32 = 1024;
/// Legacy video-mode flag indicating pixel multiplexing (deprecated).
pub const DRM_MODE_FLAG_PIXMUX: u32 = 2048;
/// Video-mode flag indicating double-clock mode.
pub const DRM_MODE_FLAG_DBLCLK: u32 = 4096;
/// Video-mode flag indicating a divide-by-two pixel clock.
pub const DRM_MODE_FLAG_CLKDIV2: u32 = 8192;
/// Mask selecting the stereo 3D layout field (bits 14 through 18) in a mode's flags.
pub const DRM_MODE_FLAG_3D_MASK: u32 = 507904;
/// Stereo 3D layout field value indicating no 3D layout.
pub const DRM_MODE_FLAG_3D_NONE: u32 = 0;
/// Stereo 3D layout field value for frame-packing stereo.
pub const DRM_MODE_FLAG_3D_FRAME_PACKING: u32 = 16384;
/// Stereo 3D layout field value for field-alternative stereo.
pub const DRM_MODE_FLAG_3D_FIELD_ALTERNATIVE: u32 = 32768;
/// Stereo 3D layout field value for line-alternative stereo.
pub const DRM_MODE_FLAG_3D_LINE_ALTERNATIVE: u32 = 49152;
/// Stereo 3D layout field value for full side-by-side stereo.
pub const DRM_MODE_FLAG_3D_SIDE_BY_SIDE_FULL: u32 = 65536;
/// Stereo 3D layout field value for left-view plus depth (`L + depth`) stereo.
pub const DRM_MODE_FLAG_3D_L_DEPTH: u32 = 81920;
/// Stereo 3D layout field value for left-view, depth, graphics, and graphics-depth
/// (`L + depth + gfx + gfx-depth`) stereo.
pub const DRM_MODE_FLAG_3D_L_DEPTH_GFX_GFX_DEPTH: u32 = 98304;
/// Stereo 3D layout field value for top-and-bottom stereo.
pub const DRM_MODE_FLAG_3D_TOP_AND_BOTTOM: u32 = 114688;
/// Stereo 3D layout field value for half side-by-side stereo.
pub const DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF: u32 = 131072;
/// Picture aspect-ratio selector indicating that no aspect ratio is specified.
pub const DRM_MODE_PICTURE_ASPECT_NONE: u32 = 0;
/// Picture aspect-ratio selector for a 4:3 display aspect ratio.
pub const DRM_MODE_PICTURE_ASPECT_4_3: u32 = 1;
/// Picture aspect-ratio selector for a 16:9 display aspect ratio.
pub const DRM_MODE_PICTURE_ASPECT_16_9: u32 = 2;
/// Picture aspect-ratio selector for a 64:27 display aspect ratio.
pub const DRM_MODE_PICTURE_ASPECT_64_27: u32 = 3;
/// Picture aspect-ratio selector for a 256:135 display aspect ratio.
pub const DRM_MODE_PICTURE_ASPECT_256_135: u32 = 4;
/// Content-type selector indicating that no content classification is provided.
pub const DRM_MODE_CONTENT_TYPE_NO_DATA: u32 = 0;
/// Content-type selector for graphics content.
pub const DRM_MODE_CONTENT_TYPE_GRAPHICS: u32 = 1;
/// Content-type selector for photographic content.
pub const DRM_MODE_CONTENT_TYPE_PHOTO: u32 = 2;
/// Content-type selector for cinema content.
pub const DRM_MODE_CONTENT_TYPE_CINEMA: u32 = 3;
/// Content-type selector for game content.
pub const DRM_MODE_CONTENT_TYPE_GAME: u32 = 4;
/// Mask selecting the picture aspect-ratio field (bits 19 through 22) in mode flags.
pub const DRM_MODE_FLAG_PIC_AR_MASK: u32 = 7864320;
/// Mode flag encoding the `NONE` picture aspect-ratio selector in bits 19 through 22.
pub const DRM_MODE_FLAG_PIC_AR_NONE: u32 = 0;
/// Mode flag encoding a 4:3 picture aspect ratio in bits 19 through 22.
pub const DRM_MODE_FLAG_PIC_AR_4_3: u32 = 524288;
/// Mode flag encoding a 16:9 picture aspect ratio in bits 19 through 22.
pub const DRM_MODE_FLAG_PIC_AR_16_9: u32 = 1048576;
/// Mode flag encoding a 64:27 picture aspect ratio in bits 19 through 22.
pub const DRM_MODE_FLAG_PIC_AR_64_27: u32 = 1572864;
/// Mode flag encoding a 256:135 picture aspect ratio in bits 19 through 22.
pub const DRM_MODE_FLAG_PIC_AR_256_135: u32 = 2097152;
/// Mask of all non-deprecated timing and stereo-layout mode flags; excludes deprecated broadcast
/// and pixel-mux bits plus aspect-ratio bits.
pub const DRM_MODE_FLAG_ALL: u32 = 521215;
/// DPMS state value for a fully active display.
pub const DRM_MODE_DPMS_ON: u32 = 0;
/// DPMS state value for display standby power saving.
pub const DRM_MODE_DPMS_STANDBY: u32 = 1;
/// DPMS state value for display suspend power saving.
pub const DRM_MODE_DPMS_SUSPEND: u32 = 2;
/// DPMS state value for a powered-off display.
pub const DRM_MODE_DPMS_OFF: u32 = 3;
/// Scaling mode value that leaves output timing unmodified; the display or software may still
/// scale.
pub const DRM_MODE_SCALE_NONE: u32 = 0;
/// Scaling mode value that fills the display while ignoring the source aspect ratio.
pub const DRM_MODE_SCALE_FULLSCREEN: u32 = 1;
/// Scaling mode value that centers the image without scaling.
pub const DRM_MODE_SCALE_CENTER: u32 = 2;
/// Scaling mode value that fills the display while preserving the source aspect ratio.
pub const DRM_MODE_SCALE_ASPECT: u32 = 3;
/// Dithering mode value that disables dithering.
pub const DRM_MODE_DITHERING_OFF: u32 = 0;
/// Dithering mode value that enables dithering.
pub const DRM_MODE_DITHERING_ON: u32 = 1;
/// Dithering mode value that lets the driver choose dithering automatically.
pub const DRM_MODE_DITHERING_AUTO: u32 = 2;
/// Dirty-region tracking option indicating that explicit dirty notifications are off.
pub const DRM_MODE_DIRTY_OFF: u32 = 0;
/// Dirty-region tracking option indicating that explicit dirty notifications are on.
pub const DRM_MODE_DIRTY_ON: u32 = 1;
/// Dirty-region tracking option indicating that userspace annotates changes as pixel copies or
/// solid fills.
pub const DRM_MODE_DIRTY_ANNOTATE: u32 = 2;
/// Link-status property value indicating a healthy display link.
pub const DRM_MODE_LINK_STATUS_GOOD: u32 = 0;
/// Link-status property value indicating a degraded or failed display link that userspace should
/// re-probe.
pub const DRM_MODE_LINK_STATUS_BAD: u32 = 1;
/// Panel-type property value used when the panel technology is unknown.
pub const DRM_MODE_PANEL_TYPE_UNKNOWN: u32 = 0;
/// Panel-type property value identifying an OLED panel.
pub const DRM_MODE_PANEL_TYPE_OLED: u32 = 1;
/// Plane rotation flag representing 0 degrees of counter-clockwise rotation.
pub const DRM_MODE_ROTATE_0: u32 = 1;
/// Plane rotation flag representing 90 degrees of counter-clockwise rotation.
pub const DRM_MODE_ROTATE_90: u32 = 2;
/// Plane rotation flag representing 180 degrees of counter-clockwise rotation.
pub const DRM_MODE_ROTATE_180: u32 = 4;
/// Plane rotation flag representing 270 degrees of counter-clockwise rotation.
pub const DRM_MODE_ROTATE_270: u32 = 8;
/// Mask selecting all rotation flags in a plane's rotation property.
pub const DRM_MODE_ROTATE_MASK: u32 = 15;
/// Plane transform flag reflecting the image across the X axis.
pub const DRM_MODE_REFLECT_X: u32 = 16;
/// Plane transform flag reflecting the image across the Y axis.
pub const DRM_MODE_REFLECT_Y: u32 = 32;
/// Mask selecting the X-axis and Y-axis reflection flags in a plane's rotation property.
pub const DRM_MODE_REFLECT_MASK: u32 = 48;
/// Content-protection property value when protected output is not requested.
pub const DRM_MODE_CONTENT_PROTECTION_UNDESIRED: u32 = 0;
/// Content-protection property value when the client requests protected output.
pub const DRM_MODE_CONTENT_PROTECTION_DESIRED: u32 = 1;
/// Content-protection property value reported when the link has protection enabled.
pub const DRM_MODE_CONTENT_PROTECTION_ENABLED: u32 = 2;
/// Plane-presentation flag selecting the top field in an interlaced or field-sequential update.
pub const DRM_MODE_PRESENT_TOP_FIELD: u32 = 1;
/// Plane-presentation flag selecting the bottom field in an interlaced or field-sequential update.
pub const DRM_MODE_PRESENT_BOTTOM_FIELD: u32 = 2;
/// Encoder-type value for an unknown or absent encoder.
pub const DRM_MODE_ENCODER_NONE: u32 = 0;
/// Encoder type for an analog DAC output such as VGA.
pub const DRM_MODE_ENCODER_DAC: u32 = 1;
/// Encoder type for a Transition-Minimized Differential Signaling digital output such as DVI or
/// HDMI.
pub const DRM_MODE_ENCODER_TMDS: u32 = 2;
/// Encoder type for an internal LVDS display panel.
pub const DRM_MODE_ENCODER_LVDS: u32 = 3;
/// Encoder type for an analog television DAC output.
pub const DRM_MODE_ENCODER_TVDAC: u32 = 4;
/// Encoder type for a virtual encoder not backed by physical output hardware.
pub const DRM_MODE_ENCODER_VIRTUAL: u32 = 5;
/// Encoder type for a MIPI Display Serial Interface link.
pub const DRM_MODE_ENCODER_DSI: u32 = 6;
/// Encoder type for a DisplayPort Multi-Stream Transport encoder.
pub const DRM_MODE_ENCODER_DPMST: u32 = 7;
/// Encoder type for a parallel Display Pixel Interface output.
pub const DRM_MODE_ENCODER_DPI: u32 = 8;
/// Connector-type value used when the physical connector type is unknown.
pub const DRM_MODE_CONNECTOR_UNKNOWN: u32 = 0;
/// Connector type for an analog VGA (DE-15) output.
pub const DRM_MODE_CONNECTOR_VGA: u32 = 1;
/// Connector type for a DVI-I output carrying both digital and analog signals.
pub const DRM_MODE_CONNECTOR_DVII: u32 = 2;
/// Connector type for a digital-only DVI-D output.
pub const DRM_MODE_CONNECTOR_DVID: u32 = 3;
/// Connector type for an analog-only DVI-A output.
pub const DRM_MODE_CONNECTOR_DVIA: u32 = 4;
/// Connector type for composite video output.
pub const DRM_MODE_CONNECTOR_COMPOSITE: u32 = 5;
/// Connector type for S-Video output.
pub const DRM_MODE_CONNECTOR_SVIDEO: u32 = 6;
/// Connector type for an internal LVDS panel.
pub const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
/// Connector type for component video output.
pub const DRM_MODE_CONNECTOR_COMPONENT: u32 = 8;
/// Connector type for a 9-pin DIN video connector.
pub const DRM_MODE_CONNECTOR_9PINDIN: u32 = 9;
/// Connector type for a DisplayPort output.
pub const DRM_MODE_CONNECTOR_DISPLAYPORT: u32 = 10;
/// Connector type for an HDMI type-A output.
pub const DRM_MODE_CONNECTOR_HDMIA: u32 = 11;
/// Connector type for an HDMI type-B output.
pub const DRM_MODE_CONNECTOR_HDMIB: u32 = 12;
/// Connector type for a generic television output.
pub const DRM_MODE_CONNECTOR_TV: u32 = 13;
/// Connector type for an embedded DisplayPort (eDP) panel.
pub const DRM_MODE_CONNECTOR_EDP: u32 = 14;
/// Connector type for a virtual connector without physical sink hardware.
pub const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
/// Connector type for a MIPI Display Serial Interface panel.
pub const DRM_MODE_CONNECTOR_DSI: u32 = 16;
/// Connector type for a parallel Display Pixel Interface connector.
pub const DRM_MODE_CONNECTOR_DPI: u32 = 17;
/// Connector type for a writeback connector that captures a composition into memory.
pub const DRM_MODE_CONNECTOR_WRITEBACK: u32 = 18;
/// Connector type for an SPI display panel.
pub const DRM_MODE_CONNECTOR_SPI: u32 = 19;
/// Connector type for a USB display output.
pub const DRM_MODE_CONNECTOR_USB: u32 = 20;
/// Deprecated property flag that once marked a pending update; do not use.
pub const DRM_MODE_PROP_PENDING: u32 = 1;
/// Property flag indicating a numeric range defined by minimum and maximum values.
pub const DRM_MODE_PROP_RANGE: u32 = 2;
/// Property flag indicating that userspace cannot change the property's value.
pub const DRM_MODE_PROP_IMMUTABLE: u32 = 4;
/// Property flag indicating an enumerated value with named entries.
pub const DRM_MODE_PROP_ENUM: u32 = 8;
/// Property flag representing an immutable binary blob referenced by blob ID.
pub const DRM_MODE_PROP_BLOB: u32 = 16;
/// Property flag indicating a bitmask of enumerated entries.
pub const DRM_MODE_PROP_BITMASK: u32 = 32;
/// Mask of the legacy property-type bits: range, enum, blob, and bitmask.
pub const DRM_MODE_PROP_LEGACY_TYPE: u32 = 58;
/// Mask selecting the extended property-type field in bits 6 through 15.
pub const DRM_MODE_PROP_EXTENDED_TYPE: u32 = 65472;
/// Extended property type (ID 1) representing a reference to another KMS object.
pub const DRM_MODE_PROP_OBJECT: u32 = 64;
/// Extended property type (ID 2) representing a signed integer range.
pub const DRM_MODE_PROP_SIGNED_RANGE: u32 = 128;
/// Property flag marking an atomic-only property hidden from clients without
/// `DRM_CLIENT_CAP_ATOMIC`.
pub const DRM_MODE_PROP_ATOMIC: u32 = 2147483648;
/// KMS object-type identifier for a CRTC (`0xcccccccc`).
pub const DRM_MODE_OBJECT_CRTC: u32 = 3435973836;
/// KMS object-type identifier for a connector (`0xc0c0c0c0`).
pub const DRM_MODE_OBJECT_CONNECTOR: u32 = 3233857728;
/// KMS object-type identifier for an encoder (`0xe0e0e0e0`).
pub const DRM_MODE_OBJECT_ENCODER: u32 = 3772834016;
/// KMS object-type identifier for a display mode (`0xdededede`).
pub const DRM_MODE_OBJECT_MODE: u32 = 3739147998;
/// KMS object-type identifier for a property (`0xb0b0b0b0`).
pub const DRM_MODE_OBJECT_PROPERTY: u32 = 2964369584;
/// KMS object-type identifier for a framebuffer (`0xfbfbfbfb`).
pub const DRM_MODE_OBJECT_FB: u32 = 4227595259;
/// KMS object-type identifier for a property blob (`0xbbbbbbbb`).
pub const DRM_MODE_OBJECT_BLOB: u32 = 3149642683;
/// KMS object-type identifier for a plane (`0xeeeeeeee`).
pub const DRM_MODE_OBJECT_PLANE: u32 = 4008636142;
/// KMS object-type identifier for a plane color-pipeline operation (`0xfafafafa`).
pub const DRM_MODE_OBJECT_COLOROP: u32 = 4210752250;
/// Wildcard KMS object-type value accepted where an ioctl operates on any object type.
pub const DRM_MODE_OBJECT_ANY: u32 = 0;
/// Framebuffer flag marking scanout as interlaced.
pub const DRM_MODE_FB_INTERLACED: u32 = 1;
/// Framebuffer flag enabling the per-plane format modifier array in `DRM_IOCTL_MODE_ADDFB2` and
/// `DRM_IOCTL_MODE_GETFB2`.
pub const DRM_MODE_FB_MODIFIERS: u32 = 2;
/// Dirty-framebuffer flag indicating paired source and destination clip rectangles represent pixel
/// copies.
pub const DRM_MODE_FB_DIRTY_ANNOTATE_COPY: u32 = 1;
/// Dirty-framebuffer flag indicating each clip rectangle is filled with the supplied single color.
pub const DRM_MODE_FB_DIRTY_ANNOTATE_FILL: u32 = 2;
/// Mask of valid dirty-framebuffer annotation flags.
pub const DRM_MODE_FB_DIRTY_FLAGS: u32 = 3;
/// Maximum number of clip rectangles accepted by one `DRM_IOCTL_MODE_DIRTYFB` request.
pub const DRM_MODE_FB_DIRTY_MAX_CLIPS: u32 = 256;
/// Cursor action flag selecting cursor-buffer-object update mode.
pub const DRM_MODE_CURSOR_BO: u32 = 1;
/// Cursor action flag selecting cursor-position update mode.
pub const DRM_MODE_CURSOR_MOVE: u32 = 2;
/// Mask of valid `DRM_MODE_CURSOR_*` action flags.
pub const DRM_MODE_CURSOR_FLAGS: u32 = 3;
/// Page-flip flag requesting a completion event after the flip.
pub const DRM_MODE_PAGE_FLIP_EVENT: u32 = 1;
/// Page-flip flag requesting immediate asynchronous application, which may tear.
pub const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 2;
/// Page-flip flag treating the target sequence as an absolute vertical-blank sequence.
pub const DRM_MODE_PAGE_FLIP_TARGET_ABSOLUTE: u32 = 4;
/// Page-flip flag treating the target sequence as relative to the current vertical-blank sequence.
pub const DRM_MODE_PAGE_FLIP_TARGET_RELATIVE: u32 = 8;
/// Mask selecting the page-flip target-sequence mode: absolute or relative.
pub const DRM_MODE_PAGE_FLIP_TARGET: u32 = 12;
/// Mask of all flags accepted by the legacy `DRM_IOCTL_MODE_PAGE_FLIP` ioctl.
pub const DRM_MODE_PAGE_FLIP_FLAGS: u32 = 15;
/// Atomic-commit flag that validates the configuration without applying it to hardware.
pub const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 256;
/// Atomic-commit flag requesting an immediate return while the update is applied asynchronously.
pub const DRM_MODE_ATOMIC_NONBLOCK: u32 = 512;
/// Atomic-commit flag permitting updates that can cause transient visual artifacts; without it such
/// updates fail with `-EINVAL`.
pub const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 1024;
/// Mask of all flags accepted in an atomic commit request, combining page-flip, test-only,
/// nonblocking, and allow-modeset bits.
pub const DRM_MODE_ATOMIC_FLAGS: u32 = 1795;
/// Flag bit in a DRM format FOURCC indicating big-endian component packing instead of little-endian
/// order.
pub const DRM_FORMAT_BIG_ENDIAN: u32 = 2147483648;
/// Reserved invalid pixel-format FOURCC value (0).
pub const DRM_FORMAT_INVALID: u32 = 0;
/// 1-bpp color-indexed format storing eight pixels per byte as `C0:C1:C2:C3:C4:C5:C6:C7` with 1 bit
/// each.
pub const DRM_FORMAT_C1: u32 = 538980675;
/// 2-bpp color-indexed format storing four pixels per byte as `C0:C1:C2:C3` with 2 bits each.
pub const DRM_FORMAT_C2: u32 = 538980931;
/// 4-bpp color-indexed format storing two pixels per byte as `C0:C1` with 4 bits each.
pub const DRM_FORMAT_C4: u32 = 538981443;
/// 8-bpp color-indexed format storing one 8-bit palette index (`C`) per pixel.
pub const DRM_FORMAT_C8: u32 = 538982467;
/// 1-bpp darkness format (higher value is darker) storing eight pixels per byte as
/// `D0:D1:D2:D3:D4:D5:D6:D7`.
pub const DRM_FORMAT_D1: u32 = 538980676;
/// 2-bpp darkness format (higher value is darker) storing four pixels per byte as `D0:D1:D2:D3`.
pub const DRM_FORMAT_D2: u32 = 538980932;
/// 4-bpp darkness format (higher value is darker) storing two pixels per byte as `D0:D1`.
pub const DRM_FORMAT_D4: u32 = 538981444;
/// 8-bpp darkness format storing one 8-bit sample per pixel, where higher values represent darker
/// output.
pub const DRM_FORMAT_D8: u32 = 538982468;
/// 1-bpp red-only format (higher value is brighter) storing eight pixels per byte as
/// `R0:R1:R2:R3:R4:R5:R6:R7`.
pub const DRM_FORMAT_R1: u32 = 538980690;
/// 2-bpp red-only format (higher value is brighter) storing four pixels per byte as `R0:R1:R2:R3`.
pub const DRM_FORMAT_R2: u32 = 538980946;
/// 4-bpp red-only format (higher value is brighter) storing two pixels per byte as `R0:R1`.
pub const DRM_FORMAT_R4: u32 = 538981458;
/// 8-bpp single-channel red format storing one 8-bit red sample per pixel.
pub const DRM_FORMAT_R8: u32 = 538982482;
/// 16-bpp red-only container with a 10-bit sample and 6 padding bits (`x:R` = 6:10, little endian).
pub const DRM_FORMAT_R10: u32 = 540029266;
/// 16-bpp red-only container with a 12-bit sample and 4 padding bits (`x:R` = 4:12, little endian).
pub const DRM_FORMAT_R12: u32 = 540160338;
/// 16-bpp single-channel red format storing one 16-bit little-endian red sample per pixel.
pub const DRM_FORMAT_R16: u32 = 540422482;
/// 16-bpp two-channel format with 8-bit red and green samples in little-endian `R:G` order.
pub const DRM_FORMAT_RG88: u32 = 943212370;
/// 16-bpp two-channel format with 8-bit green and red samples in little-endian `G:R` order.
pub const DRM_FORMAT_GR88: u32 = 943215175;
/// 32-bpp two-channel format with 16-bit red and green samples in little-endian `R:G` order.
pub const DRM_FORMAT_RG1616: u32 = 842221394;
/// 32-bpp two-channel format with 16-bit green and red samples in little-endian `G:R` order.
pub const DRM_FORMAT_GR1616: u32 = 842224199;
/// 8-bpp RGB format packed into one byte as `R:G:B` with 3:3:2 bits per component.
pub const DRM_FORMAT_RGB332: u32 = 943867730;
/// 8-bpp RGB format packed into one byte as `B:G:R` with 2:3:3 bits per component.
pub const DRM_FORMAT_BGR233: u32 = 944916290;
/// 16-bpp RGB format stored little-endian as `x:R:G:B` with 4 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_XRGB4444: u32 = 842093144;
/// 16-bpp RGB format stored little-endian as `x:B:G:R` with 4 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_XBGR4444: u32 = 842089048;
/// 16-bpp RGB format stored little-endian as `R:G:B:x` with 4 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_RGBX4444: u32 = 842094674;
/// 16-bpp RGB format stored little-endian as `B:G:R:x` with 4 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_BGRX4444: u32 = 842094658;
/// 16-bpp RGBA format stored little-endian as `A:R:G:B` with 4 bits per component.
pub const DRM_FORMAT_ARGB4444: u32 = 842093121;
/// 16-bpp RGBA format stored little-endian as `A:B:G:R` with 4 bits per component.
pub const DRM_FORMAT_ABGR4444: u32 = 842089025;
/// 16-bpp RGBA format stored little-endian as `R:G:B:A` with 4 bits per component.
pub const DRM_FORMAT_RGBA4444: u32 = 842088786;
/// 16-bpp RGBA format stored little-endian as `B:G:R:A` with 4 bits per component.
pub const DRM_FORMAT_BGRA4444: u32 = 842088770;
/// 16-bpp RGB format stored little-endian as `x:R:G:B` with 1:5:5:5 bits and an unused `x` bit.
pub const DRM_FORMAT_XRGB1555: u32 = 892424792;
/// 16-bpp RGB format stored little-endian as `x:B:G:R` with 1:5:5:5 bits and an unused `x` bit.
pub const DRM_FORMAT_XBGR1555: u32 = 892420696;
/// 16-bpp RGB format stored little-endian as `R:G:B:x` with 5:5:5:1 bits and an unused `x` bit.
pub const DRM_FORMAT_RGBX5551: u32 = 892426322;
/// 16-bpp RGB format stored little-endian as `B:G:R:x` with 5:5:5:1 bits and an unused `x` bit.
pub const DRM_FORMAT_BGRX5551: u32 = 892426306;
/// 16-bpp RGBA format stored little-endian as `A:R:G:B` with 1:5:5:5 bits.
pub const DRM_FORMAT_ARGB1555: u32 = 892424769;
/// 16-bpp RGBA format stored little-endian as `A:B:G:R` with 1:5:5:5 bits.
pub const DRM_FORMAT_ABGR1555: u32 = 892420673;
/// 16-bpp RGBA format stored little-endian as `R:G:B:A` with 5:5:5:1 bits.
pub const DRM_FORMAT_RGBA5551: u32 = 892420434;
/// 16-bpp RGBA format stored little-endian as `B:G:R:A` with 5:5:5:1 bits.
pub const DRM_FORMAT_BGRA5551: u32 = 892420418;
/// 16-bpp RGB format stored little-endian as `R:G:B` with 5:6:5 bits per component.
pub const DRM_FORMAT_RGB565: u32 = 909199186;
/// 16-bpp RGB format stored little-endian as `B:G:R` with 5:6:5 bits per component.
pub const DRM_FORMAT_BGR565: u32 = 909199170;
/// 24-bpp RGB format stored little-endian as three 8-bit components in `R:G:B` order.
pub const DRM_FORMAT_RGB888: u32 = 875710290;
/// 24-bpp RGB format stored little-endian as three 8-bit components in `B:G:R` order.
pub const DRM_FORMAT_BGR888: u32 = 875710274;
/// 32-bpp RGB format stored little-endian as `x:R:G:B` with 8 bits per channel and an unused `x`
/// byte.
pub const DRM_FORMAT_XRGB8888: u32 = 875713112;
/// 32-bpp RGB format stored little-endian as `x:B:G:R` with 8 bits per channel and an unused `x`
/// byte.
pub const DRM_FORMAT_XBGR8888: u32 = 875709016;
/// 32-bpp RGB format stored little-endian as `R:G:B:x` with 8 bits per channel and an unused `x`
/// byte.
pub const DRM_FORMAT_RGBX8888: u32 = 875714642;
/// 32-bpp RGB format stored little-endian as `B:G:R:x` with 8 bits per channel and an unused `x`
/// byte.
pub const DRM_FORMAT_BGRX8888: u32 = 875714626;
/// 32-bpp RGBA format stored little-endian as `A:R:G:B` with 8 bits per component.
pub const DRM_FORMAT_ARGB8888: u32 = 875713089;
/// 32-bpp RGBA format stored little-endian as `A:B:G:R` with 8 bits per component.
pub const DRM_FORMAT_ABGR8888: u32 = 875708993;
/// 32-bpp RGBA format stored little-endian as `R:G:B:A` with 8 bits per component.
pub const DRM_FORMAT_RGBA8888: u32 = 875708754;
/// 32-bpp RGBA format stored little-endian as `B:G:R:A` with 8 bits per component.
pub const DRM_FORMAT_BGRA8888: u32 = 875708738;
/// 32-bpp RGB format stored little-endian as `x:R:G:B` with 2:10:10:10 bits and an unused `x`
/// channel.
pub const DRM_FORMAT_XRGB2101010: u32 = 808669784;
/// 32-bpp RGB format stored little-endian as `x:B:G:R` with 2:10:10:10 bits and an unused `x`
/// channel.
pub const DRM_FORMAT_XBGR2101010: u32 = 808665688;
/// 32-bpp RGB format stored little-endian as `R:G:B:x` with 10:10:10:2 bits and an unused `x`
/// channel.
pub const DRM_FORMAT_RGBX1010102: u32 = 808671314;
/// 32-bpp RGB format stored little-endian as `B:G:R:x` with 10:10:10:2 bits and an unused `x`
/// channel.
pub const DRM_FORMAT_BGRX1010102: u32 = 808671298;
/// 32-bpp RGBA format stored little-endian as `A:R:G:B` with 2:10:10:10 bits.
pub const DRM_FORMAT_ARGB2101010: u32 = 808669761;
/// 32-bpp RGBA format stored little-endian as `A:B:G:R` with 2:10:10:10 bits.
pub const DRM_FORMAT_ABGR2101010: u32 = 808665665;
/// 32-bpp RGBA format stored little-endian as `R:G:B:A` with 10:10:10:2 bits.
pub const DRM_FORMAT_RGBA1010102: u32 = 808665426;
/// 32-bpp RGBA format stored little-endian as `B:G:R:A` with 10:10:10:2 bits.
pub const DRM_FORMAT_BGRA1010102: u32 = 808665410;
/// 48-bpp RGB format stored little-endian as three 16-bit components in `R:G:B` order.
pub const DRM_FORMAT_RGB161616: u32 = 942950226;
/// 48-bpp RGB format stored little-endian as three 16-bit components in `B:G:R` order.
pub const DRM_FORMAT_BGR161616: u32 = 942950210;
/// 64-bpp RGB format stored little-endian as `x:R:G:B` with 16 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_XRGB16161616: u32 = 942953048;
/// 64-bpp RGB format stored little-endian as `x:B:G:R` with 16 bits per channel and an unused `x`
/// channel.
pub const DRM_FORMAT_XBGR16161616: u32 = 942948952;
/// 64-bpp RGBA format stored little-endian as `A:R:G:B` with 16 bits per component.
pub const DRM_FORMAT_ARGB16161616: u32 = 942953025;
/// 64-bpp RGBA format stored little-endian as `A:B:G:R` with 16 bits per component.
pub const DRM_FORMAT_ABGR16161616: u32 = 942948929;
/// 64-bpp RGB format stored little-endian as `x:R:G:B` with 16-bit IEEE 754-2008 binary16 channels
/// and an unused `x` channel.
pub const DRM_FORMAT_XRGB16161616F: u32 = 1211388504;
/// 64-bpp RGB format stored little-endian as `x:B:G:R` with 16-bit IEEE 754-2008 binary16 channels
/// and an unused `x` channel.
pub const DRM_FORMAT_XBGR16161616F: u32 = 1211384408;
/// 64-bpp RGBA format stored little-endian as `A:R:G:B` with 16-bit IEEE 754-2008 binary16
/// channels.
pub const DRM_FORMAT_ARGB16161616F: u32 = 1211388481;
/// 64-bpp RGBA format stored little-endian as `A:B:G:R` with 16-bit IEEE 754-2008 binary16
/// channels.
pub const DRM_FORMAT_ABGR16161616F: u32 = 1211384385;
/// 16-bpp single-channel red format storing one IEEE 754-2008 binary16 value per pixel.
pub const DRM_FORMAT_R16F: u32 = 1210064978;
/// 32-bpp two-channel floating-point format with 16-bit IEEE 754-2008 binary16 green and red
/// samples in `G:R` order.
pub const DRM_FORMAT_GR1616F: u32 = 1210077767;
/// 48-bpp RGB floating-point format with 16-bit IEEE 754-2008 binary16 samples in `B:G:R` order.
pub const DRM_FORMAT_BGR161616F: u32 = 1213351746;
/// 32-bpp single-channel red format storing one IEEE 754-2008 binary32 value per pixel.
pub const DRM_FORMAT_R32F: u32 = 1176510546;
/// 64-bpp two-channel floating-point format with 32-bit green and red samples in `G:R` order.
pub const DRM_FORMAT_GR3232F: u32 = 1176523335;
/// 96-bpp RGB floating-point format with three 32-bit samples in `B:G:R` order.
pub const DRM_FORMAT_BGR323232F: u32 = 1179797314;
/// 128-bpp RGBA floating-point format with four 32-bit samples in `A:B:G:R` order.
pub const DRM_FORMAT_ABGR32323232F: u32 = 1178092097;
/// 64-bpp four-channel format storing `A:x:B:x:G:x:R:x` with 10-bit alpha/RGB components and 6
/// padding bits after each.
pub const DRM_FORMAT_AXBXGXRX106106106106: u32 = 808534593;
/// 32-bpp packed 4:2:2 YCbCr format for two pixels as `Cr0:Y1:Cb0:Y0`, 8 bits each in little-endian
/// order.
pub const DRM_FORMAT_YUYV: u32 = 1448695129;
/// 32-bpp packed 4:2:2 YCbCr format for two pixels as `Cb0:Y1:Cr0:Y0`, 8 bits each in little-endian
/// order.
pub const DRM_FORMAT_YVYU: u32 = 1431918169;
/// 32-bpp packed 4:2:2 YCbCr format for two pixels as `Y1:Cr0:Y0:Cb0`, 8 bits each in little-endian
/// order.
pub const DRM_FORMAT_UYVY: u32 = 1498831189;
/// 32-bpp packed 4:2:2 YCbCr format for two pixels as `Y1:Cb0:Y0:Cr0`, 8 bits each in little-endian
/// order.
pub const DRM_FORMAT_VYUY: u32 = 1498765654;
/// 32-bpp packed 4:4:4 YCbCr format with alpha, stored little-endian as `A:Y:Cb:Cr` with 8 bits
/// each.
pub const DRM_FORMAT_AYUV: u32 = 1448433985;
/// 32-bpp packed 4:4:4 YCbCr format with alpha, stored little-endian as `A:Cr:Cb:Y` with 8 bits
/// each.
pub const DRM_FORMAT_AVUY8888: u32 = 1498764865;
/// 32-bpp packed 4:4:4 YCbCr format with an unused `X` byte, stored little-endian as `X:Y:Cb:Cr`.
pub const DRM_FORMAT_XYUV8888: u32 = 1448434008;
/// 32-bpp packed 4:4:4 YCbCr format with an unused `X` byte, stored little-endian as `X:Cr:Cb:Y`.
pub const DRM_FORMAT_XVUY8888: u32 = 1498764888;
/// 24-bpp packed 4:4:4 YCbCr format stored little-endian as `Cr:Cb:Y` with 8 bits each.
pub const DRM_FORMAT_VUY888: u32 = 875713878;
/// Packed 10-bit YCbCr format with 10 bits each for Y, U, and V in that order; usable only with a
/// non-linear modifier.
pub const DRM_FORMAT_VUY101010: u32 = 808670550;
/// 32-bpp packed 4:4:4 YCbCr format stored little-endian in `X:V:U:Y` (`X:Cr:Cb:Y`) order with
/// 2:10:10:10 bits.
pub const DRM_FORMAT_XVUY2101010: u32 = 808671576;
/// 64-bpp packed 4:2:2 YCbCr format for two pixels, stored little-endian as `Cr0:0:Y1:0:Cb0:0:Y0:0`
/// with 10:6 fields and MSB-aligned samples.
pub const DRM_FORMAT_Y210: u32 = 808530521;
/// 64-bpp packed 4:2:2 YCbCr format for two pixels, stored little-endian as `Cr0:0:Y1:0:Cb0:0:Y0:0`
/// with 12:4 fields and MSB-aligned samples.
pub const DRM_FORMAT_Y212: u32 = 842084953;
/// 64-bpp packed 4:2:2 YCbCr format for two pixels, stored little-endian as `Cr0:Y1:Cb0:Y0` with 16
/// bits per component.
pub const DRM_FORMAT_Y216: u32 = 909193817;
/// 32-bpp packed 4:4:4 YCbCr format with alpha, stored little-endian as `A:Cr:Y:Cb` with 2:10:10:10
/// bits.
pub const DRM_FORMAT_Y410: u32 = 808531033;
/// 64-bpp packed 4:4:4 YCbCr format with alpha, stored little-endian as `A:0:Cr:0:Y:0:Cb:0` with
/// 12:4 fields.
pub const DRM_FORMAT_Y412: u32 = 842085465;
/// 64-bpp packed 4:4:4 YCbCr format with alpha, stored little-endian as `A:Cr:Y:Cb` with 16 bits
/// per component.
pub const DRM_FORMAT_Y416: u32 = 909194329;
/// 32-bpp packed 4:4:4 YCbCr format stored little-endian as `X:Cr:Y:Cb` with 2:10:10:10 bits.
pub const DRM_FORMAT_XVYU2101010: u32 = 808670808;
/// 64-bpp packed 4:4:4 YCbCr format stored little-endian as `X:0:Cr:0:Y:0:Cb:0` with 12:4 fields.
pub const DRM_FORMAT_XVYU12_16161616: u32 = 909334104;
/// 64-bpp packed 4:4:4 YCbCr format stored little-endian as `X:Cr:Y:Cb` with 16 bits per component.
pub const DRM_FORMAT_XVYU16161616: u32 = 942954072;
/// Packed 2x2-tiled 8-bit 4:2:0 YCbCr format with alpha as
/// `A3:A2:Y3:pad:Cr0:pad:Y2:pad:A1:A0:Y1:pad:Cb0:pad:Y0:pad` in 64 bits.
pub const DRM_FORMAT_Y0L0: u32 = 810299481;
/// Packed 2x2-tiled 8-bit 4:2:0 YCbCr format without alpha as
/// `X3:X2:Y3:pad:Cr0:pad:Y2:pad:X1:X0:Y1:pad:Cb0:pad:Y0:pad` in 64 bits.
pub const DRM_FORMAT_X0L0: u32 = 810299480;
/// Packed 2x2-tiled 10-bit 4:2:0 YCbCr format with alpha as `A3:A2:Y3:Cr0:Y2:A1:A0:Y1:Cb0:Y0` in 64
/// bits.
pub const DRM_FORMAT_Y0L2: u32 = 843853913;
/// Packed 2x2-tiled 10-bit 4:2:0 YCbCr format without alpha as `X3:X2:Y3:Cr0:Y2:X1:X0:Y1:Cb0:Y0` in
/// 64 bits.
pub const DRM_FORMAT_X0L2: u32 = 843853912;
/// Single-plane 4:2:0 YUV format with 8-bit Y, U, V components; the linear layout is undefined and
/// requires a non-linear modifier.
pub const DRM_FORMAT_YUV420_8BIT: u32 = 942691673;
/// Single-plane 4:2:0 YUV format with 10-bit Y, U, V components; the linear layout is undefined and
/// requires a non-linear modifier.
pub const DRM_FORMAT_YUV420_10BIT: u32 = 808539481;
/// Two-plane format with `XRGB8888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_XRGB8888_A8: u32 = 943805016;
/// Two-plane format with `XBGR8888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_XBGR8888_A8: u32 = 943800920;
/// Two-plane format with `RGBX8888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_RGBX8888_A8: u32 = 943806546;
/// Two-plane format with `BGRX8888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_BGRX8888_A8: u32 = 943806530;
/// Two-plane format with `RGB888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_RGB888_A8: u32 = 943798354;
/// Two-plane format with `BGR888` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_BGR888_A8: u32 = 943798338;
/// Two-plane format with `RGB565` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_RGB565_A8: u32 = 943797586;
/// Two-plane format with `BGR565` on plane 0 and a separate 8-bit alpha plane on plane 1.
pub const DRM_FORMAT_BGR565_A8: u32 = 943797570;
/// Two-plane 8-bit 4:2:0 YCbCr format: plane 0 is Y and plane 1 is interleaved Cr:Cb with 2x2
/// chroma subsampling.
pub const DRM_FORMAT_NV12: u32 = 842094158;
/// Two-plane 8-bit 4:2:0 YCbCr format: plane 0 is Y and plane 1 is interleaved Cb:Cr with 2x2
/// chroma subsampling.
pub const DRM_FORMAT_NV21: u32 = 825382478;
/// Two-plane 8-bit 4:2:2 YCbCr format: plane 0 is Y and plane 1 is interleaved Cr:Cb with 2x1
/// chroma subsampling.
pub const DRM_FORMAT_NV16: u32 = 909203022;
/// Two-plane 8-bit 4:2:2 YCbCr format: plane 0 is Y and plane 1 is interleaved Cb:Cr with 2x1
/// chroma subsampling.
pub const DRM_FORMAT_NV61: u32 = 825644622;
/// Two-plane 8-bit 4:4:4 YCbCr format: plane 0 is Y and plane 1 is interleaved Cr:Cb without chroma
/// subsampling.
pub const DRM_FORMAT_NV24: u32 = 875714126;
/// Two-plane 8-bit 4:4:4 YCbCr format: plane 0 is Y and plane 1 is interleaved Cb:Cr without chroma
/// subsampling.
pub const DRM_FORMAT_NV42: u32 = 842290766;
/// Two-plane 10-bit 4:2:0 YCbCr format packing four Y samples in 5 bytes on plane 0 and two Cr:Cb
/// sample pairs in 5 bytes on plane 1.
pub const DRM_FORMAT_NV15: u32 = 892425806;
/// Two-plane 10-bit 4:2:2 YCbCr format packing four Y samples in 5 bytes on plane 0 and two Cr:Cb
/// sample pairs in 5 bytes on plane 1.
pub const DRM_FORMAT_NV20: u32 = 808605262;
/// Two-plane 10-bit 4:4:4 YCbCr format packing Y samples in 40-bit groups on plane 0 and
/// interleaved Cr:Cb sample pairs in 40-bit groups on plane 1.
pub const DRM_FORMAT_NV30: u32 = 808670798;
/// Two-plane 4:2:2 YCbCr format with 10-bit MSB-aligned samples: plane 0 is `Y:x` (10:6) and plane
/// 1 is `Cr:x:Cb:x` (10:6:10:6).
pub const DRM_FORMAT_P210: u32 = 808530512;
/// Two-plane 4:2:0 YCbCr format with 10-bit MSB-aligned samples: plane 0 is `Y:x` (10:6) and plane
/// 1 is `Cr:x:Cb:x` (10:6:10:6).
pub const DRM_FORMAT_P010: u32 = 808530000;
/// Two-plane 4:2:0 YCbCr format with 12-bit MSB-aligned samples: plane 0 is `Y:x` (12:4) and plane
/// 1 is `Cr:x:Cb:x` (12:4:12:4).
pub const DRM_FORMAT_P012: u32 = 842084432;
/// Two-plane 4:2:0 YCbCr format with 16-bit samples: plane 0 is Y and plane 1 is interleaved Cr:Cb
/// (16:16).
pub const DRM_FORMAT_P016: u32 = 909193296;
/// Two-plane packed 10-bit 4:2:0 YCbCr format: plane 0 packs `x:Y2:Y1:Y0` (2:10:10:10) and plane 1
/// packs three Cr:Cb pairs with 2-bit padding.
pub const DRM_FORMAT_P030: u32 = 808661072;
/// Two-plane packed 10-bit 4:2:2 YCbCr format using the same 4-byte Y and 8-byte Cr:Cb packing
/// groups as `DRM_FORMAT_P030`.
pub const DRM_FORMAT_P230: u32 = 808661584;
/// Three-plane non-subsampled YCbCr format with 10-bit MSB-aligned samples in 16-bit words, stored
/// as Y, Cb, Cr planes.
pub const DRM_FORMAT_Q410: u32 = 808531025;
/// Three-plane non-subsampled YCrCb format with 10-bit MSB-aligned samples in 16-bit words, stored
/// as Y, Cr, Cb planes.
pub const DRM_FORMAT_Q401: u32 = 825242705;
/// Three-plane non-subsampled YCbCr format using packed 10-bit samples, with three samples stored
/// in each 32-bit word per plane.
pub const DRM_FORMAT_T430: u32 = 808662100;
/// Three-plane LSB-aligned 10-bit YCbCr format in 16-bit little-endian words with 6 zero padding
/// bits and 2x2 chroma subsampling.
pub const DRM_FORMAT_S010: u32 = 808530003;
/// Three-plane LSB-aligned 10-bit YCbCr format in 16-bit little-endian words with 6 zero padding
/// bits and 2x1 chroma subsampling.
pub const DRM_FORMAT_S210: u32 = 808530515;
/// Three-plane LSB-aligned 10-bit YCbCr format in 16-bit little-endian words with 6 zero padding
/// bits and no chroma subsampling.
pub const DRM_FORMAT_S410: u32 = 808531027;
/// Three-plane LSB-aligned 12-bit YCbCr format in 16-bit little-endian words with 4 zero padding
/// bits and 2x2 chroma subsampling.
pub const DRM_FORMAT_S012: u32 = 842084435;
/// Three-plane LSB-aligned 12-bit YCbCr format in 16-bit little-endian words with 4 zero padding
/// bits and 2x1 chroma subsampling.
pub const DRM_FORMAT_S212: u32 = 842084947;
/// Three-plane LSB-aligned 12-bit YCbCr format in 16-bit little-endian words with 4 zero padding
/// bits and no chroma subsampling.
pub const DRM_FORMAT_S412: u32 = 842085459;
/// Three-plane 16-bit YCbCr format with 2x2 chroma subsampling.
pub const DRM_FORMAT_S016: u32 = 909193299;
/// Three-plane 16-bit YCbCr format with 2x1 chroma subsampling.
pub const DRM_FORMAT_S216: u32 = 909193811;
/// Three-plane 16-bit YCbCr format without chroma subsampling.
pub const DRM_FORMAT_S416: u32 = 909194323;
/// Three-plane 4:1:0 YUV format with 8-bit Y first, then 4x4-subsampled Cb and Cr planes.
pub const DRM_FORMAT_YUV410: u32 = 961959257;
/// Three-plane 4:1:0 YCrCb format with 8-bit Y first, then 4x4-subsampled Cr and Cb planes.
pub const DRM_FORMAT_YVU410: u32 = 961893977;
/// Three-plane 4:1:1 YUV format with 8-bit Y first, then 4x1-subsampled Cb and Cr planes.
pub const DRM_FORMAT_YUV411: u32 = 825316697;
/// Three-plane 4:1:1 YCrCb format with 8-bit Y first, then 4x1-subsampled Cr and Cb planes.
pub const DRM_FORMAT_YVU411: u32 = 825316953;
/// Three-plane 4:2:0 YUV format with 8-bit Y first, then 2x2-subsampled Cb and Cr planes.
pub const DRM_FORMAT_YUV420: u32 = 842093913;
/// Three-plane 4:2:0 YCrCb format with 8-bit Y first, then 2x2-subsampled Cr and Cb planes.
pub const DRM_FORMAT_YVU420: u32 = 842094169;
/// Three-plane 4:2:2 YUV format with 8-bit Y first, then 2x1-subsampled Cb and Cr planes.
pub const DRM_FORMAT_YUV422: u32 = 909202777;
/// Three-plane 4:2:2 YCrCb format with 8-bit Y first, then 2x1-subsampled Cr and Cb planes.
pub const DRM_FORMAT_YVU422: u32 = 909203033;
/// Three-plane 4:4:4 YUV format with 8-bit Y, Cb, and Cr planes without chroma subsampling.
pub const DRM_FORMAT_YUV444: u32 = 875713881;
/// Three-plane 4:4:4 YCrCb format with 8-bit Y, Cr, and Cb planes without chroma subsampling.
pub const DRM_FORMAT_YVU444: u32 = 875714137;
/// Single-plane 8-bit luma-only (greyscale) format with FOURCC `GREY`, storing one Y byte per
/// pixel.
pub const DRM_FORMAT_Y8: u32 = 1497715271;
/// Single-plane packed 10-bit luma format storing three Y samples per 32-bit word as `X:Y2:Y1:Y0`
/// with 2:10:10:10 bits.
pub const DRM_FORMAT_XYYY2101010: u32 = 876695641;
/// Vendor identifier 0 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// representing vendor-neutral layouts.
pub const DRM_FORMAT_MOD_VENDOR_NONE: u64 = 0;
/// Vendor identifier 1 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Intel.
pub const DRM_FORMAT_MOD_VENDOR_INTEL: u64 = 1;
/// Vendor identifier 2 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to AMD.
pub const DRM_FORMAT_MOD_VENDOR_AMD: u64 = 2;
/// Vendor identifier 3 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to NVIDIA.
pub const DRM_FORMAT_MOD_VENDOR_NVIDIA: u64 = 3;
/// Vendor identifier 4 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Samsung.
pub const DRM_FORMAT_MOD_VENDOR_SAMSUNG: u64 = 4;
/// Vendor identifier 5 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Qualcomm.
pub const DRM_FORMAT_MOD_VENDOR_QCOM: u64 = 5;
/// Vendor identifier 6 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Vivante.
pub const DRM_FORMAT_MOD_VENDOR_VIVANTE: u64 = 6;
/// Vendor identifier 7 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Broadcom.
pub const DRM_FORMAT_MOD_VENDOR_BROADCOM: u64 = 7;
/// Vendor identifier 8 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Arm.
pub const DRM_FORMAT_MOD_VENDOR_ARM: u64 = 8;
/// Vendor identifier 9 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Allwinner.
pub const DRM_FORMAT_MOD_VENDOR_ALLWINNER: u64 = 9;
/// Vendor identifier 10 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Amlogic.
pub const DRM_FORMAT_MOD_VENDOR_AMLOGIC: u64 = 10;
/// Vendor identifier 11 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to MediaTek.
pub const DRM_FORMAT_MOD_VENDOR_MTK: u64 = 11;
/// Vendor identifier 12 placed in the upper 8 bits of a DRM format modifier by `fourcc_mod_code`,
/// assigned to Apple.
pub const DRM_FORMAT_MOD_VENDOR_APPLE: u64 = 12;
/// Reserved all-ones 56-bit vendor payload (`(1 << 56) - 1`) used to form invalid format-modifier
/// sentinels.
pub const DRM_FORMAT_RESERVED: u64 = 72057594037927935;
/// Vendor-neutral alias for `DRM_FORMAT_MOD_SAMSUNG_16_16_TILE`: 16x16-pixel row-major tiles with
/// chroma aligned to luma blocks.
pub const DRM_FORMAT_MOD_GENERIC_16_16_TILE: u64 = 288230376151711746;
/// Invalid format-modifier sentinel, `fourcc_mod_code(NONE, DRM_FORMAT_RESERVED)`, used to
/// terminate lists or report errors.
pub const DRM_FORMAT_MOD_INVALID: u64 = 72057594037927935;
/// Explicit linear pixel layout with no tiling or compression; distinct from omitting
/// `DRM_MODE_FB_MODIFIERS`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Deprecated value-0 alias for a linear layout; modifier use is signalled out-of-band by
/// `DRM_MODE_FB_MODIFIERS`.
pub const DRM_FORMAT_MOD_NONE: u64 = 0;
/// Samsung NV12MT layout in 64x32-pixel Z-order macroblocks; requires width aligned to 128 pixels
/// and height to 32 pixels.
pub const DRM_FORMAT_MOD_SAMSUNG_64_32_TILE: u64 = 288230376151711745;
/// Samsung simple tiled layout using 16x16-pixel row-major tiles, with YCbCr chroma aligned to each
/// luma tile.
pub const DRM_FORMAT_MOD_SAMSUNG_16_16_TILE: u64 = 288230376151711746;
/// Qualcomm compressed layout using platform- and format-specific m-by-n macrotiles, with pitch
/// and height aligned to macrotile dimensions and the whole buffer aligned to 4 KiB.
pub const DRM_FORMAT_MOD_QCOM_COMPRESSED: u64 = 360287970189639681;
/// Qualcomm uncompressed tiled layout using the same macrotile alignment rules as
/// `DRM_FORMAT_MOD_QCOM_COMPRESSED`.
pub const DRM_FORMAT_MOD_QCOM_TILED3: u64 = 360287970189639683;
/// Qualcomm alternate tiled layout that is typically used only within GMEM and is platform- and
/// format-specific.
pub const DRM_FORMAT_MOD_QCOM_TILED2: u64 = 360287970189639682;
/// Vivante simple tiled layout using 4x4-pixel tiles stored in row-major order.
pub const DRM_FORMAT_MOD_VIVANTE_TILED: u64 = 432345564227567617;
/// Vivante 64x64-pixel super-tiled layout composed of row-major 8x4 groups of 2x4 blocks of
/// 4x4-pixel tiles.
pub const DRM_FORMAT_MOD_VIVANTE_SUPER_TILED: u64 = 432345564227567618;
/// Vivante dual-pipe 4x4-pixel tile layout where every second tile starts at a separate base
/// address, halving tile offsets.
pub const DRM_FORMAT_MOD_VIVANTE_SPLIT_TILED: u64 = 432345564227567619;
/// Vivante dual-pipe 64x64-pixel super-tiled layout where every second tile uses a separate base
/// address.
pub const DRM_FORMAT_MOD_VIVANTE_SPLIT_SUPER_TILED: u64 = 432345564227567620;
/// NVIDIA Tegra 2, 3, and 4 tiled layout using simple 16x16-byte tiles.
pub const DRM_FORMAT_MOD_NVIDIA_TEGRA_TILED: u64 = 216172782113783809;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of one 64x8-byte group of bytes (GOB),
/// encoded as log2 height 0.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_ONE_GOB: u64 = 216172782113783824;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of two 64x8-byte groups of bytes (GOBs),
/// encoded as log2 height 1.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_TWO_GOB: u64 = 216172782113783825;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of four 64x8-byte groups of bytes
/// (GOBs), encoded as log2 height 2.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_FOUR_GOB: u64 = 216172782113783826;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of eight 64x8-byte groups of bytes
/// (GOBs), encoded as log2 height 3.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_EIGHT_GOB: u64 = 216172782113783827;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of sixteen 64x8-byte groups of bytes
/// (GOBs), encoded as log2 height 4.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_SIXTEEN_GOB: u64 = 216172782113783828;
/// Tegra K1+ 16Bx2 block-linear layout with a block height of thirty-two 64x8-byte groups of bytes
/// (GOBs), encoded as log2 height 5.
pub const DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_THIRTYTWO_GOB: u64 = 216172782113783829;
/// Broadcom VC4 T layout using 64-bit utiles, 4x4-utile 1 KiB subtiles, and 2x2-subtile 4 KiB tiles
/// with alternating row scan order.
pub const DRM_FORMAT_MOD_BROADCOM_VC4_T_TILED: u64 = 504403158265495553;
/// Broadcom SAND layout with 32-pixel-wide columns and a zero column-height parameter in the
/// modifier.
pub const DRM_FORMAT_MOD_BROADCOM_SAND32: u64 = 504403158265495554;
/// Broadcom SAND layout with 64-pixel-wide columns and a zero column-height parameter in the
/// modifier.
pub const DRM_FORMAT_MOD_BROADCOM_SAND64: u64 = 504403158265495555;
/// Broadcom SAND layout with 128-pixel-wide columns and a zero column-height parameter in the
/// modifier.
pub const DRM_FORMAT_MOD_BROADCOM_SAND128: u64 = 504403158265495556;
/// Broadcom SAND layout with 256-pixel-wide columns and a zero column-height parameter in the
/// modifier.
pub const DRM_FORMAT_MOD_BROADCOM_SAND256: u64 = 504403158265495557;
/// Broadcom UIF layout built from 64-bit utiles, 2x2-utile UIF blocks, and 4x4-UIF-block
/// macroblocks arranged in columns with SDRAM bank padding.
pub const DRM_FORMAT_MOD_BROADCOM_UIF: u64 = 504403158265495558;
/// Arm modifier category ID (`0x0`) for Arm Frame Buffer Compression (AFBC) payloads in the top 4
/// bits of the 56-bit Arm vendor payload.
pub const DRM_FORMAT_MOD_ARM_TYPE_AFBC: u64 = 0;
/// Arm modifier category ID (`0x1`) for miscellaneous Arm layouts in the top 4 bits of the 56-bit
/// Arm vendor payload.
pub const DRM_FORMAT_MOD_ARM_TYPE_MISC: u64 = 1;
/// Arm modifier category ID (`0x2`) for Arm Fixed-Rate Compression (AFRC) payloads in the top 4
/// bits of the 56-bit Arm vendor payload.
pub const DRM_FORMAT_MOD_ARM_TYPE_AFRC: u64 = 2;
/// Arm MISC-category modifier for Mali Utgard and Midgard GPUs, storing linearly ordered
/// 16x16-pixel blocks with reordered pixels inside each block.
pub const DRM_FORMAT_MOD_ARM_16X16_BLOCK_U_INTERLEAVED: u64 = 580964351930793985;
/// Arm MISC-category modifier (identifier 2) selecting the 64 KiB interleaved buffer layout defined
/// by the Linux DRM UAPI.
pub const DRM_FORMAT_MOD_ARM_INTERLEAVED_64K: u64 = 580964351930793986;
/// Allwinner sunxi VPU tiled YUV layout using 32x32-pixel luma tiles and 32x64-pixel chroma tiles
/// in row-major order.
pub const DRM_FORMAT_MOD_ALLWINNER_TILED: u64 = 648518346341351425;
/// MediaTek tiled layout selecting the `16L_32S` tile mode (`0x1`) with zero compression and packed
/// 10-bit layout fields.
pub const DRM_FORMAT_MOD_MTK_16L_32S_TILE: u64 = 792633534417207297;
/// Apple GPU 16 KiB tile layout with raster-order tiles and Morton-interleaved pixels; tile
/// dimensions depend on bytes per pixel, each image is 128-byte aligned, and the nominal stride is
/// width times bytes per pixel.
pub const DRM_FORMAT_MOD_APPLE_GPU_TILED: u64 = 864691128455135233;
/// Apple GPU 16 KiB tiled layout with lossless compression, a 128-byte-padded body followed by a
/// Morton-ordered metadata section of 8 bytes per 16x16 subtile; treated as a single plane.
pub const DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED: u64 = 864691128455135234;
