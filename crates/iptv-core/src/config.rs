//! Persistent configuration, porting the Python `options.py` contract.
//!
//! The on-disk format is the Python one: a JSON object in `iptvclient.conf`.
//! Loading never fails the caller: an unreadable or wrong-shaped file is
//! copied to `<name>.corrupt`, the next candidate is tried, and defaults are
//! the last resort. Normalization clamps hand-edited values instead of
//! crashing startup, exactly as the reference does. Unknown keys survive a
//! load/save round trip untouched.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

pub const CONFIG_FILE_NAME: &str = "iptvclient.conf";
pub const APP_DATA_DIR_NAME: &str = "AccessibleIPTVClient";
pub const DEFAULT_BUFFER_SECONDS: f64 = 25.0;
pub const DEFAULT_MAX_BUFFER_SECONDS: f64 = 30.0;
pub const DEFAULT_RECORDING_FORMAT: &str = "provider_mkv";

const RECORDING_FORMATS: [&str; 10] = [
    "provider_mkv",
    "provider_mp4",
    "x264_mkv",
    "x264_mp4",
    "provider_mka",
    "audio_mp3_v0",
    "audio_flac",
    "audio_wav",
    "audio_aac_m4a",
    "audio_opus",
];

/// The Python default key set (`options.load_config`).
fn defaults() -> Map<String, Value> {
    let mut map = Map::new();
    let mut put = |key: &str, value: Value| {
        map.insert(key.to_string(), value);
    };
    put("playlists", json!([]));
    put("epgs", json!([]));
    put("media_player", json!("Built-in Player"));
    put("custom_player_path", json!(""));
    put(
        "internal_player_buffer_seconds",
        json!(DEFAULT_BUFFER_SECONDS),
    );
    put(
        "internal_player_max_buffer_seconds",
        json!(DEFAULT_MAX_BUFFER_SECONDS),
    );
    put("internal_player_variant_max_mbps", json!(0.0));
    put("minimize_to_tray", json!(false));
    put("auto_check_updates", json!(true));
    put("epg_enabled", json!(true));
    put("use_playlist_epg", json!(true));
    put("epg_auto_import_interval_hours", json!(6.0));
    put("show_player_on_enter", json!(true));
    put("show_channel_url", json!(true));
    put("language", json!("auto"));
    put("recordings_dir", json!(""));
    put("recording_format", json!(DEFAULT_RECORDING_FORMAT));
    put("recording_format_audio", json!("audio_mp3_v0"));
    put("recording_format_video", json!(DEFAULT_RECORDING_FORMAT));
    put("recording_pre_padding_minutes", json!(0));
    put("recording_post_padding_minutes", json!(2));
    put("shutdown_after_recordings", json!(false));
    put("prevent_sleep_while_recording", json!(true));
    put("wake_for_recordings", json!(false));
    put("auto_next_episode", json!(false));
    put("notify_reminder_guide_changes", json!(false));
    put("favorites", json!([]));
    put("recent_channels", json!([]));
    put("live_buffer_enabled", json!(false));
    put("live_buffer_seconds", json!(600));
    put("live_buffer_mib", json!(512));
    put("sleep_fade_seconds", json!(5));
    put("announcement_level", json!(2));
    put("shortcuts", json!({}));
    put("preferred_audio_tracks", json!([]));
    put("prefer_audio_description", json!(false));
    put("last_audio_track", json!(""));
    put("channel_audio_tracks", json!({}));
    put("channel_audio_track_indices", json!({}));
    map
}

/// The per-event announcement categories (Python's
/// `ANNOUNCE_EVENT_CATEGORIES` in options.py), in menu order.
pub const ANNOUNCE_EVENT_CATEGORIES: [&str; 3] = ["playback", "subtitles", "guide"];

/// Python truthiness for a JSON value (`bool(value)`): only
/// null, false, zero, and empty string/array/object are false.
#[must_use]
pub fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `coerce_bool`: booleans pass through, numbers are truthy-tested,
/// and the strings 1/true/yes/on and 0/false/no/off/"" are recognized.
#[must_use]
pub fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" | "" => false,
            _ => default,
        },
        _ => default,
    }
}

/// Python `coerce_string_list`: a bare string splits on commas; containers
/// and nulls drop out; remaining items stringify, trim, and dedupe in order.
#[must_use]
pub fn coerce_string_list(value: Option<&Value>) -> Vec<String> {
    let items: Vec<&Value> = match value {
        Some(Value::String(text)) => {
            return normalize_texts(text.split(',').map(str::to_string));
        }
        Some(Value::Array(items)) => items.iter().collect(),
        _ => return Vec::new(),
    };
    let texts = items.into_iter().filter_map(|item| match item {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    });
    normalize_texts(texts)
}

/// PR #50's persisted source-list form: from a list, only the
/// string entries survive (trimmed, non-empty, de-duplicated,
/// in order) — numbers, booleans and records are dropped, not
/// stringified. A bare string keeps the legacy comma split; any
/// other container becomes an empty list.
fn normalize_source_strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => {
            let texts = items.iter().filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                _ => None,
            });
            normalize_texts(texts)
        }
        _ => coerce_string_list(value),
    }
}

