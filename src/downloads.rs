//! Background audio downloads used by the local MCP server.

use crate::{db::Track, integrations};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

static NEXT_JOB: AtomicU64 = AtomicU64::new(1);
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(1);

const MIN_TRACK_DELAY_SECS: u64 = 5;
const MAX_TRACK_DELAY_SECS: u64 = 12;
const RATE_LIMIT_BACKOFF_SECS: [u64; 2] = [30, 90];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileResult {
    pub title: String,
    pub path: Option<PathBuf>,
    pub skipped: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub status: Status,
    pub collection: String,
    pub format: String,
    pub total: usize,
    pub completed: usize,
    pub downloaded: usize,
    pub skipped: usize,
    pub remaining: usize,
    pub files: Vec<FileResult>,
    pub error: Option<String>,
}

struct Entry {
    job: Mutex<Job>,
    cancelled: AtomicBool,
}

#[derive(Clone, Default)]
pub struct Manager {
    jobs: Arc<Mutex<BTreeMap<String, Arc<Entry>>>>,
}

#[derive(Clone)]
pub struct Request {
    pub collection: String,
    pub tracks: Vec<Track>,
    pub output_directory: PathBuf,
    pub format: String,
    pub overwrite: bool,
    pub numbered: bool,
    pub max_downloads: Option<usize>,
}

impl Manager {
    pub fn start(&self, request: Request) -> Result<Job> {
        validate(&request)?;
        let id = job_id();
        let total = request.tracks.len();
        let entry = Arc::new(Entry {
            job: Mutex::new(Job {
                id: id.clone(),
                status: Status::Queued,
                collection: request.collection.clone(),
                format: request.format.clone(),
                total,
                completed: 0,
                downloaded: 0,
                skipped: 0,
                remaining: total,
                files: Vec::new(),
                error: None,
            }),
            cancelled: AtomicBool::new(false),
        });
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, entry.clone());
        let initial = entry.job.lock().unwrap_or_else(|e| e.into_inner()).clone();
        thread::spawn(move || run(entry, request));
        Ok(initial)
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|entry| entry.job.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    pub fn list(&self) -> Vec<Job> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| entry.job.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect()
    }

    pub fn cancel(&self, id: &str) -> Option<Job> {
        let entry = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()?;
        entry.cancelled.store(true, Ordering::Release);
        Some(entry.job.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

fn validate(request: &Request) -> Result<()> {
    if request.tracks.is_empty() {
        bail!("there are no available tracks to download");
    }
    if !request.output_directory.is_absolute() {
        bail!("output_directory must be an absolute path");
    }
    if request.format != "best"
        && (request.format.is_empty()
            || request.format.len() > 16
            || !request.format.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        bail!("format must be 'best' or an audio filename extension");
    }
    if let Some(0) = request.max_downloads {
        bail!("max_downloads must be at least 1 when specified");
    }
    Ok(())
}

fn job_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "download-{millis}-{}",
        NEXT_JOB.fetch_add(1, Ordering::Relaxed)
    )
}

enum DownloadError {
    RateLimited(String),
    Other(anyhow::Error),
}

