use std::time::Duration;

use crab_usb::USBHost;
use crab_uvc::{UncompressedFormat, UvcDevice, VideoControlEvent, VideoFormat, VideoFormatType};
use log::{debug, error, info, warn};
use tokio::fs;
use uvc_frame_parser::Parser;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Debug)
        .init();

    info!("Starting UVC video capture example");

    let mut host = USBHost::new_libusb()?;
    host.init().await?;
    let devices = host.probe_devices().await?;
    let mut uvc_device = None;
    for probed in devices.connected {
        let Some(device_info) = probed.into_device_info() else {
            continue;
        };
        info!(
            "Checking device: VID={:04x}, PID={:04x}",
            device_info.vendor_id(),
            device_info.product_id()
        );

        if UvcDevice::check(&device_info) {
            info!("Found UVC device!");
            let device = host.open_device(&device_info).await?;
            uvc_device = Some(UvcDevice::new(device).await?);
            break;
        }
    }

    let mut uvc = match uvc_device {
        Some(device) => device,
        None => {
            warn!("No UVC device found. Make sure a USB camera is connected.");
            return Ok(());
        }
    };

    // 获取设备信息
    let device_info = uvc.get_device_info().await?;
    info!("Device info: {}", device_info);

    // 获取支持的视频格式
    let formats = uvc.get_supported_formats().await?;
    info!("Supported formats:");
    for format in &formats {
        info!("  {:?}", format);
    }

    // 设置视频格式 (选择第一个可用格式)
    if let Some(format) = formats.first() {
        info!("Setting format: {:?}", format);
        uvc.set_format(format.clone()).await?;
    } else {
        error!("No supported formats available");
        return Ok(());
    }

    // 开始视频流
    info!("Starting video streaming...");
    let mut stream = uvc.start_streaming().await?;

    // 获取当前视频格式信息
    let current_format = stream.vedio_format.clone();
    info!("Current video format: {:?}", current_format);

    // 将格式信息写入文件，供脚本使用
    if let Err(e) = write_format_info(&current_format).await {
        warn!("Failed to write format info: {:?}", e);
    }

    // 设置一些控制参数的示例
    info!("Setting video controls...");

    // 尝试设置亮度（如果失败也继续）
    if let Err(e) = uvc
        .send_control_command(VideoControlEvent::BrightnessChanged(100))
        .await
    {
        warn!("Failed to set brightness: {:?}", e);
    }

    let parser = Parser::new("frames".into(), ".".into()).await;
    let start_time = tokio::time::Instant::now();
    let deadline = start_time + Duration::from_secs(6);
    let mut frame_count = 0u32;
    let mut saved_frame_numbers = Vec::new();
    let mut last_err = String::new();
    while tokio::time::Instant::now() < deadline {
        match stream.recv().await {
            Ok(frames) => {
                for frame in frames {
                    let number = frame_count;
                    frame_count += 1;
                    debug!("Received frame data of {} bytes", frame.data.len());
                    match parser.save_frame_to_file(&frame, number).await {
                        Ok(()) => saved_frame_numbers.push(number),
                        Err(e) => warn!("Failed to save frame {number}: {e:?}"),
                    }
                }
            }
            Err(e) => {
                if e.to_string() != last_err {
                    warn!("Error receiving frame: {e:?}");
                    last_err = e.to_string();
                }
            }
        }
    }
    drop(stream);
    let avg_fps = frame_count as f32 / start_time.elapsed().as_secs_f32();
    info!(
        "Capture completed. Total frames: {}, Average FPS: {:.2}",
        frame_count, avg_fps
    );

    // 生成视频文件
    if !saved_frame_numbers.is_empty() {
        info!("Converting frames to video...");
        if let Err(e) = parser
            .create_video_from_frames(&saved_frame_numbers, avg_fps, &current_format)
            .await
        {
            error!("Failed to create video: {:?}", e);
        } else {
            info!("Video saved");
        }

        // 转换每帧为图片
        info!("Converting frames to images...");
        if let Err(e) = parser
            .convert_frames_to_images(&saved_frame_numbers, &current_format)
            .await
        {
            error!("Failed to convert frames to images: {:?}", e);
        } else {
            info!("Images saved to images/ directory");
        }
    }

    Ok(())
}

// Keep the shell-readable metadata expected by the capture scripts.
async fn write_format_info(format: &VideoFormat) -> std::io::Result<()> {
    let pixel = match format.format_type {
        VideoFormatType::Uncompressed(raw) => match raw {
            UncompressedFormat::Yuy2 => "yuyv422",
            UncompressedFormat::Nv12 => "nv12",
            UncompressedFormat::Rgb24 => "rgb24",
            UncompressedFormat::Rgb32 => "rgba",
        },
        VideoFormatType::Mjpeg => "mjpeg",
        VideoFormatType::H264 => "h264",
    };
    fs::write(
        "video_format_info.txt",
        format!(
            "# 视频格式信息 (由 capture_video \
             自动生成)\nWIDTH={}\nHEIGHT={}\nPIXEL_FORMAT=\"{pixel}\"\n",
            format.width, format.height
        ),
    )
    .await
}
