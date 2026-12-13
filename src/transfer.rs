use crate::{
    cli::Repo,
    error::{Error, Result},
    hub::{Hub, status_error},
    plan::PlannedFile,
};
use futures_util::{StreamExt, stream};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use reqwest::{
    Response, StatusCode, Url,
    header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE},
};
use std::{
    future::Future,
    io::SeekFrom,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::Semaphore,
    task::JoinHandle,
    time::sleep,
};

const WRITE_BUFFER_SIZE: usize = 8 * 1024 * 1024;
const MIN_PARALLEL_CHUNK_SIZE: u64 = 2 * 1024 * 1024;
const MAX_PARALLEL_CHUNK_SIZE: u64 = 16 * 1024 * 1024;
const PROGRESS_BATCH_BYTES: u64 = 128 * 1024;
const MAX_GLOBAL_RANGE_STREAMS: usize = 32;
const MAX_RETRIES: u32 = 4;

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = std::result::Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn download_all(
    hub: Hub,
    repo: &Repo,
    revision: &str,
    plan: Vec<PlannedFile>,
    jobs: usize,
    max_parallel_parts_per_job: usize,
    quiet: bool,
) -> Result<()> {
    let bars = Arc::new(MultiProgress::new());
    let global_permits = (jobs.saturating_mul(max_parallel_parts_per_job)).clamp(
        max_parallel_parts_per_job.max(1),
        MAX_GLOBAL_RANGE_STREAMS.max(max_parallel_parts_per_job),
    );
    let semaphore = Arc::new(Semaphore::new(global_permits));

    stream::iter(plan)
        .map(|file| {
            let hub = hub.clone();
            let repo = repo.clone();
            let revision = revision.to_owned();
            let bars = bars.clone();
            let semaphore = semaphore.clone();
            async move {
                download_one(
                    &hub,
                    &repo,
                    &revision,
                    file,
                    bars,
                    max_parallel_parts_per_job,
                    semaphore,
                    quiet,
                )
                .await
            }
        })
        .buffer_unordered(jobs.max(1))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn download_one(
    hub: &Hub,
    repo: &Repo,
    revision: &str,
    file: PlannedFile,
    bars: Arc<MultiProgress>,
    max_parallel_parts: usize,
    semaphore: Arc<Semaphore>,
    quiet: bool,
) -> Result<()> {
    if let Ok(meta) = fs::metadata(&file.destination).await
        && meta.len() == file.size
    {
        return Ok(());
    }
    if let Some(parent) = file.destination.parent() {
        fs::create_dir_all(parent).await?;
    }
    let part = part_path(&file.destination);
    let mut offset = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    if offset > file.size {
        fs::remove_file(&part).await?;
        offset = 0;
    }
    if offset == file.size && file.size > 0 {
        fs::rename(part, file.destination).await?;
        return Ok(());
    }

    let url = hub.file_url(repo, revision, &file.remote)?;
    let bar = progress_bar(&bars, &file, offset, quiet);

    let ranges = if max_parallel_parts > 1 && file.size - offset > MIN_PARALLEL_CHUNK_SIZE {
        split_chunk_ranges(offset, file.size, max_parallel_parts)
    } else {
        Vec::new()
    };

    if ranges.len() > 1 {
        download_parallel(
            hub,
            url,
            &file,
            offset,
            &part,
            ranges,
            max_parallel_parts,
            semaphore,
            &bar,
        )
        .await?;
    } else {
        download_single(hub, url, &file, offset, &part, &bar).await?;
    }

    bar.finish_and_clear();
    fs::rename(part, file.destination).await?;
    Ok(())
}

fn part_path(destination: &Path) -> PathBuf {
    destination.with_file_name(format!(
        "{}.part",
        destination.file_name().unwrap().to_string_lossy()
    ))
}

async fn open_part_writer(part: &Path, offset: u64) -> Result<BufWriter<File>> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .open(part)
        .await?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
    }
    file.set_max_buf_size(MAX_PARALLEL_CHUNK_SIZE as usize);
    Ok(BufWriter::with_capacity(WRITE_BUFFER_SIZE, file))
}

