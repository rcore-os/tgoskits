//! Diagnose isochronous transfers using a single UVC receive operation.

use crab_usb::USBHost;
use crab_uvc::*;
use log::{debug, info, warn};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Debug)
        .init();

    info!("Starting simple UVC streaming test");

    let mut host = USBHost::new_libusb()?;
    host.init().await?;
    let devices = host.probe_devices().await?;
    let mut uvc_device = None;
    for probed in devices.connected {
        let Some(device_info) = probed.into_device_info() else {
            continue;
        };
        let vid = device_info.vendor_id();
        let pid = device_info.product_id();
        debug!("Checking device: VID={:04x}, PID={:04x}", vid, pid);

        if UvcDevice::check(&device_info) {
            info!("Found UVC device: VID={:04x}, PID={:04x}", vid, pid);
            let device = host.open_device(&device_info).await?;
            uvc_device = Some(UvcDevice::new(device).await?);
            break;
        }
    }

    let mut device = match uvc_device {
        Some(dev) => dev,
        None => {
            warn!("No UVC device found");
            return Ok(());
        }
    };

    info!("Getting supported formats...");
    let formats = device.get_supported_formats().await?;
    if formats.is_empty() {
        warn!("No supported formats found");
        return Ok(());
    }

    info!("Found {} formats", formats.len());

    // 选择最简单的格式
    let format = formats
        .into_iter()
        .find(|f| {
            matches!(
                f,
                VideoFormat {
                    format_type: VideoFormatType::Mjpeg,
                    width: 320,
                    height: 240,
                    ..
                }
            )
        })
        .unwrap_or(VideoFormat {
            width: 640,
            height: 480,
            frame_rate: 30,
            format_type: VideoFormatType::Mjpeg,
        });

    info!("Testing with format: {:?}", format);

    // 设置格式
    device.set_format(format).await?;
    info!("Format set successfully");

    // 开始流传输
    let mut stream = device.start_streaming().await?;
    info!("Streaming started");

    let frames = stream.recv().await?;
    info!("Received {} complete frames", frames.len());
    info!("Test completed");
    Ok(())
}
