//! Concurrent range reads with ordered writes so every saved prefix can resume.
use super::{
    Error, Http, MAX_PARALLEL_CHUNK_SIZE, MIN_PARALLEL_CHUNK_SIZE, PROGRESS_BATCH_BYTES, Path,
    PlannedFile, ProgressBar, Response, Result, Retries, Semaphore, download_single,
    open_part_writer, request,
};
use futures_util::{StreamExt, stream};
use reqwest::{StatusCode, Url};
use tokio::io::AsyncWriteExt;

pub(super) async fn download(
    http: &Http,
    file: &PlannedFile,
    offset: u64,
    part: &Path,
    parts: usize,
    permits: &Semaphore,
    bar: &ProgressBar,
) -> Result<()> {
    let mut ranges = split_chunk_ranges(offset, file.size, parts).peekable();
    let &(start, end) = ranges.peek().expect("nonempty remaining file");
    if end == file.size - 1 {
        return download_single(http, file, offset, part, bar, None).await;
    }
    let permit = permits.acquire().await.expect("range semaphore open");
    let mut retries = Retries::default();
    let response = retries
        .send(
            http,
            &file.download.url,
            Some(format!("bytes={start}-{end}")),
        )
        .await?;
    if response.status() == StatusCode::OK && offset == 0 {
        drop(permit);
        return download_single(http, file, offset, part, bar, Some(response)).await;
    }
    request::validate(http, &response, file, start, end)?;
    let resolved = response.url().clone();
    let mut first = Some((response, permit, retries));
    let mut writer = open_part_writer(part, offset).await?;
    // Borrowed futures are dropped together on failure. buffered preserves range order.
    let mut chunks = stream::iter(ranges)
        .map(|(start, end)| {
            let initial = first.take();
            let resolved = &resolved;
            async move {
                let (response, _permit, retries) = match initial {
                    Some((r, p, retries)) => (Some(r), p, retries),
                    None => (
                        None,
                        permits.acquire().await.expect("range semaphore open"),
                        Retries::default(),
                    ),
                };
                fetch_chunk(http, file, resolved, (start, end), response, retries, bar).await
            }
        })
        .buffered(parts);
    while let Some(result) = chunks.next().await {
        match result {
            Ok(bytes) => writer.write_all(&bytes).await?,
            Err(e) => {
                writer.flush().await?;
                return Err(e);
            }
        }
    }
    writer.flush().await?;
    Ok(())
}

async fn fetch_chunk(
    http: &Http,
    file: &PlannedFile,
    resolved: &Url,
    (start, end): (u64, u64),
    mut initial: Option<Response>,
    mut retries: Retries,
    bar: &ProgressBar,
) -> Result<Vec<u8>> {
    let original = &file.download.url;
    let mut target = resolved;
    loop {
        let response = if let Some(response) = initial.take() {
            response
        } else {
            let r = retries
                .send(http, target, Some(format!("bytes={start}-{end}")))
                .await?;
            if target != original
                && matches!(r.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
            {
                // Refresh an expired CDN signature at the provider.
                target = original;
                continue;
            }
            request::validate(http, &r, file, start, end)?;
            r
        };
        match read_chunk_bytes(response, &file.remote, end - start + 1, bar).await {
            Ok(bytes) => return Ok(bytes),
            Err((e, reported)) => {
                bar.dec(reported);
                if !retries.retry_body(&e).await {
                    return Err(e);
                }
            }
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

pub(super) fn split_chunk_ranges(
    mut start: u64,
    total: u64,
    parts: usize,
) -> impl Iterator<Item = (u64, u64)> {
    let size = (total.saturating_sub(start) / parts as u64)
        .clamp(MIN_PARALLEL_CHUNK_SIZE, MAX_PARALLEL_CHUNK_SIZE);
    std::iter::from_fn(move || {
        if start >= total {
            return None;
        }
        let mut next = start.saturating_add(size).min(total);
        if total - next < MIN_PARALLEL_CHUNK_SIZE / 2 {
            next = total;
        }
        let range = (start, next - 1);
        start = next;
        Some(range)
    })
}
