//! File scheduling, resumable local writes and atomic completion.
mod parallel;
mod request;
#[cfg(test)]
mod tests;

use crate::{
    error::{Error, Result},
    http::Http,
    plan::{PlannedFile, part_path},
};
use futures_util::{StreamExt, stream};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use request::Retries;
use reqwest::Response;
use sha2::{Digest, Sha256};
use std::{io::SeekFrom, path::Path};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::Semaphore,
};

const WRITE_BUFFER_SIZE: usize = 8 * 1024 * 1024;
const MIN_PARALLEL_CHUNK_SIZE: u64 = 2 * 1024 * 1024;
const MAX_PARALLEL_CHUNK_SIZE: u64 = 16 * 1024 * 1024;
const PROGRESS_BATCH_BYTES: u64 = 128 * 1024;
const MAX_GLOBAL_RANGE_STREAMS: usize = 32;

pub async fn download_all(
    http: Http,
    plan: Vec<PlannedFile>,
    jobs: usize,
    parts: usize,
    quiet: bool,
) -> Result<()> {
    let bars = MultiProgress::new();
    let parts = parts.min(MAX_GLOBAL_RANGE_STREAMS);
    let permits = Semaphore::new(MAX_GLOBAL_RANGE_STREAMS);
    stream::iter(plan)
        .map(|file| download_one(&http, file, &bars, parts, &permits, quiet))
        .buffer_unordered(jobs)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

async fn download_one(
    http: &Http,
    mut file: PlannedFile,
    bars: &MultiProgress,
    parts: usize,
    permits: &Semaphore,
    quiet: bool,
) -> Result<()> {
    if file.download.probe_size {
        file.size = request::probe_size(http, &file).await?;
    }
    let expected = file.download.sha256.as_deref();
    if local_size(&file.destination).await? == Some(file.size)
        && hash_matches(&file.destination, expected).await?
    {
        return Ok(());
    }
    if let Some(parent) = file.destination.parent() {
        fs::create_dir_all(parent).await?;
    }
    let part = part_path(&file.destination);
    let mut offset = local_size(&part).await?.unwrap_or(0);
    if offset > file.size {
        fs::remove_file(&part).await?;
        offset = 0;
    }
    if offset == file.size && file.size > 0 {
        if hash_matches(&part, expected).await? {
            fs::rename(part, file.destination).await?;
            return Ok(());
        }
        fs::remove_file(&part).await?;
        offset = 0;
    }

    let bar = progress_bar(bars, &file, offset, quiet);
    if parts > 1 && file.size - offset > MIN_PARALLEL_CHUNK_SIZE {
        parallel::download(http, &file, offset, &part, parts, permits, &bar).await?;
    } else {
        download_single(http, &file, offset, &part, &bar, None).await?;
    }

    bar.finish_and_clear();
    if !hash_matches(&part, expected).await? {
        fs::remove_file(&part).await?;
        return Err(Error::HashMismatch(file.remote));
    }
    fs::rename(part, file.destination).await?;
    Ok(())
}

// Only missing files are equivalent to an empty prefix. Never resume through
// a symlink or promote a non-regular file as a completed download.
async fn local_size(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(Error::OutputConflict(path.display().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn hash_matches(path: &Path, expected: Option<&str>) -> Result<bool> {
    let Some(expected) = expected else {
        return Ok(true);
    };
    let path = path.to_owned();
    let digest = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let mut input = std::fs::File::open(path)?;
        let mut hash = Sha256::new();
        std::io::copy(&mut input, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(digest.eq_ignore_ascii_case(expected))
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
    http: &Http,
    file: &PlannedFile,
    initial_offset: u64,
    part: &Path,
    bar: &ProgressBar,
    mut first: Option<Response>,
) -> Result<()> {
    let mut offset = initial_offset;
    let mut writer = None;
    let mut retries = Retries::default();
    loop {
        let response = match first.take() {
            Some(response) => response,
            None => {
                retries
                    .send(
                        http,
                        &file.download.url,
                        (offset > 0).then(|| format!("bytes={offset}-")),
                    )
                    .await?
            }
        };
        request::validate(http, &response, file, offset, file.size.saturating_sub(1))?;
        if writer.is_none() {
            writer = Some(open_part_writer(part, offset).await?);
        }
        let out = writer.as_mut().unwrap();
        let result = stream_to_writer(response, out, bar, &mut offset, file).await;
        out.flush().await?;
        match result {
            Err(e) if offset < file.size && retries.retry_body(&e).await => continue,
            other => return other,
        }
    }
}

async fn stream_to_writer(
    response: Response,
    writer: &mut BufWriter<File>,
    bar: &ProgressBar,
    offset: &mut u64,
    file: &PlannedFile,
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
        if chunk.len() as u64 > file.size - *offset {
            return Err(Error::SizeMismatch {
                path: file.remote.clone(),
                expected: file.size,
                actual: offset.saturating_add(chunk.len() as u64),
            });
        }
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
    if *offset != file.size {
        return Err(Error::SizeMismatch {
            path: file.remote.clone(),
            expected: file.size,
            actual: *offset,
        });
    }
    Ok(())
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

fn bar_style(bar: &ProgressBar) {
    bar.set_style(
        ProgressStyle::with_template(
            "{msg:.green} [{bar:30.cyan/blue}] {bytes}/{total_bytes} {bytes_per_sec}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
}
