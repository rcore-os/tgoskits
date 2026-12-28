use std::io::Write;

use tempfile::tempdir;

use super::*;
use crate::support::{download::test_support, fingerprint::sha256_hex};

fn sample_registry() -> &'static str {
    r#"
[[images]]
name = "linux"
version = "0.0.1"
released_at = "2025-01-01T00:00:00Z"
description = "Linux guest"
sha256 = "abc"
arch = "aarch64"
url = "https://example.com/linux-0.0.1.tar.gz"
"#
}

fn make_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar_data = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_data);
        for (name, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, *contents).unwrap();
        }
        builder.finish().unwrap();
    }

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar_data).unwrap();
    encoder.finish().unwrap()
}

fn make_tar_xz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let encoder = xz2::write::XzEncoder::new(Vec::new(), 6);
    let mut builder = tar::Builder::new(encoder);
    for (name, contents) in files {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).unwrap();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, *contents).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn image_entry(name: &str, version: &str, sha256: &str, url: &str) -> ImageEntry {
    ImageEntry {
        name: name.to_string(),
        version: version.to_string(),
        released_at: Some("2025-01-01T00:00:00Z".parse().unwrap()),
        description: "test image".to_string(),
        sha256: sha256.to_string(),
        arch: "aarch64".to_string(),
        url: url.to_string(),
    }
}

fn test_storage(root: &Path, image_registry: ImageRegistry) -> Storage {
    let download_dir = root.join("downloads");
    let extract_dir = root.join("extracted");
    fs::create_dir_all(&download_dir).unwrap();
    fs::create_dir_all(&extract_dir).unwrap();
    Storage {
        prebuilt: None,
        download_dir,
        extract_dir,
        image_registry,
    }
}

fn registry_url(image_registry: &ImageRegistry) -> test_support::MockHandle {
    test_support::register_text(
        "registry.toml",
        toml::to_string(image_registry).unwrap().into_bytes(),
    )
}

#[tokio::test]
async fn storage_fetches_registry_on_every_creation() {
    let registry_url = test_support::register_text("registry.toml", sample_registry().into());
    let root = tempdir().unwrap();
    let config = ImageConfig {
        registry: registry_url.url().to_string(),
        download_dir: root.path().join("downloads"),
        extract_dir: root.path().join("rootfs"),
    };

    Storage::new_from_config(&config).await.unwrap();
    let requests_after_first_creation = registry_url.request_count();
    let path = config.download_dir.join(REGISTRY_FILENAME);
    let previous = fs::read_to_string(&path).unwrap();
    let mut reader = fs::File::open(&path).unwrap();
    let replacement = test_support::register_text(
        "updated.toml",
        sample_registry().replace("0.0.1", "0.0.2").into_bytes(),
    );
    Storage::new_from_config(&config).await.unwrap();
    assert!(registry_url.request_count() > requests_after_first_creation);
    let updated = ImageConfig {
        registry: replacement.url().into(),
        ..config
    };
    Storage::new_from_config(&updated).await.unwrap();

    let mut snapshot = String::new();
    reader.read_to_string(&mut snapshot).unwrap();
    assert_eq!(
        snapshot, previous,
        "a reader must retain its complete snapshot"
    );
    let current: ImageRegistry = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(current.images[0].version, "0.0.2");
}

#[tokio::test]
async fn pull_image_uses_separate_download_and_extract_dirs() {
    let archive = make_tar_gz(&[("rootfs.img", b"rootfs"), ("qemu", b"kernel")]);
    let sha256 = sha256_hex(&archive);
    let archive_url = test_support::register_bytes("archive.tar.gz", archive);
    let root = tempdir().unwrap();
    let storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry(
                "demo-x86_64",
                "0.0.1",
                &sha256,
                archive_url.url(),
            )],
        },
    );

    let extracted = storage
        .pull_image(ImageSpecRef::parse("demo-x86_64"), true)
        .await
        .unwrap();

    assert_eq!(extracted, root.path().join("extracted/demo-x86_64"));
    assert_eq!(fs::read(extracted.join("rootfs.img")).unwrap(), b"rootfs");
    assert!(root.path().join("downloads/archive.tar.gz").is_file());
    assert!(!root.path().join("downloads/archive.tar.gz.part").exists());
}