fn normalize_texts(texts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for text in texts {
        let text = text.trim().to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push(text);
        }
    }
    out
}

fn coerce_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

// Python coerces with int(float(value)), which truncates; the clamp right
// after bounds the result, and Rust float-to-int casts saturate safely.
#[allow(clippy::cast_possible_truncation)]
fn coerce_minutes(value: Option<&Value>, default: i64) -> i64 {
    coerce_f64(value)
        .map_or(default, |n| n as i64)
        .clamp(0, 180)
}

fn normalize_recording_format(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) if RECORDING_FORMATS.contains(&text.as_str()) => text.clone(),
        _ => DEFAULT_RECORDING_FORMAT.to_string(),
    }
}

/// The clamped internal-player buffering triple.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InternalPlayerSettings {
    pub buffer_seconds: f64,
    pub max_buffer_seconds: f64,
    pub variant_max_mbps: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    values: Map<String, Value>,
}

impl Config {
    /// Defaults, normalized.
    #[must_use]
    pub fn new() -> Self {
        let mut config = Self { values: defaults() };
        config.normalize();
        config
    }

    /// A loaded JSON object, or `None` when it is not an object at all
    /// (Python treats that as unreadable, same as a parse error).
    #[must_use]
    pub fn from_json(value: Value) -> Option<Self> {
        let Value::Object(values) = value else {
            return None;
        };
        let mut config = Self { values };
        config.normalize();
        Some(config)
    }

    /// Fill missing defaults and clamp every normalized key, in place.
    pub fn normalize(&mut self) {
        for (key, value) in defaults() {
            if key == "recording_format_audio" || key == "recording_format_video" {
                continue; // seeded by the migration below, as in Python
            }
            self.values.entry(key).or_insert(value);
        }
        let format = normalize_recording_format(self.values.get("recording_format"));
        self.values
            .insert("recording_format".to_string(), json!(format));
        // migrate_recording_format_prefs: per-media keys seed from the
        // legacy single format when absent; audio keeps its own default.
        self.values
            .entry("recording_format_video".to_string())
            .or_insert_with(|| json!(format));
        self.values
            .entry("recording_format_audio".to_string())
            .or_insert_with(|| json!("audio_mp3_v0"));
        for key in ["recording_format_audio", "recording_format_video"] {
            let normalized = normalize_recording_format(self.values.get(key));
            self.values.insert(key.to_string(), json!(normalized));
        }
        let pre = coerce_minutes(self.values.get("recording_pre_padding_minutes"), 0);
        let post = coerce_minutes(self.values.get("recording_post_padding_minutes"), 2);
        self.values
            .insert("recording_pre_padding_minutes".to_string(), json!(pre));
        self.values
            .insert("recording_post_padding_minutes".to_string(), json!(post));
        for key in ["favorites", "preferred_audio_tracks"] {
            let list = coerce_string_list(self.values.get(key));
            self.values.insert(key.to_string(), json!(list));
        }
        // Named favourite lists normalize at load, as Python's
        // options.py does for `favorite_collections`.
        let collections =
            crate::favorite_collections::normalize(self.values.get("favorite_collections"));
        self.values.insert(
            "favorite_collections".to_string(),
            Value::Array(
                collections
                    .iter()
                    .map(crate::favorite_collections::FavList::to_value)
                    .collect(),
            ),
        );
        self.normalize_source_lists();
        for key in ["prefer_audio_description", "shutdown_after_recordings"] {
            let flag = coerce_bool(self.values.get(key), false);
            self.values.insert(key.to_string(), json!(flag));
        }
        // Python `normalize_config`: recording power stays
        // on by default, waking for scheduled recordings off.
        let flag = coerce_bool(self.values.get("prevent_sleep_while_recording"), true);
        self.values
            .insert("prevent_sleep_while_recording".to_string(), json!(flag));
        let flag = coerce_bool(self.values.get("wake_for_recordings"), false);
        self.values
            .insert("wake_for_recordings".to_string(), json!(flag));
        // Python `options.normalize_config`: automatically
        // playing the next episode is off by default.
        let flag = coerce_bool(self.values.get("auto_next_episode"), false);
        self.values
            .insert("auto_next_episode".to_string(), json!(flag));
        // Python `options.normalize_config` (PR #44): telling the
        // user when the guide moves a reminded programme is off
        // by default.
        let flag = coerce_bool(self.values.get("notify_reminder_guide_changes"), false);
        self.values
            .insert("notify_reminder_guide_changes".to_string(), json!(flag));
        // Truncation is the Python int() behavior; clamped to 0..=3 below.
        // PR #50: a non-finite value (JSON 1e309 parses to infinity)
        // makes Python's int() raise OverflowError, which its loader
        // recovers as the default level, the rest of the config
        // untouched — a saturating cast would silently land on 3 or 0.
        #[allow(clippy::cast_possible_truncation)]
        let level = coerce_f64(self.values.get("announcement_level"))
            .filter(|n| n.is_finite())
            .map_or(2, |n| n as i64);
        self.values
            .insert("announcement_level".to_string(), json!(level.clamp(0, 3)));
        // Per-event announcement switches (Python
        // `normalize_announce_events`): one bool per known
        // category; missing or malformed values fall back to
        // every category on.
        let raw_events = self.values.get("announce_events");
        let events: serde_json::Map<String, Value> = ANNOUNCE_EVENT_CATEGORIES
            .iter()
            .map(|category| {
                let enabled = raw_events
                    .and_then(Value::as_object)
                    .and_then(|map| map.get(*category))
                    .is_none_or(python_truthy);
                ((*category).to_string(), json!(enabled))
            })
            .collect();
        self.values
            .insert("announce_events".to_string(), Value::Object(events));
        let settings = self.internal_player_settings();
        self.values.insert(
            "internal_player_buffer_seconds".to_string(),
            json!(settings.buffer_seconds),
        );
        self.values.insert(
            "internal_player_max_buffer_seconds".to_string(),
            json!(settings.max_buffer_seconds),
        );
        self.values.insert(
            "internal_player_variant_max_mbps".to_string(),
            json!(settings.variant_max_mbps),
        );
        // Python's options load normalizes the named-bookmark
        // store in place (M3), so a hand-edited or Python-written
        // store is validated identically in both programs.
        let bookmarks = crate::named_bookmarks::normalize(
            self.values
                .get("named_playback_bookmarks")
                .unwrap_or(&Value::Null),
        );
        self.values.insert(
            "named_playback_bookmarks".to_string(),
            crate::named_bookmarks::to_value(&bookmarks),
        );
    }

