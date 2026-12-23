//! One speculative URL, never audio bytes. Results live only in memory.
use crate::{db::Track, playback_metrics::Metrics};
use serde_json::{Value, json};
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

// Leave another full preparation window after our bounded resolver times out so
// mpv can still prefetch the YouTube fallback before the current track ends.
pub(crate) const LEAD_SECONDS: f64 = 60.;
const STARTUP_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
const MAX_AGE: Duration = Duration::from_secs(120);

pub(crate) fn next_index(index: usize, len: usize, shuffle: bool, repeat: bool) -> Option<usize> {
    if len == 0 {
        None
    } else if shuffle && len > 1 {
        Some((index + rand::random_range(1..len)) % len)
    } else if index + 1 < len {
        Some(index + 1)
    } else if repeat || shuffle {
        Some(0)
    } else {
        None
    }
}

pub(crate) fn due(position: f64, duration: f64, paused: bool) -> bool {
    !paused
        && position.is_finite()
        && duration.is_finite()
        && duration > 0.
        && position >= 0.
        && duration - position <= LEAD_SECONDS
}

pub(crate) struct Stream {
    pub url: String,
    pub replacement: Option<String>,
    headers: Vec<String>,
    resolved: Instant,
}
impl Stream {
    fn fresh(&self) -> bool {
        // A successful resolver result is fresh in this process regardless of
        // wall-clock skew between the device and YouTube's signing service.
        self.resolved.elapsed() < MAX_AGE
    }
    // Two nested mpv lists: header fields and loadfile's per-file options.
    pub fn options(&self) -> String {
        let headers = self
            .headers
            .iter()
            .map(|s| s.replace('\\', "\\\\").replace(',', "\\,"))
            .collect::<Vec<_>>()
            .join(",");
        // Keep mpv's resolver script alive. Toggling ytdl per file asynchronously
        // unloads/reloads it while its end/load hooks may still be running.
        format!("http-header-fields={}", quote(&headers))
    }
}
fn quote(s: &str) -> String {
    format!("%{}%{}", s.len(), s)
}

#[derive(Clone, Copy, Debug)]
struct ResolveError {
    code: &'static str,
    request_stage: Option<&'static str>,
    specific_error: Option<&'static str>,
}

impl From<&'static str> for ResolveError {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            request_stage: None,
            specific_error: None,
        }
    }
}

struct Outcome {
    stream: Result<Stream, ResolveError>,
    elapsed_ms: u128,
    finished_at: Instant,
}
static NEXT_PREPARATION_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Preparation {
    pub id: u64,
    pub index: usize,
    url: String,
    purpose: &'static str,
    cancel: Arc<AtomicBool>,
    result: Receiver<Outcome>,
    outcome: Option<Outcome>,
    startup_retries: usize,
}
impl Preparation {
    pub fn start(index: usize, track: &Track, purpose: &'static str, metrics: &Metrics) -> Self {
        let id = NEXT_PREPARATION_ID.fetch_add(1, Ordering::Relaxed);
        let url = track.url.clone();
        let worker_track = track.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, result) = mpsc::channel();
        let worker_cancel = cancel.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let stream = resolve(&worker_track, &worker_cancel);
            let _ = tx.send(Outcome {
                stream,
                elapsed_ms: start.elapsed().as_millis(),
                finished_at: Instant::now(),
            });
        });
        metrics.emit(json!({"event":"prepare_started","preparation_id":id,"queue_index":index,"purpose":purpose}));
        Self {
            id,
            index,
            url,
            purpose,
            cancel,
            result,
            outcome: None,
            startup_retries: 0,
        }
    }
    fn startup_retry_due(&self, now: Instant) -> bool {
        let Some(Outcome {
            stream: Err(reason),
            finished_at,
            ..
        }) = &self.outcome
        else {
            return false;
        };
        self.purpose == "startup"
            && (matches!(
                reason.code,
                "network_timeout"
                    | "dns_failed"
                    | "network_failed"
                    | "remote_server_error"
                    | "js_challenge_failed"
            ) || reason.code.starts_with("timeout_"))
            && STARTUP_RETRY_DELAYS
                .get(self.startup_retries)
                .is_some_and(|delay| now.duration_since(*finished_at) >= *delay)
    }

    pub fn retry_startup(&mut self, index: usize, track: &Track, metrics: &Metrics) {
        if self.matches(index, track) && self.startup_retry_due(Instant::now()) {
            let mut retry = Self::start(index, track, "startup", metrics);
            retry.startup_retries = self.startup_retries + 1;
            *self = retry;
        }
    }

    pub fn finished(&self) -> bool {
        self.outcome.is_some()
    }
    pub fn unavailable(&self) -> bool {
        matches!(
            &self.outcome,
            Some(Outcome {
                stream: Err(ResolveError {
                    code: "unavailable",
                    ..
                }),
                ..
            })
        )
    }
    pub fn matches(&self, index: usize, track: &Track) -> bool {
        self.index == index && self.url == track.url
    }
    pub fn needs_refresh(&self) -> bool {
        matches!(&self.outcome, Some(Outcome { stream: Ok(stream), .. }) if stream.resolved.elapsed() >= MAX_AGE)
    }
    #[cfg(test)]
    pub fn pending(index: usize, url: &str) -> Self {
        let (_, result) = mpsc::channel();
        Self {
            id: NEXT_PREPARATION_ID.fetch_add(1, Ordering::Relaxed),
            index,
            url: url.into(),
            purpose: "test",
            cancel: Arc::new(AtomicBool::new(false)),
            result,
            outcome: None,
            startup_retries: 0,
        }
    }
    pub fn poll(&mut self, metrics: &Metrics) {
        if self.outcome.is_some() {
            return;
        }
        if let Ok(outcome) = self.result.try_recv() {
            let mut event = json!({
                "event":"prepare_finished","preparation_id":self.id,"queue_index":self.index,
                "purpose":self.purpose,"resolve_ms":outcome.elapsed_ms,"outcome":"ready"
            });
            if let Err(error) = &outcome.stream {
                event["outcome"] = json!(error.code);
                if let Some(stage) = error.request_stage {
                    event["request_stage"] = json!(stage);
                }
                if let Some(detail) = error.specific_error {
                    event["specific_error"] = json!(detail);
                }
            }
            metrics.emit(event);
            self.outcome = Some(outcome);
        }
    }
    pub fn take(
        mut self,
        index: usize,
        url: &str,
        metrics: &Metrics,
    ) -> (Option<Stream>, &'static str) {
        self.poll(metrics);
        if self.index != index || self.url != url {
            return (None, "mismatch");
        }
        match self.outcome.take() {
            Some(Outcome { stream: Ok(s), .. }) if s.fresh() => (Some(s), "ready"),
            Some(Outcome { stream: Ok(_), .. }) => (None, "expired"),
            Some(Outcome {
                stream:
                    Err(ResolveError {
                        code: "unavailable",
                        ..
                    }),
                ..
            }) => (None, "unavailable"),
            Some(_) => (None, "failed"),
            None => (None, "pending"),
        }
    }
}
impl Drop for Preparation {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
pub(crate) fn invalidate(
    preparation: &mut Option<Preparation>,
    metrics: &Metrics,
    reason: &'static str,
) {
    if let Some(p) = preparation.take() {
        metrics.emit(json!({"event":"prepare_discarded","preparation_id":p.id,"queue_index":p.index,"purpose":p.purpose,"reason":reason}));
    }
}

fn parse(bytes: &[u8]) -> Result<Stream, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "invalid_json")?;
    // Unsupported multi-resource formats and live streams use mpv's normal resolver.
    if value["is_live"].as_bool() == Some(true) {
        return Err("live_stream");
    }
    let url = value["url"].as_str().ok_or("unsupported_format")?;
    let parsed = url::Url::parse(url).map_err(|_| "invalid_url")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("unsupported_protocol");
    }
    let mut headers = Vec::new();
    if let Some(fields) = value["http_headers"].as_object() {
        for (name, value) in fields {
            let value = value.as_str().ok_or("invalid_headers")?;
            if name.contains(['\r', '\n', '\0', ':']) || value.contains(['\r', '\n', '\0']) {
                return Err("invalid_headers");
            }
            headers.push(format!("{name}: {value}"));
        }
    }
    Ok(Stream {
        url: url.into(),
        replacement: None,
        headers,
        resolved: Instant::now(),
    })
}