#[tokio::test]
async fn unchanged_archive_preserves_modified_image_and_protects_untracked_output() {
    let archive = make_tar_gz(&[("kernel.bin", b"kernel")]);
    let sha256 = sha256_hex(&archive);
    let archive_url = test_support::register_bytes("linux.tar.gz", archive);
    let root = tempdir().unwrap();
    let storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry("linux", "0.0.1", &sha256, archive_url.url())],
        },
    );

    let extracted = storage
        .pull_image(ImageSpecRef::parse("linux"), true)
        .await
        .unwrap();
    fs::write(extracted.join("sentinel"), b"keep").unwrap();

    let extracted_again = storage
        .pull_image(ImageSpecRef::parse("linux"), true)
        .await
        .unwrap();

    assert_eq!(extracted_again, extracted);
    assert_eq!(fs::read(extracted.join("sentinel")).unwrap(), b"keep");
    assert_eq!(archive_url.request_count(), 1);

    // Older versions removed the lock when closing it.
    fs::remove_file(storage.extract_dir.join("linux.lock")).unwrap();
    let error = storage
        .pull_image(ImageSpecRef::parse("linux"), true)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("unknown image source"));
    assert_eq!(fs::read(extracted.join("sentinel")).unwrap(), b"keep");
}

#[tokio::test]
async fn shared_download_refresh_cannot_reuse_an_older_extraction() {
    let root = tempdir().unwrap();
    let store = |archive: Vec<u8>| {
        let digest = sha256_hex(&archive);
        let url = test_support::register_bytes("linux.tar.gz", archive);
        test_storage(
            root.path(),
            ImageRegistry {
                images: vec![image_entry("linux", "1", &digest, url.url())],
            },
        )
    };
    let spec = ImageSpecRef::parse("linux");
    let first = store(make_tar_gz(&[("kernel", b"first")]));
    let original = first.pull_image(spec, true).await.unwrap();
    let invalid = store(b"not an archive".to_vec());
    for _ in 0..2 {
        assert!(invalid.pull_image(spec, true).await.is_err());
        assert_eq!(fs::read(original.join("kernel")).unwrap(), b"first");
    }
    let updated = store(make_tar_gz(&[("kernel", b"replacement")]));
    updated.pull_image(spec, false).await.unwrap();
    let extracted = updated.pull_image(spec, true).await.unwrap();
    assert_eq!(fs::read(extracted.join("kernel")).unwrap(), b"replacement");
}