    /// True unless the per-event switches explicitly turn the
    /// category off (Python `announce_event_enabled`): a
    /// missing or malformed map, or a missing category, is on.
    #[must_use]
    pub fn announce_event_enabled(&self, category: &str) -> bool {
        self.values
            .get("announce_events")
            .and_then(Value::as_object)
            .and_then(|map| map.get(category))
            .is_none_or(python_truthy)
    }

    /// Python `_apply_internal_player_bounds`, including the legacy
    /// max == 18 default migrating to 30 so the live cushion has room.
    #[must_use]
    pub fn internal_player_settings(&self) -> InternalPlayerSettings {
        let mut max = coerce_f64(self.values.get("internal_player_max_buffer_seconds"))
            .unwrap_or(DEFAULT_MAX_BUFFER_SECONDS);
        if max <= 0.0 || (max - 18.0).abs() < f64::EPSILON {
            max = DEFAULT_MAX_BUFFER_SECONDS;
        }
        max = max.min(300.0);
        let mut base = coerce_f64(self.values.get("internal_player_buffer_seconds"))
            .unwrap_or(DEFAULT_BUFFER_SECONDS);
        if base <= 0.0 {
            base = DEFAULT_BUFFER_SECONDS;
        }
        if base > max {
            base = max;
        }
        let mut variant =
            coerce_f64(self.values.get("internal_player_variant_max_mbps")).unwrap_or(0.0);
        variant = if variant <= 0.0 {
            0.0
        } else {
            variant.clamp(0.25, 500.0)
        };
        InternalPlayerSettings {
            buffer_seconds: base,
            max_buffer_seconds: max,
            variant_max_mbps: variant,
        }
    }

    /// The persisted source lists keep only their valid entries
    /// (Python's `_normalize_source_lists`, PR #50), on load and
    /// save alike — `normalize` runs in both. Guide sources are
    /// strings in both spellings (Python's `epgs` and this port's
    /// legacy `epg_urls`, audit E01); non-string entries drop
    /// instead of being stringified, and a bare comma string
    /// keeps the legacy split. `playlists` entries are non-empty
    /// strings and provider records (objects); anything else
    /// drops, order preserved, and a container that is not a
    /// list becomes an empty list. A bare string keeps the
    /// legacy read in the app's `configured_entries`.
    fn normalize_source_lists(&mut self) {
        for key in ["epgs", "epg_urls"] {
            let list = normalize_source_strings(self.values.get(key));
            self.values.insert(key.to_string(), json!(list));
        }
        match self.values.get("playlists") {
            Some(Value::Array(entries)) => {
                let kept: Vec<Value> = entries
                    .iter()
                    .filter(|entry| match entry {
                        Value::String(text) => !text.is_empty(),
                        Value::Object(map) => !map.is_empty(),
                        _ => false,
                    })
                    .cloned()
                    .collect();
                self.values.insert("playlists".to_string(), json!(kept));
            }
            Some(Value::String(_)) | None => {}
            Some(_) => {
                self.values.insert("playlists".to_string(), json!([]));
            }
        }
    }

    #[must_use]
    pub fn favorites(&self) -> Vec<String> {
        coerce_string_list(self.values.get("favorites"))
    }

    pub fn set_favorites(&mut self, keys: Vec<String>) {
        let list = normalize_texts(keys);
        self.values.insert("favorites".to_string(), json!(list));
    }