fn resolve(track: &Track, cancel: &AtomicBool) -> Result<Stream, ResolveError> {
    let mut error = match resolve_url(&track.url, cancel) {
        Ok(stream) => return Ok(stream),
        Err(error) => error,
    };
    let reason = match error.code {
        "private" => "PRIVATE",
        "removed" => "REMOVED",
        "region_blocked" => "REGION BLOCKED",
        "unavailable" => "UNAVAILABLE",
        _ => return Err(error),
    };
    if let Some((replacement, mut stream)) = replacement(track, cancel) {
        if track.id > 0 {
            match crate::sync::replace_unavailable_entry(track.id, &track.url, &replacement) {
                Ok(()) => stream.replacement = Some(replacement),
                Err(error) => {
                    eprintln!("Could not save replacement to its playlist: {error:#}");
                    return Err("replacement_save_failed".into());
                }
            }
        }
        return Ok(stream);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    if let Ok(db) = crate::db::library() {
        let _ = db.conn.execute(
            "UPDATE entries SET unavailable=? WHERE url=?",
            rusqlite::params![reason, track.url],
        );
    }
    error.code = "unavailable";
    Err(error)
}

fn replacement(track: &Track, cancel: &AtomicBool) -> Option<(String, Stream)> {
    if track.duration <= 0. || track.title.trim().is_empty() || track.artist.trim().is_empty() {
        return None;
    }
    let artist = track
        .artist
        .split('·')
        .next()
        .unwrap_or(&track.artist)
        .trim();
    // Long classical titles often repeat the work and movement around a colon;
    // YouTube search is substantially more accurate with the movement plus one credit.
    let movement = track
        .title
        .rsplit(':')
        .next()
        .unwrap_or(&track.title)
        .trim();
    let mut attempted = std::collections::HashSet::new();
    let exact = format!("{movement} {artist}");
    let fallback = replacement_fallback_query(&track.title, artist);
    std::iter::once(exact).chain(fallback).find_map(|query| {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        replacement_candidates(&query, cancel)?
            .into_iter()
            .filter(|item| replacement_matches(track, item))
            .find_map(|item| {
                let id = item["id"].as_str()?;
                let url = format!("https://www.youtube.com/watch?v={id}");
                if url == track.url || !attempted.insert(url.clone()) {
                    return None;
                }
                resolve_url(&url, cancel).ok().map(|stream| (url, stream))
            })
    })
}

fn replacement_fallback_query(title: &str, artist: &str) -> Option<String> {
    let (prefix, movement) = title.rsplit_once(':')?;
    // Drop the movement label when the title includes a separate work segment.
    let work = prefix
        .rsplit_once(':')
        .map_or(prefix, |(work, _)| work)
        .trim();
    let movement = movement
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join(" ");
    if work.is_empty() || movement.is_empty() {
        return None;
    }
    Some(format!("{work} {movement} {artist}"))
}

fn replacement_candidates(query: &str, cancel: &AtomicBool) -> Option<Vec<Value>> {
    let _auth = crate::ytdlp_auth::prepare_or_none();
    let mut command = crate::integrations::ytdlp_command();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.args([
        "--ignore-config",
        "--flat-playlist",
        "--dump-single-json",
        "--no-warnings",
        "--socket-timeout",
        "10",
        "--retries",
        "1",
        "--playlist-end",
        "20",
    ]);
    _auth.apply(&mut command);
    command.args(["--", &format!("ytsearch20:{query}")]);
    let bytes = command_output(command, cancel, Duration::from_secs(25)).ok()?;
    #[derive(serde::Deserialize)]
    struct SearchResults {
        entries: Vec<Value>,
    }
    Some(
        serde_json::from_slice::<SearchResults>(&bytes)
            .ok()?
            .entries,
    )
}

fn replacement_matches(track: &Track, item: &Value) -> bool {
    let Some(title) = item["title"].as_str() else {
        return false;
    };
    let Some(duration) = item["duration"].as_f64() else {
        return false;
    };
    let channel = item["channel"]
        .as_str()
        .or_else(|| item["uploader"].as_str())
        .unwrap_or("")
        .trim_end_matches(" - Topic");
    item["id"].as_str().is_some()
        && replacement_title_similarity(title, &track.title) >= 0.8
        && (duration - track.duration).abs() <= 3.
        && artist_parts(channel).iter().any(|candidate| {
            artist_parts(&track.artist)
                .iter()
                .any(|saved| artist_matches(candidate, saved))
        })
}

fn replacement_title_similarity(candidate: &str, stored: &str) -> f64 {
    let movement = stored
        .rsplit(" - ")
        .next()
        .unwrap_or(stored)
        .rsplit(':')
        .next()
        .unwrap_or(stored)
        .trim();
    title_similarity(candidate, stored).max(title_similarity(candidate, movement))
}

fn title_similarity(left: &str, right: &str) -> f64 {
    let left = words(left);
    let right = words(right);
    let shorter = left.len().min(right.len());
    if shorter == 0 {
        return 0.;
    }
    left.iter().filter(|word| right.contains(*word)).count() as f64 / shorter as f64
}

fn words(value: &str) -> std::collections::HashSet<String> {
    value
        .split(|character: char| !character.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|word| !word.is_empty())
        .collect()
}

fn artist_parts(value: &str) -> Vec<String> {
    value
        .split(['·', ',', '&'])
        .map(normalize)
        .filter(|part| !part.is_empty())
        .collect()
}

fn artist_matches(candidate: &str, saved: &str) -> bool {
    if candidate == saved {
        return true;
    }
    let left: Vec<char> = candidate.chars().collect();
    let right: Vec<char> = saved.chars().collect();
    let min_len = left.len().min(right.len());
    let max_edits = if min_len >= 16 {
        2
    } else if min_len >= 6 {
        1
    } else {
        return false;
    };
    left.len().abs_diff(right.len()) <= max_edits && edit_distance(&left, &right) <= max_edits
}

fn edit_distance(left: &[char], right: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (i, &left_char) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, &right_char) in right.iter().enumerate() {
            let cost = usize::from(left_char != right_char);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn command_output(
    mut command: Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<Vec<u8>, &'static str> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "resolver_unavailable")?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .read_to_end(&mut bytes)
            .map_err(|_| "resolver_read_failed")?;
        (bytes.len() <= 8 * 1024 * 1024)
            .then_some(bytes)
            .ok_or("resolver_output_limit")
    });
    let start = Instant::now();
    let success = loop {
        if cancel.load(Ordering::Relaxed) || start.elapsed() > timeout {
            let _ = child.kill();
            break false;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break false,
        }
    };
    let _ = child.wait();
    let bytes = reader.join().map_err(|_| "resolver_read_failed")??;
    success.then_some(bytes).ok_or("resolver_failed")
}