fn run(entry: Arc<Entry>, request: Request) {
    {
        let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
        job.status = Status::Running;
    }
    let directory = if request.numbered {
        request
            .output_directory
            .join(safe_name(&request.collection))
    } else {
        request.output_directory.clone()
    };
    if let Err(error) = fs::create_dir_all(&directory) {
        finish_error(&entry, error.into());
        return;
    }

    let mut downloaded_this_run = 0usize;
    let mut rate_limit_stop: Option<String> = None;

    for (index, track) in request.tracks.iter().enumerate() {
        if entry.cancelled.load(Ordering::Acquire) {
            finish_cancelled(&entry);
            return;
        }
        let prefix = if request.numbered {
            format!("{:03} - ", index + 1)
        } else {
            String::new()
        };
        let artist = if track.artist.trim().is_empty() {
            String::new()
        } else {
            format!("{} - ", track.artist.trim())
        };
        let stem = safe_name(&format!("{prefix}{artist}{}", track.title));

        // Skip already-downloaded files before invoking yt-dlp or sleeping.
        if !request.overwrite {
            if let Some(existing) = find_existing(&directory, &stem, &request.format) {
                let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
                job.completed += 1;
                job.skipped += 1;
                job.remaining = job.total.saturating_sub(job.completed);
                job.files.push(FileResult {
                    title: track.title.clone(),
                    path: Some(existing),
                    skipped: true,
                    error: None,
                });
                continue;
            }
        }

        if let Some(limit) = request.max_downloads {
            if downloaded_this_run >= limit {
                break;
            }
        }

        // Pace consecutive network downloads with jittered delay.
        if downloaded_this_run > 0 {
            let delay = pacing_delay(index);
            if !sleep_cancellable(delay, &entry.cancelled) {
                finish_cancelled(&entry);
                return;
            }
        }

        let result = download_with_backoff(
            track,
            &directory,
            &stem,
            &request.format,
            request.overwrite,
            &entry.cancelled,
        );

        match result {
            Ok(path) => {
                downloaded_this_run += 1;
                let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
                job.completed += 1;
                job.downloaded += 1;
                job.remaining = job.total.saturating_sub(job.completed);
                job.files.push(FileResult {
                    title: track.title.clone(),
                    path: Some(path),
                    skipped: false,
                    error: None,
                });
            }
            Err(DownloadError::RateLimited(message)) => {
                let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
                job.files.push(FileResult {
                    title: track.title.clone(),
                    path: None,
                    skipped: false,
                    error: Some(message.clone()),
                });
                rate_limit_stop = Some(format!(
                    "stopped early due to YouTube rate limit or bot check ({message}); retry later to resume remaining tracks"
                ));
                break;
            }
            Err(DownloadError::Other(error)) => {
                downloaded_this_run += 1;
                let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
                job.completed += 1;
                job.remaining = job.total.saturating_sub(job.completed);
                job.files.push(FileResult {
                    title: track.title.clone(),
                    path: None,
                    skipped: false,
                    error: Some(format!("{error:#}")),
                });
            }
        }
    }

    let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
    if entry.cancelled.load(Ordering::Acquire) {
        job.status = Status::Cancelled;
    } else if let Some(message) = rate_limit_stop {
        job.status = Status::Failed;
        job.error = Some(message);
    } else if !job.files.is_empty() && job.files.iter().all(|file| file.path.is_none()) {
        job.status = Status::Failed;
        job.error = Some("every track failed to download".into());
    } else {
        job.status = Status::Completed;
    }
}

fn download_with_backoff(
    track: &Track,
    directory: &Path,
    stem: &str,
    format: &str,
    overwrite: bool,
    cancelled: &AtomicBool,
) -> std::result::Result<PathBuf, DownloadError> {
    let mut attempt = 0usize;
    loop {
        match download_one(track, directory, stem, format, overwrite, cancelled) {
            Ok(path) => return Ok(path),
            Err(DownloadError::RateLimited(message)) => {
                if is_bot_check(&message) || attempt >= RATE_LIMIT_BACKOFF_SECS.len() {
                    return Err(DownloadError::RateLimited(message));
                }
                let backoff = Duration::from_secs(RATE_LIMIT_BACKOFF_SECS[attempt]);
                attempt += 1;
                if !sleep_cancellable(backoff, cancelled) {
                    return Err(DownloadError::Other(anyhow!("download cancelled")));
                }
            }
            Err(DownloadError::Other(error)) => return Err(DownloadError::Other(error)),
        }
    }
}

fn find_existing(directory: &Path, stem: &str, format: &str) -> Option<PathBuf> {
    if format != "best" {
        let candidate = directory.join(format!("{stem}.{format}"));
        if is_non_empty_file(&candidate) {
            return Some(candidate);
        }
        return None;
    }
    let entries = fs::read_dir(directory).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_non_empty_file(&path) {
            continue;
        }
        let Some(file_stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(ext) = path.extension().and_then(|value| value.to_str()) else {
            continue;
        };
        if file_stem == stem && !matches!(ext, "part" | "ytdl" | "tmp") {
            return Some(path);
        }
    }
    None
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

fn pacing_delay(index: usize) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    let span = MAX_TRACK_DELAY_SECS - MIN_TRACK_DELAY_SECS + 1;
    let jitter = (nanos.wrapping_add((index as u64).wrapping_mul(2654435761))) % span;
    Duration::from_secs(MIN_TRACK_DELAY_SECS + jitter)
}

