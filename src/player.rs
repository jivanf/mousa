use crate::{
    db::{self, Track},
    integrations,
    playback_diagnostics::EngineDiagnostics,
    playback_metrics::{Metrics, Playback},
    playback_start::StartupDeadline,
    stream_prepare::{self, Preparation},
};
use libmpv2::{Mpv, events::Event};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub queue: Arc<Vec<Track>>,
    pub index: usize,
    pub paused: bool,
    #[serde(default)]
    pub stopped: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat: bool,
    pub error: String,
    pub revision: u64,
    #[serde(skip)]
    pub seek_serial: u64,
}
impl Snapshot {
    pub fn current(&self) -> Option<&Track> {
        self.queue.get(self.index)
    }
}
// Keep seeks made before FileLoaded out of mpv: it rejects them while idle/loading.
fn seek_to(
    s: &mut Snapshot,
    ready: bool,
    pending: &mut Option<f64>,
    position: f64,
    seek: impl FnOnce(f64) -> Result<(), String>,
) {
    if !position.is_finite() || s.current().is_none() {
        return;
    }
    let position = if s.duration > 0. {
        position.clamp(0., s.duration)
    } else {
        position.max(0.)
    };
    if ready {
        if let Err(error) = seek(position) {
            s.error = format!("Seek failed: {error}");
            return;
        }
    } else {
        *pending = Some(position);
    }
    s.position = position;
    s.seek_serial += 1;
}

pub enum Command {
    Queue(Vec<Track>, usize),
    Toggle,
    Pause(bool),
    Next,
    Previous,
    Seek(f64),
    SeekAcknowledged(f64, Sender<()>),
    Volume(f64),
    VolumeAcknowledged(f64, Sender<()>),
    Shuffle,
    SetShuffle(bool),
    SetRepeat(bool),
    Repeat,
    Append(Track),
    Remove(usize),
    Jump(usize),
    Stop,
    Metadata(Vec<(Track, Track)>),
}
/// The transport operation for an individual track row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowPlaybackAction {
    Start,
    Toggle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowPlayback {
    Inactive,
    Paused,
    Playing,
}

impl RowPlayback {
    pub fn new(active: bool, paused: bool) -> Self {
        match (active, paused) {
            (false, _) => Self::Inactive,
            (true, true) => Self::Paused,
            (true, false) => Self::Playing,
        }
    }

    pub fn action(self) -> RowPlaybackAction {
        match self {
            Self::Inactive => RowPlaybackAction::Start,
            Self::Paused | Self::Playing => RowPlaybackAction::Toggle,
        }
    }
}

/// Holds the requested position until the playback thread has handled that seek.
pub struct PendingSeek {
    position: f64,
    completed: Receiver<()>,
}
impl PendingSeek {
    pub fn position(&self) -> Option<f64> {
        match self.completed.try_recv() {
            Err(mpsc::TryRecvError::Empty) => Some(self.position),
            _ => None,
        }
    }
}

/// Holds the requested volume until the playback thread has applied it.
pub struct PendingVolume {
    volume: f64,
    completed: Receiver<()>,
}
impl PendingVolume {
    pub fn volume(&self) -> Option<f64> {
        match self.completed.try_recv() {
            Err(mpsc::TryRecvError::Empty) => Some(self.volume),
            _ => None,
        }
    }
}

// A seek command returns before mpv has necessarily updated time-pos.
fn can_sample_position(previous_seek: u64, current_seek: u64, seeking: bool) -> bool {
    previous_seek == current_seek && !seeking
}

// Retain the random choice until it is consumed or a relevant command invalidates it.
fn planned_next(s: &Snapshot, preparation: Option<&Preparation>) -> Option<usize> {
    preparation
        .map(|p| p.index)
        .or_else(|| stream_prepare::next_index(s.index, s.queue.len(), s.shuffle, s.repeat))
}
fn invalidates_preparation(cmd: &Command, s: &Snapshot) -> bool {
    match cmd {
        Command::Queue(..)
        | Command::Jump(_)
        | Command::Previous
        | Command::Append(_)
        | Command::Remove(_)
        | Command::Stop
        | Command::Shuffle
        | Command::Repeat => true,
        Command::SetShuffle(v) => *v != s.shuffle,
        Command::SetRepeat(v) => *v != s.repeat,
        _ => false,
    }
}
// Startup preparation belongs to the saved current entry, never to the next-track plan.
fn startup_track(s: &Snapshot, signed_in: bool) -> Option<(usize, Track)> {
    if !signed_in || s.stopped {
        return None;
    }
    s.current().cloned().map(|track| (s.index, track))
}
fn invalidates_startup_preparation(cmd: &Command, s: &Snapshot) -> bool {
    matches!(
        cmd,
        Command::Queue(..) | Command::Jump(_) | Command::Next | Command::Remove(_) | Command::Stop
    ) || matches!(cmd, Command::Previous) && s.position <= 3.
}
fn preparation_for_load(
    resuming: bool,
    startup: &mut Option<Preparation>,
    next: &mut Option<Preparation>,
) -> Option<Preparation> {
    if resuming {
        startup.take()
    } else {
        next.take()
    }
}
fn is_youtube_track(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| {
            host == "youtu.be" || host == "youtube.com" || host.ends_with(".youtube.com")
        })
}

fn mpv_error_category(code: libmpv2::MpvError) -> &'static str {
    use libmpv2::mpv_error;
    match code {
        mpv_error::LoadingFailed => "loading_failed",
        mpv_error::NothingToPlay => "nothing_to_play",
        mpv_error::UnknownFormat => "unknown_format",
        mpv_error::Unsupported => "unsupported",
        mpv_error::AoInitFailed => "audio_output_failed",
        mpv_error::VoInitFailed => "video_output_failed",
        mpv_error::EventQueueFull => "event_queue_full",
        mpv_error::NoMem => "out_of_memory",
        mpv_error::Uninitialized => "uninitialized",
        mpv_error::InvalidParameter => "invalid_parameter",
        mpv_error::OptionNotFound | mpv_error::OptionFormat | mpv_error::OptionError => {
            "option_error"
        }
        mpv_error::PropertyNotFound
        | mpv_error::PropertyFormat
        | mpv_error::PropertyUnavailable
        | mpv_error::PropertyError => "property_error",
        mpv_error::Command => "command_failed",
        mpv_error::NotImplemented => "not_implemented",
        mpv_error::Generic => "generic",
        _ => "unknown",
    }
}