async fn download_single(
    hub: &Hub,
    url: Url,
    file: &PlannedFile,
    initial_offset: u64,
    part: &Path,
    bar: &ProgressBar,
) -> Result<()> {
    let mut offset = initial_offset;
    let mut writer: Option<BufWriter<File>> = None;
    let mut attempt = 0;

    loop {
        let mut request = hub.get(url.clone());
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }

        let response = match request.send().await {
            Ok(resp) => resp,
            Err(err) if is_retryable_error(&err) && attempt < MAX_RETRIES => {
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        let status = response.status();
        if is_retryable_status(status) && attempt < MAX_RETRIES {
            attempt += 1;
            sleep(backoff_delay(attempt)).await;
            continue;
        }

        if offset > 0 {
            if status != StatusCode::PARTIAL_CONTENT
                || !valid_range(
                    response
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|h| h.to_str().ok()),
                    offset,
                )
            {
                return Err(Error::InvalidRange(file.remote.clone()));
            }
        } else if !status.is_success()
            || (status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT)
        {
            return Err(status_error(
                status,
                &file.remote,
                response.text().await.unwrap_or_default(),
            ));
        }

        if let Some(length) = content_length(&response)
            && offset + length != file.size
        {
            return Err(Error::SizeMismatch {
                path: file.remote.clone(),
                expected: file.size,
                actual: offset + length,
            });
        }

        if writer.is_none() {
            writer = Some(open_part_writer(part, offset).await?);
        }
        let out = writer.as_mut().unwrap();

        match stream_to_writer(response, out, bar, &mut offset).await {
            Ok(()) => break,
            Err(err) if attempt < MAX_RETRIES && is_transient_transfer_error(&err) => {
                out.flush().await?;
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
            }
            Err(err) => {
                let _ = out.flush().await;
                return Err(err);
            }
        }
    }

    if let Some(mut out) = writer {
        out.flush().await?;
    }
    if offset != file.size {
        return Err(Error::SizeMismatch {
            path: file.remote.clone(),
            expected: file.size,
            actual: offset,
        });
    }
    Ok(())
}

async fn stream_to_writer(
    response: Response,
    writer: &mut BufWriter<File>,
    bar: &ProgressBar,
    offset: &mut u64,
) -> Result<()> {
    let mut body = response.bytes_stream();
    let mut pending_progress = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = match chunk {
            Ok(bytes) => bytes,
            Err(err) => {
                if pending_progress > 0 {
                    bar.inc(pending_progress);
                }
                return Err(err.into());
            }
        };
        writer.write_all(&chunk).await?;
        let len = chunk.len() as u64;
        *offset += len;
        pending_progress += len;
        if pending_progress >= PROGRESS_BATCH_BYTES {
            bar.inc(pending_progress);
            pending_progress = 0;
        }
    }
    if pending_progress > 0 {
        bar.inc(pending_progress);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn download_parallel(
    hub: &Hub,
    original_url: Url,
    file: &PlannedFile,
    offset: u64,
    part: &Path,
    ranges: Vec<(u64, u64)>,
    max_parallel_parts: usize,
    semaphore: Arc<Semaphore>,
    bar: &ProgressBar,
) -> Result<()> {
    let (first_start, first_end) = ranges[0];
    let first_permit = semaphore
        .clone()
        .acquire_owned()
        .await
        .expect("range semaphore open");

    let first_response = send_range_with_retry(hub, &original_url, first_start, first_end).await?;
    let status = first_response.status();

    if status == StatusCode::OK && offset == 0 {
        drop(first_permit);
        if let Some(length) = content_length(&first_response)
            && length != file.size
        {
            return Err(Error::SizeMismatch {
                path: file.remote.clone(),
                expected: file.size,
                actual: length,
            });
        }
        let mut writer = open_part_writer(part, 0).await?;
        let mut written = 0u64;
        stream_to_writer(first_response, &mut writer, bar, &mut written).await?;
        writer.flush().await?;
        if written != file.size {
            return Err(Error::SizeMismatch {
                path: file.remote.clone(),
                expected: file.size,
                actual: written,
            });
        }
        return Ok(());
    }

    if !status.is_success() {
        return Err(status_error(
            status,
            &file.remote,
            first_response.text().await.unwrap_or_default(),
        ));
    }

    if status != StatusCode::PARTIAL_CONTENT
        || !valid_range(
            first_response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|h| h.to_str().ok()),
            first_start,
        )
    {
        return Err(Error::InvalidRange(file.remote.clone()));
    }

    let first_expected = first_end - first_start + 1;
    if let Some(length) = content_length(&first_response)
        && length != first_expected
    {
        return Err(Error::SizeMismatch {
            path: file.remote.clone(),
            expected: first_expected,
            actual: length,
        });
    }

    let resolved_url = first_response.url().clone();
    let mut writer = open_part_writer(part, offset).await?;
    let concurrency = max_parallel_parts.min(ranges.len());
    let mut first_slot = Some((first_response, first_permit));

    let mut chunk_stream = stream::iter(ranges)
        .map(|(start, end)| {
            let hub = hub.clone();
            let resolved_url = resolved_url.clone();
            let original_url = original_url.clone();
            let remote = file.remote.clone();
            let bar = bar.clone();
            let semaphore = semaphore.clone();
            let initial = first_slot.take();

            AbortOnDrop(tokio::spawn(async move {
                if let Some((response, _permit)) = initial {
                    let expected = end - start + 1;
                    match read_chunk_bytes(response, &remote, expected, &bar).await {
                        Ok(bytes) => Ok(bytes),
                        Err((err, reported))
                            if MAX_RETRIES > 0 && is_transient_transfer_error(&err) =>
                        {
                            if reported > 0 {
                                bar.dec(reported);
                            }
                            sleep(backoff_delay(1)).await;
                            fetch_range_with_retry(
                                &hub,
                                &resolved_url,
                                &original_url,
                                &remote,
                                start,
                                end,
                                &bar,
                                1,
                            )
                            .await
                        }
                        Err((err, _)) => Err(err),
                    }
                } else {
                    let _permit = semaphore
                        .acquire_owned()
                        .await
                        .expect("range semaphore open");
                    fetch_range_with_retry(
                        &hub,
                        &resolved_url,
                        &original_url,
                        &remote,
                        start,
                        end,
                        &bar,
                        0,
                    )
                    .await
                }
            }))
        })
        .buffered(concurrency);

    let mut written = offset;
    while let Some(joined) = chunk_stream.next().await {
        let bytes = match joined {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                let _ = writer.flush().await;
                return Err(err);
            }
            Err(join_err) => {
                let _ = writer.flush().await;
                return Err(std::io::Error::other(join_err).into());
            }
        };
        writer.write_all(&bytes).await?;
        written += bytes.len() as u64;
    }

    writer.flush().await?;
    if written != file.size {
        return Err(Error::SizeMismatch {
            path: file.remote.clone(),
            expected: file.size,
            actual: written,
        });
    }
    Ok(())
}

