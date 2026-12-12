//! Playback seam: stream headers, external player commands, launch
//! debounce, the session state machine, and resume checkpoints.
//!
//! Ports the Python rules that decide *what* plays and *how it is asked*:
//! `http_headers.py` (pipe modifiers and attribute headers),
//! `external_player.py` (argv shapes, 0.75 s same-stream debounce,
//! generation supersede), the agents.md buffer law (half-second start
//! cache growing to the saved buffer; playback rate is never touched),
//! and `playback_resume.py` checkpoint rules. Engines sit behind this
//! seam; the core never spawns processes or opens sockets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::InternalPlayerSettings;
use crate::Channel;

/// Python's built-in player defaults (`internal_player.py`):
/// sent when the stream itself does not name them, because some
/// servers expect browser-like headers (second-round audit N10).
pub const DEFAULT_PLAYER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/118.0.0.0 Safari/537.36";
pub const DEFAULT_PLAYER_ACCEPT: &str =
    "application/x-mpegURL,application/vnd.apple.mpegurl,application/json,text/plain,*/*";

/// The system HTTP proxy, detected the way Python's
/// `_detect_system_http_proxy` does (urllib's `getproxies`):
/// the environment first, then the Windows Internet Settings
/// registry value. Detected once per process; a proxy change
/// mid-session applies at the next start, where Python would
/// pick it up at the next play.
#[must_use]
pub fn system_http_proxy() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED.get_or_init(detect_system_http_proxy).clone()
}

fn detect_system_http_proxy() -> Option<String> {
    for key in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    #[cfg(windows)]
    {
        windows_registry_proxy()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The `ProxyServer` value from one `reg query` output: takes
/// the `http=` entry of a per-protocol list, else the whole
/// value, and gives it the scheme urllib adds.
#[cfg(any(windows, test))]
fn parse_registry_proxy(query_output: &str) -> Option<String> {
    let line = query_output
        .lines()
        .find(|line| line.contains("ProxyServer"))?;
    let value = line.rsplit("REG_SZ").next()?.trim();
    if value.is_empty() {
        return None;
    }
    let server = value
        .split(';')
        .find_map(|part| part.trim().strip_prefix("http="))
        .unwrap_or(value)
        .trim();
    if server.is_empty() {
        return None;
    }
    if server.contains("://") {
        Some(server.to_string())
    } else {
        Some(format!("http://{server}"))
    }
}

#[cfg(windows)]
fn windows_registry_proxy() -> Option<String> {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let query = |value: &str| {
        crate::hidden_command("reg")
            .args(["query", key, "/v", value])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
    };
    let enabled = query("ProxyEnable")?;
    if !enabled.contains("0x1") {
        return None;
    }
    parse_registry_proxy(&query("ProxyServer")?)
}

/// Canonical headers for a channel: pipe modifiers on the URL fill the
/// gaps left by the attribute headers (Python `merge_headers`: base wins).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamHeaders {
    pub entries: Vec<(String, String)>,
    /// Non-canonical modifiers, kept as ready `Name: value` lines.
    pub extra: Vec<String>,
}

fn canonical_alias(key: &str) -> Option<&'static str> {
    match key {
        "user-agent" | "ua" | "http-user-agent" => Some("User-Agent"),
        "referer" | "referrer" | "http-referrer" | "http-referer" => Some("Referer"),
        "origin" | "http-origin" => Some("Origin"),
        "cookie" | "http-cookie" => Some("Cookie"),
        "authorization" | "auth" | "http-authorization" => Some("Authorization"),
        "x-forwarded-for" | "xff" => Some("X-Forwarded-For"),
        "accept" | "http-accept" => Some("Accept"),
        "range" | "http-range" => Some("Range"),
        _ => None,
    }
}

fn title_case_header(key: &str) -> String {
    key.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or(String::new(), |first| {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            })
        })
        .collect::<Vec<_>>()
        .join("-")
}

fn apply_modifier(headers: &mut StreamHeaders, key: &str, value: &str, fill_only: bool) {
    if value.is_empty() {
        return;
    }
    if let Some(name) = canonical_alias(key) {
        let present = headers.entries.iter().any(|(n, _)| n == name);
        if !fill_only || !present {
            headers.entries.retain(|(n, _)| n != name);
            headers.entries.push((name.to_string(), value.to_string()));
        }
    } else if key == "bearer" || key == "token" {
        apply_modifier(
            headers,
            "authorization",
            &format!("Bearer {value}"),
            fill_only,
        );
    } else if key == "host" || key == "http-host" {
        headers.extra.push(format!("Host: {value}"));
    } else {
        headers
            .extra
            .push(format!("{}: {value}", title_case_header(key)));
    }
}

/// Split `url|Key=Value|...` into the clean URL and its modifiers
/// (Python `split_stream_modifiers`).
#[must_use]
pub fn split_stream_modifiers(url: &str) -> (String, StreamHeaders) {
    let mut headers = StreamHeaders::default();
    let Some((base, tail)) = url.split_once('|') else {
        return (url.trim().to_string(), headers);
    };
    for part in tail.split('|') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = decode_modifier_value(value.trim());
        apply_modifier(
            &mut headers,
            key.trim().to_lowercase().as_str(),
            value.trim(),
            false,
        );
    }
    (base.trim().to_string(), headers)
}

fn decode_modifier_value(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
            {
                decoded.push((hi << 4) | lo);
                index += 3;
                continue;
            }
        }
        decoded.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl StreamHeaders {
    /// Headers for a channel: `http-user-agent` / `http-referrer` style
    /// attributes form the base; the URL's pipe modifiers fill gaps.
    #[must_use]
    pub fn for_channel(channel: &Channel) -> Self {
        let mut headers = Self::default();
        for (attr, alias) in [
            ("http-user-agent", "user-agent"),
            ("http-referrer", "referer"),
            ("http-referer", "referer"),
            ("http-origin", "origin"),
            ("http-cookie", "cookie"),
            ("http-authorization", "authorization"),
            ("http-accept", "accept"),
        ] {
            if let Some(value) = channel.unknown_attributes.get(attr) {
                apply_modifier(&mut headers, alias, value.trim(), false);
            }
        }
        let (_, modifiers) = split_stream_modifiers(&channel.url);
        for (name, value) in &modifiers.entries {
            let present = headers.entries.iter().any(|(n, _)| n == name);
            if !present {
                headers.entries.push((name.clone(), value.clone()));
            }
        }
        headers.extra.extend(modifiers.extra);
        if let Some(extra) = channel.unknown_attributes.get("http-headers") {
            // One header per line (the parser joins directive-supplied
            // headers this way); a single bare header still works.
            for line in extra.lines() {
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim();
                    let value = value.trim();
                    if !name.is_empty() && !value.is_empty() {
                        headers.extra.push(format!("{name}: {value}"));
                    }
                }
            }
        }
        headers
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// What an engine is asked to play.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlaybackRequest {
    pub url: String,
    pub title: String,
    pub headers: StreamHeaders,
    pub resume_ms: Option<i64>,
    pub live: bool,
    /// Skip the live-buffer intercept (buffer view URLs and
    /// buffer-internal replays must not re-intercept).
    pub buffer_bypass: bool,
}

impl PlaybackRequest {
    #[must_use]
    pub fn for_channel(channel: &Channel, resume_ms: Option<i64>) -> Self {
        let (url, _) = split_stream_modifiers(&channel.url);
        let live = !is_vod_url(&url);
        Self {
            url,
            title: crate::favorites::display_name(channel).to_string(),
            headers: StreamHeaders::for_channel(channel),
            resume_ms,
            live,
            buffer_bypass: false,
        }
    }
}

/// VOD heuristic: file-like stream URLs are seekable content, everything
/// else is treated as a live stream (reconnectable, not resumable).
fn is_vod_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    [".mp4", ".mkv", ".avi", ".mov", ".webm"]
        .iter()
        .any(|ext| path.ends_with(ext))
        || path.contains("/movie/")
        || path.contains("/series/")
}

/// The buffer law: start at half a second so playback begins fast, then
/// grow to the user's saved buffer. Engines that cannot set a cache use
/// the target only; the rate is never part of this contract.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StartCache {
    pub initial_ms: u32,
    pub target_ms: u32,
    pub max_ms: u32,
}

// Config normalization bounds buffers to 0..=300 s, so the millisecond
// products fit u32 comfortably; the casts cannot lose range in practice.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#[must_use]
pub fn start_cache(settings: &InternalPlayerSettings) -> StartCache {
    StartCache {
        initial_ms: 500,
        target_ms: (settings.buffer_seconds * 1000.0) as u32,
        max_ms: (settings.max_buffer_seconds * 1000.0) as u32,
    }
}

/// The cache plan for one player lifetime (Python's buffer
/// profile, `internal_player.py` `_compute_buffer_profile`): a
/// fresh live play starts at the half-second quick-start cache;
/// a live retry uses the current base; a rollover retry goes
/// back to the quick start; on-demand content always uses the
/// base. Recovery restarts with buffer adjustment grow the base
/// by one second at a time up to the saved maximum — except
/// Dispatcharr live streams, whose server-side buffering makes
/// a bigger client cache pure delay, so their saved base is
/// kept exactly. A new channel choice resets the base to the
/// saved opening value.
#[derive(Clone, Debug, PartialEq)]
pub struct CachePlan {
    /// The saved opening value (ms).
    initial: u32,
    /// The current base (ms), grown by recovery restarts.
    base: u32,
    /// The saved maximum (ms).
    max: u32,
}

impl CachePlan {
    #[must_use]
    pub fn new(settings: &InternalPlayerSettings) -> Self {
        let cache = start_cache(settings);
        Self {
            initial: cache.target_ms,
            base: cache.target_ms,
            max: cache.max_ms,
        }
    }

    /// A new (non-retry) channel choice: the base returns to
    /// the saved opening value.
    pub fn reset(&mut self) {
        self.base = self.initial;
    }