fn resolve_url(url: &str, cancel: &AtomicBool) -> Result<Stream, ResolveError> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let _auth = crate::ytdlp_auth::prepare_or_none();
    let mut command = crate::integrations::ytdlp_command();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command.args([
        "--verbose",
        "--ignore-config",
        "--no-playlist",
        "--skip-download",
        // YouTube can advertise formats whose media URLs return HTTP 403.
        "--check-formats",
        "--dump-single-json",
        // Retry a stalled format probe promptly. mpv retains its normal
        // network timeout if preparation cannot reach the media server.
        "--socket-timeout",
        "3",
        "--retries",
        "1",
        "-f",
        "bestaudio/best",
    ]);
    _auth.apply(&mut command);
    command.args(["--", url]);
    resolve_command(command, cancel, Duration::from_secs(25))
}
fn resolve_command(
    mut command: Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<Stream, ResolveError> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "resolver_unavailable")?;
    let stderr = child.stderr.take().unwrap();
    // Inspect a bounded diagnostic in memory; never log URLs or raw errors.
    let error_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut stderr = stderr;
        let mut chunk = [0; 4096];
        while let Ok(count) = stderr.read(&mut chunk) {
            if count == 0 {
                break;
            }
            let remaining = 65536usize.saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..count.min(remaining)]);
        }
        bytes
    });
    let stdout = child.stdout.take().unwrap();
    // Drain concurrently, retain at most 8 MiB, and never persist resolver output.
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut stdout = stdout;
        let mut chunk = [0; 8192];
        let mut overflow = false;
        loop {
            let count = stdout
                .read(&mut chunk)
                .map_err(|_| "resolver_read_failed")?;
            if count == 0 {
                break;
            }
            if bytes.len() + count <= 8 * 1024 * 1024 {
                bytes.extend_from_slice(&chunk[..count]);
            } else {
                overflow = true;
            }
        }
        if overflow {
            Err("resolver_output_limit")
        } else {
            Ok(bytes)
        }
    });
    let start = Instant::now();
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("cancelled");
        }
        if start.elapsed() > timeout {
            break Err("timeout");
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err("resolver_failed")
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break Err("resolver_failed"),
        }
    };
    if status.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let bytes = reader.join().map_err(|_| "resolver_read_failed")?;
    let diagnostic = error_reader.join().unwrap_or_default();
    if status == Err("resolver_failed") {
        return Err(resolver_error(
            resolver_failure_reason(&diagnostic),
            &diagnostic,
        ));
    }
    if status == Err("timeout") {
        return Err(resolver_error(
            resolver_timeout_reason(&diagnostic),
            &diagnostic,
        ));
    }
    status?;
    Ok(parse(&bytes?)?)
}

