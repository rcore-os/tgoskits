//! Host-side regression tests for the AIC8800 firmware build script's download
//! fallback behavior (#3619).

#[allow(dead_code)]
#[path = "../build.rs"]
mod build_script;

use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::Duration,
};

use build_script::{
    DownloadSource, FIRMWARE_FILES, download_bytes, download_sources, download_with_sources,
    sha256_hex,
};

fn test_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into()
}

fn serve_once(status: &'static str, body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let address = listener.local_addr().expect("test server address");
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });
    format!("http://{address}/firmware.bin")
}

fn local_source(url: String) -> DownloadSource {
    DownloadSource { url, accept: None }
}

#[test]
fn candidate_sources_cover_primary_cdn_and_api() {
    let sources = download_sources(&FIRMWARE_FILES[0]);
    let urls: Vec<&str> = sources.iter().map(|source| source.url.as_str()).collect();
    assert_eq!(urls.len(), 3);
    assert!(
        urls[0].starts_with("https://raw.githubusercontent.com/lxowalle/aic8800-sdio-firmware/")
    );
    assert!(urls[1].starts_with("https://cdn.jsdelivr.net/gh/lxowalle/aic8800-sdio-firmware@"));
    assert!(
        urls[2]
            .starts_with("https://api.github.com/repos/lxowalle/aic8800-sdio-firmware/contents/")
    );
    assert_eq!(sources[0].accept, None);
    assert_eq!(sources[1].accept, None);
    assert_eq!(sources[2].accept, Some("application/vnd.github.raw"));
}

#[test]
fn falls_back_to_the_next_source_after_an_http_failure() {
    let first = local_source(serve_once("503 Service Unavailable", b"unavailable"));
    let second = local_source(serve_once("200 OK", b"firmware-bytes"));
    let expected = sha256_hex(b"firmware-bytes");

    let bytes = download_bytes(&test_agent(), &[first, second], &expected)
        .expect("the second source should provide the blob");

    assert_eq!(bytes, b"firmware-bytes");
}

#[test]
fn rejects_a_source_with_the_wrong_digest_and_uses_the_next_one() {
    let corrupt = local_source(serve_once("200 OK", b"corrupt-firmware"));
    let valid = local_source(serve_once("200 OK", b"valid-firmware"));
    let expected = sha256_hex(b"valid-firmware");

    let bytes = download_bytes(&test_agent(), &[corrupt, valid], &expected)
        .expect("the valid source should be used after a digest mismatch");

    assert_eq!(bytes, b"valid-firmware");
}

#[test]
fn all_sources_failing_reports_the_offline_cache_locations() {
    let first = local_source(serve_once("503 Service Unavailable", b"unavailable"));
    let second = local_source(serve_once("503 Service Unavailable", b"unavailable"));

    let err = download_with_sources(&test_agent(), &FIRMWARE_FILES[0], &[first, second])
        .expect_err("all sources failing must return an error");

    assert!(err.contains("All download sources failed"), "{err}");
    assert!(err.contains("$AIC8800_FIRMWARE_DIR/"), "{err}");
    assert!(err.contains("drivers/net/aic8800/firmware/"), "{err}");
    assert!(err.contains(FIRMWARE_FILES[0].sha256), "{err}");
}