fn sleep_cancellable(duration: Duration, cancelled: &AtomicBool) -> bool {
    let mut remaining = duration;
    let step = Duration::from_millis(100);
    while !remaining.is_zero() {
        if cancelled.load(Ordering::Acquire) {
            return false;
        }
        let slice = remaining.min(step);
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
    !cancelled.load(Ordering::Acquire)
}

fn is_rate_limited(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("http error 429")
        || lower.contains("too many requests")
        || lower.contains("rate-limited")
        || lower.contains("rate limit")
        || is_bot_check(stderr)
}

fn is_bot_check(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("confirm you're not a bot")
        || lower.contains("confirm you\u{2019}re not a bot")
        || lower.contains("sign in to confirm")
}

fn download_one(
    track: &Track,
    directory: &Path,
    stem: &str,
    format: &str,
    overwrite: bool,
    cancelled: &AtomicBool,
) -> std::result::Result<PathBuf, DownloadError> {
    let temporary = directory.join(format!(
        ".{stem}.mousa-download-{}",
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&temporary).map_err(|e| DownloadError::Other(e.into()))?;
    let template = temporary.join("source.%(ext)s");
    let _auth = crate::ytdlp_auth::prepare_or_none();
    let mut command = Command::new(integrations::ytdlp_path());
    command.args([
        "--no-playlist",
        "--no-warnings",
        "--no-progress",
        "--socket-timeout",
        "20",
        "--sleep-requests",
        "1.5",
        "--retries",
        "3",
        "--fragment-retries",
        "3",
        "-f",
        "bestaudio/best",
        "-o",
    ]);
    command.arg(&template);
    _auth.apply(&mut command);
    command.args(["--", &track.url]);
    let (output, stderr) = run_child(command, cancelled)
        .context("yt-dlp could not download the track")
        .map_err(DownloadError::Other)?;
    if !output.success() {
        cleanup(&temporary);
        let detail = stderr.trim();
        if is_rate_limited(detail) {
            return Err(DownloadError::RateLimited(if detail.is_empty() {
                format!("yt-dlp exited with status {output}")
            } else {
                detail.lines().last().unwrap_or(detail).to_string()
            }));
        }
        let message = if detail.is_empty() {
            format!("yt-dlp exited with status {output}")
        } else {
            format!(
                "yt-dlp exited with status {output}: {}",
                detail.lines().last().unwrap_or(detail)
            )
        };
        return Err(DownloadError::Other(anyhow!(message)));
    }
    let source = fs::read_dir(&temporary)
        .map_err(|e| DownloadError::Other(e.into()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.is_file() && path.extension().is_some())
        .ok_or_else(|| DownloadError::Other(anyhow!("yt-dlp did not produce an audio file")))?;
    let extension = if format == "best" {
        source
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("audio")
    } else {
        format
    };
    let destination = directory.join(format!("{stem}.{extension}"));
    if destination.exists() && !overwrite {
        cleanup(&temporary);
        return Ok(destination);
    }
    if format == "best" {
        if overwrite && destination.exists() {
            fs::remove_file(&destination).map_err(|e| DownloadError::Other(e.into()))?;
        }
        fs::rename(&source, &destination).map_err(|e| DownloadError::Other(e.into()))?;
    } else {
        let mut ffmpeg = Command::new(integrations::ffmpeg_path());
        ffmpeg.args(["-hide_banner", "-loglevel", "error"]);
        ffmpeg.arg(if overwrite { "-y" } else { "-n" });
        ffmpeg.arg("-i").arg(&source).args(["-vn", "-metadata"]);
        ffmpeg.arg(format!("title={}", track.title));
        ffmpeg.args(["-metadata"]);
        ffmpeg.arg(format!("artist={}", track.artist));
        ffmpeg.arg(&destination);
        let (output, stderr) = run_child(ffmpeg, cancelled)
            .context("ffmpeg is required to export the requested format")
            .map_err(DownloadError::Other)?;
        if !output.success() {
            cleanup(&temporary);
            let detail = stderr.trim();
            let message = if detail.is_empty() {
                format!("ffmpeg could not export '{format}' (status {output})")
            } else {
                format!("ffmpeg could not export '{format}' (status {output}): {detail}")
            };
            return Err(DownloadError::Other(anyhow!(message)));
        }
    }
    cleanup(&temporary);
    Ok(destination)
}

fn run_child(mut command: Command, cancelled: &AtomicBool) -> Result<(ExitStatus, String)> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buffer = String::new();
            let _ = pipe.read_to_string(&mut buffer);
            buffer
        })
    });
    let status = poll_child(&mut child, cancelled)?;
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok((status, stderr))
}

