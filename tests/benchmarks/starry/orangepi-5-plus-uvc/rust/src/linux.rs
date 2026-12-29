//! The Linux board user can access uvcvideo but cannot claim raw USB interfaces.
use super::*;

unsafe extern "C" {
    fn linux_uvc_open(width: u32, height: u32, fps: u32) -> *mut c_void;
    fn linux_uvc_start(
        camera: *mut c_void,
        callback: extern "C" fn(*mut c_void, *mut c_void, usize, u32),
        user: *mut c_void,
    ) -> c_int;
    fn linux_uvc_stop(camera: *mut c_void) -> c_int;
    fn linux_uvc_close(camera: *mut c_void);
}

struct Camera(*mut c_void);

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: open returned this unique handle. The stream guard has joined
        // the worker before the camera owner can be dropped.
        unsafe { linux_uvc_close(self.0) }
    }
}

struct Stream<'a> {
    camera: &'a Camera,
    stop_status: &'a mut c_int,
}

impl Drop for Stream<'_> {
    fn drop(&mut self) {
        // SAFETY: only constructed after successful start. Stop joins all
        // callbacks before the borrowed counters can leave scope on unwind.
        *self.stop_status = unsafe { linux_uvc_stop(self.camera.0) };
    }
}

struct Context<'a> {
    counters: &'a FrameCounters,
    width: u32,
    height: u32,
}

extern "C" fn on_frame(user: *mut c_void, data: *mut c_void, len: usize, sequence: u32) {
    // SAFETY: the worker receives the shared Context from the round closure. The
    // guard joins it before the context goes out of scope. The C worker
    // checks bytesused against the mapping and requeues only after we return.
    let ctx = unsafe { &*user.cast::<Context<'_>>() };
    let frame = UvcFrame {
        data,
        data_bytes: len,
        width: ctx.width,
        height: ctx.height,
        frame_format: UVC_FRAME_FORMAT_MJPEG,
        sequence,
        ..UvcFrame::default()
    };
    record_frame(ctx.counters, &frame);
}

pub(super) fn run(options: &Options) -> Result<(), String> {
    if options.device != 0
        || !matches!(options.format, FrameFormat::Mjpeg)
        || options.auto_min_data
        || options.list_modes
    {
        return Err("Linux benchmark requires camera 0 and an explicit MJPEG mode".into());
    }
    let (width, height, fps) = (
        options.width as u32,
        options.height as u32,
        options.fps as u32,
    );
    // SAFETY: the CLI checks for positive dimensions and rate. The C API
    // returns an owned camera only after verifying the negotiated mode.
    let handle = unsafe { linux_uvc_open(width, height, fps) };
    if handle.is_null() {
        return Err("uvcvideo camera setup failed".into());
    }
    let camera = Camera(handle);
    println!(
        "uvc-fps: selected mode format=mjpeg size={width}x{height} fps={fps} interval={} \
         backend=uvcvideo",
        10_000_000 / fps
    );
    run_lifecycle(options, Backend::UvcVideo, |counters| {
        let ctx = Context {
            counters,
            width,
            height,
        };
        // SAFETY: ctx remains stationary and shared until stop joins the
        // worker. A failed start never retains the pointer.
        if unsafe { linux_uvc_start(camera.0, on_frame, ptr::from_ref(&ctx).cast_mut().cast()) }
            != 0
        {
            return Err("uvcvideo stream start failed".into());
        }
        let mut stop_status = -1;
        let guard = Stream {
            camera: &camera,
            stop_status: &mut stop_status,
        };
        let summary = report_loop(options, counters);
        drop(guard);
        if stop_status != 0 {
            return Err("uvcvideo capture or stream stop failed".into());
        }
        Ok(summary)
    })
}