    /// One recovery restart with buffer adjustment: grow the
    /// base by one second, capped at the saved maximum.
    /// Dispatcharr live streams never grow.
    pub fn grow(&mut self, dispatcharr: bool, live: bool) {
        if dispatcharr && live {
            return;
        }
        self.base = (self.base + 1_000).min(self.max);
    }

    /// The cache (ms) for one load. `retry` marks a recovery or
    /// rollover reload of the same choice; `rollover` marks the
    /// expected-TS-ending refresh path (P04).
    #[must_use]
    pub fn cache_ms(&self, live: bool, retry: bool, rollover: bool) -> u32 {
        if live && (!retry || rollover) {
            500
        } else {
            self.base
        }
    }

    /// The current base (ms); the freeze watchdog's startup
    /// grace extends by this much (P03).
    #[must_use]
    pub const fn base_ms(&self) -> u32 {
        self.base
    }
}

/// Whether a URL is an expected Xtream-style live TS segment
/// stream (Python `_looks_like_xtream_live_ts`): a `.ts` path
/// with at least three parts whose final stem (or, with four or
/// more parts, the segment before it) is all digits, or a
/// content-detected TS pattern (numeric last part, `/live/`
/// plus a numeric part, or an `/auth/`, `/stream/` or `/play/`
/// path). Timeshift, movie, series, archive, catch-up and
/// recording URLs are never rollovers.
// The path is lowercased before the extension test, exactly
// as the Python check sees it, so the comparison is already
// case-insensitive in effect.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
#[must_use]
pub fn looks_like_live_ts(url: &str, live: bool) -> bool {
    if !live {
        return false;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    for token in [
        "/timeshift/",
        "/movie/",
        "/series/",
        "/archive/",
        "catchup",
        "recording",
    ] {
        if path.contains(token) {
            return false;
        }
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let digits = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
    if path.ends_with(".ts") && parts.len() >= 3 {
        let stem = parts[parts.len() - 1].trim_end_matches(".ts");
        if digits(stem) {
            return true;
        }
        if parts.len() >= 4 && digits(parts[parts.len() - 2]) {
            return true;
        }
    }
    // Content-detected TS (extensionless, e.g. Dispatcharr):
    // a numeric final part, or /live/ with a numeric part, or
    // an auth/stream/play path.
    if parts.last().is_some_and(|last| digits(last)) {
        return true;
    }
    if path.contains("/live/") && parts.iter().any(|part| digits(part)) {
        return true;
    }
    ["/auth/", "/stream/", "/play/"]
        .iter()
        .any(|token| path.contains(token))
}

/// Whether a channel's own metadata declares it audio-only
/// (Python `media_type.media_hint_from_attributes`): a `radio`
/// attribute is authoritative (true/1/yes = audio, false/0/no =
/// video); otherwise the media-type equivalents decide with
/// audio/radio/music vs video/tv/television values.
#[must_use]
pub fn audio_only_hint(attributes: &BTreeMap<String, String>) -> bool {
    let get = |key: &str| -> String {
        attributes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map_or(String::new(), |(_, value)| value.trim().to_lowercase())
    };
    let radio = get("radio");
    if ["true", "1", "yes"].contains(&radio.as_str()) {
        return true;
    }
    if ["false", "0", "no"].contains(&radio.as_str()) {
        return false;
    }
    for key in [
        "media-type",
        "mediatype",
        "media_type",
        "stream-type",
        "streamtype",
        "tvg-type",
        "tvgtype",
    ] {
        let value = get(key);
        if ["audio", "radio", "music"].contains(&value.as_str()) {
            return true;
        }
        if ["video", "tv", "television"].contains(&value.as_str()) {
            return false;
        }
    }
    false
}

/// Decoded/played counters from the engine (libVLC media
/// statistics), the freeze watchdog's primary evidence (P03).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AvCounters {
    pub read_bytes: i64,
    pub decoded_video: i64,
    pub displayed_pictures: i64,
    pub decoded_audio: i64,
    pub played_abuffers: i64,
}

/// The frozen-stream watchdog (Python `_monitor_av_progress`
/// plus its presentation-clock fallback): a stream that keeps
/// reporting Playing while its decoded/played counters — or,
/// when no counters exist, its position — stop advancing is
/// stalled. Any counter change counts as progress, so a reset
/// or wrapped counter re-baselines instead of stalling. Video
/// evidence arms only for a visible, non-audio-only stream
/// after two progressing samples; nothing is judged inside
/// the startup grace (12 s plus the current base buffer).
#[derive(Debug)]
pub struct FreezeWatchdog {
    audio_only: bool,
    video_visible: bool,
    previous: Option<AvCounters>,
    video_samples: u32,
    audio_samples: u32,
    last_video_progress_ms: i64,
    last_audio_progress_ms: i64,
    last_position_ms: Option<i64>,
    last_position_progress_ms: i64,
}

impl FreezeWatchdog {
    #[must_use]
    pub fn new(audio_only: bool, video_visible: bool) -> Self {
        Self {
            audio_only,
            video_visible,
            previous: None,
            video_samples: 0,
            audio_samples: 0,
            last_video_progress_ms: 0,
            last_audio_progress_ms: 0,
            last_position_ms: None,
            last_position_progress_ms: 0,
        }
    }

    /// Forget all evidence (new load, or playback left the
    /// Playing state).
    pub fn reset(&mut self) {
        self.previous = None;
        self.video_samples = 0;
        self.audio_samples = 0;
        self.last_position_ms = None;
    }

    /// Feed one poll. `playing` is the engine-confirmed state;
    /// `play_start_ms` anchors the startup grace together with
    /// `base_buffer_ms`. Returns true exactly once per stall:
    /// the watchdog resets itself when it fires.
    pub fn sample(
        &mut self,
        counters: Option<AvCounters>,
        position_ms: Option<i64>,
        playing: bool,
        now_ms: i64,
        play_start_ms: i64,
        base_buffer_ms: i64,
    ) -> bool {
        if !playing {
            self.reset();
            return false;
        }
        let in_grace = now_ms - play_start_ms < 12_000 + base_buffer_ms;
        if let Some(counters) = counters {
            return self.sample_counters(counters, now_ms, in_grace);
        }
        self.sample_clock(position_ms, now_ms, in_grace)
    }

    fn sample_counters(&mut self, counters: AvCounters, now_ms: i64, in_grace: bool) -> bool {
        let Some(previous) = self.previous else {
            self.previous = Some(counters);
            self.last_video_progress_ms = now_ms;
            self.last_audio_progress_ms = now_ms;
            return false;
        };
        let video_progressed = counters.decoded_video != previous.decoded_video
            || counters.displayed_pictures != previous.displayed_pictures;
        let audio_progressed = counters.decoded_audio != previous.decoded_audio
            || counters.played_abuffers != previous.played_abuffers;
        self.previous = Some(counters);
        if video_progressed {
            if self.video_visible {
                self.video_samples += 1;
            }
            self.last_video_progress_ms = now_ms;
        }
        if audio_progressed {
            self.audio_samples += 1;
            self.last_audio_progress_ms = now_ms;
        }
        let video_armed = self.video_visible && !self.audio_only && self.video_samples >= 2;
        let audio_armed = self.audio_samples >= 2;
        if in_grace || (!video_armed && !audio_armed) {
            return false;
        }
        let stalled = (video_armed && now_ms - self.last_video_progress_ms >= 10_000)
            || (audio_armed && now_ms - self.last_audio_progress_ms >= 10_000);
        if stalled {
            self.reset();
        }
        stalled
    }

    fn sample_clock(&mut self, position_ms: Option<i64>, now_ms: i64, in_grace: bool) -> bool {
        let Some(position) = position_ms.filter(|value| *value >= 0) else {
            self.last_position_ms = None;
            return false;
        };
        let Some(last) = self.last_position_ms else {
            self.last_position_ms = Some(position);
            self.last_position_progress_ms = now_ms;
            return false;
        };
        if position < last - 1_000 {
            // Timestamp reset / discontinuity: re-baseline.
            self.last_position_ms = Some(position);
            self.last_position_progress_ms = now_ms;
            return false;
        }
        if position > last + 200 {
            self.last_position_ms = Some(position);
            self.last_position_progress_ms = now_ms;
            return false;
        }
        if in_grace {
            return false;
        }
        let stalled = now_ms - self.last_position_progress_ms >= 10_000;
        if stalled {
            self.reset();
        }
        stalled
    }
}

/// The configured player choice (`media_player` config values).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlayerChoice {
    BuiltIn,
    Named(String),
    Custom(String),
}

#[must_use]
pub fn player_choice(media_player: &str, custom_path: &str) -> PlayerChoice {
    match media_player {
        "Built-in Player" => PlayerChoice::BuiltIn,
        "Custom" => PlayerChoice::Custom(custom_path.to_string()),
        other => PlayerChoice::Named(other.to_string()),
    }
}

/// Detect a known player from a custom executable path (Python heuristic).
#[must_use]
pub fn detect_from_path(path: &str) -> String {
    let base = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    if base.contains("mpv") {
        "MPV".to_string()
    } else if base.contains("vlc") {
        "VLC".to_string()
    } else if base.contains("mpc-be") || base.contains("mpcbe") {
        "MPC-BE".to_string()
    } else if base.starts_with("mpc-hc") || base.starts_with("mpc") {
        "MPC".to_string()
    } else {
        "Custom".to_string()
    }
}

/// Command line for an external player (Python `_argv_for`): VLC replaces
/// through one-instance flags, MPV gets its IPC/idle flags, MPC and
/// everything else take the bare URL.
#[must_use]
pub fn external_argv(player_name: &str, exe: &str, url: &str, mpv_ipc_path: &str) -> Vec<String> {
    match player_name {
        "VLC" => vec![
            exe.to_string(),
            "--one-instance".to_string(),
            "--one-instance-when-started-from-file".to_string(),
            url.to_string(),
        ],
        "MPV" => vec![
            exe.to_string(),
            format!("--input-ipc-server={mpv_ipc_path}"),
            "--force-window=yes".to_string(),
            "--idle=yes".to_string(),
            "--no-terminal".to_string(),
            url.to_string(),
        ],
        _ => vec![exe.to_string(), url.to_string()],
    }
}

