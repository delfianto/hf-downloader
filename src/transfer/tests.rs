use tokio::time::{Duration, sleep};

use super::parallel::split_chunk_ranges;
use super::*;
use crate::{cli::Cli, plan::Download, providers::Provider};
use clap::Parser;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("wdl-transfer-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pattern_bytes(len: usize) -> Arc<Vec<u8>> {
    Arc::new(
        (0..len)
            .map(|i| (i.wrapping_mul(31) ^ (i >> 8) ^ (i >> 16)) as u8)
            .collect(),
    )
}

async fn read_http_headers(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(0) if buf.is_empty() => return None,
            Ok(0) => return None,
            Ok(_) => buf.push(byte[0]),
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_range_header(headers: &str, total: usize) -> Option<(usize, usize)> {
    for line in headers.lines() {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("range")
        {
            let spec = val.trim().strip_prefix("bytes=")?;
            let (start_s, end_s) = spec.split_once('-')?;
            let start: usize = start_s.parse().ok()?;
            let end: usize = if end_s.is_empty() {
                total - 1
            } else {
                end_s.parse().ok()?
            };
            return Some((start, end));
        }
    }
    None
}

fn has_header(headers: &str, wanted: &str, expected_val: Option<&str>) -> bool {
    headers.lines().any(|line| {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case(wanted)
        {
            expected_val.is_none_or(|exp| val.trim() == exp)
        } else {
            false
        }
    })
}

#[tokio::test]
async fn civitai_resume_verifies_hash_before_replacing_destination() {
    let dir = TempDir::new("civitai");
    let dest = dir.0.join("test.safetensors");
    let part = part_path(&dest);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let headers = read_http_headers(&mut socket).await.unwrap();
            assert!(has_header(
                &headers,
                "authorization",
                Some("Bearer civ-fixture")
            ));
            let reply = if headers.starts_with("GET /api/v1/models/7 ") {
                let hash = format!("{:X}", Sha256::digest(b"abc"));
                let json = serde_json::json!({"modelVersions":[{"id":9,"files":[{"name":"test.safetensors","sizeKB":0.01,"hashes":{"SHA256":hash}}]}]});
                format!(
                    "200 OK\r\nContent-Length: {}\r\n\r\n{json}",
                    json.to_string().len()
                )
            } else {
                assert!(headers.starts_with("GET /api/download/models/9 "));
                match parse_range_header(&headers,3) {
                        Some((0,0)) => "206 Partial Content\r\nContent-Range: bytes 0-0/3\r\nContent-Length: 1\r\n\r\na".into(),
                        Some((1,2)) => "206 Partial Content\r\nContent-Range: bytes 1-2/3\r\nContent-Length: 2\r\n\r\nbc".into(),
                        other => panic!("unexpected request {other:?}"),
                    }
            };
            socket
                .write_all(format!("HTTP/1.1 {reply}").as_bytes())
                .await
                .unwrap();
        }
    });
    let cli = Cli::try_parse_from([
        "wdl",
        "civitai:7",
        "--endpoint",
        &endpoint,
        "--token",
        "hf-fixture",
        "--civitai-api-key",
        "civ-fixture",
        "--quiet",
        "-o",
        dir.0.to_str().unwrap(),
    ])
    .unwrap();
    std::fs::write(&dest, b"old").unwrap();
    std::fs::write(&part, b"x").unwrap();
    assert!(matches!(
        crate::run(cli.clone()).await,
        Err(Error::HashMismatch(_))
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    assert!(!part.exists());
    std::fs::write(&part, b"a").unwrap();
    crate::run(cli.clone()).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
    assert!(!part.exists());
    crate::run(cli).await.unwrap();
    server.abort();
}

#[test]
fn splits_chunk_ranges_contiguously() {
    let total = 10 * 1024 * 1024;
    let ranges = split_chunk_ranges(0, total, 4).collect::<Vec<_>>();
    assert_eq!(ranges.len(), 4);
    assert_eq!(ranges[0].0, 0);
    assert_eq!(ranges.last().unwrap().1, total - 1);
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].1 + 1, pair[1].0);
    }

    let big = 200 * 1024 * 1024;
    let big_ranges = split_chunk_ranges(0, big, 8).collect::<Vec<_>>();
    assert_eq!(big_ranges.len(), 13);
    assert_eq!(big_ranges[0], (0, MAX_PARALLEL_CHUNK_SIZE - 1));
    assert_eq!(big_ranges.last().unwrap().1, big - 1);
    for pair in big_ranges.windows(2) {
        assert_eq!(pair[0].1 + 1, pair[1].0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_redirect_strips_cross_origin_auth_and_retries_503() {
    let size = 10 * 1024 * 1024;
    let payload = pattern_bytes(size);

    let cdn_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdn_addr = cdn_listener.local_addr().unwrap();
    let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_listener.local_addr().unwrap();

    let hub_hits = Arc::new(AtomicUsize::new(0));
    let cdn_hits = Arc::new(AtomicUsize::new(0));
    let injected_503 = Arc::new(AtomicBool::new(false));

    let hub_hits_srv = hub_hits.clone();
    let hub_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = hub_listener.accept().await {
            let hub_hits_srv = hub_hits_srv.clone();
            tokio::spawn(async move {
                while let Some(headers) = read_http_headers(&mut sock).await {
                    hub_hits_srv.fetch_add(1, Ordering::SeqCst);
                    if !has_header(&headers, "authorization", Some("Bearer unit_test_tok")) {
                        let _ = sock
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        continue;
                    }
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{cdn_addr}/cdn-blob\r\nContent-Length: 0\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let cdn_hits_srv = cdn_hits.clone();
    let injected_503_srv = injected_503.clone();
    let payload_srv = payload.clone();
    let cdn_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = cdn_listener.accept().await {
            let cdn_hits_srv = cdn_hits_srv.clone();
            let injected_503_conn = injected_503_srv.clone();
            let payload_srv = payload_srv.clone();
            tokio::spawn(async move {
                while let Some(headers) = read_http_headers(&mut sock).await {
                    let hit = cdn_hits_srv.fetch_add(1, Ordering::SeqCst);
                    // Pre-signed CDNs reject cross-origin Authorization headers.
                    if has_header(&headers, "authorization", None) {
                        let _ = sock
                            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        continue;
                    }
                    if hit == 2 && !injected_503_conn.swap(true, Ordering::SeqCst) {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                        continue;
                    }
                    let (start, end) = parse_range_header(&headers, payload_srv.len()).unwrap();
                    if start == 0 {
                        // Ensure later chunks complete before chunk 0 to verify ordered assembly.
                        sleep(Duration::from_millis(15)).await;
                    }
                    let slice = &payload_srv[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\n\r\n",
                        payload_srv.len(),
                        slice.len()
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        break;
                    }
                    if sock.write_all(slice).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let tmp = TempDir::new("parallel");
    let dest = tmp.0.join("model.gguf");
    let endpoint = format!("http://{hub_addr}");
    let cli = Cli::try_parse_from([
        "wdl",
        "owner/repo",
        "--endpoint",
        &endpoint,
        "--token",
        "unit_test_tok",
    ])
    .unwrap();
    let http = Http::connect(&endpoint, cli.token, Provider::HuggingFace).unwrap();

    download_all(
        http,
        vec![PlannedFile {
            download: Download {
                url: format!("{endpoint}/owner/repo/resolve/main/file")
                    .parse()
                    .unwrap(),
                sha256: None,
                probe_size: false,
            },
            remote: "model.gguf".into(),
            size: size as u64,
            destination: dest.clone(),
        }],
        1,
        4,
        true,
    )
    .await
    .unwrap();

    hub_task.abort();
    cdn_task.abort();

    assert!(injected_503.load(Ordering::SeqCst));
    assert_eq!(hub_hits.load(Ordering::SeqCst), 1);
    assert!(cdn_hits.load(Ordering::SeqCst) >= 5);
    assert!(!part_path(&dest).exists());
    let downloaded = std::fs::read(&dest).unwrap();
    assert_eq!(downloaded, *payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_resume_continues_from_existing_part_file() {
    let size = 8 * 1024 * 1024;
    let preseeded = 2 * 1024 * 1024;
    let payload = pattern_bytes(size);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let min_requested_start = Arc::new(AtomicU64::new(u64::MAX));

    let min_srv = min_requested_start.clone();
    let payload_srv = payload.clone();
    let srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let min_srv = min_srv.clone();
            let payload_srv = payload_srv.clone();
            tokio::spawn(async move {
                while let Some(headers) = read_http_headers(&mut sock).await {
                    let (start, end) = parse_range_header(&headers, payload_srv.len()).unwrap();
                    min_srv.fetch_min(start as u64, Ordering::SeqCst);
                    let slice = &payload_srv[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\n\r\n",
                        payload_srv.len(),
                        slice.len()
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        break;
                    }
                    if sock.write_all(slice).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let tmp = TempDir::new("resume");
    let dest = tmp.0.join("weights.safetensors");
    std::fs::write(part_path(&dest), &payload[..preseeded]).unwrap();

    let endpoint = format!("http://{addr}");
    let cli = Cli::try_parse_from(["wdl", "owner/repo", "--endpoint", &endpoint]).unwrap();
    let http = Http::connect(&endpoint, cli.token, Provider::HuggingFace).unwrap();

    download_all(
        http,
        vec![PlannedFile {
            download: Download {
                url: format!("{endpoint}/owner/repo/resolve/main/file")
                    .parse()
                    .unwrap(),
                sha256: None,
                probe_size: false,
            },
            remote: "weights.safetensors".into(),
            size: size as u64,
            destination: dest.clone(),
        }],
        1,
        3,
        true,
    )
    .await
    .unwrap();

    srv.abort();
    assert_eq!(min_requested_start.load(Ordering::SeqCst), preseeded as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), *payload);
}

#[tokio::test]
async fn resume_rejects_server_ignoring_range_and_preserves_part() {
    let size = 4 * 1024 * 1024;
    let preseeded = 1024 * 1024;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await
            && read_http_headers(&mut sock).await.is_some()
        {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n");
            let _ = sock.write_all(head.as_bytes()).await;
        }
    });

    let tmp = TempDir::new("bad-range");
    let dest = tmp.0.join("weights.safetensors");
    let part = part_path(&dest);
    let initial_bytes = vec![0xAB; preseeded];
    std::fs::write(&part, &initial_bytes).unwrap();

    let endpoint = format!("http://{addr}");
    let cli = Cli::try_parse_from(["wdl", "owner/repo", "--endpoint", &endpoint]).unwrap();
    let http = Http::connect(&endpoint, cli.token, Provider::HuggingFace).unwrap();

    let err = download_all(
        http,
        vec![PlannedFile {
            download: Download {
                url: format!("{endpoint}/owner/repo/resolve/main/file")
                    .parse()
                    .unwrap(),
                sha256: None,
                probe_size: false,
            },
            remote: "weights.safetensors".into(),
            size: size as u64,
            destination: dest.clone(),
        }],
        1,
        4,
        true,
    )
    .await
    .unwrap_err();

    srv.abort();
    assert!(matches!(err, Error::InvalidRange(_)));
    assert!(!dest.exists());
    assert_eq!(std::fs::read(&part).unwrap(), initial_bytes);
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_symlink_as_partial_file() {
    let dir = TempDir::new("symlink");
    let path = dir.0.join("model.part");
    let target = dir.0.join("unrelated");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(matches!(
        local_size(&path).await,
        Err(Error::OutputConflict(_))
    ));
}

#[test]
fn ranges_are_lazy_and_handle_large_offsets() {
    let first = split_chunk_ranges(0, u64::MAX, 8).next();
    assert_eq!(first, Some((0, MAX_PARALLEL_CHUNK_SIZE - 1)));
    let tail = split_chunk_ranges(u64::MAX - 10, u64::MAX, 8).collect::<Vec<_>>();
    assert_eq!(tail, [(u64::MAX - 10, u64::MAX - 1)]);
}

#[tokio::test]
async fn wrong_range_total_preserves_partial_file() {
    let dir = TempDir::new("wrong-total");
    let destination = dir.0.join("weights.bin");
    let part = part_path(&destination);
    std::fs::write(&part, b"ab").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let headers = read_http_headers(&mut socket).await.unwrap();
        assert_eq!(parse_range_header(&headers, 4), Some((2, 3)));
        socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/5\r\nContent-Length: 2\r\n\r\ncd").await.unwrap();
    });
    let http = Http::connect(&endpoint, None, Provider::HuggingFace).unwrap();
    let file = PlannedFile {
        remote: "weights.bin".into(),
        size: 4,
        destination: destination.clone(),
        download: Download {
            url: endpoint.parse().unwrap(),
            sha256: None,
            probe_size: false,
        },
    };
    let result = download_all(http, vec![file], 1, 1, true).await;
    server.await.unwrap();
    assert!(matches!(result, Err(Error::InvalidRange(_))));
    assert!(!destination.exists());
    assert_eq!(std::fs::read(part).unwrap(), b"ab");
}