#[tokio::test]
async fn pull_rootfs_image_returns_direct_mutable_file() {
    let image_name = "rootfs-riscv64-alpine.img";
    let archive = make_tar_xz(&[(image_name, b"rootfs")]);
    let sha256 = sha256_hex(&archive);
    let archive_url =
        test_support::register_bytes(format!("{image_name}.tar.xz").as_str(), archive);
    let root = tempdir().unwrap();
    let storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry(image_name, "0.0.1", &sha256, archive_url.url())],
        },
    );

    let published = root.path().join("extracted").join(image_name);
    let published_during_prepare = published.clone();
    let rootfs = storage
        .pull_rootfs_image_with_prepare(ImageSpecRef::parse(image_name), move |image| {
            assert!(!published_during_prepare.exists());
            assert_eq!(fs::read(image).unwrap(), b"rootfs");
            fs::write(image, b"prepared rootfs")?;
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(rootfs, published);
    assert_eq!(fs::read(&rootfs).unwrap(), b"prepared rootfs");
    let archive_path = root
        .path()
        .join("downloads")
        .join(format!("{image_name}.tar.xz"));
    assert_eq!(sha256_hex(&fs::read(archive_path).unwrap()), sha256);
    let reused = storage
        .pull_rootfs_image_with_prepare(ImageSpecRef::parse(image_name), |_| {
            bail!("reused images must not be prepared in place")
        })
        .await
        .unwrap();
    assert_eq!(fs::read(reused).unwrap(), b"prepared rootfs");
}

#[tokio::test]
async fn fixed_registry_preserves_modified_rootfs_across_storage_reloads() {
    let image_name = "rootfs-riscv64-alpine.img";
    let archive = make_tar_xz(&[(image_name, b"rootfs")]);
    let sha256 = sha256_hex(&archive);
    let archive_url =
        test_support::register_bytes(format!("{image_name}.tar.xz").as_str(), archive);
    let registry = ImageRegistry {
        images: vec![image_entry(
            image_name,
            "0.0.11",
            &sha256,
            archive_url.url(),
        )],
    };
    let registry_url = registry_url(&registry);
    let workspace = tempdir().unwrap();
    let config = ImageConfig {
        registry: registry_url.url().to_string(),
        download_dir: workspace.path().join("downloads"),
        extract_dir: workspace.path().join("rootfs"),
    };

    let storage = Storage::new_from_config(&config).await.unwrap();
    let rootfs = storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await
        .unwrap();
    fs::write(&rootfs, b"locally modified").unwrap();

    let reloaded_storage = Storage::new_from_config(&config).await.unwrap();
    let rootfs_again = reloaded_storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await
        .unwrap();

    assert_eq!(fs::read(rootfs_again).unwrap(), b"locally modified");
    assert_eq!(registry_url.request_count(), 2);
    assert_eq!(archive_url.request_count(), 1);

    // Evicting the shared archive must not reset a workspace pinned to the
    // same source digest.
    fs::remove_file(config.download_dir.join(format!("{image_name}.tar.xz"))).unwrap();
    let restored = reloaded_storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await
        .unwrap();
    assert_eq!(archive_url.request_count(), 2);
    assert_eq!(fs::read(restored).unwrap(), b"locally modified");

    let base = workspace.path().join("offline");
    fs::create_dir(&base).unwrap();
    fs::write(base.join(image_name), b"offline").unwrap();
    fs::write(
        base.join("SHA256SUMS"),
        format!("{}  {image_name}\n", sha256_hex(b"offline")),
    )
    .unwrap();
    let mut storage = reloaded_storage;
    let spec = ImageSpecRef::parse(image_name);
    storage.prebuilt = Some(base.clone());
    assert!(
        storage
            .pull_rootfs_image_with_prepare(spec, |_| bail!("prepare failed"))
            .await
            .is_err()
    );
    storage.prebuilt = None;
    storage.pull_rootfs_image(spec).await.unwrap();
    assert_eq!(fs::read(&rootfs).unwrap(), b"locally modified");
    storage.prebuilt = Some(base.clone());
    storage.pull_rootfs_image(spec).await.unwrap();
    assert_eq!(fs::read(&rootfs).unwrap(), b"offline");
    storage.prebuilt = None;
    storage.pull_rootfs_image(spec).await.unwrap();
    assert_eq!(fs::read(&rootfs).unwrap(), b"rootfs");
    fs::remove_file(rootfs.with_extension("img.lock")).unwrap();
    fs::write(&rootfs, b"untracked").unwrap();
    for source in [None, Some(base)] {
        storage.prebuilt = source;
        let error = storage.pull_rootfs_image(spec).await.unwrap_err();
        assert!(format!("{error:#}").contains("unknown image source"));
        assert_eq!(fs::read(&rootfs).unwrap(), b"untracked");
    }
}

#[tokio::test]
async fn changed_archive_replaces_modified_rootfs() {
    let image_name = "rootfs-riscv64-alpine.img";
    let old_archive = make_tar_xz(&[(image_name, b"old rootfs")]);
    let old_sha256 = sha256_hex(&old_archive);
    let old_url =
        test_support::register_bytes(format!("{image_name}.tar.xz").as_str(), old_archive);
    let root = tempdir().unwrap();
    let old_storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry(image_name, "0.0.1", &old_sha256, old_url.url())],
        },
    );
    let rootfs = old_storage
        .pull_rootfs_image(ImageSpecRef::parse(image_name))
        .await
        .unwrap();
    fs::write(&rootfs, b"locally modified").unwrap();

    let new_archive = make_tar_xz(&[(image_name, b"new rootfs")]);
    let new_sha256 = sha256_hex(&new_archive);
    let new_url =
        test_support::register_bytes(format!("{image_name}.tar.xz").as_str(), new_archive);
    let new_storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry(image_name, "0.0.2", &new_sha256, new_url.url())],
        },
    );

    // Another task has already refreshed the shared download, but the
    // original workspace still contains the modified, older extraction.
    new_storage
        .pull_image(ImageSpecRef::parse(image_name), false)
        .await
        .unwrap();
    let published_during_prepare = rootfs.clone();
    let error = new_storage
        .pull_rootfs_image_with_prepare(ImageSpecRef::parse(image_name), move |image| {
            assert_eq!(
                fs::read(&published_during_prepare).unwrap(),
                b"locally modified"
            );
            fs::write(image, b"partially prepared")?;
            bail!("rootfs preparation failed")
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("rootfs preparation failed"));
    assert_eq!(fs::read(&rootfs).unwrap(), b"locally modified");
    assert_eq!(
        sha256_hex(
            &fs::read(
                root.path()
                    .join("downloads")
                    .join(format!("{image_name}.tar.xz"))
            )
            .unwrap()
        ),
        new_sha256
    );

    let published_during_retry = rootfs.clone();
    let updated_rootfs = new_storage
        .pull_rootfs_image_with_prepare(ImageSpecRef::parse(image_name), move |image| {
            assert_eq!(
                fs::read(&published_during_retry).unwrap(),
                b"locally modified"
            );
            assert_eq!(fs::read(image).unwrap(), b"new rootfs");
            fs::write(image, b"prepared new rootfs")?;
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(fs::read(&updated_rootfs).unwrap(), b"prepared new rootfs");
    assert!(
        fs::read_dir(root.path().join("extracted"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".rootfs-extract-"))
    );
    assert_eq!(new_url.request_count(), 1);
}

#[tokio::test]
async fn corrupt_archive_is_redownloaded_and_reextracted() {
    let archive = make_tar_gz(&[("rootfs.img", b"new-rootfs")]);
    let sha256 = sha256_hex(&archive);
    let archive_url = test_support::register_bytes("linux.tar.gz", archive);
    let root = tempdir().unwrap();
    let storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry("linux", "0.0.1", &sha256, archive_url.url())],
        },
    );
    fs::write(root.path().join("downloads/linux.tar.gz"), b"corrupt").unwrap();
    fs::write(root.path().join("extracted/linux.lock"), sha256_hex(b"old")).unwrap();
    let stale_extract_dir = root.path().join("extracted/linux");
    fs::create_dir_all(&stale_extract_dir).unwrap();
    fs::write(stale_extract_dir.join("rootfs.img"), b"old-rootfs").unwrap();

    let extracted = storage
        .pull_image(ImageSpecRef::parse("linux"), true)
        .await
        .unwrap();

    assert_eq!(
        fs::read(extracted.join("rootfs.img")).unwrap(),
        b"new-rootfs"
    );
}