/// Well-known install locations / commands for the headline players.
/// The Python tables cover a long tail of niche players; those fall back
/// to a same-named command on POSIX and "not located" on Windows, as the
/// reference reports them.
#[must_use]
pub fn candidate_executables(player_name: &str, windows: bool, macos: bool) -> Vec<String> {
    // Python external_player.py tables, verbatim: a player with no
    // entry for the platform yields no candidates (the adapter then
    // reports it could not be located / is not configured there).
    if windows {
        return windows_candidates(player_name);
    }
    if macos {
        return macos_candidates(player_name);
    }
    linux_candidates(player_name)
}

fn windows_candidates(player_name: &str) -> Vec<String> {
    {
        let paths: &[&str] = match player_name {
            "VLC" => &[
                r"C:\Program Files\VideoLAN\VLC\vlc.exe",
                r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe",
            ],
            "MPC" => &[
                r"C:\Program Files\MPC-HC\mpc-hc64.exe",
                r"C:\Program Files (x86)\K-Lite Codec Pack\MPC-HC64\mpc-hc64.exe",
                r"C:\Program Files (x86)\MPC-HC\mpc-hc.exe",
            ],
            "MPC-BE" => &[
                r"C:\Program Files\MPC-BE\mpc-be64.exe",
                r"C:\Program Files (x86)\MPC-BE\mpc-be.exe",
                r"C:\Program Files\MPC-BE x64\mpc-be64.exe",
                r"C:\Program Files\MPC-BE\mpc-be.exe",
            ],
            "Kodi" => &[r"C:\Program Files\Kodi\kodi.exe"],
            "Winamp" => &[r"C:\Program Files\Winamp\winamp.exe"],
            "Foobar2000" => &[r"C:\Program Files\foobar2000\foobar2000.exe"],
            "MPV" => &[
                r"C:\Program Files\mpv\mpv.exe",
                r"C:\Program Files (x86)\mpv\mpv.exe",
            ],
            "SMPlayer" => &[
                r"C:\Program Files\SMPlayer\smplayer.exe",
                r"C:\Program Files (x86)\SMPlayer\smplayer.exe",
            ],
            "QuickTime" => &[
                r"C:\Program Files\QuickTime\QuickTimePlayer.exe",
                r"C:\Program Files (x86)\QuickTime\QuickTimePlayer.exe",
            ],
            "iTunes/Apple Music" => &[
                r"C:\Program Files\iTunes\iTunes.exe",
                r"C:\Program Files (x86)\iTunes\iTunes.exe",
                r"C:\Program Files\Apple\Music\AppleMusic.exe",
            ],
            "PotPlayer" => &[
                r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe",
                r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini.exe",
            ],
            "KMPlayer" => &[
                r"C:\Program Files\KMP Media\KMPlayer\KMPlayer64.exe",
                r"C:\Program Files (x86)\KMP Media\KMPlayer\KMPlayer.exe",
            ],
            "AIMP" => &[
                r"C:\Program Files\AIMP\AIMP.exe",
                r"C:\Program Files (x86)\AIMP\AIMP.exe",
            ],
            "QMPlay2" => &[
                r"C:\Program Files\QMPlay2\QMPlay2.exe",
                r"C:\Program Files (x86)\QMPlay2\QMPlay2.exe",
            ],
            "GOM Player" => &[
                r"C:\Program Files\GRETECH\GomPlayer\GOM.exe",
                r"C:\Program Files (x86)\GRETECH\GomPlayer\GOM.exe",
            ],
            "Clementine" => &[r"C:\Program Files\Clementine\clementine.exe"],
            "Strawberry" => &[r"C:\Program Files\Strawberry\strawberry.exe"],
            _ => &[],
        };
        paths.iter().map(ToString::to_string).collect()
    }
}

/// The on-disk macOS MPV locations, in resolution order after PATH.
#[must_use]
fn macos_mpv_file_candidates(home: &Path) -> Vec<PathBuf> {
    vec![
        PathBuf::from("/opt/homebrew/bin/mpv"),
        PathBuf::from("/usr/local/bin/mpv"),
        PathBuf::from("/Applications/mpv.app/Contents/MacOS/mpv"),
        home.join("Applications")
            .join("mpv.app")
            .join("Contents")
            .join("MacOS")
            .join("mpv"),
    ]
}

fn resolve_mpv_with_probe(
    custom_path: &str,
    home: &Path,
    path_lookup: &dyn Fn(&str) -> Option<PathBuf>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if !custom_path.is_empty() {
        return Some(PathBuf::from(custom_path));
    }
    if let Some(hit) = path_lookup("mpv") {
        return Some(hit);
    }
    macos_mpv_file_candidates(home)
        .into_iter()
        .find(|candidate| exists(candidate))
}

/// Resolve the MPV executable on macOS for both the external-player
/// launch and the MPV IPC subtitle session (they share one launch).
/// A configured custom path is authoritative: when set it is used
/// exactly as configured, with no fallback. Otherwise PATH wins,
/// then the Homebrew and Intel prefixes, then the app bundles.
#[must_use]
pub fn resolve_mpv_executable(
    custom_path: &str,
    home: &Path,
    path_lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    resolve_mpv_with_probe(custom_path, home, path_lookup, &Path::exists)
}

/// The real PATH lookup injected into [`resolve_mpv_executable`]:
/// the first `PATH` entry holding a file with this name.
#[must_use]
pub fn path_lookup(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn macos_candidates(player_name: &str) -> Vec<String> {
    {
        let paths: &[&str] = match player_name {
            "MPV" => &[
                "mpv",
                "/opt/homebrew/bin/mpv",
                "/usr/local/bin/mpv",
                "/Applications/mpv.app/Contents/MacOS/mpv",
            ],
            "VLC" => &["/Applications/VLC.app/Contents/MacOS/VLC"],
            "QuickTime" => &["/Applications/QuickTime Player.app/Contents/MacOS/QuickTime Player"],
            "iTunes/Apple Music" => &[
                "/Applications/Music.app/Contents/MacOS/Music",
                "/Applications/iTunes.app/Contents/MacOS/iTunes",
            ],
            "QMPlay2" => &["/Applications/QMPlay2.app/Contents/MacOS/QMPlay2"],
            "Audacious" => &["/Applications/Audacious.app/Contents/MacOS/Audacious"],
            "Fauxdacious" => &["/Applications/Fauxdacious.app/Contents/MacOS/Fauxdacious"],
            _ => &[],
        };
        paths.iter().map(ToString::to_string).collect()
    }
}

fn linux_candidates(player_name: &str) -> Vec<String> {
    let command = match player_name {
        "VLC" => "vlc",
        "MPV" => "mpv",
        "Kodi" => "kodi",
        "SMPlayer" => "smplayer",
        "Totem" => "totem",
        "PotPlayer" => "potplayer",
        "KMPlayer" => "kmplayer",
        "AIMP" => "aimp",
        "QMPlay2" => "qmplay2",
        "GOM Player" => "gomplayer",
        "Audacious" => "audacious",
        "Fauxdacious" => "fauxdacious",
        "MPC-BE" => "mpc-be",
        "Clementine" => "clementine",
        "Strawberry" => "strawberry",
        "Amarok" => "amarok",
        "Rhythmbox" => "rhythmbox",
        "Pragha" => "pragha",
        "Lollypop" => "lollypop",
        "Exaile" => "exaile",
        "Quod Libet" => "quodlibet",
        "Gmusicbrowser" => "gmusicbrowser",
        "Xmms" => "xmms",
        "Vocal" => "vocal",
        "Haruna" => "haruna",
        "Celluloid" => "celluloid",
        _ => return Vec::new(),
    };
    vec![command.to_string()]
}

/// The launch debounce (Python): the same stream in the same player
/// within 0.75 s is a duplicate; every accepted launch supersedes the
/// previous generation.
#[derive(Debug, Default)]
pub struct LaunchGate {
    last_ms: i64,
    last_key: (String, String, String),
    generation: u64,
}

impl LaunchGate {
    /// Returns the new generation when the launch is accepted.
    pub fn accept(&mut self, player: &str, path: &str, url: &str, now_ms: i64) -> Option<u64> {
        let key = (player.to_string(), path.to_string(), url.to_string());
        if now_ms - self.last_ms < 750 && self.last_key == key {
            return None;
        }
        self.last_ms = now_ms;
        self.last_key = key;
        self.generation += 1;
        Some(self.generation)
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Release the debounce for a launch that failed to start
    /// (Python PR #56): an immediate retry is accepted. Only the
    /// current generation may clear the guard — a newer launch
    /// may have started while the old one was failing.
    pub fn release(&mut self, generation: u64) {
        if generation == self.generation {
            self.last_ms = 0;
            self.last_key = (String::new(), String::new(), String::new());
        }
    }
}

/// Session state an engine reports and the UI announces.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SessionState {
    #[default]
    Idle,
    Opening,
    Playing,
    Paused,
    Ended,
    Failed(String),
    /// The reconnect budget or the startup deadline ran out
    /// (Python's "Stream lost").
    Lost,
}

/// What a fallback (wxMediaCtrl) Stopped report means for the
/// session (issues #129, #137). `MediaCtrl` reports Stopped
/// while a healthy stream is still loading, so before playback
/// has been confirmed the report is withheld from the session
/// — failed starts belong to the startup deadline, not to a
/// stop classification. After confirmation a stop is real:
/// Ended near the end of the item, Stalled otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackStop {
    /// Do not feed this report to the session.
    Withhold,
    /// The item played to (near) its end.
    Ended,
    /// Playback stopped early.
    Stalled,
}