fn unavailable_reason(diagnostic: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(diagnostic).to_ascii_lowercase();
    if text.contains("not available in your country")
        || text.contains("not made this video available in your country")
    {
        Some("region_blocked")
    } else if text.contains("private video") {
        Some("private")
    } else if text.contains("this video has been removed")
        || text.contains("video has been deleted")
    {
        Some("removed")
    } else if text.contains("video unavailable") {
        Some("unavailable")
    } else {
        None
    }
}

fn resolver_failure_reason(diagnostic: &[u8]) -> &'static str {
    if let Some(reason) = unavailable_reason(diagnostic) {
        return reason;
    }
    // Verbose output echoes --socket-timeout and authentication flags even
    // when the failure has nothing to do with the network or credentials.
    let text = String::from_utf8_lossy(diagnostic)
        .lines()
        .filter(|line| !line.trim_start().starts_with("[debug]"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if text.contains("http error 403") || text.contains("forbidden") {
        "http_forbidden"
    } else if text.contains("http error 429") || text.contains("too many requests") {
        "rate_limited"
    } else if text.contains("http error 5") {
        "remote_server_error"
    } else if text.contains("timed out") || text.contains("timeout") {
        "network_timeout"
    } else if text.contains("name or service not known")
        || text.contains("temporary failure in name resolution")
        || text.contains("getaddrinfo failed")
    {
        "dns_failed"
    } else if text.contains("unable to download")
        || text.contains("network is unreachable")
        || text.contains("connection reset")
        || text.contains("connection refused")
    {
        "network_failed"
    } else if text.contains("challenge solving failed")
        || text.contains("no supported javascript runtime")
    {
        "js_challenge_failed"
    } else if text.contains("sign in") || text.contains("login") || text.contains("cookies") {
        "authentication_required"
    } else if text.contains("unsupported url") || text.contains("no suitable extractor") {
        "extractor_unsupported"
    } else {
        "resolver_failed"
    }
}

// yt-dlp diagnostics may include URLs, headers and command-line arguments.
// Only fixed labels leave this function.
fn resolver_error(code: &'static str, diagnostic: &[u8]) -> ResolveError {
    let text = String::from_utf8_lossy(diagnostic).to_ascii_lowercase();
    let detail = text
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with("error:"))
        .unwrap_or_default();
    let specific_error = [
        ("connection timed out", "connect_timeout"),
        ("connect timeout", "connect_timeout"),
        ("connecttimeouterror", "connect_timeout"),
        ("read timed out", "read_timeout"),
        ("read timeout", "read_timeout"),
        ("readtimeouterror", "read_timeout"),
        (
            "temporary failure in name resolution",
            "temporary_dns_failure",
        ),
        ("name or service not known", "name_not_found"),
        ("getaddrinfo failed", "address_lookup_failed"),
        ("failed to resolve", "address_lookup_failed"),
        ("network is unreachable", "network_unreachable"),
        ("no route to host", "no_route_to_host"),
        ("connection refused", "connection_refused"),
        ("connection reset", "connection_reset"),
        (
            "certificate verify failed",
            "certificate_verification_failed",
        ),
        ("http error 403", "http_403"),
        ("http error 429", "http_429"),
        ("http error 500", "http_500"),
        ("http error 502", "http_502"),
        ("http error 503", "http_503"),
        ("http error 504", "http_504"),
    ]
    .into_iter()
    .find_map(|(pattern, label)| detail.contains(pattern).then_some(label));

    ResolveError {
        code,
        request_stage: request_stage(&text),
        specific_error,
    }
}