    #[must_use]
    pub fn string_list(&self, key: &str) -> Vec<String> {
        coerce_string_list(self.values.get(key))
    }

    #[must_use]
    pub fn bool_or(&self, key: &str, default: bool) -> bool {
        coerce_bool(self.values.get(key), default)
    }

    #[must_use]
    pub fn f64_or(&self, key: &str, default: f64) -> f64 {
        coerce_f64(self.values.get(key)).unwrap_or(default)
    }

    #[must_use]
    pub fn string_or(&self, key: &str, default: &str) -> String {
        match self.values.get(key) {
            Some(Value::String(text)) => text.clone(),
            _ => default.to_string(),
        }
    }

    #[must_use]
    pub fn raw(&self) -> &Map<String, Value> {
        &self.values
    }

    /// Set an arbitrary key (used by features that own a config section,
    /// such as resume positions). Normalization never removes unknown keys.
    pub fn set_value(&mut self, key: &str, value: Value) {
        self.values.insert(key.to_string(), value);
    }

    /// Remove an arbitrary key (the revert path of a checked save).
    pub fn remove_value(&mut self, key: &str) {
        self.values.remove(key);
    }

    #[must_use]
    pub fn value(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// Pretty JSON exactly as a save would write it.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string_pretty(&Value::Object(self.values.clone()))
            .unwrap_or_else(|_| "{}".to_string())
    }

    /// Atomic save: unique temp file in the same directory, fsync, rename.
    /// Normalizes first, as Python's `save_config` does.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the directory cannot be created, the temp
    /// file cannot be written or synced, or the rename fails.
    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        self.normalize();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let name = path.file_name().map_or_else(
            || CONFIG_FILE_NAME.to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let temp = dir.join(format!(".{name}.{stamp}.tmp"));
        let result = (|| {
            fs::write(&temp, self.to_json_string())?;
            fs::OpenOptions::new().write(true).open(&temp)?.sync_all()?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// The outcome of a candidate scan: where saves go, and which unreadable
/// files were preserved as `.corrupt` copies along the way.
#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    pub path: PathBuf,
    pub recovered: Vec<PathBuf>,
}

/// Parse config JSON the way Python's `json` module does: a
/// number beyond the f64 range (1e309) is infinity there, while
/// `serde_json` refuses the whole document — which would condemn
/// an otherwise good config to the `.corrupt` path (PR #50).
/// On a strict-parse failure, retry once with each overflowing
/// number literal quoted as a string: the coercion helpers parse
/// strings back to floats, infinity included, and each field's
/// own normalization decides what an infinite value means (the
/// announcement level resets to its default).
fn parse_json_lenient(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(byte);
            index += 1;
            continue;
        }
        let starts_number = byte.is_ascii_digit()
            || (byte == b'-' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit));
        if !starts_number {
            out.push(byte);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < bytes.len()
            && (bytes[index].is_ascii_digit()
                || matches!(bytes[index], b'.' | b'e' | b'E' | b'+' | b'-'))
        {
            index += 1;
        }
        let token = &text[start..index];
        match token.parse::<f64>() {
            Ok(value) if !value.is_finite() => {
                out.push(b'"');
                out.extend_from_slice(token.as_bytes());
                out.push(b'"');
            }
            _ => out.extend_from_slice(token.as_bytes()),
        }
    }
    let out = String::from_utf8(out).ok()?;
    serde_json::from_str::<Value>(&out).ok()
}

/// Try each candidate in order; fall back to defaults aimed at
/// `write_target`. Corrupt candidates are preserved, never deleted.
#[must_use]
pub fn load(candidates: &[PathBuf], write_target: &Path) -> Loaded {
    let mut recovered = Vec::new();
    for candidate in candidates {
        let Ok(text) = fs::read_to_string(candidate) else {
            continue;
        };
        let parsed = parse_json_lenient(&text).and_then(Config::from_json);
        if let Some(config) = parsed {
            return Loaded {
                config,
                path: candidate.clone(),
                recovered,
            };
        }
        let kept = PathBuf::from(format!("{}.corrupt", candidate.display()));
        if fs::copy(candidate, &kept).is_ok() {
            recovered.push(kept);
        }
    }
    Loaded {
        config: Config::new(),
        path: write_target.to_path_buf(),
        recovered,
    }
}

/// The macOS per-user config directory under a given home.
#[must_use]
fn macos_user_config_dir(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join(APP_DATA_DIR_NAME)
}

/// The pre-fix per-user config directory under a given home and
/// optional XDG config home (the old macOS location).
#[must_use]
fn legacy_user_config_dir(home: &Path, xdg: Option<&Path>) -> PathBuf {
    match xdg {
        Some(xdg) if !xdg.as_os_str().is_empty() => xdg.join(APP_DATA_DIR_NAME),
        _ => home.join(".config").join(APP_DATA_DIR_NAME),
    }
}

#[must_use]
fn user_config_dir_for(
    is_macos: bool,
    is_windows: bool,
    home: &Path,
    xdg: Option<&Path>,
    appdata: Option<&Path>,
) -> PathBuf {
    if is_windows {
        if let Some(appdata) = appdata {
            return appdata.join(APP_DATA_DIR_NAME);
        }
    }
    if is_macos {
        return macos_user_config_dir(home);
    }
    legacy_user_config_dir(home, xdg)
}

#[must_use]
fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(PathBuf::new, PathBuf::from)
}