/// Classify a fallback Stopped report. `confirmed` is whether
/// the session has reached Playing or Paused; `near_end` is
/// whether the position is within the end margin of the item.
#[must_use]
pub fn fallback_stop(confirmed: bool, near_end: bool) -> FallbackStop {
    match (confirmed, near_end) {
        (false, _) => FallbackStop::Withhold,
        (true, true) => FallbackStop::Ended,
        (true, false) => FallbackStop::Stalled,
    }
}

/// Events the engine side feeds the session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EngineEvent {
    Started,
    Stalled,
    Ended,
    Error(String),
    /// The engine reported Stopped on its own (not a user stop:
    /// a user stop clears the session's current request first).
    Stopped,
}

/// What the session asks the engine to do next.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EngineAction {
    None,
    Load(PlaybackRequest),
    /// Reload after `delay_ms`; the caller guards execution with
    /// the session generation so a superseded retry never fires.
    Reconnect(PlaybackRequest, i64),
    /// Reload after an expected TS segment ending (P04): same
    /// scheduling shape as a reconnect, but the caller must not
    /// grow the cache or treat it as a failure — it runs on the
    /// rollover budget and the quick-start cache.
    Rollover(PlaybackRequest, i64),
    Stop,
}

/// Reconnect attempts per channel choice (Python
/// `_max_reconnect_attempts`).
pub const MAX_RECONNECTS: u32 = 6;
/// Expected TS segment rollovers per channel choice, on their
/// own budget separate from the failure budget (Python
/// `_max_xtream_refreshes`, P04).
pub const MAX_ROLLOVERS: u32 = 6;
/// Delay before reopening after an expected TS ending
/// (Python's `wx.CallLater(200, ...)`).
pub const ROLLOVER_DELAY_MS: i64 = 200;
/// No-playback deadline from the moment a channel is chosen;
/// retries never extend it (Python `_first_play_deadline_seconds`).
pub const STARTUP_DEADLINE_MS: i64 = 30_000;
/// Silence this long after a (re)start counts as "no media
/// received" and earns a reconnect (Python
/// `_first_start_buffer_timeout_seconds`).
const FIRST_START_TIMEOUT_MS: i64 = 25_000;
/// Post-start buffering this long earns a reconnect (Python's
/// prolonged-buffering restart).
const STALL_LIMIT_MS: i64 = 10_000;
/// Quiet this long resets the reconnect budget (Python
/// `_reconnect_reset_window`).
const BUDGET_RESET_MS: i64 = 120_000;
/// A buffering episode shorter than this is not a choppy-playback
/// episode (Python `_min_buffer_event_seconds`).
const MIN_BUFFER_EVENT_MS: i64 = 1_250;
/// Episodes inside this window count toward the choppy cluster
/// (Python `_choppy_window_seconds`).
const CHOPPY_WINDOW_MS: i64 = 60_000;
/// Episodes in the window that trigger a choppy recovery
/// (Python `_choppy_threshold`).
const CHOPPY_THRESHOLD: usize = 4;
/// Minimum gap between choppy recoveries (Python
/// `_choppy_cooldown`).
const CHOPPY_COOLDOWN_MS: i64 = 20_000;

/// Backoff before reconnect `attempt` (1-based), Python's table:
/// 0.4, 2, 4, 8, 8, 8 seconds.
#[must_use]
pub fn reconnect_delay_ms(attempt: u32) -> i64 {
    if attempt <= 1 {
        400
    } else {
        (1000 * 2_i64.pow(attempt - 1)).min(8000)
    }
}

/// The playback session: owns the current request, the bounded
/// recovery policy (six reconnects under one 30-second startup
/// deadline, Python's internal-player rules), and volume (2% fine
/// / 5% coarse steps, as in Python). Time is injected (`now_ms`)
/// so tests drive it with fake clocks. Every `play` and `stop`
/// bumps the generation; delayed work carries the generation it
/// was scheduled under and must not fire once it has moved on.
#[derive(Debug)]
pub struct PlaybackSession {
    state: SessionState,
    current: Option<PlaybackRequest>,
    attempts: u32,
    volume: i32,
    generation: u64,
    chosen_ms: i64,
    started_ms: i64,
    last_attempt_ms: Option<i64>,
    played: bool,
    last_error: Option<String>,
    stall_since_ms: Option<i64>,
    rollovers: u32,
    /// End times of recent buffering episodes (Python
    /// `_buffering_events`), for choppy-cluster detection.
    buffer_events: std::collections::VecDeque<i64>,
    /// A choppy recovery is owed on the next tick.
    choppy_pending: bool,
    /// Last choppy recovery time, for the cooldown (Python
    /// `_last_adjust_ts`).
    last_choppy_ms: Option<i64>,
    /// Whether the most recent recovery adjusts the cache base
    /// (Python's per-reason `adjust_buffer` flag on
    /// `_schedule_restart`).
    recovery_adjusts_buffer: bool,
}