fn engine_failure(
    event: &Result<Event<'_>, libmpv2::Error>,
) -> (&'static str, &'static str, Option<i64>) {
    match event {
        Ok(Event::EndFile(reason)) => ("end_file", "end_file_error", Some(*reason as i64)),
        Err(libmpv2::Error::Raw(code)) => (
            "mpv_event",
            mpv_error_category(*code),
            Some(i64::from(*code)),
        ),
        Err(libmpv2::Error::VersionMismatch { .. }) => ("mpv_event", "version_mismatch", None),
        Err(libmpv2::Error::InvalidUtf8) => ("mpv_event", "invalid_utf8", None),
        Err(libmpv2::Error::Null) => ("mpv_event", "null_value", None),
        _ => ("mpv_event", "unknown", None),
    }
}

// Only one successor is staged; Mousa remains responsible for shuffle/repeat order.
struct QueuedTrack {
    preparation_id: Option<u64>,
    index: usize,
    prepared: bool,
    status: &'static str,
    replacement: Option<String>,
}

fn apply_replacement(s: &mut Snapshot, index: usize, replacement: Option<String>) {
    let Some(replacement) = replacement else {
        return;
    };
    if let Some(track) = Arc::make_mut(&mut s.queue).get_mut(index) {
        track.url = replacement;
        track.unavailable = None;
    }
}

fn clear_successor(mpv: &Mpv, queued: &mut Option<QueuedTrack>) {
    queued.take();
    // Keeps the currently playing entry, including after an automatic transition.
    let _ = mpv.command("playlist-clear", &[]);
}

fn unavailable_error(track: &Track, status: &'static str, prepared: bool) -> Option<String> {
    if prepared {
        None
    } else if let Some(reason) = &track.unavailable {
        Some(format!("Track unavailable: {reason}"))
    } else if status == "unavailable" {
        Some("This track is unavailable on YouTube. Choose another track.".into())
    } else {
        None
    }
}

fn mpv_ytdlp_options(runtime: &str) -> String {
    // mpv length quoting keeps spaces and commas in the runtime path intact.
    format!("check-formats=,js-runtimes=%{}%{runtime}", runtime.len())
}

fn refresh_mpv_ytdlp_auth(mpv: &Mpv, slot: &mut Option<crate::ytdlp_auth::YtdlpAuthGuard>) {
    let guard = crate::ytdlp_auth::prepare_or_none();
    let options = guard.mpv_ytdl_raw_options(&mpv_ytdlp_options(&crate::playback_tools::runtime()));
    let _ = mpv.set_property("ytdl-raw-options", options.as_str());
    *slot = Some(guard);
}

fn stage_successor(
    mpv: &Mpv,
    track: &Track,
    index: usize,
    preparation: Option<Preparation>,
    metrics: &Metrics,
    ytdlp_auth: &mut Option<crate::ytdlp_auth::YtdlpAuthGuard>,
) -> Option<QueuedTrack> {
    let preparation_id = preparation.as_ref().map(|p| p.id);
    let (stream, status) = preparation
        .map(|p| p.take(index, &track.url, metrics))
        .unwrap_or((None, "not_requested"));
    let prepared = stream.is_some();
    if unavailable_error(track, status, prepared).is_some() {
        return None;
    }
    let (result, replacement) = if let Some(stream) = stream {
        let replacement = stream.replacement.clone();
        (
            mpv.command(
                "loadfile",
                &[&stream.url, "append", "-1", &stream.options()],
            ),
            replacement,
        )
    } else {
        refresh_mpv_ytdlp_auth(mpv, ytdlp_auth);
        (mpv.command("loadfile", &[&track.url, "append"]), None)
    };
    result.ok().map(|_| QueuedTrack {
        preparation_id,
        index,
        prepared,
        status,
        replacement,
    })
}

fn load_track(
    mpv: &Mpv,
    track: &Track,
    index: usize,
    preparation: Option<Preparation>,
    metrics: &Metrics,
    playback_id: u64,
    ytdlp_auth: &mut Option<crate::ytdlp_auth::YtdlpAuthGuard>,
) -> (Result<(), String>, bool, &'static str, Option<String>) {
    let preparation_id = preparation.as_ref().map(|p| p.id);
    let (stream, status) = preparation
        .map(|p| p.take(index, &track.url, metrics))
        .unwrap_or((None, "not_requested"));
    metrics.emit(serde_json::json!({
        "event":"prepare_consumed","playback_id":playback_id,"preparation_id":preparation_id,
        "queue_index":index,"track_id":track.id,"outcome":status
    }));
    let prepared = stream.is_some();
    if let Some(error) = unavailable_error(track, status, prepared) {
        let _ = mpv.command("stop", &[]);
        return (Err(error), false, status, None);
    }
    let status = if let Some(stream) = stream {
        let replacement = stream.replacement.clone();
        let options = stream.options();
        match mpv.command("loadfile", &[&stream.url, "replace", "-1", &options]) {
            Ok(()) => return (Ok(()), true, status, replacement),
            Err(error) => emit_load_rejection(metrics, playback_id, "prepared_stream", &error),
        }
        "fallback"
    } else {
        status
    };
    refresh_mpv_ytdlp_auth(mpv, ytdlp_auth);
    (
        mpv.command("loadfile", &[&track.url, "replace"])
            .map_err(|error| {
                emit_load_rejection(metrics, playback_id, "original_source", &error);
                error.to_string()
            }),
        false,
        status,
        None,
    )
}

fn emit_load_rejection(metrics: &Metrics, playback_id: u64, input: &str, error: &libmpv2::Error) {
    let (category, code) = match error {
        libmpv2::Error::Raw(code) => (mpv_error_category(*code), Some(i64::from(*code))),
        _ => ("unknown", None),
    };
    metrics.emit(serde_json::json!({
        "event":"playback_load_rejected","playback_id":playback_id,
        "input":input,"category":category,"code":code
    }));
}