#[must_use]
fn xdg_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
}

/// The legacy (pre-fix) config file on this host: the old
/// per-user location, which on macOS was `~/.config` style.
#[must_use]
pub fn legacy_user_config_file() -> PathBuf {
    legacy_user_config_dir(&home_dir(), xdg_config_home().as_deref()).join(CONFIG_FILE_NAME)
}

/// The per-user config directory: `%APPDATA%` on Windows,
/// `~/Library/Application Support` on macOS (XDG is ignored
/// there), and `$XDG_CONFIG_HOME` or `~/.config` elsewhere.
#[must_use]
pub fn user_config_dir() -> PathBuf {
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let xdg = xdg_config_home();
    user_config_dir_for(
        cfg!(target_os = "macos"),
        cfg!(windows),
        &home_dir(),
        xdg.as_deref(),
        appdata.as_deref(),
    )
}

/// The directory the executable lives in (Python's `get_app_dir`).
#[must_use]
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// Whether a directory accepts a new file (Python's
/// `_is_writable_dir`, probed for real: access bits lie for root
/// and for ACL'd folders).
#[must_use]
pub fn dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".iptvclient-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[must_use]
fn default_write_target_for(
    is_macos: bool,
    user_target: &Path,
    exe_target: Option<&Path>,
    exe_writable: bool,
    cwd_writable: bool,
) -> PathBuf {
    if is_macos {
        return user_target.to_path_buf();
    }
    if let Some(exe_target) = exe_target {
        if exe_writable {
            return exe_target.to_path_buf();
        }
    }
    if cwd_writable {
        return PathBuf::from(CONFIG_FILE_NAME);
    }
    user_target.to_path_buf()
}

/// The write target when no existing config was loaded (Python's
/// `_config_write_target` with nothing loaded): the portable
/// location beside the executable when it is writable, then the
/// working directory, then the per-user directory. On macOS the
/// executable directory is inside the app bundle, so the
/// per-user directory always wins there.
#[must_use]
pub fn default_write_target() -> PathBuf {
    let user_target = user_config_dir().join(CONFIG_FILE_NAME);
    let exe_dir_opt = exe_dir();
    let exe_target = exe_dir_opt.as_ref().map(|dir| dir.join(CONFIG_FILE_NAME));
    let exe_writable = exe_dir_opt.as_ref().is_some_and(|dir| dir_writable(dir));
    default_write_target_for(
        cfg!(target_os = "macos"),
        &user_target,
        exe_target.as_deref(),
        exe_writable,
        dir_writable(Path::new(".")),
    )
}

#[must_use]
fn config_candidates_for(
    is_macos: bool,
    exe_file: Option<&Path>,
    cwd_file: &Path,
    user_file: &Path,
    legacy_file: &Path,
) -> Vec<PathBuf> {
    if is_macos {
        let mut candidates: Vec<PathBuf> = vec![user_file.to_path_buf()];
        if let Some(exe_file) = exe_file {
            candidates.push(exe_file.to_path_buf());
        }
        candidates.push(cwd_file.to_path_buf());
        candidates.push(legacy_file.to_path_buf());
        let mut seen: Vec<PathBuf> = Vec::new();
        candidates.retain(|candidate| {
            if seen.contains(candidate) {
                false
            } else {
                seen.push(candidate.clone());
                true
            }
        });
        return candidates;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(exe_file) = exe_file {
        candidates.push(exe_file.to_path_buf());
    }
    candidates.push(cwd_file.to_path_buf());
    candidates.push(user_file.to_path_buf());
    candidates.dedup();
    candidates
}

/// Copy the first existing legacy config to `user_file`, creating
/// its directory. Never overwrites an existing `user_file` and
/// never modifies the legacy file. Returns the new path on a copy.
fn migrate_config_with(user_file: &Path, legacy_candidates: &[PathBuf]) -> Option<PathBuf> {
    use std::io::Write as _;
    if user_file.exists() {
        return None;
    }
    let legacy = legacy_candidates.iter().find(|path| path.is_file())?;
    if let Some(parent) = user_file.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).ok()?;
        }
    }
    let mut reader = fs::File::open(legacy).ok()?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(user_file)
        .ok()?;
    std::io::copy(&mut reader, &mut writer).ok()?;
    writer.flush().ok()?;
    Some(user_file.to_path_buf())
}