impl Default for PlaybackSession {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackSession {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: SessionState::Idle,
            current: None,
            attempts: 0,
            volume: 100,
            generation: 0,
            chosen_ms: 0,
            started_ms: 0,
            last_attempt_ms: None,
            played: false,
            last_error: None,
            stall_since_ms: None,
            rollovers: 0,
            buffer_events: std::collections::VecDeque::new(),
            choppy_pending: false,
            last_choppy_ms: None,
            recovery_adjusts_buffer: false,
        }
    }

    pub fn play(&mut self, request: PlaybackRequest, now_ms: i64) -> EngineAction {
        self.generation += 1;
        self.current = Some(request.clone());
        self.attempts = 0;
        self.chosen_ms = now_ms;
        self.started_ms = now_ms;
        self.last_attempt_ms = None;
        self.played = false;
        self.last_error = None;
        self.stall_since_ms = None;
        self.rollovers = 0;
        self.buffer_events.clear();
        self.choppy_pending = false;
        self.last_choppy_ms = None;
        self.recovery_adjusts_buffer = false;
        self.state = SessionState::Opening;
        EngineAction::Load(request)
    }

    pub fn stop(&mut self) -> EngineAction {
        self.generation += 1;
        self.current = None;
        self.state = SessionState::Idle;
        EngineAction::Stop
    }

    /// The current generation; delayed callbacks compare against
    /// it and drop themselves when it has moved on.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Reconnect attempts spent on the current request.
    #[must_use]
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn toggle_pause(&mut self) {
        match self.state {
            SessionState::Playing => self.state = SessionState::Paused,
            SessionState::Paused => self.state = SessionState::Playing,
            _ => {}
        }
    }

    /// Engine buffering on/off (post-start prolonged buffering
    /// earns a reconnect through `on_tick`). A finished episode
    /// of at least 1.25 s joins the choppy-cluster record
    /// (Python `_record_buffer_event`); reaching the cluster
    /// threshold owes a recovery on the next tick.
    pub fn note_buffering(&mut self, buffering: bool, now_ms: i64) {
        if !self.played {
            return;
        }
        if buffering {
            if self.stall_since_ms.is_none() {
                self.stall_since_ms = Some(now_ms);
            }
        } else if let Some(since) = self.stall_since_ms.take() {
            if now_ms - since >= MIN_BUFFER_EVENT_MS {
                self.record_buffer_event(now_ms);
            }
        }
    }

    /// Record one finished buffering episode and, when the
    /// cluster threshold is met outside the cooldown, owe the
    /// choppy recovery (Python `_maybe_handle_choppy`).
    fn record_buffer_event(&mut self, now_ms: i64) {
        while let Some(&first) = self.buffer_events.front() {
            if now_ms - first > CHOPPY_WINDOW_MS {
                self.buffer_events.pop_front();
            } else {
                break;
            }
        }
        self.buffer_events.push_back(now_ms);
        if self.buffer_events.len() < CHOPPY_THRESHOLD {
            return;
        }
        if let Some(last) = self.last_choppy_ms {
            if now_ms - last < CHOPPY_COOLDOWN_MS {
                return;
            }
        }
        self.last_choppy_ms = Some(now_ms);
        self.choppy_pending = true;
    }

    /// Whether the most recent recovery adjusts the cache base.
    /// Python grows the buffer only for restarts scheduled with
    /// `adjust_buffer=True` (prolonged buffering, choppy cluster,
    /// playback error, AV stall) — never for no-media, unexpected
    /// stop/end, or rollovers.
    #[must_use]
    pub const fn recovery_adjusts_buffer(&self) -> bool {
        self.recovery_adjusts_buffer
    }

    pub fn on_event(&mut self, event: EngineEvent, now_ms: i64) -> EngineAction {
        // Giving up is final: settling a lost stream stops the
        // engine, and its late stop/error callbacks must not give
        // up again (one Stream Lost report per loss).
        if self.state == SessionState::Lost {
            return EngineAction::None;
        }
        match event {
            EngineEvent::Started => {
                if self.current.is_none() {
                    return EngineAction::None; // stale engine callback
                }
                self.state = SessionState::Playing;
                self.played = true;
                self.stall_since_ms = None;
                // Reaching Playing refills the rollover budget
                // (Python resets it on every Playing transition).
                self.rollovers = 0;
                EngineAction::None
            }
            EngineEvent::Stalled => self.recover_inner(now_ms, "stream stopped unexpectedly", true),
            EngineEvent::Ended => {
                if self.current.as_ref().is_some_and(|r| r.live) {
                    self.recover_inner(now_ms, "stream ended unexpectedly", false)
                } else {
                    self.state = SessionState::Ended;
                    EngineAction::None
                }
            }
            EngineEvent::Error(message) => self.recover_inner(now_ms, &message, true),
            EngineEvent::Stopped => {
                // Python: an unsolicited Stopped after playback
                // started restarts with no buffer adjustment. A
                // Stopped before start confirmation belongs to
                // the startup deadline, and a user stop already
                // cleared the current request.
                if self.played {
                    self.recover_inner(now_ms, "stream stopped unexpectedly", false)
                } else {
                    EngineAction::None
                }
            }
        }
    }

    /// Periodic drive (the desktop tick): the startup deadline,
    /// the no-media timeout, and prolonged post-start buffering.
    pub fn on_tick(&mut self, now_ms: i64) -> EngineAction {
        if self.current.is_none() || self.state == SessionState::Lost {
            return EngineAction::None;
        }
        if !self.played && self.state == SessionState::Opening {
            if now_ms - self.chosen_ms >= STARTUP_DEADLINE_MS {
                return self.give_up();
            }
            if now_ms - self.started_ms >= FIRST_START_TIMEOUT_MS {
                return self.recover_inner(now_ms, "no media received", false);
            }
        }
        if self.state == SessionState::Playing {
            if self.choppy_pending {
                self.choppy_pending = false;
                return self.recover_inner(now_ms, "detected choppy playback", true);
            }
            if let Some(since) = self.stall_since_ms {
                if now_ms - since >= STALL_LIMIT_MS {
                    return self.recover_inner(now_ms, "prolonged buffering", true);
                }
            }
        }
        EngineAction::None
    }

    /// An expected live TS ending (P04): reopen after the
    /// rollover delay on the rollover budget, never the failure
    /// budget, and never for a stream that has not played yet
    /// (a never-played ending is a failed open and belongs to
    /// ordinary recovery — the adapter routes it there when
    /// this returns `None`). Exhausting the rollover budget
    /// loses the stream. The caller passes only endings it has
    /// classified as expected TS rollovers. A lost session
    /// swallows the ending (`Some(None)`): giving up is final.
    pub fn note_rollover(&mut self, now_ms: i64) -> Option<EngineAction> {
        let request = self.current.clone()?;
        if self.state == SessionState::Lost {
            return Some(EngineAction::None);
        }
        if !request.live || !self.played {
            return None;
        }
        if self.rollovers >= MAX_ROLLOVERS {
            self.last_error = Some("stream ended unexpectedly".to_string());
            return Some(self.give_up());
        }
        self.rollovers += 1;
        self.started_ms = now_ms + ROLLOVER_DELAY_MS;
        self.stall_since_ms = None;
        self.state = SessionState::Opening;
        Some(EngineAction::Rollover(request, ROLLOVER_DELAY_MS))
    }

    /// Rollovers spent since playback last reached Playing.
    #[must_use]
    pub const fn rollovers(&self) -> u32 {
        self.rollovers
    }

    /// Whether this session has confirmed playback at least
    /// once for the current choice.
    #[must_use]
    pub const fn played_once(&self) -> bool {
        self.played
    }

    /// One bounded recovery step, shared by every failure trigger:
    /// the startup deadline is never extended, the budget resets
    /// only after two quiet minutes, and giving up is final.
    fn recover_inner(&mut self, now_ms: i64, reason: &str, adjust_buffer: bool) -> EngineAction {
        let Some(request) = self.current.clone() else {
            return EngineAction::None;
        };
        self.recovery_adjusts_buffer = adjust_buffer;
        self.last_error = Some(reason.to_string());
        if !self.played && now_ms - self.chosen_ms >= STARTUP_DEADLINE_MS {
            return self.give_up();
        }
        if let Some(last) = self.last_attempt_ms {
            if now_ms - last >= BUDGET_RESET_MS {
                self.attempts = 0;
            }
        }
        if self.attempts >= MAX_RECONNECTS {
            return self.give_up();
        }
        self.attempts += 1;
        self.last_attempt_ms = Some(now_ms);
        let delay = reconnect_delay_ms(self.attempts);
        self.started_ms = now_ms + delay;
        self.stall_since_ms = None;
        self.buffer_events.clear();
        self.choppy_pending = false;
        self.state = SessionState::Opening;
        EngineAction::Reconnect(request, delay)
    }

    fn give_up(&mut self) -> EngineAction {
        self.state = SessionState::Lost;
        EngineAction::Stop
    }

    /// The long form of a give-up (Python's Stream Lost dialog
    /// text), for the status details surface.
    #[must_use]
    pub fn lost_report(&self) -> Option<String> {
        if self.state != SessionState::Lost {
            return None;
        }
        let mut text = format!(
            "Stream disconnected after {} retries. The stream may be offline or experiencing issues.",
            self.attempts
        );
        if let Some(error) = &self.last_error {
            use std::fmt::Write as _;
            let _ = write!(text, "\n\nLast error: {error}");
        }
        text.push_str("\n\nPlease try another channel or try again later.");
        Some(text)
    }

    #[must_use]
    pub fn state(&self) -> &SessionState {
        &self.state
    }

    #[must_use]
    pub fn current(&self) -> Option<&PlaybackRequest> {
        self.current.as_ref()
    }

    /// Adjust volume by `delta` (Python: 2% arrow steps, 5% Ctrl steps),
    /// clamped 0..=200 (boost past 100, as in Python). Returns the new volume.
    pub fn adjust_volume(&mut self, delta: i32) -> i32 {
        self.volume = (self.volume + delta).clamp(0, 200);
        self.volume
    }

    #[must_use]
    pub const fn volume(&self) -> i32 {
        self.volume
    }

    /// Status text for announcements.
    #[must_use]
    pub fn announcement(&self) -> String {
        match &self.state {
            SessionState::Idle => "Stopped.".to_string(),
            SessionState::Opening => format!(
                "Opening {}.",
                self.current.as_ref().map_or("", |r| r.title.as_str())
            ),
            SessionState::Playing => format!(
                "Playing {}.",
                self.current.as_ref().map_or("", |r| r.title.as_str())
            ),
            SessionState::Paused => "Paused.".to_string(),
            SessionState::Ended => "Playback ended.".to_string(),
            SessionState::Failed(message) => format!("Playback failed: {message}"),
            SessionState::Lost => "Stream lost".to_string(),
        }
    }
}

/// The verdict of one guarded checkpoint (P16).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardVerdict {
    /// The engine has not reached the saved position yet: the
    /// old checkpoint stays untouched.
    Protected,
    /// Playback reached the saved position (within the 2 s
    /// window): checkpoints proceed normally from here.
    Confirmed,
    /// Sixty seconds of playback never reached the saved
    /// position: report the failure once; protection ends.
    Failed,
}

/// Resume-seek protection (P16, Python `_save_resume_checkpoint`):
/// after a resume is adopted, an early engine position (a
/// rejected or ignored seek) must not overwrite the useful
/// saved checkpoint through the ordinary early-position rules.
/// Armed when a non-retry play adopts a saved position; all
/// times are monotonic milliseconds.
#[derive(Clone, Debug)]
pub struct ResumeGuard {
    start_ms: i64,
    armed_ms: i64,
}

impl ResumeGuard {
    #[must_use]
    pub fn new(start_ms: i64, now_ms: i64) -> Self {
        Self {
            start_ms,
            armed_ms: now_ms,
        }
    }

    /// Judge one checkpoint at `position_ms`. Confirmation and
    /// failure both disarm the guard.
    pub fn on_checkpoint(&mut self, position_ms: i64, now_ms: i64) -> GuardVerdict {
        if self.start_ms == 0 {
            return GuardVerdict::Confirmed;
        }
        if position_ms >= self.start_ms - 2_000 {
            self.start_ms = 0;
            return GuardVerdict::Confirmed;
        }
        if now_ms - self.armed_ms > 60_000 {
            self.start_ms = 0;
            return GuardVerdict::Failed;
        }
        GuardVerdict::Protected
    }
}

/// Percent-decode a query component (Python's `parse_qsl`
/// decoding): `+` is a space, invalid escapes stay literal.
fn query_unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A bitrate estimate (Mbps) from the stream URL's query
/// hints only — no network (Python's
/// `_extract_bitrate_from_query`): the first `bitrate` or
/// `bandwidth` parameter wins, scaled by magnitude (raw
/// bits/s above 10,000, kbit/s above 500, Mbps as-is).
#[must_use]
pub fn bitrate_hint_from_url(url: &str) -> Option<f64> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    if query.is_empty() {
        return None;
    }
    for part in query.split('&') {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let key = query_unquote(key).to_lowercase();
        if !key.contains("bitrate") && !key.contains("bandwidth") {
            continue;
        }
        let Ok(numeric) = query_unquote(value).trim().parse::<f64>() else {
            continue;
        };
        if numeric > 10_000.0 {
            return Some(numeric / 1_000_000.0);
        }
        if numeric > 500.0 {
            return Some(numeric / 1_000.0);
        }
        if numeric > 0.0 {
            return Some(numeric);
        }
    }
    None
}

