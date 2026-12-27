use super::*;

#[test]
fn pack_and_compose_preserve_the_compressed_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("theme");
    fs::create_dir_all(source.join("starryos"))?;
    fs::write(
        source.join("starryos/logo.svg"),
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><circle cx="8" cy="8" r="8" fill="orange"/></svg>"#,
    )?;
    let assets = dir.path().join("assets");
    Pack {
        source: source.clone(),
        output: assets.clone(),
    }
    .execute()?;
    let prefix = fs::read(&assets)?;
    let theme = BootAssets::open(&prefix).unwrap();
    assert_eq!(&theme.logo("StarryOS").unwrap()[..2], b"BM");
    assert!(theme.logo("ArceOS").is_none());
    assert!(BootAssets::open(&prefix[..prefix.len() - 1]).is_none());
    let root = dir.path().join("root");
    let output = dir.path().join("result");
    let mut builder = InitramfsBuilder::new();
    builder.add_file("init", b"root", 0o755)?;
    let compressed = builder.build(InitramfsCompression::Gzip(flate2::Compression::fast()))?;
    fs::write(&root, &compressed)?;
    Compose {
        assets,
        root,
        output: output.clone(),
    }
    .execute()?;
    let result = fs::read(output)?;
    assert_eq!(
        &result[BootAssets::open(&result).unwrap().prefix_len()..],
        compressed
    );
    assert!(validate(&result).is_err());
    fs::write(source.join("theme.toml"), "interval_ms = 1")?;
    assert!(
        Pack {
            source,
            output: dir.path().join("invalid")
        }
        .execute()
        .is_err()
    );
    Ok(())
}

#[test]
fn pack_reports_all_conflicting_logo_paths_before_writing_output() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("theme");
    let product = source.join("arceos");
    fs::create_dir_all(&product)?;
    let svg = product.join("logo.svg");
    let png = product.join("logo.png");
    fs::write(&svg, b"not decoded")?;
    fs::write(&png, b"not decoded")?;
    let output = dir.path().join("assets");

    let error = Pack {
        source,
        output: output.clone(),
    }
    .execute()
    .unwrap_err()
    .to_string();

    assert!(error.contains(&svg.display().to_string()), "{error}");
    assert!(error.contains(&png.display().to_string()), "{error}");
    assert!(!output.exists());
    Ok(())
}

#[test]
fn external_assets_reject_links_duplicate_files_and_unrelated_paths() -> Result<()> {
    let mut archive = InitramfsBuilder::new();
    archive.add_directory("boot", 0o755)?;
    archive.add_directory("boot/splash", 0o755)?;
    archive.add_file("boot/splash/theme", b"080e1b auto 75 true", 0o644)?;
    archive.add_file("boot/splash/other", b"data", 0o644)?;
    let mut data = archive.build(InitramfsCompression::None)?;
    assert!(validate(&data).is_err());
    let i = data.windows(5).position(|s| s == b"other").unwrap();
    data[i..i + 5].copy_from_slice(b"theme");
    assert!(validate(&data).is_err());
    let mut link = InitramfsBuilder::new();
    link.add_directory("boot", 0o755)?;
    link.add_directory("boot/splash", 0o755)?;
    link.add_symlink("boot/splash/theme", "/init", 0o777)?;
    assert!(validate(&link.build(InitramfsCompression::None)?).is_err());
    Ok(())
}