/// macOS-only, never-overwrite migration: when the macOS
/// per-user config does not exist yet, copy the first legacy
/// config (executable directory, then working directory, then
/// the old `~/.config` style location) there. The legacy file
/// is left byte-identical. No-op on other platforms.
#[must_use]
pub fn migrate_config_to_user_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let user_file = user_config_dir().join(CONFIG_FILE_NAME);
    let mut legacy: Vec<PathBuf> = Vec::new();
    if let Some(dir) = exe_dir() {
        legacy.push(dir.join(CONFIG_FILE_NAME));
    }
    legacy.push(PathBuf::from(CONFIG_FILE_NAME));
    legacy.push(legacy_user_config_file());
    migrate_config_with(&user_file, &legacy)
}

/// Read candidates in Python's order (port of
/// `get_config_read_candidates`): settings beside the executable
/// first — this build is portable, like Python's portable build —
/// then the working directory, then the per-user location. The
/// loaded location is retained as the save path by `load`'s caller,
/// so portable settings win *and* persist; `default_write_target`
/// covers the nothing-loaded case with the writable fallback.
#[must_use]
pub fn config_candidates() -> Vec<PathBuf> {
    let exe_dir_opt = exe_dir();
    let exe_file = exe_dir_opt.as_ref().map(|dir| dir.join(CONFIG_FILE_NAME));
    config_candidates_for(
        cfg!(target_os = "macos"),
        exe_file.as_deref(),
        Path::new(CONFIG_FILE_NAME),
        &user_config_dir().join(CONFIG_FILE_NAME),
        &legacy_user_config_file(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_from(text: &str) -> Config {
        Config::from_json(serde_json::from_str(text).expect("json")).expect("object")
    }

    #[test]
    fn announce_events_normalize_and_gate() {
        // Missing entirely: every category on, and normalize
        // seeds the full map.
        let config = config_from(r"{}");
        for category in ANNOUNCE_EVENT_CATEGORIES {
            assert!(config.announce_event_enabled(category));
        }
        assert_eq!(
            config.raw()["announce_events"],
            json!({"playback": true, "subtitles": true, "guide": true})
        );
        // An explicit off survives; Python truthiness applies
        // to hand-edited values (0 off, "false" the string on).
        let config = config_from(
            r#"{"announce_events": {"subtitles": false, "guide": 0, "playback": "false"}}"#,
        );
        assert!(config.announce_event_enabled("playback"));
        assert!(!config.announce_event_enabled("subtitles"));
        assert!(!config.announce_event_enabled("guide"));
        assert_eq!(config.raw()["announce_events"]["playback"], json!(true));
        // A malformed map enables everything.
        let config = config_from(r#"{"announce_events": [1, 2]}"#);
        assert!(config.announce_event_enabled("guide"));
        // Unknown categories are dropped by normalize, as in Python.
        let config = config_from(r#"{"announce_events": {"other": false}}"#);
        assert_eq!(
            config.raw()["announce_events"],
            json!({"playback": true, "subtitles": true, "guide": true})
        );
    }

    #[test]
    fn defaults_carry_the_python_key_set() {
        let config = Config::new();
        assert_eq!(config.string_or("media_player", "?"), "Built-in Player");
        assert_eq!(config.string_or("language", "?"), "auto");
        assert!(config.favorites().is_empty());
        assert_eq!(
            config.internal_player_settings(),
            InternalPlayerSettings {
                buffer_seconds: 25.0,
                max_buffer_seconds: 30.0,
                variant_max_mbps: 0.0,
            }
        );
    }

    #[test]
    fn non_finite_announcement_level_recovers_without_losing_the_config() {
        // Python PR #50: JSON 1e309 parses to infinity, int() raises
        // OverflowError, and the loader recovers just the level.
        // serde_json refuses the literal outright, so the config
        // goes through the loader's lenient parse.
        for text in ["1e309", "-1e309"] {
            let raw = format!(
                r#"{{"playlists": ["https://example.invalid/list.m3u"], "announcement_level": {text}}}"#
            );
            let config = Config::from_json(parse_json_lenient(&raw).expect("lenient parse"))
                .expect("object");
            assert_eq!(config.raw()["announcement_level"], json!(2), "{text}");
            assert_eq!(
                config.string_list("playlists"),
                ["https://example.invalid/list.m3u"]
            );
        }
        // A "1e309" inside a string value is text, not a number:
        // the lenient pass must leave it alone.
        let raw = r#"{"announcement_level": 1, "notes": "level 1e309 test"}"#;
        let config =
            Config::from_json(parse_json_lenient(raw).expect("lenient parse")).expect("object");
        assert_eq!(config.raw()["notes"], json!("level 1e309 test"));
        assert_eq!(config.raw()["announcement_level"], json!(1));
    }

    #[test]
    fn source_lists_normalize_like_python_pr50() {
        // Valid entries keep their order; everything else drops.
        let config = config_from(
            r#"{"playlists": ["list.m3u", null, {"type": "xtream", "id": "p"}, 42, "list2.m3u"],
                "epgs": [false, "guide.xml", {}, "another.xml"]}"#,
        );
        assert_eq!(
            config.raw()["playlists"],
            json!(["list.m3u", {"type": "xtream", "id": "p"}, "list2.m3u"])
        );
        assert_eq!(config.raw()["epgs"], json!(["guide.xml", "another.xml"]));
        // A container of the wrong type becomes an empty list, and
        // the rest of the config survives.
        for (key, bad, other) in [
            ("playlists", "123", "epgs"),
            ("epgs", "123", "playlists"),
            ("epgs", r#"{"url": "guide.xml"}"#, "playlists"),
            ("epgs", "null", "playlists"),
        ] {
            let config = config_from(&format!(
                r#"{{"playlists": ["list.m3u"], "epgs": ["guide.xml"], "{key}": {bad}}}"#
            ));
            assert_eq!(config.raw()[key], json!([]), "{key} = {bad}");
            assert_eq!(config.string_list(other).len(), 1, "{other} survives");
        }
    }

    #[test]
    fn buffer_bounds_match_python_including_the_18_migration() {
        let config = config_from(
            r#"{"internal_player_buffer_seconds": 99, "internal_player_max_buffer_seconds": 18}"#,
        );
        let settings = config.internal_player_settings();
        assert!((settings.max_buffer_seconds - 30.0).abs() < f64::EPSILON);
        assert!((settings.buffer_seconds - 30.0).abs() < f64::EPSILON); // clamped to max
        let zeroed = config_from(
            r#"{"internal_player_buffer_seconds": "junk", "internal_player_variant_max_mbps": 0.1}"#,
        );
        assert!((zeroed.internal_player_settings().buffer_seconds - 25.0).abs() < f64::EPSILON);
        assert!((zeroed.internal_player_settings().variant_max_mbps - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn hand_edited_lists_and_bools_are_coerced_not_fatal() {
        let config = config_from(
            r#"{"favorites": "a|b, a|b, , c", "shutdown_after_recordings": "yes", "announcement_level": 9}"#,
        );
        assert_eq!(config.favorites(), vec!["a|b", "c"]);
        assert!(config.bool_or("shutdown_after_recordings", false));
        assert_eq!(config.raw()["announcement_level"], json!(3));
    }

    #[test]
    fn python_epgs_key_is_normalized_and_round_trips() {
        // Audit E01: a Python settings backup carries its guide
        // list under `epgs` only; it must load as a usable string
        // list and survive a save unchanged in shape.
        let config = config_from(
            r#"{"epgs": "https://example.com/guide.xml, /tmp/local.xml.gz", "epg_last_import_epoch": 42}"#,
        );
        assert_eq!(
            config.string_list("epgs"),
            ["https://example.com/guide.xml", "/tmp/local.xml.gz"]
        );
        let reparsed = config_from(&config.to_json_string());
        assert_eq!(reparsed.string_list("epgs"), config.string_list("epgs"));
        assert!((reparsed.f64_or("epg_last_import_epoch", 0.0) - 42.0).abs() < 1e-9);
        assert_eq!(reparsed.string_or("epg_last_sources_hash", ""), "");
    }

    #[test]
    fn unknown_keys_survive_and_wrong_shape_is_rejected() {
        let config = config_from(r#"{"my_custom_key": {"x": 1}}"#);
        assert_eq!(config.raw()["my_custom_key"], json!({"x": 1}));
        assert!(Config::from_json(json!([1, 2, 3])).is_none());
    }

    #[test]
    fn portable_settings_beside_the_executable_come_first() {
        let candidates = config_candidates();
        let exe_config = exe_dir().expect("exe dir").join(CONFIG_FILE_NAME);
        assert_eq!(
            candidates.first(),
            Some(&exe_config),
            "portable settings win over per-user ones: {candidates:?}"
        );
        assert!(candidates.contains(&user_config_dir().join(CONFIG_FILE_NAME)));
        // Whatever loaded first is where saves go: with both copies
        // present the portable one is the loaded (and saved) path.
        let dir = std::env::temp_dir().join(format!("iptv-config-portable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let portable = dir.join("portable").join(CONFIG_FILE_NAME);
        let per_user = dir.join("user").join(CONFIG_FILE_NAME);
        fs::create_dir_all(portable.parent().expect("p")).expect("dir");
        fs::create_dir_all(per_user.parent().expect("u")).expect("dir");
        fs::write(&portable, r#"{"language": "es"}"#).expect("write");
        fs::write(&per_user, r#"{"language": "fr"}"#).expect("write");
        let loaded = load(&[portable.clone(), per_user.clone()], &per_user);
        assert_eq!(loaded.path, portable);
        assert_eq!(loaded.config.string_or("language", "?"), "es");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_target_prefers_a_writable_portable_dir() {
        // The test binary's own directory is writable, so the
        // portable target wins; an unwritable executable directory
        // (read-only install) falls back instead of failing saves.
        let target = default_write_target();
        assert_eq!(target, exe_dir().expect("exe dir").join(CONFIG_FILE_NAME));
        assert!(dir_writable(&std::env::temp_dir()));
        assert!(!dir_writable(Path::new("/nonexistent-iptv-dir")));
    }

    #[test]
    fn corrupt_candidate_is_preserved_and_defaults_load() {
        let dir = std::env::temp_dir().join(format!("iptv-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let bad = dir.join("iptvclient.conf");
        fs::write(&bad, "{not json").expect("write");
        let target = dir.join("fresh").join("iptvclient.conf");
        let loaded = load(std::slice::from_ref(&bad), &target);
        assert_eq!(loaded.path, target);
        assert_eq!(loaded.recovered.len(), 1);
        assert!(loaded.recovered[0].exists());
        assert!(bad.exists(), "original kept");
        let mut config = loaded.config;
        config.set_favorites(vec!["k1".to_string(), "k1".to_string(), " k2 ".to_string()]);
        config.save(&target).expect("save");
        let reloaded = load(std::slice::from_ref(&target), &target);
        assert_eq!(reloaded.config.favorites(), vec!["k1", "k2"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_user_config_dir_is_under_application_support() {
        let home = Path::new("/home/tester");
        let dir = user_config_dir_for(true, false, home, Some(Path::new("/some/xdg")), None);
        assert_eq!(
            dir,
            Path::new("/home/tester/Library/Application Support/AccessibleIPTVClient")
        );
        // The legacy location the migration reads from stays XDG-style.
        assert_eq!(
            legacy_user_config_dir(home, None),
            Path::new("/home/tester/.config/AccessibleIPTVClient")
        );
        assert_eq!(
            legacy_user_config_dir(home, Some(Path::new("/some/xdg"))),
            Path::new("/some/xdg/AccessibleIPTVClient")
        );
    }

    #[test]
    fn macos_write_target_ignores_a_writable_exe_dir() {
        let user = Path::new(
            "/home/tester/Library/Application Support/AccessibleIPTVClient/iptvclient.conf",
        );
        let exe =
            Path::new("/Applications/AccessibleIPTVClient.app/Contents/MacOS/iptvclient.conf");
        assert_eq!(
            default_write_target_for(true, user, Some(exe), true, true),
            user.to_path_buf()
        );
        // Other platforms keep the portable preference.
        assert_eq!(
            default_write_target_for(false, user, Some(exe), true, true),
            exe.to_path_buf()
        );
    }

    #[test]
    fn macos_candidate_order_puts_the_user_file_first() {
        let user = Path::new("/user/iptvclient.conf");
        let exe = Path::new("/exe/iptvclient.conf");
        let cwd = Path::new("iptvclient.conf");
        let legacy = Path::new("/home/tester/.config/AccessibleIPTVClient/iptvclient.conf");
        let candidates = config_candidates_for(true, Some(exe), cwd, user, legacy);
        assert_eq!(
            candidates,
            vec![
                user.to_path_buf(),
                exe.to_path_buf(),
                cwd.to_path_buf(),
                legacy.to_path_buf()
            ]
        );
        let other = config_candidates_for(false, Some(exe), cwd, user, legacy);
        assert_eq!(
            other,
            vec![exe.to_path_buf(), cwd.to_path_buf(), user.to_path_buf()]
        );
    }

    #[test]
    fn migration_copies_the_first_legacy_file_without_touching_it() {
        let dir =
            std::env::temp_dir().join(format!("iptv-config-migrate-{}-copy", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let user_file = dir.join("user").join(CONFIG_FILE_NAME);
        let first = dir.join("exe").join(CONFIG_FILE_NAME);
        let second = dir.join("cwd").join(CONFIG_FILE_NAME);
        fs::create_dir_all(first.parent().expect("p")).expect("dir");
        fs::create_dir_all(second.parent().expect("p")).expect("dir");
        fs::write(&first, "first-bytes").expect("write");
        fs::write(&second, "second-bytes").expect("write");
        let migrated = migrate_config_with(&user_file, &[first.clone(), second.clone()]);
        assert_eq!(migrated, Some(user_file.clone()));
        assert_eq!(fs::read(&user_file).expect("read"), b"first-bytes");
        assert_eq!(fs::read(&first).expect("read"), b"first-bytes");
        assert_eq!(fs::read(&second).expect("read"), b"second-bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_never_overwrites_an_existing_user_file() {
        let dir = std::env::temp_dir().join(format!(
            "iptv-config-migrate-{}-nooverwrite",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let user_file = dir.join("user").join(CONFIG_FILE_NAME);
        let legacy = dir.join("exe").join(CONFIG_FILE_NAME);
        fs::create_dir_all(user_file.parent().expect("p")).expect("dir");
        fs::create_dir_all(legacy.parent().expect("p")).expect("dir");
        fs::write(&user_file, "new-bytes").expect("write");
        fs::write(&legacy, "legacy-bytes").expect("write");
        assert_eq!(
            migrate_config_with(&user_file, std::slice::from_ref(&legacy)),
            None
        );
        assert_eq!(fs::read(&user_file).expect("read"), b"new-bytes");
        assert_eq!(fs::read(&legacy).expect("read"), b"legacy-bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn migration_is_a_noop_off_macos() {
        assert_eq!(migrate_config_to_user_dir(), None);
    }
}