/// The player status line (Python's `_update_status_label`
/// format, audit N23): `{prefix} {buffer:.1}s buffer`
/// plus ` | ~{mbps:.1} Mbps` when a bitrate is known, the
/// always-present ` | Vol {volume}%`, ` | Muted` when muted, and
/// ` | Audio: {track}` when a track label is known. The whole line
/// is stripped, like Python's.
#[must_use]
pub fn player_status_line(
    prefix: &str,
    buffer_seconds: f64,
    bitrate_mbps: Option<f64>,
    volume: i32,
    audio_track: &str,
    muted: bool,
) -> String {
    use std::fmt::Write as _;
    let mut line = String::new();
    if !prefix.is_empty() {
        line.push_str(prefix);
        line.push(' ');
    }
    let _ = write!(line, "{buffer_seconds:.1}s buffer");
    if let Some(mbps) = bitrate_mbps {
        if mbps != 0.0 {
            let _ = write!(line, " | ~{mbps:.1} Mbps");
        }
    }
    let _ = write!(line, " | Vol {volume}%");
    if muted {
        line.push_str(" | Muted");
    }
    if !audio_track.is_empty() {
        let _ = write!(line, " | Audio: {audio_track}");
    }
    line.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap as Map;

    fn channel(url: &str) -> Channel {
        Channel {
            name: "Chan".to_string(),
            group: String::new(),
            url: url.to_string(),
            tvg_id: String::new(),
            tvg_name: String::new(),
            tvg_logo: String::new(),
            unknown_attributes: Map::new(),
        }
    }

    #[test]
    fn registry_proxy_parsing() {
        let plain = "    ProxyServer    REG_SZ    proxy.local:8080\r\n";
        assert_eq!(
            parse_registry_proxy(plain).as_deref(),
            Some("http://proxy.local:8080")
        );
        let per_protocol =
            "    ProxyServer    REG_SZ    http=proxy.local:8080;https=secure.local:8443\r\n";
        assert_eq!(
            parse_registry_proxy(per_protocol).as_deref(),
            Some("http://proxy.local:8080")
        );
        let schemed = "    ProxyServer    REG_SZ    http://proxy.local:8080\r\n";
        assert_eq!(
            parse_registry_proxy(schemed).as_deref(),
            Some("http://proxy.local:8080")
        );
        assert_eq!(parse_registry_proxy("no proxy here"), None);
    }

    #[test]
    fn pipe_modifiers_split_and_canonicalize() {
        let (url, headers) = split_stream_modifiers(
            "http://x/y.m3u8|User-Agent=My+Agent|http-referrer=http://ref/|X-Custom=v",
        );
        assert_eq!(url, "http://x/y.m3u8");
        assert_eq!(headers.get("User-Agent"), Some("My Agent"));
        assert_eq!(headers.get("Referer"), Some("http://ref/"));
        assert_eq!(headers.extra, vec!["X-Custom: v"]);
    }

    #[test]
    fn attribute_headers_win_over_pipe_modifiers() {
        let mut chan = channel("http://x/y|User-Agent=PipeAgent");
        chan.unknown_attributes
            .insert("http-user-agent".to_string(), "AttrAgent".to_string());
        let headers = StreamHeaders::for_channel(&chan);
        assert_eq!(headers.get("User-Agent"), Some("AttrAgent"));
        let request = PlaybackRequest::for_channel(&chan, None);
        assert_eq!(
            request.url, "http://x/y",
            "pipe tail never reaches the engine"
        );
    }

    #[test]
    fn candidate_tables_match_python() {
        // Windows: the full 32-player menu's located paths.
        assert_eq!(
            candidate_executables("PotPlayer", true, false)[0],
            r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe"
        );
        assert_eq!(candidate_executables("MPC", true, false).len(), 3);
        assert!(candidate_executables("Totem", true, false).is_empty());
        assert!(candidate_executables("Winamp", true, false)
            .iter()
            .any(|p| p.ends_with("winamp.exe")));
        // macOS: Python locates only six players there.
        assert_eq!(
            candidate_executables("QuickTime", false, true)[0],
            "/Applications/QuickTime Player.app/Contents/MacOS/QuickTime Player"
        );
        let mpv_macos = candidate_executables("MPV", false, true);
        for expected in [
            "mpv",
            "/opt/homebrew/bin/mpv",
            "/usr/local/bin/mpv",
            "/Applications/mpv.app/Contents/MacOS/mpv",
        ] {
            assert!(
                mpv_macos.iter().any(|candidate| candidate == expected),
                "macOS MPV candidates must include {expected}: {mpv_macos:?}"
            );
        }
        // Linux: bare commands; unconfigured players yield none.
        assert_eq!(
            candidate_executables("Celluloid", false, false),
            ["celluloid"]
        );
        assert_eq!(candidate_executables("MPC-BE", false, false), ["mpc-be"]);
        assert!(candidate_executables("MPC", false, false).is_empty());
        assert!(candidate_executables("Winamp", false, false).is_empty());
    }

    #[test]
    fn macos_mpv_resolution_order() {
        let home =
            std::env::temp_dir().join(format!("iptv-mpv-resolve-home-{}", std::process::id()));
        let home_bundle = home
            .join("Applications")
            .join("mpv.app")
            .join("Contents")
            .join("MacOS")
            .join("mpv");
        let none_lookup = |_: &str| None;
        let no_probe = |_: &Path| false;

        // A configured custom path is authoritative, even when it
        // does not exist and PATH would have answered.
        let resolved = resolve_mpv_with_probe(
            "/missing/custom/mpv",
            &home,
            &|name: &str| Some(PathBuf::from(format!("/path/{name}"))),
            &no_probe,
        );
        assert_eq!(resolved, Some(PathBuf::from("/missing/custom/mpv")));

        // PATH wins over every on-disk location.
        let resolved = resolve_mpv_with_probe(
            "",
            &home,
            &|_: &str| Some(PathBuf::from("/path/mpv")),
            &|_: &Path| true,
        );
        assert_eq!(resolved, Some(PathBuf::from("/path/mpv")));

        // Homebrew before /usr/local.
        let resolved = resolve_mpv_with_probe("", &home, &none_lookup, &|_: &Path| true);
        assert_eq!(resolved, Some(PathBuf::from("/opt/homebrew/bin/mpv")));

        // /usr/local when Homebrew is absent.
        let resolved = resolve_mpv_with_probe("", &home, &none_lookup, &|candidate: &Path| {
            candidate == Path::new("/usr/local/bin/mpv")
        });
        assert_eq!(resolved, Some(PathBuf::from("/usr/local/bin/mpv")));

        // The system bundle before the home bundle.
        let resolved = resolve_mpv_with_probe("", &home, &none_lookup, &|candidate: &Path| {
            candidate == Path::new("/Applications/mpv.app/Contents/MacOS/mpv")
                || candidate == home_bundle.as_path()
        });
        assert_eq!(
            resolved,
            Some(PathBuf::from("/Applications/mpv.app/Contents/MacOS/mpv"))
        );

        // The home bundle uses the injected home last.
        let resolved = resolve_mpv_with_probe("", &home, &none_lookup, &|candidate: &Path| {
            candidate == home_bundle.as_path()
        });
        assert_eq!(resolved, Some(home_bundle));

        // Nothing anywhere resolves to None.
        assert_eq!(
            resolve_mpv_with_probe("", &home, &none_lookup, &no_probe),
            None
        );

        // The public wrapper honours a custom path without probing.
        assert_eq!(
            resolve_mpv_executable("/missing/custom/mpv", &home, &none_lookup),
            Some(PathBuf::from("/missing/custom/mpv"))
        );
    }

    #[test]
    fn argv_shapes_match_python() {
        assert_eq!(
            external_argv("VLC", "vlc", "http://s", "ipc"),
            vec![
                "vlc",
                "--one-instance",
                "--one-instance-when-started-from-file",
                "http://s"
            ]
        );
        let mpv = external_argv("MPV", "mpv", "http://s", "/tmp/ipc");
        assert!(mpv[1].starts_with("--input-ipc-server=/tmp/ipc"));
        assert_eq!(
            external_argv("MPC", "mpc", "http://s", "ipc"),
            vec!["mpc", "http://s"]
        );
        assert_eq!(detect_from_path(r"C:\players\MpvPortable\mpv.exe"), "MPV");
        assert_eq!(detect_from_path("/usr/bin/mpc-hc"), "MPC");
    }

    #[test]
    fn launch_gate_debounces_same_stream_only() {
        let mut gate = LaunchGate::default();
        assert_eq!(gate.accept("VLC", "vlc", "http://s", 1_000), Some(1));
        assert_eq!(gate.accept("VLC", "vlc", "http://s", 1_500), None);
        assert_eq!(gate.accept("VLC", "vlc", "http://other", 1_600), Some(2));
        assert_eq!(gate.accept("VLC", "vlc", "http://s", 2_000), Some(3));
    }

    #[test]
    fn failed_plain_launch_can_be_retried_without_debounce() {
        // Python test_failed_plain_launch_can_be_retried_without_debounce
        // (PR #56): releasing the current generation frees the
        // retry; releasing a stale one does not.
        let mut gate = LaunchGate::default();
        let first = gate.accept("VLC", "vlc", "http://s", 1_000).expect("g1");
        gate.release(first);
        let second = gate.accept("VLC", "vlc", "http://s", 1_100).expect("g2");
        assert_eq!(gate.accept("VLC", "vlc", "http://s", 1_200), None);
        gate.release(first); // stale: the newer launch keeps its guard
        assert_eq!(gate.accept("VLC", "vlc", "http://s", 1_300), None);
        gate.release(second);
        assert!(gate.accept("VLC", "vlc", "http://s", 1_400).is_some());
    }

    #[test]
    fn session_reconnects_then_loses_and_vod_ends() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        assert!(request.live);
        assert!(matches!(session.play(request, 0), EngineAction::Load(_)));
        session.on_event(EngineEvent::Started, 100);
        let mut now = 1_000;
        for _ in 0..MAX_RECONNECTS {
            now += 5_000;
            assert!(matches!(
                session.on_event(EngineEvent::Stalled, now),
                EngineAction::Reconnect(_, _)
            ));
        }
        assert!(matches!(
            session.on_event(EngineEvent::Stalled, now + 5_000),
            EngineAction::Stop
        ));
        assert_eq!(session.state(), &SessionState::Lost);
        assert_eq!(session.announcement(), "Stream lost");
        let report = session.lost_report().expect("report");
        assert!(report.contains("Stream disconnected after 6 retries."));
        assert!(report.contains("Last error: stream stopped unexpectedly"));
        assert_eq!(session.adjust_volume(5), 105);
        assert_eq!(session.adjust_volume(500), 200);
        assert_eq!(session.adjust_volume(-250), 0);

        let mut vod = PlaybackSession::new();
        let movie = PlaybackRequest::for_channel(&channel("http://x/movie/1.mp4"), None);
        assert!(!movie.live);
        vod.play(movie, 0);
        vod.on_event(EngineEvent::Started, 100);
        assert!(matches!(
            vod.on_event(EngineEvent::Ended, 200),
            EngineAction::None
        ));
        assert_eq!(vod.state(), &SessionState::Ended);
    }

    #[test]
    fn lost_is_final_and_reports_once() {
        // Regression: settling a lost stream stops the engine, and
        // the engine's own stop/error callbacks fed back in gave up
        // again — one more Stream Lost dialog per callback.
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live/1.ts"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        let mut now = 1_000;
        for _ in 0..MAX_RECONNECTS {
            now += 5_000;
            session.on_event(EngineEvent::Stalled, now);
        }
        assert!(matches!(
            session.on_event(EngineEvent::Stalled, now + 5_000),
            EngineAction::Stop
        ));
        let generation = session.generation();
        for event in [
            EngineEvent::Stalled,
            EngineEvent::Ended,
            EngineEvent::Error("late".to_string()),
            EngineEvent::Started,
        ] {
            assert_eq!(session.on_event(event, now + 6_000), EngineAction::None);
        }
        assert_eq!(session.on_tick(now + 60_000), EngineAction::None);
        assert_eq!(session.note_rollover(now + 7_000), Some(EngineAction::None));
        assert_eq!(session.state(), &SessionState::Lost);
        assert_eq!(session.generation(), generation);
        assert!(session
            .lost_report()
            .expect("report")
            .contains("Last error: stream stopped unexpectedly"));
    }

    #[test]
    fn playing_is_reported_only_after_engine_confirmation() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        assert_eq!(session.state(), &SessionState::Opening);
        assert!(session.announcement().starts_with("Opening"));
        session.on_event(EngineEvent::Started, 500);
        assert_eq!(session.state(), &SessionState::Playing);
        assert!(session.announcement().starts_with("Playing"));
        // A stale Started after Stop must not resurrect playback.
        session.stop();
        session.on_event(EngineEvent::Started, 600);
        assert_eq!(session.state(), &SessionState::Idle);
    }

    #[test]
    fn startup_deadline_is_shared_and_retries_do_not_extend_it() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        // Errors at 5-second intervals consume the shared budget.
        for step in 1..=4 {
            assert!(matches!(
                session.on_event(EngineEvent::Error("boom".to_string()), step * 5_000),
                EngineAction::Reconnect(_, _)
            ));
        }
        assert_eq!(session.attempts(), 4);
        // At 30 s from the choice the session gives up even though
        // two attempts remain: retries never reset the deadline.
        assert!(matches!(session.on_tick(30_000), EngineAction::Stop));
        assert_eq!(session.state(), &SessionState::Lost);
        assert!(session
            .lost_report()
            .expect("report")
            .contains("Last error: boom"));
    }

    #[test]
    fn no_media_timeout_reconnects_then_the_deadline_loses() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        assert!(matches!(session.on_tick(24_999), EngineAction::None));
        assert!(matches!(
            session.on_tick(25_000),
            EngineAction::Reconnect(_, 400)
        ));
        assert!(matches!(session.on_tick(30_000), EngineAction::Stop));
        assert_eq!(session.state(), &SessionState::Lost);
    }

    #[test]
    fn stop_and_supersede_bump_the_generation() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request.clone(), 0);
        let first = session.generation();
        session.play(request, 1_000);
        assert!(session.generation() > first);
        let second = session.generation();
        session.stop();
        assert!(session.generation() > second);
    }

    #[test]
    fn reconnect_backoff_matches_python() {
        let delays: Vec<i64> = (1..=6).map(reconnect_delay_ms).collect();
        assert_eq!(delays, vec![400, 2_000, 4_000, 8_000, 8_000, 8_000]);
    }

    #[test]
    fn prolonged_buffering_reconnects_and_quiet_resets_the_budget() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        session.note_buffering(true, 1_000);
        assert!(matches!(session.on_tick(10_999), EngineAction::None));
        assert!(matches!(
            session.on_tick(11_000),
            EngineAction::Reconnect(_, _)
        ));
        session.on_event(EngineEvent::Started, 12_000);
        // Two quiet minutes between failures reset the budget.
        let mut now = 12_000;
        for _ in 0..MAX_RECONNECTS + 2 {
            now += BUDGET_RESET_MS + 1_000;
            session.on_event(EngineEvent::Started, now);
            assert!(matches!(
                session.on_event(EngineEvent::Stalled, now + 10),
                EngineAction::Reconnect(_, _)
            ));
        }
    }

    #[test]
    fn four_short_stalls_in_a_minute_recover_once_with_adjustment() {
        // Python's choppy cluster: episodes of at least 1.25 s,
        // four inside 60 s, recover with buffer adjustment.
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        let mut now = 1_000;
        for episode in 0..4 {
            session.note_buffering(true, now);
            session.note_buffering(false, now + 2_000);
            if episode < 3 {
                assert!(matches!(session.on_tick(now + 2_100), EngineAction::None));
            }
            now += 10_000;
        }
        assert!(matches!(
            session.on_tick(now),
            EngineAction::Reconnect(_, _)
        ));
        assert!(session.recovery_adjusts_buffer());
        // The recovery consumed the cluster: no second recovery.
        session.on_event(EngineEvent::Started, now + 1_000);
        assert!(matches!(session.on_tick(now + 2_000), EngineAction::None));
    }

    #[test]
    fn short_episodes_under_the_minimum_do_not_cluster() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        let mut now = 1_000;
        for _ in 0..6 {
            session.note_buffering(true, now);
            session.note_buffering(false, now + 1_000);
            now += 5_000;
        }
        assert!(matches!(session.on_tick(now), EngineAction::None));
    }

    #[test]
    fn prolonged_buffering_recovery_adjusts_the_buffer() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        session.note_buffering(true, 1_000);
        assert!(matches!(
            session.on_tick(11_000),
            EngineAction::Reconnect(_, _)
        ));
        assert!(session.recovery_adjusts_buffer());
    }

    #[test]
    fn unexpected_stop_recovers_without_buffer_adjustment() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        assert!(matches!(
            session.on_event(EngineEvent::Stopped, 5_000),
            EngineAction::Reconnect(_, _)
        ));
        assert!(!session.recovery_adjusts_buffer());
    }

    #[test]
    fn stopped_before_start_and_user_stop_do_not_recover() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live"), None);
        session.play(request.clone(), 0);
        // Before start confirmation the startup deadline owns it.
        assert_eq!(
            session.on_event(EngineEvent::Stopped, 5_000),
            EngineAction::None
        );
        session.on_event(EngineEvent::Started, 6_000);
        // A user stop clears the request; a late Stopped is inert.
        session.stop();
        assert_eq!(
            session.on_event(EngineEvent::Stopped, 7_000),
            EngineAction::None
        );
    }

    #[test]
    fn no_media_and_rollover_never_adjust_the_buffer() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live/1.ts"), None);
        session.play(request, 0);
        assert!(matches!(
            session.on_tick(25_000),
            EngineAction::Reconnect(_, _)
        ));
        assert!(!session.recovery_adjusts_buffer());

        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live/1.ts"), None);
        session.play(request, 0);
        session.on_event(EngineEvent::Started, 100);
        assert!(matches!(
            session.note_rollover(5_000),
            Some(EngineAction::Rollover(_, _))
        ));
        assert!(!session.recovery_adjusts_buffer());
    }

    #[test]
    fn resume_guard_protects_until_the_seek_is_confirmed() {
        // A rejected seek leaves the engine near zero: every
        // checkpoint is suppressed, so the saved position is
        // never overwritten by the early-position rules.
        let mut guard = ResumeGuard::new(900_000, 1_000);
        assert_eq!(guard.on_checkpoint(0, 2_000), GuardVerdict::Protected);
        assert_eq!(guard.on_checkpoint(5_000, 30_000), GuardVerdict::Protected);
        // Within 2 s before the target counts as restored, and
        // the guard disarms.
        assert_eq!(
            guard.on_checkpoint(898_500, 31_000),
            GuardVerdict::Confirmed
        );
        assert_eq!(guard.on_checkpoint(0, 32_000), GuardVerdict::Confirmed);
        // Unconfirmed after 60 s: one failure verdict, then the
        // guard is done.
        let mut guard = ResumeGuard::new(900_000, 1_000);
        assert_eq!(guard.on_checkpoint(0, 61_500), GuardVerdict::Failed);
        assert_eq!(guard.on_checkpoint(0, 62_000), GuardVerdict::Confirmed);
    }

    #[test]
    fn fallback_stop_withholds_until_playback_is_confirmed() {
        use super::{fallback_stop, FallbackStop};
        // The withholding guard (issues #129, #137): a Stopped
        // report before confirmation — even at the very end of
        // the item's reported length — must not reach the
        // session. Inverting this assertion is the regression
        // this test exists to catch.
        assert_eq!(fallback_stop(false, false), FallbackStop::Withhold);
        assert_eq!(fallback_stop(false, true), FallbackStop::Withhold);
        assert_eq!(fallback_stop(true, true), FallbackStop::Ended);
        assert_eq!(fallback_stop(true, false), FallbackStop::Stalled);
    }

    #[test]
    fn cache_plan_quick_starts_live_and_grows_the_base_on_recovery() {
        let settings = InternalPlayerSettings {
            buffer_seconds: 25.0,
            max_buffer_seconds: 30.0,
            variant_max_mbps: 0.0,
        };
        let mut plan = CachePlan::new(&settings);
        // Initial live play: half-second quick start.
        assert_eq!(plan.cache_ms(true, false, false), 500);
        // On-demand content always uses the saved base.
        assert_eq!(plan.cache_ms(false, false, false), 25_000);
        assert_eq!(plan.cache_ms(false, true, false), 25_000);
        // A live failure retry uses the (grown) base, not 500.
        assert_eq!(plan.cache_ms(true, true, false), 25_000);
        plan.grow(false, true);
        assert_eq!(plan.cache_ms(true, true, false), 26_000);
        // Rollover retries return to the quick start.
        assert_eq!(plan.cache_ms(true, true, true), 500);
        // Growth caps at the saved maximum.
        for _ in 0..10 {
            plan.grow(false, true);
        }
        assert_eq!(plan.base_ms(), 30_000);
        // Dispatcharr live never grows; Dispatcharr on-demand does.
        plan.reset();
        plan.grow(true, true);
        assert_eq!(plan.base_ms(), 25_000);
        plan.grow(true, false);
        assert_eq!(plan.base_ms(), 26_000);
        // A new choice resets the base to the saved opening value.
        plan.reset();
        assert_eq!(plan.base_ms(), 25_000);
    }

    #[test]
    fn live_ts_detection_matches_python() {
        assert!(looks_like_live_ts(
            "http://host/live/user/pass/12345.ts",
            true
        ));
        assert!(looks_like_live_ts("http://host/user/pass/12345.ts", true));
        assert!(!looks_like_live_ts("http://host/user/pass/12345.ts", false));
        // Segment-before-last numeric form.
        assert!(looks_like_live_ts("http://host/live/998877/seg.ts", true));
        // Never for timeshift / movie / series / archive URLs.
        assert!(!looks_like_live_ts(
            "http://host/timeshift/user/pass/60/2024-01-01/12345.ts",
            true
        ));
        assert!(!looks_like_live_ts(
            "http://host/movie/user/pass/12345.ts",
            true
        ));
        assert!(!looks_like_live_ts(
            "http://host/series/user/pass/12345.ts",
            true
        ));
        // Content-detected extensionless TS (Dispatcharr style).
        assert!(looks_like_live_ts("http://host/play/12345", true));
        assert!(looks_like_live_ts("http://host/live/12345", true));
        // An ordinary VOD file is not a rollover.
        assert!(!looks_like_live_ts("http://host/movie.mp4", true));
    }

    #[test]
    fn rollovers_use_their_own_budget_and_refill_on_playing() {
        let mut session = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live/12345.ts"), None);
        session.play(request, 0);
        // Never played: not a rollover (failed open instead).
        assert!(session.note_rollover(100).is_none());
        session.on_event(EngineEvent::Started, 200);
        // Seven segment endings: six roll over at 200 ms without
        // touching the failure budget; the seventh loses.
        for index in 0..MAX_ROLLOVERS {
            let now = 1_000 + i64::from(index) * 1_000;
            assert!(
                matches!(
                    session.note_rollover(now),
                    Some(EngineAction::Rollover(_, ROLLOVER_DELAY_MS))
                ),
                "rollover {} must reopen",
                index + 1
            );
            assert_eq!(session.attempts(), 0, "failure budget untouched");
        }
        assert!(matches!(
            session.note_rollover(20_000),
            Some(EngineAction::Stop)
        ));
        assert_eq!(session.state(), &SessionState::Lost);
        // Reaching Playing refills the rollover budget.
        let mut again = PlaybackSession::new();
        let request = PlaybackRequest::for_channel(&channel("http://live/12345.ts"), None);
        again.play(request, 0);
        again.on_event(EngineEvent::Started, 100);
        assert!(again.note_rollover(200).is_some());
        again.on_event(EngineEvent::Started, 500);
        assert_eq!(again.rollovers(), 0);
    }

    #[test]
    fn audio_only_hint_reads_the_radio_attribute_first() {
        let mut attrs = Map::new();
        attrs.insert("radio".to_string(), "true".to_string());
        attrs.insert("media-type".to_string(), "video".to_string());
        assert!(audio_only_hint(&attrs), "radio=true is authoritative");
        attrs.insert("radio".to_string(), "false".to_string());
        assert!(!audio_only_hint(&attrs), "radio=false marks video");
        attrs.remove("radio");
        attrs.insert("media-type".to_string(), "audio".to_string());
        assert!(audio_only_hint(&attrs));
        attrs.insert("tvg-type".to_string(), "tv".to_string());
        assert!(audio_only_hint(&attrs), "first recognized key decides");
        attrs.clear();
        assert!(!audio_only_hint(&attrs));
    }

    #[test]
    fn freeze_watchdog_detects_frozen_counters_after_grace() {
        let base = AvCounters {
            read_bytes: 1_000,
            decoded_video: 10,
            displayed_pictures: 10,
            decoded_audio: 20,
            played_abuffers: 20,
        };
        let mut watch = FreezeWatchdog::new(false, true);
        // First sample only baselines.
        assert!(!watch.sample(Some(base), None, true, 0, 0, 25_000));
        // Progressing samples arm the watchdog (grace is 37 s).
        let mut progressed = base;
        progressed.decoded_video += 5;
        progressed.displayed_pictures += 5;
        progressed.decoded_audio += 5;
        progressed.played_abuffers += 5;
        assert!(!watch.sample(Some(progressed), None, true, 500, 0, 25_000));
        let mut progressed2 = progressed;
        progressed2.decoded_video += 5;
        progressed2.displayed_pictures += 5;
        progressed2.decoded_audio += 5;
        progressed2.played_abuffers += 5;
        assert!(!watch.sample(Some(progressed2), None, true, 1_000, 0, 25_000));
        // Frozen inside the grace: no verdict.
        assert!(!watch.sample(Some(progressed2), None, true, 20_000, 0, 25_000));
        // Frozen past grace + 10 s stall threshold: stall.
        assert!(watch.sample(Some(progressed2), None, true, 37_500, 0, 25_000));
        let progressed = progressed2;
        // It fires once; the watchdog reset itself.
        assert!(!watch.sample(Some(progressed), None, true, 60_000, 0, 25_000));
    }

    #[test]
    fn freeze_watchdog_never_arms_video_for_radio_or_hidden_video() {
        let base = AvCounters {
            decoded_video: 2,
            displayed_pictures: 2,
            ..AvCounters::default()
        };
        // Radio: cover art decodes twice then freezes; the audio
        // group never progresses either, so nothing arms.
        let mut radio = FreezeWatchdog::new(true, true);
        assert!(!radio.sample(Some(base), None, true, 0, 0, 0));
        let mut art = base;
        art.decoded_video += 1;
        art.displayed_pictures += 1;
        assert!(!radio.sample(Some(art), None, true, 500, 0, 0));
        assert!(!radio.sample(Some(art), None, true, 1_000, 0, 0));
        assert!(!radio.sample(Some(art), None, true, 120_000, 0, 0));
        // A counter reset counts as progress, never as a stall.
        let mut watch = FreezeWatchdog::new(false, true);
        let big = AvCounters {
            decoded_video: 900,
            displayed_pictures: 900,
            decoded_audio: 900,
            played_abuffers: 900,
            ..AvCounters::default()
        };
        assert!(!watch.sample(Some(big), None, true, 0, 0, 0));
        assert!(!watch.sample(Some(big), None, true, 500, 0, 0));
        assert!(!watch.sample(Some(big), None, true, 1_000, 0, 0));
        let wrapped = AvCounters::default();
        assert!(!watch.sample(Some(wrapped), None, true, 30_000, 0, 0));
        assert!(!watch.sample(Some(wrapped), None, true, 39_000, 0, 0));
    }

    #[test]
    fn freeze_watchdog_clock_fallback_rebaselines_on_timestamp_resets() {
        let mut watch = FreezeWatchdog::new(false, true);
        assert!(!watch.sample(None, Some(10_000), true, 0, 0, 0));
        assert!(!watch.sample(None, Some(11_000), true, 1_000, 0, 0));
        // Frozen position past the stall window: stall.
        assert!(watch.sample(None, Some(11_100), true, 13_500, 0, 0));
        // A backwards jump is a discontinuity, not a stall.
        let mut watch = FreezeWatchdog::new(false, true);
        assert!(!watch.sample(None, Some(50_000), true, 0, 0, 0));
        assert!(!watch.sample(None, Some(51_000), true, 1_000, 0, 0));
        assert!(!watch.sample(None, Some(2_000), true, 30_000, 0, 0));
        assert!(!watch.sample(None, Some(2_100), true, 35_000, 0, 0));
        // Leaving Playing clears all evidence.
        watch.sample(None, Some(2_100), false, 36_000, 0, 0);
        assert!(!watch.sample(None, Some(2_100), true, 90_000, 0, 0));
    }

    #[test]
    fn start_cache_is_half_second_to_saved_buffer() {
        let cache = start_cache(&InternalPlayerSettings {
            buffer_seconds: 25.0,
            max_buffer_seconds: 30.0,
            variant_max_mbps: 0.0,
        });
        assert_eq!(cache.initial_ms, 500);
        assert_eq!(cache.target_ms, 25_000);
    }

    #[test]
    fn bitrate_hint_scales_by_magnitude() {
        assert_eq!(
            bitrate_hint_from_url("http://h/s?bitrate=8000000"),
            Some(8.0)
        );
        assert_eq!(
            bitrate_hint_from_url("http://h/s?bandwidth=2500"),
            Some(2.5)
        );
        assert_eq!(bitrate_hint_from_url("http://h/s?bitrate=12"), Some(12.0));
        // The first matching key wins; junk values are skipped.
        assert_eq!(
            bitrate_hint_from_url("http://h/s?bitrate=abc&bandwidth=4000000"),
            Some(4.0)
        );
        assert_eq!(bitrate_hint_from_url("http://h/s?token=9"), None);
        assert_eq!(bitrate_hint_from_url("http://h/s"), None);
        assert_eq!(bitrate_hint_from_url("http://h/s?bitrate=0"), None);
    }

    #[test]
    fn status_line_matches_python_format() {
        assert_eq!(
            player_status_line("Audio: English", 25.0, Some(8.0), 40, "English", false),
            "Audio: English 25.0s buffer | ~8.0 Mbps | Vol 40% | Audio: English"
        );
        // No prefix, no bitrate, no track: buffer and Vol only.
        assert_eq!(
            player_status_line("", 0.5, None, 100, "", false),
            "0.5s buffer | Vol 100%"
        );
        // A zero bitrate omits the segment, like Python's
        // truthiness check.
        assert_eq!(
            player_status_line("Reconnecting...", 25.0, Some(0.0), 40, "", false),
            "Reconnecting... 25.0s buffer | Vol 40%"
        );
        // Muted rides the volume segment, before the track, as in
        // Python's `_update_status_label`.
        assert_eq!(
            player_status_line("", 0.5, None, 40, "English", true),
            "0.5s buffer | Vol 40% | Muted | Audio: English"
        );
    }
}