async fn send_range_with_retry(hub: &Hub, url: &Url, start: u64, end: u64) -> Result<Response> {
    let mut attempt = 0;
    loop {
        match hub
            .get(url.clone())
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
        {
            Ok(resp) if is_retryable_status(resp.status()) && attempt < MAX_RETRIES => {
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
            }
            Ok(resp) => return Ok(resp),
            Err(err) if is_retryable_error(&err) && attempt < MAX_RETRIES => {
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_range_with_retry(
    hub: &Hub,
    resolved_url: &Url,
    original_url: &Url,
    remote: &str,
    start: u64,
    end: u64,
    bar: &ProgressBar,
    initial_attempt: u32,
) -> Result<Vec<u8>> {
    let expected = end - start + 1;
    let mut attempt = initial_attempt;
    let mut use_original = false;

    loop {
        let target = if use_original {
            original_url
        } else {
            resolved_url
        };

        let response = match hub
            .get(target.clone())
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) if is_retryable_error(&err) && attempt < MAX_RETRIES => {
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        let status = response.status();
        if !use_original
            && resolved_url != original_url
            && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        {
            // Signed CDN URL may have expired during a long download; re-resolve via Hub.
            use_original = true;
            continue;
        }

        if is_retryable_status(status) && attempt < MAX_RETRIES {
            attempt += 1;
            sleep(backoff_delay(attempt)).await;
            continue;
        }

        if !status.is_success() {
            return Err(status_error(
                status,
                remote,
                response.text().await.unwrap_or_default(),
            ));
        }

        if status != StatusCode::PARTIAL_CONTENT
            || !valid_range(
                response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|h| h.to_str().ok()),
                start,
            )
        {
            return Err(Error::InvalidRange(remote.into()));
        }

        if let Some(length) = content_length(&response)
            && length != expected
        {
            return Err(Error::SizeMismatch {
                path: remote.into(),
                expected,
                actual: length,
            });
        }

        match read_chunk_bytes(response, remote, expected, bar).await {
            Ok(bytes) => return Ok(bytes),
            Err((err, reported)) if attempt < MAX_RETRIES && is_transient_transfer_error(&err) => {
                if reported > 0 {
                    bar.dec(reported);
                }
                attempt += 1;
                sleep(backoff_delay(attempt)).await;
            }
            Err((err, _)) => return Err(err),
        }
    }
}

async fn read_chunk_bytes(
    response: Response,
    remote: &str,
    expected: u64,
    bar: &ProgressBar,
) -> std::result::Result<Vec<u8>, (Error, u64)> {
    let mut buf = Vec::with_capacity(expected as usize);
    let mut body = response.bytes_stream();
    let mut pending_progress = 0u64;
    let mut reported_progress = 0u64;

    while let Some(chunk) = body.next().await {
        let chunk = match chunk {
            Ok(bytes) => bytes,
            Err(err) => {
                if pending_progress > 0 {
                    bar.inc(pending_progress);
                    reported_progress += pending_progress;
                }
                return Err((err.into(), reported_progress));
            }
        };
        if buf.len() as u64 + chunk.len() as u64 > expected {
            return Err((
                Error::SizeMismatch {
                    path: remote.into(),
                    expected,
                    actual: buf.len() as u64 + chunk.len() as u64,
                },
                reported_progress,
            ));
        }
        buf.extend_from_slice(&chunk);
        pending_progress += chunk.len() as u64;
        if pending_progress >= PROGRESS_BATCH_BYTES {
            bar.inc(pending_progress);
            reported_progress += pending_progress;
            pending_progress = 0;
        }
    }

    if pending_progress > 0 {
        bar.inc(pending_progress);
        reported_progress += pending_progress;
    }

    let actual = buf.len() as u64;
    if actual != expected {
        return Err((
            Error::SizeMismatch {
                path: remote.into(),
                expected,
                actual,
            },
            reported_progress,
        ));
    }
    Ok(buf)
}

fn content_length(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|x| x.parse::<u64>().ok())
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn is_retryable_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_body() || err.is_request()
}

fn is_transient_transfer_error(err: &Error) -> bool {
    match err {
        Error::HttpClient(req_err) => is_retryable_error(req_err),
        // Truncated HTTP/1.1 stream before EOF surfaces as SizeMismatch or body error.
        Error::SizeMismatch {
            expected, actual, ..
        } => actual < expected,
        _ => false,
    }
}

fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    Duration::from_millis(250 * (1u64 << shift))
}

fn progress_bar(bars: &MultiProgress, file: &PlannedFile, offset: u64, quiet: bool) -> ProgressBar {
    if quiet {
        ProgressBar::hidden()
    } else {
        let bar = bars.add(ProgressBar::new(file.size));
        bar_style(&bar);
        bar.set_message(file.remote.clone());
        bar.set_position(offset);
        bar
    }
}

fn split_chunk_ranges(offset: u64, total_size: u64, max_parts: usize) -> Vec<(u64, u64)> {
    if offset >= total_size || max_parts == 0 {
        return Vec::new();
    }
    let remaining = total_size - offset;
    let chunk_size =
        (remaining / max_parts as u64).clamp(MIN_PARALLEL_CHUNK_SIZE, MAX_PARALLEL_CHUNK_SIZE);
    let mut ranges = Vec::new();
    let mut start = offset;
    while start < total_size {
        let mut end = (start + chunk_size - 1).min(total_size - 1);
        if total_size - 1 - end < MIN_PARALLEL_CHUNK_SIZE / 2 {
            end = total_size - 1;
        }
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

fn valid_range(value: Option<&str>, offset: u64) -> bool {
    value.is_some_and(|v| v.starts_with(&format!("bytes {offset}-")))
}

fn bar_style(bar: &ProgressBar) {
    bar.set_style(
        ProgressStyle::with_template(
            "{msg:.green} [{bar:30.cyan/blue}] {bytes}/{total_bytes} {bytes_per_sec}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, RepoArg};
    use clap::Parser;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("hfdl-transfer-{label}-{}-{id}", std::process::id()));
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

    #[test]
    fn range_validation() {
        assert!(valid_range(Some("bytes 5-9/10"), 5));
        assert!(!valid_range(Some("bytes 0-9/10"), 5));
    }

    #[test]
    fn splits_chunk_ranges_contiguously() {
        let total = 10 * 1024 * 1024;
        let ranges = split_chunk_ranges(0, total, 4);
        assert_eq!(ranges.len(), 4);
        assert_eq!(ranges[0].0, 0);
        assert_eq!(ranges.last().unwrap().1, total - 1);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1 + 1, pair[1].0);
        }

        let big = 200 * 1024 * 1024;
        let big_ranges = split_chunk_ranges(0, big, 8);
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
                                .write_all(
                                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
                                )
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
            "hfdl",
            "owner/repo",
            "--endpoint",
            &endpoint,
            "--token",
            "unit_test_tok",
        ])
        .unwrap();
        let hub = Hub::new(&cli).unwrap();
        let repo = RepoArg("owner/repo".into()).validate().unwrap();

        download_all(
            hub,
            &repo,
            "main",
            vec![PlannedFile {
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
        let cli = Cli::try_parse_from(["hfdl", "owner/repo", "--endpoint", &endpoint]).unwrap();
        let hub = Hub::new(&cli).unwrap();
        let repo = RepoArg("owner/repo".into()).validate().unwrap();

        download_all(
            hub,
            &repo,
            "main",
            vec![PlannedFile {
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
        let cli = Cli::try_parse_from(["hfdl", "owner/repo", "--endpoint", &endpoint]).unwrap();
        let hub = Hub::new(&cli).unwrap();
        let repo = RepoArg("owner/repo".into()).validate().unwrap();

        let err = download_all(
            hub,
            &repo,
            "main",
            vec![PlannedFile {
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
}
