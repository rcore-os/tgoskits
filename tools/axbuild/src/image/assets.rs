//! Convert artwork on the host. Firmware only handles bounded RGB bitmaps.
use std::{
    fs,
    io::{self, Cursor, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use ax_newc::{BootAssets, MAX_ASSETS};
use image::{DynamicImage, ImageFormat, RgbaImage};
use resvg::{tiny_skia, usvg};

use super::{InitramfsBuilder, InitramfsCompression};

#[derive(clap::Args)]
pub struct Pack {
    /// Theme directory containing product-specific artwork.
    source: PathBuf,
    /// Destination boot-assets.cpio.
    output: PathBuf,
}

#[derive(clap::Args)]
pub struct Compose {
    /// Standalone boot-assets.cpio.
    assets: PathBuf,
    /// Original raw or compressed root archive.
    root: PathBuf,
    /// Destination combined initramfs.
    output: PathBuf,
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Theme {
    background: Option<String>,
    accent: Option<String>,
    interval_ms: Option<u16>,
    footer: Option<bool>,
}

impl Pack {
    pub(super) fn execute(self) -> Result<()> {
        ensure!(self.source.is_dir(), "missing artwork directory");
        let path = self.source.join("theme.toml");
        let theme: Theme = if path.try_exists()? {
            toml::from_str(std::str::from_utf8(&read(&path)?)?)?
        } else {
            Theme::default()
        };
        let bg = color(theme.background.as_deref().unwrap_or("080e1b"))?;
        let accent = match theme.accent {
            Some(v) => format!("{:06x}", color(&v)?),
            None => "auto".into(),
        };
        let interval = theme.interval_ms.unwrap_or(75);
        ensure!(
            (30..=500).contains(&interval),
            "interval_ms must be 30..500"
        );
        let mut builder = InitramfsBuilder::new();
        builder.add_directory("boot", 0o755)?;
        builder.add_directory("boot/splash", 0o755)?;
        let settings = format!(
            "{bg:06x} {accent} {interval} {}\n",
            theme.footer.unwrap_or(true)
        );
        builder.add_file("boot/splash/theme", settings.as_bytes(), 0o644)?;
        let mut found = path.exists();
        for product in ["arceos", "starryos", "axvisor", "common"] {
            let dir = self.source.join(product);
            let prefix = format!("boot/splash/{product}");
            let (name, w, h) = if product == "common" {
                ("powered-by", 160, 32)
            } else {
                ("logo", 320, 160)
            };
            if !dir.is_dir() {
                continue;
            }
            let artwork = artwork_path(&dir, product, name)?;
            builder.add_directory(&prefix, 0o755)?;
            if let Some(path) = artwork {
                builder.add_file(
                    &format!("{prefix}/{name}.bmp"),
                    &bitmap(&path, bg, w, h).with_context(|| path.display().to_string())?,
                    0o644,
                )?;
                found = true;
            }
            if product == "common" && dir.join("font.psf").try_exists()? {
                builder.add_file(
                    "boot/splash/common/font.psf",
                    &read(&dir.join("font.psf"))?,
                    0o644,
                )?;
                found = true;
            }
        }
        ensure!(found, "no theme or supported artwork found");
        validate(&builder.build(InitramfsCompression::None)?)?;
        builder.write_to_path(
            &std::path::absolute(self.output)?,
            InitramfsCompression::None,
        )
    }
}

impl Compose {
    pub(super) fn execute(self) -> Result<()> {
        let prefix = read(&self.assets)?;
        validate(&prefix)?;
        let mut root = fs::File::open(self.root)?;
        let output = std::path::absolute(self.output)?;
        let parent = output.parent().context("missing output directory")?;
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(&prefix)?;
        ensure!(io::copy(&mut root, &mut tmp)? > 0, "empty root archive");
        tmp.as_file().sync_all()?;
        tmp.persist(output)?;
        Ok(())
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    ensure!(
        fs::metadata(path)?.len() <= MAX_ASSETS as u64,
        "oversized input {}",
        path.display()
    );
    Ok(fs::read(path)?)
}

fn color(value: &str) -> Result<u32> {
    let digits = value.strip_prefix('#').unwrap_or(value);
    ensure!(
        digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected RRGGBB color"
    );
    Ok(u32::from_str_radix(digits, 16)?)
}

fn artwork_path(dir: &Path, product: &str, name: &str) -> Result<Option<PathBuf>> {
    let mut paths = Vec::new();
    for ext in ["svg", "png", "bmp"] {
        let path = dir.join(format!("{name}.{ext}"));
        if path.try_exists()? {
            paths.push(path);
        }
    }
    ensure!(
        paths.len() <= 1,
        "conflicting artwork for {product}: {}",
        paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(paths.pop())
}

fn bitmap(path: &Path, bg: u32, width: u32, height: u32) -> Result<Vec<u8>> {
    let bytes = read(path)?;
    let mut rgba = if path.extension().is_some_and(|e| e == "svg") {
        let tree = usvg::Tree::from_data(
            &bytes,
            &usvg::Options::default(),
            &usvg::Resolvers::default(),
        )?;
        let size = tree.size().to_int_size();
        ensure!(
            size.width() <= 4096 && size.height() <= 4096,
            "SVG exceeds 4096 pixels"
        );
        let mut pix = tiny_skia::Pixmap::new(size.width(), size.height())
            .context("invalid SVG dimensions")?;
        pix.fill(tiny_skia::Color::from_rgba8(
            (bg >> 16) as u8,
            (bg >> 8) as u8,
            bg as u8,
            255,
        ));
        resvg::render(&tree, tiny_skia::Transform::identity(), &mut pix.as_mut());
        RgbaImage::from_raw(size.width(), size.height(), pix.take())
            .context("unexpected raster size")?
    } else {
        let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        reader.limits(limits);
        reader.decode()?.into_rgba8()
    };
    for pixel in rgba.pixels_mut() {
        let a = u32::from(pixel[3]);
        for (index, shift) in [16, 8, 0].into_iter().enumerate() {
            pixel[index] = ((u32::from(pixel[index]) * a + ((bg >> shift) & 255) * (255 - a) + 127)
                / 255) as u8;
        }
        pixel[3] = 255;
    }
    let rgb = DynamicImage::ImageRgba8(rgba)
        .thumbnail(width, height)
        .into_rgb8();
    let mut buffer = Cursor::new(Vec::new());
    rgb.write_to(&mut buffer, ImageFormat::Bmp)?;
    Ok(buffer.into_inner())
}

fn validate(bytes: &[u8]) -> Result<()> {
    ensure!(
        BootAssets::open(bytes).is_some_and(|a| a.prefix_len() == bytes.len()),
        "expected exactly one bounded boot-assets archive"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