fn poll_child(child: &mut Child, cancelled: &AtomicBool) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if cancelled.load(Ordering::Acquire) {
            child.kill()?;
            return Ok(child.wait()?);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn finish_error(entry: &Entry, error: anyhow::Error) {
    let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
    job.status = Status::Failed;
    job.error = Some(format!("{error:#}"));
}

fn finish_cancelled(entry: &Entry) {
    let mut job = entry.job.lock().unwrap_or_else(|e| e.into_inner());
    job.status = Status::Cancelled;
}

fn cleanup(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

fn safe_name(value: &str) -> String {
    let mut name = value
        .chars()
        .map(|character| match character {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\u{1f}' => '_',
            other => other,
        })
        .collect::<String>();
    name = name.trim().trim_end_matches(['.', ' ']).to_string();
    if name.is_empty() {
        name = "Untitled".into();
    }
    const MAX: usize = 180;
    if name.chars().count() > MAX {
        name = name.chars().take(MAX).collect();
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_portable_file_names() {
        assert_eq!(safe_name(" A/B:C*? . "), "A_B_C__");
        assert_eq!(safe_name("..."), "Untitled");
    }

    #[test]
    fn accepts_free_form_safe_formats() {
        let base = Request {
            collection: "Track".into(),
            tracks: vec![Track {
                id: 1,
                playlist_index: 0,
                url: "https://example.com".into(),
                title: "Track".into(),
                artist: "Artist".into(),
                duration: 1.0,
                thumbnail: None,
                unavailable: None,
            }],
            output_directory: std::env::temp_dir(),
            format: "aiff".into(),
            overwrite: false,
            numbered: false,
            max_downloads: None,
        };
        assert!(validate(&base).is_ok());
        assert!(
            validate(&Request {
                format: "x;rm".into(),
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            validate(&Request {
                max_downloads: Some(0),
                ..base
            })
            .is_err()
        );
    }

    #[test]
    fn detects_rate_limit_and_bot_check_errors() {
        assert!(is_rate_limited(
            "ERROR: [youtube] abc: HTTP Error 429: Too Many Requests"
        ));
        assert!(is_rate_limited(
            "ERROR: [youtube] abc: Sign in to confirm you're not a bot."
        ));
        assert!(is_bot_check(
            "ERROR: Sign in to confirm you\u{2019}re not a bot"
        ));
        assert!(!is_rate_limited("ERROR: Video unavailable"));
    }

    #[test]
    fn finds_existing_downloaded_file_before_invoking_ytdlp() {
        let dir = std::env::temp_dir().join(format!(
            "mousa-download-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("001 - Bach - Cantata.opus");
        fs::write(&file, b"audio").unwrap();

        assert_eq!(
            find_existing(&dir, "001 - Bach - Cantata", "best"),
            Some(file.clone())
        );
        assert_eq!(
            find_existing(&dir, "001 - Bach - Cantata", "opus"),
            Some(file)
        );
        assert_eq!(find_existing(&dir, "001 - Bach - Cantata", "mp3"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pacing_delay_stays_within_bounds() {
        for i in 0..20 {
            let delay = pacing_delay(i);
            assert!(delay >= Duration::from_secs(MIN_TRACK_DELAY_SECS));
            assert!(delay <= Duration::from_secs(MAX_TRACK_DELAY_SECS));
        }
    }
}