#[derive(Clone)]
pub struct Player {
    pub tx: Sender<Command>,
    pub state: Arc<Mutex<Snapshot>>,
}
impl Player {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut initial = Snapshot {
            volume: 70.,
            paused: true,
            ..Default::default()
        };
        if let Ok(db) = db::library()
            && let Some(s) = db.load("session")
            && let Ok(saved) = serde_json::from_str::<Snapshot>(&s)
        {
            initial = saved;
            initial.paused = true;
            initial.error.clear();
        }
        std::thread::spawn(|| {
            loop {
                let _ = integrations::flush_scrobbles();
                std::thread::sleep(Duration::from_secs(60));
            }
        });
        let state = Arc::new(Mutex::new(initial));
        let output = state.clone();
        std::thread::spawn(move || {
            let mpv = match Mpv::with_initializer(|m| {
                m.set_property("vo", "null")?;
                m.set_property("vid", "no")?;
                m.set_property("ytdl-format", "bestaudio/best")?;
                // Metadata can advertise streams that the CDN rejects. The fallback
                // must test the selected format and try another before handing it to mpv.
                m.set_property(
                    "ytdl-raw-options",
                    mpv_ytdlp_options(&crate::playback_tools::runtime()).as_str(),
                )?;
                m.set_property("idle", "yes")?;
                m.set_property("gapless-audio", "yes")?;
                m.set_property("audio-samplerate", 48000i64)?;
                m.set_property("prefetch-playlist", "yes")?;
                m.set_property(
                    "script-opts",
                    format!(
                        "ytdl_hook-ytdl_path={}",
                        integrations::ytdlp_path().display()
                    )
                    .as_str(),
                )?;
                Ok(())
            }) {
                Ok(m) => m,
                Err(e) => {
                    output.lock().unwrap().error = format!("Playback initialization failed: {e}");
                    return;
                }
            };
            let events = mpv.create_client(None).expect("mpv event client");
            let _ = mpv.set_property("volume", output.lock().unwrap().volume);
            let metrics = Metrics::start();
            let mut diagnostics = EngineDiagnostics::new(&mpv);
            if !diagnostics.available() {
                metrics.emit(serde_json::json!({"event":"mpv_diagnostics_unavailable"}));
            }
            let mut preparation: Option<Preparation> = None;
            let mut queued: Option<QueuedTrack> = None;
            let mut ytdlp_auth: Option<crate::ytdlp_auth::YtdlpAuthGuard> = None;
            let saved = output.lock().unwrap().clone();
            // Credential checks and resolution happen on the worker, without holding UI state.
            let signed_in = !saved.stopped
                && saved.current().is_some()
                && integrations::get_secret("google-refresh").is_ok()
                && integrations::get_secret("google-name").is_ok();
            let mut startup_preparation = startup_track(&saved, signed_in)
                .map(|(index, track)| Preparation::start(index, &track, "startup", &metrics));
            let mut active_preparation: Option<Preparation> = None;
            let mut measurement: Option<Playback> = None;
            let mut startup_deadline = StartupDeadline::default();
            let mut playback_id = 0;
            let mut using_prepared = false;
            let mut now_playing_sent = false;
            let mut loaded = false;
            let mut ready = false;
            let mut resume_at = None;
            let mut started = 0;
            let mut listened = 0.;
            let mut scrobbled = false;
            let mut last = Instant::now();
            let mut persisted = Instant::now();
            let mut history = Vec::new();
            let mut saved_revision = u64::MAX;
            loop {
                let cmd = rx.recv_timeout(Duration::from_millis(50));
                if matches!(cmd, Err(mpsc::RecvTimeoutError::Disconnected)) {
                    stream_prepare::invalidate(&mut preparation, &metrics, "shutdown");
                    stream_prepare::invalidate(&mut startup_preparation, &metrics, "shutdown");
                    if let Some(m) = measurement.take() {
                        m.finish("shutdown", &metrics);
                    }
                    break;
                }
                if let Some(p) = active_preparation.as_mut() {
                    p.poll(&metrics);
                }
                if let Some(p) = preparation.as_mut() {
                    p.poll(&metrics);
                }
                if let Some(p) = startup_preparation.as_mut() {
                    p.poll(&metrics);
                }
                let mut s = output.lock().unwrap();
                let previous_seek = s.seek_serial;
                let mut load_origin = "manual";
                let mut load = false;
                let mut resuming = false;
                let mut recovery_from = None;
                while let Some(event) = events.wait_event(0.) {
                    match event {
                        Ok(Event::EndFile(0)) if loaded => {
                            diagnostics.clear();
                            resume_at = None;
                            loaded = false;
                            ready = false;
                            startup_deadline.cancel();
                            if let Some(m) = measurement.take() {
                                m.finish("end", &metrics);
                            }
                            if let Some(next) = queued.take() {
                                history.push(s.index);
                                s.index = next.index;
                                apply_replacement(&mut s, next.index, next.replacement);
                                s.position = 0.;
                                s.duration = s.current().map_or(0., |t| t.duration);
                                s.revision += 1;
                                using_prepared = next.prepared;
                                now_playing_sent = false;
                                loaded = true;
                                started = integrations::now();
                                listened = 0.;
                                scrobbled = false;
                                playback_id += 1;
                                measurement = Some(Playback::new(
                                    playback_id,
                                    "automatic",
                                    next.status,
                                    &metrics,
                                ));
                                metrics.emit(serde_json::json!({
                                    "event":"prepare_consumed","playback_id":playback_id,
                                    "preparation_id":next.preparation_id,"queue_index":next.index,
                                    "track_id":s.current().map(|track| track.id),"outcome":next.status
                                }));
                                startup_deadline.arm(Instant::now(), next.prepared);
                                // mpv advances itself without stop/loadfile or a device drain.
                            } else if let Some(index) = planned_next(&s, preparation.as_ref()) {
                                history.push(s.index);
                                s.index = index;
                                load = true;
                                load_origin = "automatic";
                            } else {
                                stream_prepare::invalidate(
                                    &mut preparation,
                                    &metrics,
                                    "queue_ended",
                                );
                                s.paused = true;
                            }
                        }
                        // libmpv2 returns failed EndFile events as Err, not EndFile(4).
                        // Handle both so a rejected stream retries promptly instead of
                        // leaving the UI playing until the startup watchdog expires.
                        failure @ (Ok(Event::EndFile(4)) | Err(_)) if loaded => {
                            let (source, category, code) = engine_failure(&failure);
                            metrics.emit(serde_json::json!({
                                "event":"playback_engine_error",
                                "playback_id":playback_id,
                                "source":source,
                                "category":category,
                                "code":code,
                                "mpv_causes":diagnostics.take(),
                                "phase":if ready { "playback" } else { "startup" },
                                "prepared_stream":using_prepared,
                                "queue_index":s.index,
                                "position_seconds":s.position.floor() as u64
                            }));
                            clear_successor(&mpv, &mut queued);
                            if using_prepared {
                                // A prepared stream URL can expire or fail after playback has
                                // already started. Re-resolve it through the normal preparation
                                // worker, just as selecting the track again would, and retain the
                                // current position for the replacement load.
                                using_prepared = false;
                                loaded = false;
                                ready = false;
                                resume_at = Some(s.position);
                                resuming = true;
                                load = true;
                                startup_deadline.cancel();
                                recovery_from = s.current().map(|track| (playback_id, track.id));
                                continue;
                            }
                            s.error =
                                "This track could not be played from YouTube. It may be unavailable; try another track."
                                    .into();
                            s.paused = true;
                            loaded = false;
                            ready = false;
                            startup_deadline.cancel();
                            if let Some(m) = measurement.take() {
                                m.finish("playback_error", &metrics);
                            }
                        }
                        Ok(Event::PlaybackRestart) if loaded => {
                            if let Some(m) = measurement.as_mut() {
                                m.restarted();
                            }
                        }
                        Ok(Event::FileLoaded) if loaded => {
                            ready = true;
                            if let Some(m) = measurement.as_mut() {
                                m.loaded(&metrics);
                            }
                            if let Some(position) = resume_at.take() {
                                seek_to(&mut s, true, &mut resume_at, position, |position| {
                                    mpv.command("seek", &[&position.to_string(), "absolute"])
                                        .map_err(|e| e.to_string())
                                });
                            }
                            if !now_playing_sent && let Some(t) = s.current().cloned() {
                                now_playing_sent = true;
                                std::thread::spawn(move || {
                                    let _ = integrations::lastfm_track(&t, None);
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if loaded {
                    diagnostics.poll();
                }
                if let Ok(cmd) = cmd {
                    // Keep the acknowledgement alive through validation and execution.
                    // Dropping it also releases the preview if the request is rejected.
                    let (cmd, _acknowledgement) = match cmd {
                        Command::SeekAcknowledged(position, ack) => {
                            (Command::Seek(position), Some(ack))
                        }
                        Command::VolumeAcknowledged(volume, ack) => {
                            (Command::Volume(volume), Some(ack))
                        }
                        cmd => (cmd, None),
                    };
                    if !matches!(cmd, Command::Metadata(_)) {
                        s.error.clear();
                    }
                    if !matches!(
                        cmd,
                        Command::Stop
                            | Command::Volume(_)
                            | Command::Pause(true)
                            | Command::Metadata(_)
                    ) && (integrations::get_secret("google-refresh").is_err()
                        || integrations::get_secret("google-name").is_err())
                    {
                        continue;
                    }
                    if invalidates_startup_preparation(&cmd, &s) {
                        stream_prepare::invalidate(
                            &mut startup_preparation,
                            &metrics,
                            "current_track_changed",
                        );
                    }
                    if invalidates_preparation(&cmd, &s) {
                        clear_successor(&mpv, &mut queued);
                        stream_prepare::invalidate(
                            &mut preparation,
                            &metrics,
                            "queue_or_mode_changed",
                        );
                    }
                    if matches!(cmd, Command::Seek(_))
                        && let Some(m) = measurement.as_mut()
                    {
                        m.interrupt();
                    }
                    match cmd {
                        Command::SeekAcknowledged(..) | Command::VolumeAcknowledged(..) => {
                            unreachable!()
                        }
                        Command::Metadata(updates) => {
                            crate::queue_metadata::apply(&mut s, updates);
                        }
                        Command::Queue(q, i) => {
                            resume_at = None;
                            if i < q.len() {
                                s.queue = Arc::new(q);
                                s.index = i;
                                history.clear();
                                load = true;
                            }
                        }
                        Command::Toggle => {
                            if !loaded && active_preparation.is_none() && !s.queue.is_empty() {
                                resume_at = Some(s.position);
                                resuming = true;
                                load = true;
                            } else {
                                s.paused = !s.paused;
                                let _ = mpv.set_property("pause", s.paused);
                            }
                        }
                        Command::Pause(p) => {
                            s.paused = p;
                            let _ = mpv.set_property("pause", p);
                            if !p && !loaded && active_preparation.is_none() && !s.queue.is_empty()
                            {
                                resume_at = Some(s.position);
                                resuming = true;
                                load = true;
                            }
                        }
                        Command::Next => {
                            resume_at = None;
                            if !s.queue.is_empty() {
                                history.push(s.index);
                                if let Some(index) = queued
                                    .as_ref()
                                    .map(|q| q.index)
                                    .or_else(|| planned_next(&s, preparation.as_ref()))
                                {
                                    s.index = index;
                                    load = true;
                                } else {
                                    s.paused = true;
                                    let _ = mpv.set_property("pause", true);
                                }
                            }
                        }
                        Command::Previous => {
                            if s.position > 3. {
                                seek_to(&mut s, loaded && ready, &mut resume_at, 0., |position| {
                                    mpv.command("seek", &[&position.to_string(), "absolute"])
                                        .map_err(|e| e.to_string())
                                });
                            } else if !s.queue.is_empty() {
                                resume_at = None;
                                s.index = history.pop().unwrap_or(s.index.saturating_sub(1));
                                load = true;
                            }
                        }
                        Command::Seek(p) => {
                            seek_to(&mut s, loaded && ready, &mut resume_at, p, |position| {
                                mpv.command("seek", &[&position.to_string(), "absolute"])
                                    .map_err(|e| e.to_string())
                            });
                        }
                        Command::Volume(v) => {
                            s.volume = if v.is_finite() {
                                v.clamp(0., 100.)
                            } else {
                                s.volume
                            };
                            let _ = mpv.set_property("volume", s.volume);
                        }
                        Command::SetShuffle(v) => s.shuffle = v,
                        Command::SetRepeat(v) => s.repeat = v,
                        Command::Shuffle => s.shuffle = !s.shuffle,
                        Command::Repeat => s.repeat = !s.repeat,
                        Command::Append(t) => Arc::make_mut(&mut s.queue).push(t),
                        Command::Jump(i) => {
                            resume_at = None;
                            if i < s.queue.len() {
                                history.push(s.index);
                                s.index = i;
                                load = true;
                            }
                        }
                        Command::Remove(i) => {
                            history.clear();
                            if i < s.queue.len() {
                                Arc::make_mut(&mut s.queue).remove(i);
                                if i < s.index {
                                    s.index -= 1;
                                    if active_preparation.is_some() {
                                        load = true;
                                    }
                                } else if i == s.index {
                                    resume_at = None;
                                    if s.queue.is_empty() {
                                        active_preparation = None;
                                        let _ = mpv.command("stop", &[]);
                                        loaded = false;
                                        ready = false;
                                        startup_deadline.cancel();
                                        if let Some(m) = measurement.take() {
                                            m.finish("queue_empty", &metrics);
                                        }
                                        s.paused = true;
                                    } else {
                                        s.index = s.index.min(s.queue.len() - 1);
                                        load = true;
                                    }
                                }
                            }
                        }
                        Command::Stop => {
                            load = false;
                            active_preparation = None;
                            resume_at = None;
                            s.stopped = true;
                            s.position = 0.;
                            let _ = mpv.command("stop", &[]);
                            s.paused = true;
                            loaded = false;
                            ready = false;
                            startup_deadline.cancel();
                            if let Some(m) = measurement.take() {
                                m.finish("stop", &metrics);
                            }
                        }
                    }
                    s.revision += 1;
                }
                // Keep an in-flight resolver alive when Play is pressed immediately.
                // Manual loads use the same bounded worker as speculative preparation.
                if load && let Some(t) = s.current().cloned() {
                    clear_successor(&mpv, &mut queued);
                    active_preparation =
                        preparation_for_load(resuming, &mut startup_preparation, &mut preparation)
                            .filter(|p| p.matches(s.index, &t));
                    if active_preparation.is_none() && is_youtube_track(&t.url) {
                        active_preparation =
                            Some(Preparation::start(s.index, &t, "current", &metrics));
                    }
                    if let Some(m) = measurement.take() {
                        m.finish("replaced", &metrics);
                    }
                    playback_id += 1;
                    if let Some((previous, track_id)) = recovery_from
                        && track_id == t.id
                        && resuming
                        && resume_at.is_some()
                    {
                        metrics.emit(serde_json::json!({
                            "event":"stream_recovery_started","reason":"playback_error",
                            "previous_playback_id":previous,"playback_id":playback_id
                        }));
                    }
                    measurement = Some(Playback::new(
                        playback_id,
                        if resuming { "resume" } else { load_origin },
                        "pending",
                        &metrics,
                    ));
                    let _ = mpv.command("stop", &[]);
                    loaded = false;
                    ready = false;
                    startup_deadline.cancel();
                    s.stopped = false;
                    s.paused = false;
                    s.position = resume_at.unwrap_or(0.);
                    s.duration = t.duration;
                    listened = 0.;
                    scrobbled = false;
                    s.revision += 1;
                }
                let resolved = active_preparation
                    .as_ref()
                    .is_some_and(Preparation::finished);
                if (resolved || load && active_preparation.is_none())
                    && let Some(t) = s.current().cloned()
                {
                    diagnostics.take();
                    let (result, prepared, status, replacement) = load_track(
                        &mpv,
                        &t,
                        s.index,
                        active_preparation.take(),
                        &metrics,
                        playback_id,
                        &mut ytdlp_auth,
                    );
                    if let Some(timing) = measurement.as_mut() {
                        timing.preparation_status(status);
                    }
                    s.revision += 1;
                    using_prepared = prepared;
                    now_playing_sent = false;
                    match result {
                        Ok(_) => {
                            let index = s.index;
                            apply_replacement(&mut s, index, replacement);
                            loaded = true;
                            ready = false;
                            startup_deadline.arm(Instant::now(), prepared);
                            s.stopped = false;
                            s.position = resume_at.unwrap_or(0.);
                            s.duration = t.duration;
                            let _ = mpv.set_property("pause", s.paused);
                            started = integrations::now();
                            listened = 0.;
                            scrobbled = false;
                        }
                        Err(e) => {
                            s.error = e.to_string();
                            loaded = false;
                            ready = false;
                            s.paused = true;
                            if let Some(m) = measurement.take() {
                                m.finish("load_error", &metrics);
                            }
                        }
                    }
                }
                let elapsed = last.elapsed().as_secs_f64();
                last = Instant::now();
                if loaded && ready {
                    if can_sample_position(
                        previous_seek,
                        s.seek_serial,
                        mpv.get_property::<bool>("seeking").unwrap_or(true),
                    ) {
                        s.position = mpv.get_property::<f64>("time-pos").unwrap_or(s.position);
                    }
                    s.duration = mpv.get_property::<f64>("duration").unwrap_or(s.duration);
                    if ready
                        && !s.paused
                        && !mpv
                            .get_property::<bool>("paused-for-cache")
                            .unwrap_or(false)
                    {
                        listened += elapsed;
                    }
                }
                if let Some(p) = startup_preparation.as_mut()
                    && let Some(track) = s.current()
                {
                    p.retry_startup(s.index, track, &metrics);
                }
                if loaded {
                    if let Some(m) = measurement.as_mut() {
                        m.sample(
                            if ready {
                                mpv.get_property::<f64>("time-pos").ok()
                            } else {
                                None
                            },
                            s.paused,
                            mpv.get_property::<bool>("seeking").unwrap_or(false),
                            mpv.get_property::<bool>("paused-for-cache")
                                .unwrap_or(false),
                            mpv.get_property::<f64>("demuxer-cache-duration").ok(),
                            &metrics,
                        );
                    }
                    if startup_deadline.expired(
                        Instant::now(),
                        s.paused,
                        measurement.as_ref().is_some_and(|m| m.has_progressed()),
                    ) {
                        if let Some(m) = measurement.as_ref() {
                            m.timeout(
                                ready,
                                mpv.get_property::<bool>("pause").unwrap_or(false),
                                mpv.get_property::<bool>("paused-for-cache")
                                    .unwrap_or(false),
                                &diagnostics.take(),
                                &metrics,
                            );
                        }
                        clear_successor(&mpv, &mut queued);
                        if using_prepared {
                            using_prepared = false;
                            ready = false;
                            resume_at = Some(s.position);
                            if let Some(m) = measurement.as_mut() {
                                m.fallback("startup_timeout", &metrics);
                            }
                            loaded = s.current().is_some_and(|track| {
                                refresh_mpv_ytdlp_auth(&mpv, &mut ytdlp_auth);
                                match mpv.command("loadfile", &[&track.url, "replace"]) {
                                    Ok(()) => {
                                        let _ = mpv.set_property("pause", s.paused);
                                        startup_deadline.arm(Instant::now(), false);
                                        true
                                    }
                                    Err(error) => {
                                        emit_load_rejection(
                                            &metrics,
                                            playback_id,
                                            "original_source",
                                            &error,
                                        );
                                        false
                                    }
                                }
                            });
                        } else {
                            loaded = false;
                        }
                        if !loaded {
                            let _ = mpv.command("stop", &[]);
                            ready = false;
                            s.paused = true;
                            s.error = "Playback could not start. Press Play to retry or choose another track.".into();
                            stream_prepare::invalidate(
                                &mut preparation,
                                &metrics,
                                "startup_timeout",
                            );
                            if let Some(m) = measurement.take() {
                                m.finish("startup_timeout", &metrics);
                            }
                        }
                    }
                    if ready
                        && queued.is_none()
                        && stream_prepare::due(s.position, s.duration, s.paused)
                        && (preparation.is_none()
                            || preparation.as_ref().is_some_and(|p| p.needs_refresh()))
                        && let Some(index) = planned_next(&s, preparation.as_ref())
                        && let Some(track) = s.queue.get(index)
                    {
                        stream_prepare::invalidate(&mut preparation, &metrics, "expired");
                        preparation = Some(Preparation::start(index, track, "next", &metrics));
                    }
                }
                if loaded && ready && queued.is_none() {
                    let next = planned_next(&s, preparation.as_ref());
                    if let Some(index) = next
                        && let Some(track) = s.queue.get(index)
                        && !preparation.as_ref().is_some_and(Preparation::unavailable)
                        && (!is_youtube_track(&track.url)
                            || preparation.as_ref().is_some_and(Preparation::finished))
                    {
                        // Remove completed playlist entries before appending one successor.
                        clear_successor(&mpv, &mut queued);
                        queued = stage_successor(
                            &mpv,
                            track,
                            index,
                            preparation.take(),
                            &metrics,
                            &mut ytdlp_auth,
                        );
                    }
                }
                if !scrobbled
                    && s.duration > 30.
                    && listened >= (s.duration / 2.).min(240.)
                    && let Some(t) = s.current().cloned()
                {
                    scrobbled = true;
                    std::thread::spawn(move || {
                        let _ = integrations::queue_scrobble(&t, started);
                        let _ = integrations::flush_scrobbles();
                    });
                }
                if persisted.elapsed() > Duration::from_secs(3) && saved_revision != s.revision {
                    let snapshot = s.clone();
                    drop(s);
                    if let (Ok(json), Ok(db)) = (serde_json::to_string(&snapshot), db::library()) {
                        // A cache refresh must not stall the audio command loop.
                        // If a writer owns the database, retry this revision later.
                        if db.conn.busy_timeout(Duration::ZERO).is_ok()
                            && db.save("session", &json).is_ok()
                        {
                            saved_revision = snapshot.revision;
                        }
                    }
                    persisted = Instant::now();
                }
            }
        });
        let player = Self { tx, state };
        player.refresh_metadata();
        player
    }
    /// Resolve cached metadata off the UI and playback threads.
    pub fn refresh_metadata(&self) {
        let queue = self.state.lock().unwrap().queue.clone();
        if queue.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Ok(updates) = crate::queue_metadata::read(&queue)
                && !updates.is_empty()
            {
                let _ = tx.send(Command::Metadata(updates));
            }
        });
    }
    pub fn seek_with_preview(&self, position: f64) -> PendingSeek {
        let (ack, completed) = mpsc::channel();
        self.send(Command::SeekAcknowledged(position, ack));
        PendingSeek {
            position,
            completed,
        }
    }
    pub fn set_volume_with_preview(&self, volume: f64) -> PendingVolume {
        let volume = if volume.is_finite() {
            volume.clamp(0., 100.)
        } else {
            self.state.lock().unwrap().volume
        };
        let (ack, completed) = mpsc::channel();
        self.send(Command::VolumeAcknowledged(volume, ack));
        PendingVolume { volume, completed }
    }
    pub fn activate_row(&self, action: RowPlaybackAction, start: impl FnOnce()) {
        match action {
            RowPlaybackAction::Start => start(),
            RowPlaybackAction::Toggle => self.send(Command::Toggle),
        }
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpv_accepts_a_runtime_path_with_spaces_and_commas() {
        let runtime = "deno:C:/User Files/Mousa, cache/deno.exe";
        let options = mpv_ytdlp_options(runtime);
        let mpv = Mpv::with_initializer(|m| m.set_property("ytdl-raw-options", options.as_str()))
            .unwrap();
        let parsed = mpv.get_property::<String>("ytdl-raw-options").unwrap();
        assert!(parsed.contains(runtime), "{parsed}");
        assert!(parsed.contains("check-formats"));
    }

    #[test]
    fn row_playback_starts_inactive_tracks_and_toggles_the_current_track() {
        let (tx, rx) = mpsc::channel();
        let player = Player {
            tx,
            state: Arc::new(Mutex::new(Snapshot::default())),
        };
        let mut started = false;
        let inactive = RowPlayback::new(false, false);
        assert_eq!(inactive, RowPlayback::Inactive);
        player.activate_row(inactive.action(), || started = true);
        assert!(started);
        assert!(rx.try_recv().is_err());

        for (paused, expected) in [(false, RowPlayback::Playing), (true, RowPlayback::Paused)] {
            let active = RowPlayback::new(true, paused);
            assert_eq!(active, expected);
            player.activate_row(active.action(), || panic!("restarted the active row"));
            assert!(matches!(rx.try_recv(), Ok(Command::Toggle)));
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            queue: Arc::new(vec![Track {
                id: 1,
                playlist_index: 1,
                unavailable: None,
                url: "test.wav".into(),
                title: "Test".into(),
                artist: "Test".into(),
                duration: 120.,
                thumbnail: None,
            }]),
            paused: true,
            duration: 120.,
            ..Default::default()
        }
    }

    #[test]
    fn prepared_replacement_allows_an_already_unavailable_track() {
        let mut track = snapshot().queue[0].clone();
        track.unavailable = Some("UNAVAILABLE".into());

        assert!(unavailable_error(&track, "ready", true).is_none());
        assert_eq!(
            unavailable_error(&track, "not_requested", false).as_deref(),
            Some("Track unavailable: UNAVAILABLE")
        );
    }

    #[test]
    fn successful_repair_updates_the_queue_entry_immediately() {
        let mut state = snapshot();
        Arc::make_mut(&mut state.queue)[0].unavailable = Some("UNAVAILABLE".into());

        apply_replacement(
            &mut state,
            0,
            Some("https://www.youtube.com/watch?v=replacement".into()),
        );

        assert_eq!(
            state.queue[0].url,
            "https://www.youtube.com/watch?v=replacement"
        );
        assert_eq!(state.queue[0].unavailable, None);
    }

    #[test]
    fn native_queue_outputs_consecutive_tracks_without_inserted_silence() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output.wav");
        let mut tracks = Vec::new();
        for (index, sample) in [1000i16, 2000, 3000].into_iter().enumerate() {
            let path = dir.path().join(format!("{index}.wav"));
            let mut wav = Vec::new();
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36u32 + 96000).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&48000u32.to_le_bytes());
            wav.extend_from_slice(&96000u32.to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&96000u32.to_le_bytes());
            for _ in 0..48000 {
                wav.extend_from_slice(&sample.to_le_bytes());
            }
            std::fs::write(&path, wav).unwrap();
            let mut track = snapshot().queue[0].clone();
            track.url = path.to_str().unwrap().into();
            tracks.push(track);
        }
        let mpv = Mpv::with_initializer(|m| {
            m.set_property("ao", "pcm")?;
            m.set_property("ao-pcm-file", output.to_str().unwrap())?;
            m.set_property("audio-format", "s16")?;
            m.set_property("audio-samplerate", 48000i64)?;
            m.set_property("gapless-audio", "yes")?;
            m.set_property("prefetch-playlist", "yes")?;
            m.set_property("pause", true)?;
            m.set_property("vo", "null")?;
            Ok(())
        })
        .unwrap();
        let events = mpv.create_client(None).unwrap();
        mpv.command("loadfile", &[&tracks[0].url]).unwrap();
        let metrics = Metrics::silent();
        // A queue edit replaces a staged entry before playback starts.
        let mut ytdlp_auth = None;
        let mut queued = stage_successor(&mpv, &tracks[2], 2, None, &metrics, &mut ytdlp_auth);
        assert!(queued.is_some());
        clear_successor(&mpv, &mut queued);
        assert!(queued.is_none());
        assert!(stage_successor(&mpv, &tracks[1], 1, None, &metrics, &mut ytdlp_auth).is_some());
        assert!(stage_successor(&mpv, &tracks[2], 2, None, &metrics, &mut ytdlp_auth).is_some());
        mpv.set_property("pause", false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ended = 0;
        while ended < 3 {
            assert!(Instant::now() < deadline, "playlist failed to advance");
            match events.wait_event(0.1) {
                Some(Ok(Event::EndFile(0))) => ended += 1,
                Some(Err(error)) => panic!("playback failed: {error:?}"),
                _ => {}
            }
        }
        drop(events);
        drop(mpv);
        let wav = std::fs::read(output).unwrap();
        let data = wav.windows(4).position(|w| w == b"data").unwrap() + 8;
        let samples: Vec<i16> = wav[data..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let runs = samples
            .chunk_by(|left, right| left == right)
            .collect::<Vec<_>>();
        assert_eq!(
            runs.len(),
            3,
            "tracks must remain consecutive without silence or extra sample runs"
        );
        for (i, run) in runs.iter().enumerate() {
            assert!(
                run.iter().all(|s| *s == (i as i16 + 1) * 1000),
                "track {i} contains inserted silence or altered samples"
            );
            assert!(
                (47_000..=48_000).contains(&run.len()),
                "track {i} emitted {} samples; expected a complete one-second segment with only bounded backend drain loss",
                run.len()
            );
        }
    }

    #[test]
    fn preview_waits_for_its_own_seek_and_releases_on_rejection() {
        let (tx, rx) = mpsc::channel();
        let player = Player {
            tx,
            state: Arc::new(Mutex::new(snapshot())),
        };
        let first = player.seek_with_preview(45.);
        let latest = player.seek_with_preview(80.);
        assert_eq!(latest.position(), Some(80.));
        // An earlier request finishing must not release a newer preview.
        drop(rx.recv().unwrap());
        assert_eq!(first.position(), None);
        assert_eq!(latest.position(), Some(80.));
        // Rejected requests drop their acknowledgement too, restoring real state.
        drop(rx.recv().unwrap());
        assert_eq!(latest.position(), None);
        drop(rx);
        assert_eq!(player.seek_with_preview(20.).position(), None);
    }

    #[test]
    fn preview_waits_for_its_own_volume_and_releases_on_completion() {
        let (tx, rx) = mpsc::channel();
        let player = Player {
            tx,
            state: Arc::new(Mutex::new(snapshot())),
        };
        let first = player.set_volume_with_preview(35.);
        let latest = player.set_volume_with_preview(120.);
        assert_eq!(latest.volume(), Some(100.));
        // An earlier volume update finishing must not release a newer preview.
        drop(rx.recv().unwrap());
        assert_eq!(first.volume(), None);
        assert_eq!(latest.volume(), Some(100.));
        drop(rx.recv().unwrap());
        assert_eq!(latest.volume(), None);
        drop(rx);
        assert_eq!(player.set_volume_with_preview(50.).volume(), None);
    }

    #[test]
    fn stale_playback_samples_cannot_overwrite_a_seek() {
        assert!(!can_sample_position(0, 1, false));
        assert!(!can_sample_position(1, 1, true));
        assert!(can_sample_position(1, 1, false));
        assert!(!can_sample_position(1, 2, true));
    }

    #[test]
    fn engine_failures_are_reduced_to_safe_structured_diagnostics() {
        assert_eq!(
            engine_failure(&Err(libmpv2::Error::Raw(libmpv2::mpv_error::LoadingFailed))),
            ("mpv_event", "loading_failed", Some(-13))
        );
        assert_eq!(
            engine_failure(&Ok(Event::EndFile(4))),
            ("end_file", "end_file_error", Some(4))
        );
        assert_eq!(
            engine_failure(&Err(libmpv2::Error::VersionMismatch {
                linked: 1,
                loaded: 2,
            })),
            ("mpv_event", "version_mismatch", None)
        );
    }

    #[test]
    fn seeks_before_loading_are_deferred_without_starting_playback() {
        let mut s = snapshot();
        let mut pending = None;
        for position in [45., 80., 0.] {
            seek_to(&mut s, false, &mut pending, position, |_| {
                panic!("must not seek an idle or loading player")
            });
            assert_eq!(pending, Some(position));
            assert_eq!(s.position, position);
            assert!(s.paused);
            assert!(s.error.is_empty());
        }
        let position = pending.take().unwrap();
        seek_to(&mut s, true, &mut pending, position, |target| {
            assert_eq!(target, 0.);
            Ok(())
        });
        assert!(pending.is_none());
    }

    #[test]
    fn ready_seeks_clamp_positions_and_preserve_position_on_failure() {
        let mut s = snapshot();
        let mut pending = None;
        seek_to(&mut s, true, &mut pending, 200., |target| {
            assert_eq!(target, 120.);
            Ok(())
        });
        assert_eq!(s.position, 120.);
        assert_eq!(s.seek_serial, 1);
        seek_to(&mut s, true, &mut pending, 20., |_| {
            Err("unavailable".into())
        });
        assert_eq!(s.position, 120.);
        assert_eq!(s.seek_serial, 1);
        assert_eq!(s.error, "Seek failed: unavailable");
        seek_to(&mut s, true, &mut pending, f64::NAN, |_| {
            panic!("invalid seek")
        });
        s.queue = Arc::new(vec![]);
        seek_to(&mut s, false, &mut pending, 10., |_| panic!("empty queue"));
        assert!(pending.is_none());
    }
    #[test]
    fn shuffle_plan_is_reused_and_queue_edits_invalidate_it() {
        let mut s = snapshot();
        s.queue = Arc::new(vec![s.queue[0].clone(); 4]);
        s.shuffle = true;
        let p = Preparation::pending(3, &s.queue[3].url);
        for _ in 0..100 {
            assert_eq!(planned_next(&s, Some(&p)), Some(3));
        }
        for cmd in [
            Command::Queue(vec![], 0),
            Command::Jump(2),
            Command::Previous,
            Command::Append(s.queue[0].clone()),
            Command::Remove(1),
            Command::Stop,
            Command::Shuffle,
            Command::Repeat,
            Command::SetShuffle(false),
            Command::SetRepeat(true),
        ] {
            assert!(invalidates_preparation(&cmd, &s));
        }
        for cmd in [
            Command::Next,
            Command::Seek(2.),
            Command::Pause(true),
            Command::Toggle,
            Command::Volume(20.),
            Command::SetShuffle(true),
            Command::SetRepeat(false),
            Command::Metadata(vec![]),
        ] {
            assert!(!invalidates_preparation(&cmd, &s));
        }
    }
    #[test]
    fn startup_prepares_only_a_signed_in_nonstopped_current_entry() {
        let mut s = snapshot();
        s.position = 42.;
        let (index, track) = startup_track(&s, true).unwrap();
        assert_eq!(index, s.index);
        assert_eq!(track, s.current().unwrap().clone());
        assert!(s.paused);
        assert_eq!(s.position, 42.);
        assert!(startup_track(&s, false).is_none());
        s.stopped = true;
        assert!(startup_track(&s, true).is_none());
        s.stopped = false;
        s.index = 5;
        assert!(startup_track(&s, true).is_none());
        s.queue = Arc::new(vec![]);
        assert!(startup_track(&s, true).is_none());
    }
    #[test]
    fn startup_preparation_survives_controls_that_leave_current_track_selected() {
        let mut s = snapshot();
        s.position = 42.;
        for cmd in [
            Command::Toggle,
            Command::Pause(false),
            Command::Pause(true),
            Command::Volume(10.),
            Command::Seek(10.),
            Command::Previous,
            Command::Shuffle,
            Command::Repeat,
            Command::Append(s.queue[0].clone()),
            Command::Metadata(vec![]),
        ] {
            assert!(!invalidates_startup_preparation(&cmd, &s));
        }
        for cmd in [
            Command::Next,
            Command::Queue(vec![], 0),
            Command::Jump(0),
            Command::Remove(0),
            Command::Stop,
        ] {
            assert!(invalidates_startup_preparation(&cmd, &s));
        }
        s.position = 0.;
        assert!(invalidates_startup_preparation(&Command::Previous, &s));
    }
    #[test]
    fn startup_preparation_is_consumed_only_by_resume_never_next_or_shuffle() {
        let s = snapshot();
        let mut startup = Some(Preparation::pending(0, "current"));
        let mut next = Some(Preparation::pending(1, "next"));
        assert_eq!(
            preparation_for_load(false, &mut startup, &mut next)
                .unwrap()
                .index,
            1
        );
        assert!(startup.is_some());
        assert!(next.is_none());
        // No next plan: ordinary Next still follows the queue, never the startup index.
        assert_eq!(planned_next(&s, next.as_ref()), None);
        assert_eq!(
            preparation_for_load(true, &mut startup, &mut next)
                .unwrap()
                .index,
            0
        );
        assert!(startup.is_none());
        assert!(preparation_for_load(true, &mut startup, &mut next).is_none());
    }
}