fn request_stage(text: &str) -> Option<&'static str> {
    text.lines().rev().find_map(|line| {
        if line.contains("downloading m3u8 information") {
            Some("manifest")
        } else if line.contains("solving js challenges") || line.contains("running deno:") {
            Some("js_challenge")
        } else if line.contains(" player api json") {
            Some("player_api")
        } else if line.contains("downloading player ") || line.contains("loading youtube-sigfuncs.")
        {
            Some("player_js")
        } else if line.contains("downloading webpage")
            || line.contains("unable to download webpage")
        {
            Some("webpage")
        } else {
            None
        }
    })
}

fn resolver_timeout_reason(diagnostic: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(diagnostic).to_ascii_lowercase();
    match request_stage(&text) {
        Some("manifest") => "timeout_manifest",
        Some("js_challenge") => "timeout_js_challenge",
        Some("player_js") => "timeout_player_js",
        Some("player_api") => "timeout_player_api",
        Some("webpage") => "timeout_webpage",
        _ => "timeout_unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_command(unix: &str, windows: &str) -> Command {
        if cfg!(windows) {
            let mut command = Command::new("powershell.exe");
            command.args(["-NoProfile", "-NonInteractive", "-Command", windows]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", unix]);
            command
        }
    }
    #[test]
    fn unavailable_video_is_distinguished_from_transient_failure() {
        assert_eq!(
            unavailable_reason(b"Video unavailable: not available in your country"),
            Some("region_blocked")
        );
        assert_eq!(unavailable_reason(b"Private video"), Some("private"));
        assert_eq!(
            unavailable_reason(b"This video has been removed"),
            Some("removed")
        );
        assert_eq!(
            unavailable_reason(b"Sign in to confirm you are not a bot"),
            None
        );
        let command = shell_command(
            "printf 'ERROR: Video unavailable. This video is not available' >&2; exit 1",
            "[Console]::Error.WriteLine('ERROR: Video unavailable. This video is not available'); exit 1",
        );
        // A cold PowerShell start on Windows CI can take several seconds.
        assert_eq!(
            resolve_command(command, &AtomicBool::new(false), Duration::from_secs(30))
                .err()
                .map(|error| error.code),
            Some("unavailable")
        );
        assert!(unavailable_reason(b"HTTP Error 503: Service Unavailable").is_none());
        let mut preparation = Preparation::pending(1, "original");
        preparation.outcome = Some(Outcome {
            stream: Err("unavailable".into()),
            elapsed_ms: 1,
            finished_at: Instant::now(),
        });
        assert_eq!(
            preparation.take(1, "original", &Metrics::silent()).1,
            "unavailable"
        );
    }
    #[test]
    fn startup_retries_transient_failures_with_bounded_backoff() {
        let mut preparation = Preparation::pending(0, "original");
        preparation.purpose = "startup";
        let finished_at = Instant::now();
        for reason in [
            "network_timeout",
            "dns_failed",
            "network_failed",
            "remote_server_error",
            "timeout_webpage",
            "js_challenge_failed",
        ] {
            preparation.outcome = Some(Outcome {
                stream: Err(reason.into()),
                elapsed_ms: 1,
                finished_at,
            });
            for (attempt, delay) in STARTUP_RETRY_DELAYS.into_iter().enumerate() {
                preparation.startup_retries = attempt;
                assert!(
                    !preparation.startup_retry_due(finished_at + delay - Duration::from_millis(1))
                );
                assert!(preparation.startup_retry_due(finished_at + delay));
            }
            preparation.startup_retries = STARTUP_RETRY_DELAYS.len();
            assert!(!preparation.startup_retry_due(finished_at + Duration::from_secs(60)));
        }
        preparation.startup_retries = 0;
        preparation.outcome.as_mut().unwrap().stream = Err("unavailable".into());
        assert!(!preparation.startup_retry_due(finished_at + Duration::from_secs(60)));
        preparation.outcome.as_mut().unwrap().stream = Err("network_timeout".into());
        preparation.purpose = "next";
        assert!(!preparation.startup_retry_due(finished_at + Duration::from_secs(60)));
    }

    #[test]
    fn resolver_errors_are_classified_without_retaining_raw_diagnostics() {
        assert_eq!(
            resolver_failure_reason(b"[debug] Command-line config: ['--socket-timeout', '10', '--cookies-from-browser', 'firefox']\nWARNING: n challenge solving failed\nERROR: Requested format is not available"),
            "js_challenge_failed"
        );
        assert_eq!(
            resolver_failure_reason(
                b"[debug] Command-line config: ['--socket-timeout']\nERROR: getaddrinfo failed"
            ),
            "dns_failed"
        );
        assert_eq!(
            resolver_failure_reason(
                b"ERROR: HTTP Error 403: Forbidden https://signed.example/?token=secret"
            ),
            "http_forbidden"
        );
        assert_eq!(
            resolver_failure_reason(b"ERROR: HTTP Error 429: Too Many Requests"),
            "rate_limited"
        );
        assert_eq!(
            resolver_failure_reason(b"getaddrinfo failed for youtube.example"),
            "dns_failed"
        );
        assert_eq!(
            resolver_failure_reason(b"Sign in to confirm you are not a bot"),
            "authentication_required"
        );
        assert_eq!(
            resolver_failure_reason(b"unexpected raw output with /private/local/path"),
            "resolver_failed"
        );
    }
    #[test]
    fn failed_resolver_reports_last_stage_and_known_error_only() {
        let command = shell_command(
            "printf '[youtube] Downloading m3u8 information\n[youtube] Downloading webpage\nERROR: Read timed out https://example.invalid/?signature=private-token\n' >&2; exit 1",
            "[Console]::Error.WriteLine('[youtube] Downloading m3u8 information'); [Console]::Error.WriteLine('[youtube] Downloading webpage'); [Console]::Error.WriteLine('ERROR: Read timed out https://example.invalid/?signature=private-token'); exit 1",
        );
        let error = resolve_command(command, &AtomicBool::new(false), Duration::from_secs(30))
            .err()
            .unwrap();
        assert_eq!(error.code, "network_timeout");
        assert_eq!(error.request_stage, Some("webpage"));
        assert_eq!(error.specific_error, Some("read_timeout"));
        assert!(!format!("{error:?}").contains("private-token"));

        let unknown = resolver_error("resolver_failed", b"ERROR: arbitrary private data");
        assert_eq!(unknown.request_stage, None);
        assert_eq!(unknown.specific_error, None);
    }

    #[test]
    fn resolver_timeouts_only_return_fixed_stage_labels() {
        let private = "https://example.invalid/private?token=secret Artist - Track";
        let cases = [
            (String::new(), "timeout_unknown"),
            (
                format!("[debug] command {private}\nDownloading webpage"),
                "timeout_webpage",
            ),
            (
                format!("Downloading webpage\nDownloading tv samsung player API JSON {private}"),
                "timeout_player_api",
            ),
            (
                format!("Downloading player abc-main {private}"),
                "timeout_player_js",
            ),
            (
                format!("Solving JS challenges using deno {private}"),
                "timeout_js_challenge",
            ),
            (
                format!("Downloading m3u8 information {private}"),
                "timeout_manifest",
            ),
        ];

        for (diagnostic, expected) in cases {
            let reason = resolver_timeout_reason(diagnostic.as_bytes());
            assert_eq!(reason, expected);
            assert!(!reason.contains("example"));
            assert!(!reason.contains("secret"));
            assert!(!reason.contains("artist"));
        }
    }
    #[test]
    fn replacements_require_matching_title_artist_and_duration() {
        let track = Track {
            id: 1,
            playlist_index: 1,
            url: "https://www.youtube.com/watch?v=old".into(),
            title: "Liebster Immanuel (Chorus)".into(),
            artist: "Montréal Baroque · Matthew White".into(),
            duration: 283.,
            thumbnail: None,
            unavailable: Some("UNAVAILABLE".into()),
        };
        let candidate = json!({
            "id": "replacement",
            "title": "Liebster Immanuel - Chorus",
            "channel": "Matthew White - Topic",
            "duration": 284.
        });
        assert!(replacement_matches(&track, &candidate));
        assert!(!replacement_matches(
            &track,
            &json!({"id":"replacement","title":"Liebster Immanuel - Chorus","channel":"Matthew White - Topic","duration":300.})
        ));
        assert!(!replacement_matches(
            &track,
            &json!({"id":"replacement","title":"Liebster Immanuel - Chorus","channel":"Different orchestra","duration":284.})
        ));
    }
    #[test]
    fn fallback_search_uses_work_and_opening_words_of_the_aria() {
        let title = r#"J.S. Bach: Jauchzet Gott in allen Landen Cantata, BWV 51: 3. Aria: "Höchster, mache deine Güte ferner alle Morgen neu""#;
        assert_eq!(
            replacement_fallback_query(title, "Edith Mathis").as_deref(),
            Some(
                "J.S. Bach: Jauchzet Gott in allen Landen Cantata, BWV 51 Höchster mache deine Güte Edith Mathis"
            )
        );
    }
    #[test]
    fn known_bwv_157_replacement_matches_saved_metadata() {
        let track = Track {
            id: 1,
            playlist_index: 1,
            url: "https://www.youtube.com/watch?v=7v49Kaz31Cs".into(),
            title: "BWV 157 - Ich lasse dich nicht, du segnest mich denn: 1. Duett (Tenor, Bass) - Ich lasse dich nicht, du segnest mich denn".into(),
            artist: "Orchester der J.S. Bach-Stiftung · Rudolf Lutz · Georg Poplutz · Stephan MacLeod".into(),
            duration: 278.,
            thumbnail: None,
            unavailable: Some("UNAVAILABLE".into()),
        };
        let candidate = json!({
            "id": "yWiJEH8qqDk",
            "title": "Ich lasse dich nicht, du segnest mich denn!, BWV 157: No. 1, Duet, Aria. Ich lasse dich nicht,...",
            "channel": "Georg Poplutz - Topic",
            "duration": 278.
        });

        assert!(replacement_matches(&track, &candidate));
    }
    #[test]
    fn known_bwv_83_replacement_tolerates_topic_channel_typo() {
        let track = Track {
            id: 1,
            playlist_index: 1,
            url: "https://www.youtube.com/watch?v=__nvAXfS0oI".into(),
            title:
                "Erfreute Zeit im neuen Bunde, BWV 83: 1. Arie (Alt) - Erfreute Zeit im neuen Bunde"
                    .into(),
            artist: "Rudolf Lutz · Orchester der J.S. Bach-Stiftung · Alex Potter".into(),
            duration: 402.,
            thumbnail: None,
            unavailable: Some("UNAVAILABLE".into()),
        };
        let candidate = json!({
            "id": "9Nb9EuHfyC0",
            "title": "Erfreute Zeit im neuen Bunde, BWV 83: I. Arie (Alt) - Erfreute Zeit im neuen Bunde (live)",
            "channel": "Orchester der J. S. Bach-Siftung - Topic",
            "duration": 402.
        });

        assert!(replacement_matches(&track, &candidate));
    }
    #[test]
    fn artist_matching_rejects_short_name_typos_and_unrelated_artists() {
        assert!(artist_matches(
            "orchesterderjsbachsiftung",
            "orchesterderjsbachstiftung"
        ));
        assert!(artist_matches("mathewwhite", "matthewwhite"));
        assert!(!artist_matches("back", "bach"));
        assert!(!artist_matches("janebach", "johnbach"));
        assert!(!artist_matches(
            "differentorchestra",
            "orchesterderjsbachstiftung"
        ));
    }
    #[test]
    #[ignore = "read-only live YouTube replacement compatibility probe"]
    fn live_unavailable_track_finds_a_playable_replacement() {
        let track = Track {
            id: 0,
            playlist_index: 1,
            url: "https://www.youtube.com/watch?v=QgXAFUtasVE".into(),
            title: "J.S. Bach: Cantata Liebster Immanuel, herzog der frommen, BWV 123: Liebster Immanuel, Herzog der Frommen (Chorus)".into(),
            artist: "Montréal Baroque · Matthew White · Monika Mauch · Charles Daniels · Eric Milnes · Harry van der Kamp".into(),
            duration: 283.,
            thumbnail: None,
            unavailable: Some("UNAVAILABLE".into()),
        };
        let (url, _) = replacement(&track, &AtomicBool::new(false)).unwrap();
        assert_eq!(url, "https://www.youtube.com/watch?v=5FPa8stLD8k");
    }
    #[test]
    fn selection_and_trigger_respect_playback_modes() {
        assert_eq!(next_index(0, 0, false, true), None);
        assert_eq!(next_index(1, 3, false, false), Some(2));
        assert_eq!(next_index(2, 3, false, false), None);
        assert_eq!(next_index(2, 3, false, true), Some(0));
        assert_eq!(next_index(0, 1, true, false), Some(0));
        for _ in 0..100 {
            assert_ne!(next_index(1, 3, true, false), Some(1));
        }
        assert!(!due(39.9, 100., false));
        assert!(due(40., 100., false));
        assert!(due(0., 15., false));
        assert!(!due(90., 100., true));
        assert!(!due(0., 0., false));
        assert!(!due(f64::NAN, 100., false));
    }
    #[test]
    fn parses_headers_without_trusting_wall_clock_expiration() {
        let s = parse(br#"{"url":"https://example.org/audio?expire=1","http_headers":{"User-Agent":"a,b","Referer":"https://example.org"}}"#).unwrap();
        assert!(s.fresh());
        assert!(s.options().contains("User-Agent: a\\,b"));
        assert!(parse(br#"{"url":"file:///tmp/file"}"#).is_err());
        assert!(
            parse(br#"{"url":"https://example.org","http_headers":{"X":"bad\r\nheader"}}"#)
                .is_err()
        );
        assert!(parse(br#"{"requested_formats":[]}"#).is_err());
        assert!(parse(br#"{"url":"https://example.org","is_live":true}"#).is_err());
    }
    #[test]
    fn consuming_pending_mismatched_and_monotonically_stale_results_never_uses_the_url() {
        let m = Metrics::silent();
        let pending = Preparation::pending(1, "original");
        let cancel = pending.cancel.clone();
        assert_eq!(pending.take(1, "original", &m).1, "pending");
        assert!(cancel.load(Ordering::Relaxed));
        let mut ready = Preparation::pending(1, "original");
        ready.outcome = Some(Outcome {
            stream: parse(br#"{"url":"https://example.org/audio"}"#).map_err(Into::into),
            elapsed_ms: 1,
            finished_at: Instant::now(),
        });
        assert_eq!(ready.take(2, "different", &m).1, "mismatch");
        let mut stale = Preparation::pending(1, "original");
        let mut stream = parse(br#"{"url":"https://example.org/audio?expire=1"}"#).unwrap();
        stream.resolved = Instant::now() - MAX_AGE;
        stale.outcome = Some(Outcome {
            stream: Ok(stream),
            elapsed_ms: 1,
            finished_at: Instant::now(),
        });
        assert!(stale.needs_refresh());
        assert_eq!(stale.take(1, "original", &m).1, "expired");
        let mut ready = Preparation::pending(1, "original");
        ready.outcome = Some(Outcome {
            stream: parse(br#"{"url":"https://example.org/audio"}"#).map_err(Into::into),
            elapsed_ms: 1,
            finished_at: Instant::now(),
        });
        assert!(ready.take(1, "original", &m).0.is_some());
    }
    #[test]
    fn cancelled_late_result_cannot_replace_a_new_plan() {
        let m = Metrics::silent();
        let mut old = Preparation::pending(1, "old");
        let (tx, rx) = mpsc::channel();
        old.result = rx;
        let cancel = old.cancel.clone();
        let mut plan = Some(old);
        invalidate(&mut plan, &m, "queue_changed");
        plan = Some(Preparation::pending(2, "new"));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(
            tx.send(Outcome {
                stream: Err("cancelled".into()),
                elapsed_ms: 1,
                finished_at: Instant::now(),
            })
            .is_err()
        );
        assert_eq!(plan.unwrap().index, 2);
    }
    #[test]
    fn direct_stream_headers_survive_mpv_option_parsing_and_are_file_local() {
        use libmpv2::{Mpv, events::Event};
        use std::{io::Write, net::TcpListener};
        const TRANSITIONS: usize = 13;
        const TRANSITION_TIMEOUT: Duration = Duration::from_secs(15);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/audio.wav", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let start = Instant::now();
            let mut served = 0;
            while served < TRANSITIONS && start.elapsed() < TRANSITION_TIMEOUT * TRANSITIONS as u32
            {
                let Ok((mut socket, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while socket.read_exact(&mut byte).is_ok() {
                    request.push(byte[0]);
                    if request.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
                // One second of PCM silence. No device or remote network involved.
                let mut wav = Vec::new();
                wav.extend_from_slice(b"RIFF");
                wav.extend_from_slice(&16036u32.to_le_bytes());
                wav.extend_from_slice(b"WAVEfmt ");
                wav.extend_from_slice(&16u32.to_le_bytes());
                wav.extend_from_slice(&1u16.to_le_bytes());
                wav.extend_from_slice(&1u16.to_le_bytes());
                wav.extend_from_slice(&8000u32.to_le_bytes());
                wav.extend_from_slice(&16000u32.to_le_bytes());
                wav.extend_from_slice(&2u16.to_le_bytes());
                wav.extend_from_slice(&16u16.to_le_bytes());
                wav.extend_from_slice(b"data");
                wav.extend_from_slice(&16000u32.to_le_bytes());
                wav.resize(16044, 0);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(&wav);
                served += 1;
            }
        });
        let mpv = Mpv::with_initializer(|m| {
            m.set_property("ao", "null")?;
            m.set_property("vo", "null")?;
            m.set_property("speed", 20.)?;
            Ok(())
        })
        .unwrap();
        let events = mpv.create_client(None).unwrap();
        let stream = parse(
            &serde_json::to_vec(
                &json!({"url":url,"http_headers":{"X-Mousa-Test":"a,b=quoted%value"}}),
            )
            .unwrap(),
        )
        .unwrap();
        // Exercise repeated prepared-to-prepared transitions, then ordinary loading.
        for attempt in 0..TRANSITIONS {
            let prepared = attempt < 12;
            if prepared {
                mpv.command("loadfile", &[&url, "replace", "-1", &stream.options()])
                    .unwrap();
            } else {
                mpv.command("loadfile", &[&url, "replace"]).unwrap();
            }
            let start = Instant::now();
            loop {
                assert!(
                    start.elapsed() < TRANSITION_TIMEOUT,
                    "transition {attempt} hung"
                );
                if matches!(events.wait_event(0.1), Some(Ok(Event::FileLoaded))) {
                    assert!(
                        mpv.get_property::<bool>("ytdl").unwrap(),
                        "resolver must stay enabled across transitions"
                    );
                    break;
                }
            }
            let request = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(request.contains("X-Mousa-Test: a,b=quoted%value"), prepared);
        }
        mpv.command("stop", &[]).unwrap();
        server.join().unwrap();
    }
    #[test]
    fn resolver_process_failure_timeout_and_cancellation_are_bounded() {
        let cancel = AtomicBool::new(false);
        let fail = shell_command("exit 1", "exit 1");
        assert_eq!(
            resolve_command(fail, &cancel, Duration::from_secs(30))
                .err()
                .map(|error| error.code),
            Some("resolver_failed")
        );
        let sleep = shell_command(
            "printf 'Downloading webpage with private URL' >&2; exec sleep 10",
            "[Console]::Error.WriteLine('Downloading webpage with private URL'); [Console]::Error.Flush(); Start-Sleep -Seconds 20",
        );
        // PowerShell startup on a cold Windows runner can take several seconds.
        let timeout = if cfg!(windows) {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(100)
        };
        assert_eq!(
            resolve_command(sleep, &cancel, timeout)
                .err()
                .map(|error| error.code),
            Some("timeout_webpage")
        );
        let sleep = shell_command("exec sleep 10", "Start-Sleep -Seconds 10");
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            resolve_command(sleep, &cancel, Duration::from_secs(10)),
            Err(ResolveError {
                code: "cancelled",
                ..
            })
        ));
    }
    #[test]
    #[ignore = "live YouTube URL preparation and muted playback; requires network and yt-dlp"]
    fn youtube_prepared_stream_plays() {
        use libmpv2::Mpv;
        #[cfg(bundled_playback)]
        {
            crate::integrations::register_playback_bundle(include_bytes!(env!(
                "MOUSA_PLAYBACK_BUNDLE"
            )));
            assert!(crate::playback_tools::runtime().starts_with("deno:"));
        }
        let resolving = Instant::now();
        let stream = resolve_url(
            &std::env::var("MOUSA_TEST_YOUTUBE_URL")
                .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".into()),
            &AtomicBool::new(false),
        )
        .expect("URL preparation");
        eprintln!("Stream resolved in {:?}", resolving.elapsed());
        assert!(stream.fresh());
        let mpv = Mpv::with_initializer(|m| {
            m.set_property("ao", "null")?;
            m.set_property("vo", "null")?;
            m.set_property("vid", "no")?;
            Ok(())
        })
        .unwrap();
        mpv.command(
            "loadfile",
            &[&stream.url, "replace", "-1", &stream.options()],
        )
        .unwrap();
        let start = Instant::now();
        loop {
            if mpv.get_property::<f64>("time-pos").unwrap_or(0.) > 0.1 {
                eprintln!("Prepared playback advanced in {:?}", start.elapsed());
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "Prepared stream did not advance"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