#[tokio::test]
async fn failed_checksum_removes_downloaded_archive() {
    let archive = make_tar_gz(&[("rootfs.img", b"rootfs")]);
    let archive_url = test_support::register_bytes("linux.tar.gz", archive);
    let root = tempdir().unwrap();
    let storage = test_storage(
        root.path(),
        ImageRegistry {
            images: vec![image_entry("linux", "0.0.1", "deadbeef", archive_url.url())],
        },
    );

    let err = storage
        .pull_image(ImageSpecRef::parse("linux"), false)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("checksum mismatch"));
    assert!(!root.path().join("downloads/linux.tar.gz").exists());
    assert!(!root.path().join("downloads/linux.tar.gz.part").exists());
}

#[tokio::test]
async fn ensure_managed_rootfs_accepts_locally_prepared_non_registry_image() {
    let registry_url = test_support::register_text("registry.toml", sample_registry().into());
    let workspace = tempdir().unwrap();
    let image_name = "rootfs-aarch64-pipuvapp.img";
    let config = ImageConfig {
        registry: registry_url.url().to_string(),
        download_dir: workspace.path().join("downloads"),
        extract_dir: workspace.path().join("working-rootfs"),
    };
    ImageConfig::write_config(workspace.path(), &config).unwrap();
    let target_dir = workspace.path().join("custom-target");
    let reference = workspace
        .path()
        .join("target/axbuild/rootfs")
        .join(image_name);

    assert!(
        ensure_managed_rootfs(workspace.path(), &target_dir, "aarch64", &reference)
            .await
            .is_err()
    );

    let prepared = config.extract_dir.join(image_name);
    fs::create_dir_all(&config.extract_dir).unwrap();
    fs::write(&prepared, b"prepared-app-rootfs").unwrap();
    ensure_managed_rootfs(workspace.path(), &target_dir, "aarch64", &reference)
        .await
        .expect("locally prepared non-registry rootfs should be accepted");
}

#[tokio::test]
async fn offline_rootfs_prepares_private_copy_and_rejects_corruption() {
    let dir = tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir(&base).unwrap();
    let source = base.join("rootfs-test.img");
    let target = dir.path().join("rootfs-test.img");
    fs::write(&source, b"original").unwrap();
    fs::write(
        base.join("SHA256SUMS"),
        format!("{}  rootfs-test.img\n", sha256_hex(b"original")),
    )
    .unwrap();
    publish_prebuilt_rootfs(
        acquire_path_lock(&target).await.unwrap(),
        &source,
        &target,
        |image| {
            fs::write(image, b"private")?;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"original");
    fs::write(&source, b"corrupt").unwrap();
    assert!(
        publish_prebuilt_rootfs(
            acquire_path_lock(&target).await.unwrap(),
            &source,
            &target,
            |_| panic!("must validate first")
        )
        .is_err()
    );
    assert_eq!(fs::read(&target).unwrap(), b"private");
}
