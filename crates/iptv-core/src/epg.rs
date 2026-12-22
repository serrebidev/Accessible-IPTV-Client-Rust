//! Electronic programme guide: XMLTV import, guide indexes, the Python
//! channel-matching policy, now/next lookup and programme search.
//!
//! Ports `playlist.py`'s EPG import, `channel_identity.py` and the matching
//! vocabulary of `channel_names.py` (pinned Python revision in the parity
//! tool). The app keeps an in-memory snapshot for fast reads and mirrors
//! source data to `SQLite` for persistence and indexed queries.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;

use crate::Channel;

/// One guide channel: its XMLTV id and first display name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpgChannel {
    pub id: String,
    pub display_name: String,
}

/// One programme; `start`/`stop` are Unix epoch seconds.
/// `episode` is the XMLTV episode number (the `xmltv_ns` text when
/// present, else the first other system's) and `subtitle` the
/// first `<sub-title>`, as Python's import stores them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Programme {
    pub channel_id: String,
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub description: String,
    pub episode: String,
    pub subtitle: String,
}

/// The programme on at one instant and the one after it, for one
/// guide channel (a bulk snapshot entry).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NowNext {
    pub current: Option<Programme>,
    pub next: Option<Programme>,
}

/// A parsed guide: channels in document order, programmes grouped by
/// channel id and sorted by start.
#[derive(Clone, Debug, Default)]
pub struct EpgGuide {
    pub channels: Vec<EpgChannel>,
    pub programmes: HashMap<String, Vec<Programme>>,
}

impl EpgGuide {
    #[must_use]
    pub fn programme_count(&self) -> usize {
        self.programmes.values().map(Vec::len).sum()
    }

    /// Merge another parsed guide in, with Python's identity-based
    /// upsert (`playlist.py` `insert_channel` / `insert_programme`):
    /// a channel whose normalized name changed was renumbered, so its
    /// old programmes go; an incoming programme deletes the stored
    /// rows it overlaps, and an exact-slot match keeps the newer
    /// title and the longer description. Two sources describing the
    /// same slot therefore yield one row, never duplicates.
    pub fn merge(&mut self, other: EpgGuide) {
        // Channel positions by id, built once: the linear find
        // this replaces made a full-guide merge quadratic in the
        // channel count before any programme was touched.
        let mut positions: std::collections::HashMap<String, usize> = self
            .channels
            .iter()
            .enumerate()
            .map(|(index, channel)| (channel.id.clone(), index))
            .collect();
        for channel in other.channels {
            if let Some(&index) = positions.get(&channel.id) {
                let existing = &mut self.channels[index];
                let old_norm = canonicalize_name(&strip_noise_words(&existing.display_name));
                let new_norm = canonicalize_name(&strip_noise_words(&channel.display_name));
                if !old_norm.is_empty() && !new_norm.is_empty() && old_norm != new_norm {
                    self.programmes.remove(&channel.id);
                }
                existing.display_name = channel.display_name;
            } else {
                positions.insert(channel.id.clone(), self.channels.len());
                self.channels.push(channel);
            }
        }
        for (id, programmes) in other.programmes {
            let entry = self.programmes.entry(id).or_default();
            merge_programmes(entry, programmes);
        }
    }

    /// The programme on at `at` and the one after it, for a guide channel.
    #[must_use]
    pub fn now_next(&self, channel_id: &str, at: i64) -> (Option<Programme>, Option<Programme>) {
        let Some(list) = self.programmes.get(channel_id) else {
            return (None, None);
        };
        let idx = list.partition_point(|p| p.start <= at);
        let current = if idx > 0 {
            let candidate = &list[idx - 1];
            (candidate.stop > at).then(|| candidate.clone())
        } else {
            None
        };
        // The partition point is exactly the first programme that starts
        // after `at`, whether `current` is a live programme or a gap.
        (current, list.get(idx).cloned())
    }

    /// Now/next for every guide channel in one pass (port of
    /// `get_all_now_next`'s single-scan design): each channel's
    /// sorted rows are walked once, so building the snapshot costs
    /// O(programmes) total instead of a lookup — and a guide-ID set
    /// rebuild — per playlist channel (audit E12).
    #[must_use]
    pub fn bulk_now_next(&self, at: i64) -> HashMap<String, NowNext> {
        // Python's `get_all_now_next` window (audit 0068): a
        // programme airing now cannot have started more than ~a
        // day ago, and "next" reaches six hours out — the store
        // twin applies the same bounds so both guide surfaces
        // answer identically.
        let floor = at - 24 * 3_600;
        let horizon = at + 6 * 3_600;
        let mut out = HashMap::with_capacity(self.programmes.len());
        for (id, list) in &self.programmes {
            let idx = list.partition_point(|p| p.start <= at);
            let current = if idx > 0 {
                let candidate = &list[idx - 1];
                (candidate.stop > at && candidate.start >= floor).then(|| candidate.clone())
            } else {
                None
            };
            let next = list
                .get(idx)
                .filter(|programme| programme.start <= horizon)
                .cloned();
            out.insert(id.clone(), NowNext { current, next });
        }
        out
    }

    /// Case-insensitive substring search over titles and descriptions,
    /// chronological, capped at `limit` results.
    #[must_use]
    pub fn search(&self, query: &str, limit: usize) -> Vec<(Programme, String)> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let names: HashMap<&str, &str> = self
            .channels
            .iter()
            .map(|c| (c.id.as_str(), c.display_name.as_str()))
            .collect();
        let mut hits: Vec<(Programme, String)> = self
            .programmes
            .values()
            .flatten()
            .filter(|p| {
                p.title.to_lowercase().contains(&needle)
                    || p.description.to_lowercase().contains(&needle)
            })
            .map(|p| {
                (
                    p.clone(),
                    names
                        .get(p.channel_id.as_str())
                        .copied()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect();
        hits.sort_by_key(|(p, _)| p.start);
        hits.truncate(limit);
        hits
    }
}

/// Python's programme upsert against one channel's sorted rows:
/// stored rows overlapping the incoming slot (but not equal to it)
/// are removed; an exact-slot row takes the incoming title, and the
/// incoming description when the title changed or it is longer.
fn upsert_programme(rows: &mut Vec<Programme>, incoming: Programme) {
    rows.retain(|p| {
        !(p.start < incoming.stop && p.stop > incoming.start)
            || (p.start == incoming.start && p.stop == incoming.stop)
    });
    if let Some(existing) = rows
        .iter_mut()
        .find(|p| p.start == incoming.start && p.stop == incoming.stop)
    {
        absorb_slot(existing, incoming);
    } else {
        rows.push(incoming);
    }
}

/// The exact-slot field rule: a changed title brings the new
/// title AND description; an unchanged title keeps the longer
/// description.
fn absorb_slot(existing: &mut Programme, incoming: Programme) {
    if existing.title != incoming.title {
        existing.title = incoming.title;
        existing.description = incoming.description;
    } else if incoming.description.len() > existing.description.len() {
        existing.description = incoming.description;
    }
}

/// Whether `rows` is sorted by start (the parse/merge invariant
/// the fast path below relies on).
fn starts_sorted(rows: &[Programme]) -> bool {
    rows.windows(2).all(|pair| pair[0].start <= pair[1].start)
}

/// Prefix maxima of `stop` over start-sorted rows.
fn prefix_max_stop(rows: &[Programme]) -> Vec<i64> {
    let mut out = Vec::with_capacity(rows.len());
    let mut max = i64::MIN;
    for row in rows {
        max = max.max(row.stop);
        out.push(max);
    }
    out
}

/// Whether any stored row overlaps `probe` outside the probe's
/// own exact slot. Two exact cases: a stored row that starts
/// before the probe and stops after the probe starts spans it
/// (the prefix maxima answer this in one look, and such a row
/// is never the exact partner, which starts AT the probe); and
/// a stored row starting inside the probe's span overlaps it
/// by construction (its stop is past its start, hence past the
/// probe's start) — the only such row allowed is the exact
/// partner itself. Rows starting inside one span are few in a
/// real guide, so the scan is O(log n + a few).
fn stored_crossing(rows: &[Programme], prefix_max: &[i64], probe: &Programme) -> bool {
    let lo = rows.partition_point(|row| row.start < probe.start);
    if lo > 0 && prefix_max[lo - 1] > probe.start {
        return true;
    }
    let hi = lo + rows[lo..].partition_point(|row| row.start < probe.stop);
    rows[lo..hi]
        .iter()
        .any(|row| (row.start, row.stop) != (probe.start, probe.stop))
}

/// Merge one channel's incoming programmes into its stored
/// rows, with exactly `upsert_programme`'s semantics. The
/// sequential upsert is quadratic (a retain scan per programme),
/// which put a full-guide re-import merge at ~1.4 s for 813k
/// programmes (validation 0070) — paid on whatever thread
/// delivers the guide. When no incoming row overlaps a stored
/// or sibling row outside an exact slot — the re-import shape —
/// the merge is a slot-map pass instead: exact slots absorb in
/// document order, the rest append, one final sort. Any real
/// overlap (a corrected slot crossing stored rows) falls back
/// to the sequential upserts for that channel, so crossing
/// corrections keep their exact behavior.
fn merge_programmes(rows: &mut Vec<Programme>, incoming: Vec<Programme>) {
    if !starts_sorted(rows) || !starts_sorted(&incoming) {
        for programme in incoming {
            upsert_programme(rows, programme);
        }
        rows.sort_by_key(|p| p.start);
        return;
    }
    let row_slots: std::collections::HashSet<(i64, i64)> =
        rows.iter().map(|p| (p.start, p.stop)).collect();
    // Non-exact overlap detection, stored side and within the
    // incoming list; exact-slot pairs are partners, not
    // crossings, and the checks never miss a real one.
    let rows_max = prefix_max_stop(rows);
    // Incoming rows with no stored exact partner: only these
    // can cross anything. Within the list, overlap is symmetric,
    // so probing each row against the later rows (start order)
    // meets every pair once; in a sequential guide that scan
    // ends at the first row starting at or after the probe's
    // stop, i.e. it is O(1) per row in practice.
    let filtered: Vec<&Programme> = incoming
        .iter()
        .filter(|p| !row_slots.contains(&(p.start, p.stop)))
        .collect();
    let crossing = incoming
        .iter()
        .any(|probe| stored_crossing(rows, &rows_max, probe))
        || filtered.iter().enumerate().any(|(index, probe)| {
            filtered[index + 1..]
                .iter()
                .take_while(|row| row.start < probe.stop)
                .any(|row| row.stop > probe.start)
        });
    if crossing {
        for programme in incoming {
            upsert_programme(rows, programme);
        }
        rows.sort_by_key(|p| p.start);
        return;
    }
    let mut slots: std::collections::HashMap<(i64, i64), usize> = std::collections::HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        slots.entry((row.start, row.stop)).or_insert(index);
    }
    let mut appends: Vec<Programme> = Vec::new();
    let mut append_slots: std::collections::HashMap<(i64, i64), usize> =
        std::collections::HashMap::new();
    for programme in incoming {
        let key = (programme.start, programme.stop);
        if let Some(&index) = slots.get(&key) {
            absorb_slot(&mut rows[index], programme);
        } else if let Some(&index) = append_slots.get(&key) {
            absorb_slot(&mut appends[index], programme);
        } else {
            append_slots.insert(key, appends.len());
            appends.push(programme);
        }
    }
    rows.extend(appends);
    rows.sort_by_key(|p| p.start);
}

/// Parse an XMLTV timestamp (`20261101190000 +0000`; the offset and the
/// seconds are optional) into epoch seconds.
#[must_use]
pub fn parse_xmltv_time(value: &str) -> Option<i64> {
    let value = value.trim();
    // ISO 8601 form ("2026-11-01T19:00:00Z", Python's 'T' branch).
    if value.contains('T') {
        let mut iso = value.replace(' ', "");
        if let Some(stripped) = iso.strip_suffix('Z') {
            iso = format!("{stripped}+00:00");
        } else if let Some(tail) = iso.len().checked_sub(5).and_then(|at| iso.get(at..)) {
            if (tail.starts_with('+') || tail.starts_with('-'))
                && tail[1..].bytes().all(|b| b.is_ascii_digit())
            {
                iso = format!("{}:{}", &iso[..iso.len() - 2], &iso[iso.len() - 2..]);
            }
        }
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&iso) {
            return Some(parsed.timestamp());
        }
        return None;
    }
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() < 8 {
        return None;
    }
    let field = |from: usize, to: usize| -> i64 {
        digits
            .get(from..to)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let naive = chrono::NaiveDate::from_ymd_opt(
        i32::try_from(field(0, 4)).ok()?,
        u32::try_from(field(4, 6)).ok()?,
        u32::try_from(field(6, 8)).ok()?,
    )?
    .and_hms_opt(
        u32::try_from(field(8, 10)).ok()?,
        u32::try_from(field(10, 12)).ok()?,
        u32::try_from(field(12, 14)).ok()?,
    )?;
    let mut epoch = naive.and_utc().timestamp();
    let rest = &value[digits.len()..];
    if let Some(off) = rest.trim().strip_prefix(['+', '-']) {
        let sign: i64 = if rest.trim().starts_with('-') { -1 } else { 1 };
        let off_digits: String = off.chars().take(4).collect();
        if off_digits.len() == 4 {
            let hours: i64 = off_digits[..2].parse().ok()?;
            let minutes: i64 = off_digits[2..].parse().ok()?;
            epoch -= sign * (hours * 3600 + minutes * 60);
        }
    }
    Some(epoch)
}

/// SHA-1 hex digest, byte-for-byte Python's `hashlib.sha1`
/// (the guide source keys and the sources hash are shared with
/// the Python client's config and database, so the algorithm is
/// part of the format, not an implementation choice).
#[must_use]
pub fn sha1_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut words = [0_u32; 80];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }
        let (mut v0, mut v1, mut v2, mut v3, mut v4) =
            (state[0], state[1], state[2], state[3], state[4]);
        for (index, &word) in words.iter().enumerate() {
            let (mix, constant) = match index {
                0..=19 => ((v1 & v2) | (!v1 & v3), 0x5A82_7999),
                20..=39 => (v1 ^ v2 ^ v3, 0x6ED9_EBA1),
                40..=59 => ((v1 & v2) | (v1 & v3) | (v2 & v3), 0x8F1B_BCDC),
                _ => (v1 ^ v2 ^ v3, 0xCA62_C1D6),
            };
            let temp = v0
                .rotate_left(5)
                .wrapping_add(mix)
                .wrapping_add(v4)
                .wrapping_add(constant)
                .wrapping_add(word);
            v4 = v3;
            v3 = v2;
            v2 = v1.rotate_left(30);
            v1 = v0;
            v0 = temp;
        }
        state[0] = state[0].wrapping_add(v0);
        state[1] = state[1].wrapping_add(v1);
        state[2] = state[2].wrapping_add(v2);
        state[3] = state[3].wrapping_add(v3);
        state[4] = state[4].wrapping_add(v4);
    }
    state.iter().fold(String::new(), |mut out, word| {
        let _ = write!(out, "{word:08x}");
        out
    })
}

/// The store key of one guide source (Python keys every imported
/// channel by the SHA-1 of its source string).
#[must_use]
pub fn source_key(source: &str) -> String {
    sha1_hex(source.as_bytes())
}

/// Port of `reload_epg_sources`: the user's own `epgs` first, then
/// provider-discovered guides, then playlist-discovered guides
/// when `use_playlist_epg` allows; duplicates compare by stripped
/// text so a playlist naming the user's own guide never imports
/// it twice.
#[must_use]
pub fn merged_epg_sources(
    own: &[String],
    provider: &[String],
    playlist: &[String],
    use_playlist_epg: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |source: &String, out: &mut Vec<String>| {
        if seen.insert(source.trim().to_string()) {
            out.push(source.clone());
        }
    };
    for source in own {
        push(source, &mut out);
    }
    for source in provider {
        push(source, &mut out);
    }
    if use_playlist_epg {
        for source in playlist {
            push(source, &mut out);
        }
    }
    out
}

/// Port of `_hash_epg_sources`: SHA-1 over the sorted, stripped
/// source strings joined with `|`.
#[must_use]
pub fn hash_epg_sources(sources: &[String]) -> String {
    let mut normalized: Vec<&str> = sources.iter().map(|s| s.trim()).collect();
    normalized.sort_unstable();
    sha1_hex(normalized.join("|").as_bytes())
}

/// Port of `_get_epg_auto_interval_seconds` (PR #49): the
/// automatic-import interval in seconds. A value whose seconds
/// are not finite (NaN, infinity, or an hours figure so large
/// the multiplication overflows) falls back to the six-hour
/// default; negative hours clamp to zero.
#[must_use]
pub fn epg_auto_interval_seconds(interval_hours: f64) -> f64 {
    let seconds = interval_hours * 3600.0;
    if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        6.0 * 3600.0
    }
}

/// Port of `_epg_import_interval_elapsed` (PR #49): whether
/// the automatic-import interval has elapsed since the last
/// import stamp. A missing, non-finite or far-future stamp
/// counts as elapsed.
#[must_use]
pub fn epg_import_interval_elapsed(
    last_import_epoch: f64,
    now: i64,
    interval_seconds: f64,
) -> bool {
    if !last_import_epoch.is_finite() || last_import_epoch <= 0.0 {
        return true;
    }
    #[allow(clippy::cast_precision_loss)]
    let now_f = now as f64;
    if last_import_epoch > now_f + 300.0 {
        return true;
    }
    now_f - last_import_epoch >= interval_seconds
}

/// Port of `_should_auto_import_epg`: whether an automatic
/// (not user-forced) guide load should run. A changed source
/// list forces a load; otherwise the sanitized interval must
/// have elapsed or the stored guide must be unusable.
#[must_use]
pub fn should_auto_import_epg(
    sources: &[String],
    last_sources_hash: &str,
    last_import_epoch: i64,
    now: i64,
    interval_hours: f64,
    guide_usable: bool,
) -> bool {
    let current_hash = hash_epg_sources(sources);
    if !current_hash.is_empty() && current_hash != last_sources_hash {
        return true;
    }
    let interval = epg_auto_interval_seconds(interval_hours);
    #[allow(clippy::cast_precision_loss)]
    let last = last_import_epoch as f64;
    epg_import_interval_elapsed(last, now, interval) || !guide_usable
}

/// Local wall-clock `HH:MM` for an epoch second.
#[must_use]
pub fn local_hhmm(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).map_or_else(
        || "??:??".to_string(),
        |utc| {
            utc.with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        },
    )
}

/// Local wall-clock `YYYY-MM-DD HH:MM` for an epoch second
/// (Python's Last Watched column format).
#[must_use]
pub fn local_datetime(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).map_or_else(
        || "Unknown time".to_string(),
        |utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

/// Decode guide bytes: gzip when the magic bytes say so, then UTF-8
/// (lossy, as Python's import tolerates damaged text). A damaged
/// gzip is an error, never a fallback to reading the compressed
/// bytes as text: Python's importer fails such a source and keeps
/// the previously stored guide (audit E05).
///
/// # Errors
/// Returns a message when the gzip stream cannot be decoded.
pub fn decode_epg_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoder = flate2::read::GzDecoder::new(bytes);
        let mut text = String::new();
        decoder
            .read_to_string(&mut text)
            .map_err(|e| format!("damaged gzip guide: {e}"))?;
        return Ok(text);
    }
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// The element's local name: namespace prefixes (`ns:tag`, or a
/// `{uri}tag` expansion) are stripped, as Python's importer does
/// with `tag.rsplit('}', 1)[-1]` and `{*}` lookups (audit E06).
fn local_name(raw: &str) -> String {
    match raw.rfind([':', '}']) {
        Some(index) => raw[index + 1..].to_string(),
        None => raw.to_string(),
    }
}

/// Port of `_parse_duration_to_seconds`: bare digits are minutes
/// (the XMLTV `<length>` default); otherwise an ISO 8601 duration
/// (`P1D`, `PT1H30M`, ...).
#[must_use]
pub fn parse_duration_seconds(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return text.parse::<i64>().ok().and_then(|m| m.checked_mul(60));
    }
    let upper = text.to_uppercase();
    let rest = upper.strip_prefix('P')?;
    let (date_part, time_part) = match rest.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (rest, None),
    };
    let mut total: i64 = 0;
    let mut number = String::new();
    for c in date_part.chars() {
        if c.is_ascii_digit() {
            number.push(c);
        } else if c == 'D' && !number.is_empty() {
            total = total.checked_add(number.parse::<i64>().ok()?.checked_mul(86_400)?)?;
            number.clear();
        } else {
            return None;
        }
    }
    if !number.is_empty() {
        return None;
    }
    if let Some(time) = time_part {
        for c in time.chars() {
            if c.is_ascii_digit() {
                number.push(c);
                continue;
            }
            let multiplier = match c {
                'H' => 3_600,
                'M' => 60,
                'S' => 1,
                _ => return None,
            };
            if number.is_empty() {
                return None;
            }
            total = total.checked_add(number.parse::<i64>().ok()?.checked_mul(multiplier)?)?;
            number.clear();
        }
        if !number.is_empty() {
            return None;
        }
    }
    Some(total)
}

/// Port of the `<length>` half of `_calc_end_from_length_or_duration`:
/// a float count in the element's units (minutes by default).
#[must_use]
pub fn length_seconds(text: &str, units: &str) -> Option<i64> {
    let value: f64 = text.trim().parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    let multiplier = match units.trim().to_lowercase().as_str() {
        "" | "minute" | "minutes" | "mins" | "min" => 60.0,
        "second" | "seconds" | "sec" | "secs" => 1.0,
        "hour" | "hours" | "hr" | "hrs" => 3_600.0,
        _ => return None,
    };
    // Python int() truncates toward zero.
    #[allow(clippy::cast_possible_truncation)]
    Some((value * multiplier) as i64)
}

/// A programme under construction: the row plus the raw material
/// (`end` attribute, `<length>`, `<duration>`) Python uses to
/// calculate a missing stop time.
struct PendingProgramme {
    row: Programme,
    end_attr: Option<i64>,
    length: Option<(String, String)>,
    duration: Option<String>,
    /// The open `<episode-num>` is `system="xmltv_ns"`.
    episode_is_ns: bool,
    /// An `xmltv_ns` number has been kept; nothing replaces it.
    episode_ns_found: bool,
}

impl PendingProgramme {
    /// Resolve the stop time: `stop`, else `end`, else start plus
    /// the `<length>`/`<duration>` span (Python's order).
    fn finish(mut self) -> Option<Programme> {
        if self.row.stop <= 0 {
            self.row.stop = self.end_attr.unwrap_or(0);
        }
        if self.row.stop <= 0 && self.row.start > 0 {
            let span = self
                .length
                .as_ref()
                .and_then(|(text, units)| length_seconds(text, units))
                .or_else(|| self.duration.as_deref().and_then(parse_duration_seconds));
            if let Some(span) = span {
                self.row.stop = self.row.start + span;
            }
        }
        (self.row.stop > self.row.start && !self.row.channel_id.is_empty()).then_some(self.row)
    }
}

/// Stream-parse an XMLTV document into a guide. Lenient: returns
/// whatever parsed before any error. Importers use
/// [`parse_xmltv_checked`] so a broken feed fails its source
/// instead of replacing a good guide with a partial one.
#[must_use]
pub fn parse_xmltv(xml: &str) -> EpgGuide {
    parse_xmltv_inner(xml).0
}

/// Parse an XMLTV document, failing on malformed XML, truncation,
/// or a document whose root is not `<tv>` (audit E05: an HTML
/// error page served with HTTP 200 is not a guide).
///
/// # Errors
/// Returns the parse problem when the document is not usable XMLTV.
pub fn parse_xmltv_checked(xml: &str) -> Result<EpgGuide, String> {
    let (guide, error) = parse_xmltv_inner(xml);
    match error {
        Some(error) => Err(error),
        None => Ok(guide),
    }
}

fn parse_xmltv_inner(xml: &str) -> (EpgGuide, Option<String>) {
    use quick_xml::events::Event;
    let mut guide = EpgGuide::default();
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    let mut buf = Vec::new();
    let mut channel: Option<(String, String)> = None;
    let mut programme: Option<PendingProgramme> = None;
    let mut capture: Option<&'static str> = None;
    let mut text = String::new();
    let mut depth: i64 = 0;
    let mut saw_tv_root = false;
    let mut error: Option<String> = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let name = local_name(e.name().as_ref());
                if depth == 1 && name == "tv" {
                    saw_tv_root = true;
                }
                // Only direct children of <tv> are XMLTV records
                // (Python PR #52): nested extension metadata can
                // reuse the record element names, and reading it
                // as records can rename channels, drop schedules,
                // or make a source with no real channel
                // definitions count as successful.
                start_element(
                    &name,
                    &e,
                    depth,
                    &mut channel,
                    &mut programme,
                    &mut capture,
                    &mut text,
                );
            }
            Ok(Event::Text(t)) => {
                if capture.is_some() {
                    text.push_str(&t);
                }
            }
            Ok(Event::CData(t)) => {
                if capture.is_some() {
                    text.push_str(&t);
                }
            }
            Ok(Event::End(e)) => {
                depth -= 1;
                let name = local_name(e.name().as_ref());
                end_element(
                    &name,
                    depth,
                    &mut guide,
                    &mut channel,
                    &mut programme,
                    &mut capture,
                    &text,
                );
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                error = Some(format!("invalid XMLTV: {e}"));
                break;
            }
            _ => {}
        }
        buf.clear();
    }
    if error.is_none() {
        if !saw_tv_root {
            error = Some("not an XMLTV document (no <tv> root)".to_string());
        } else if depth != 0 {
            error = Some("truncated XMLTV document".to_string());
        }
    }
    for list in guide.programmes.values_mut() {
        list.sort_by_key(|p| p.start);
    }
    (guide, error)
}

/// Apply one opening tag to the parse state: begin a channel or
/// programme (direct children of the root only), or start
/// capturing the text of a known child.
fn start_element(
    name: &str,
    element: &quick_xml::events::BytesStart<'_>,
    depth: i64,
    channel: &mut Option<(String, String)>,
    programme: &mut Option<PendingProgramme>,
    capture: &mut Option<&'static str>,
    text: &mut String,
) {
    match name {
        "channel" if depth == 2 => {
            let id = attr(element, "id").unwrap_or_default();
            *channel = Some((id, String::new()));
        }
        "programme" if depth == 2 => {
            *programme = Some(PendingProgramme {
                row: Programme {
                    channel_id: attr(element, "channel").unwrap_or_default(),
                    start: attr(element, "start")
                        .and_then(|v| parse_xmltv_time(&v))
                        .unwrap_or(0),
                    stop: attr(element, "stop")
                        .and_then(|v| parse_xmltv_time(&v))
                        .unwrap_or(0),
                    ..Programme::default()
                },
                end_attr: attr(element, "end").and_then(|v| parse_xmltv_time(&v)),
                length: None,
                duration: None,
                episode_is_ns: false,
                episode_ns_found: false,
            });
        }
        "sub-title" if depth == 3 && programme.is_some() => {
            *capture = Some("sub-title");
            text.clear();
        }
        "episode-num" if depth == 3 && programme.is_some() => {
            if let Some(p) = programme.as_mut() {
                p.episode_is_ns = attr(element, "system").as_deref() == Some("xmltv_ns");
            }
            *capture = Some("episode-num");
            text.clear();
        }
        "display-name" if depth == 3 && channel.is_some() => {
            *capture = Some("display-name");
            text.clear();
        }
        "title" if depth == 3 && programme.is_some() => {
            *capture = Some("title");
            text.clear();
        }
        "desc" if depth == 3 && programme.is_some() => {
            *capture = Some("desc");
            text.clear();
        }
        "length" if depth == 3 && programme.is_some() => {
            let units = attr(element, "units").unwrap_or_default();
            if let Some(p) = programme.as_mut() {
                p.length = Some((String::new(), units));
            }
            *capture = Some("length");
            text.clear();
        }
        "duration" if depth == 3 && programme.is_some() => {
            *capture = Some("duration");
            text.clear();
        }
        _ => {}
    }
}

/// Apply one closing tag to the parse state (first display name / title /
/// description wins, as in the reference import). Record elements
/// close only at the root's child level, matching `start_element`.
fn end_element(
    name: &str,
    depth: i64,
    guide: &mut EpgGuide,
    channel: &mut Option<(String, String)>,
    programme: &mut Option<PendingProgramme>,
    capture: &mut Option<&'static str>,
    text: &str,
) {
    match name {
        "channel" if depth == 1 => {
            if let Some((id, display)) = channel.take() {
                // First definition in a source wins; Python skips
                // repeats so a renumbered id never wipes the rows
                // its first definition is about to fill.
                if !id.is_empty() && !guide.channels.iter().any(|c| c.id == id) {
                    guide.channels.push(EpgChannel {
                        id,
                        display_name: display,
                    });
                }
            }
        }
        "programme" if depth == 1 => {
            if let Some(pending) = programme.take() {
                if let Some(p) = pending.finish() {
                    guide
                        .programmes
                        .entry(p.channel_id.clone())
                        .or_default()
                        .push(p);
                }
            }
        }
        "display-name" | "title" | "desc" | "length" | "duration" | "sub-title" | "episode-num"
            if depth == 2 =>
        {
            if let Some(kind) = capture.take() {
                let value = text.trim().to_string();
                match kind {
                    "sub-title" => {
                        if let Some(p) = programme.as_mut() {
                            if p.row.subtitle.is_empty() {
                                p.row.subtitle = value;
                            }
                        }
                    }
                    "episode-num" => {
                        if let Some(p) = programme.as_mut() {
                            if !value.is_empty() && !p.episode_ns_found {
                                if p.episode_is_ns {
                                    p.row.episode = value;
                                    p.episode_ns_found = true;
                                } else if p.row.episode.is_empty() {
                                    p.row.episode = value;
                                }
                            }
                        }
                    }
                    "display-name" => {
                        if let Some((_, display)) = channel.as_mut() {
                            if display.is_empty() {
                                *display = value;
                            }
                        }
                    }
                    "title" => {
                        if let Some(p) = programme.as_mut() {
                            if p.row.title.is_empty() {
                                p.row.title = value;
                            }
                        }
                    }
                    "desc" => {
                        if let Some(p) = programme.as_mut() {
                            if p.row.description.is_empty() {
                                p.row.description = value;
                            }
                        }
                    }
                    "length" => {
                        if let Some(p) = programme.as_mut() {
                            if let Some((slot, _)) = p.length.as_mut() {
                                *slot = value;
                            }
                        }
                    }
                    _ => {
                        if let Some(p) = programme.as_mut() {
                            if p.duration.is_none() {
                                p.duration = Some(value);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn attr(event: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    event
        .attributes()
        .flatten()
        .find(|a| a.key.as_ref() == key)
        .map(|a| a.value.into_owned())
}

/// Local wall-clock `YYYY-MM-DD` for an epoch second.
#[must_use]
pub fn local_ymd(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).map_or_else(
        || "????-??-??".to_string(),
        |utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        },
    )
}

/// The row suffix Python builds from a channel's now/next
/// (`_programme_label` shapes): " — Title (HH:MM–HH:MM)" for the
/// current programme, " — Next: Title (HH:MM)" for the next one.
#[must_use]
pub fn programme_suffix(current: Option<&Programme>, next: Option<&Programme>) -> String {
    use std::fmt::Write as _;
    let mut suffix = String::new();
    if let Some(p) = current {
        if !p.title.trim().is_empty() {
            let _ = write!(
                suffix,
                " — {} ({}–{})",
                p.title,
                local_hhmm(p.start),
                local_hhmm(p.stop)
            );
        }
    }
    if let Some(p) = next {
        if !p.title.trim().is_empty() {
            let _ = write!(suffix, " — Next: {} ({})", p.title, local_hhmm(p.start));
        }
    }
    suffix
}

/// The highlighted channel's information-panel text (port of
/// `_epg_msg_from_tuple`): the current title, times and
/// description, then the next programme and its description; in a
/// gap the panel leads with the next start.
#[must_use]
pub fn epg_info_message(current: Option<&Programme>, next: Option<&Programme>) -> String {
    use std::fmt::Write as _;
    let mut msg = String::new();
    if let Some(now) = current {
        let _ = write!(
            msg,
            "Now: {} ({} – {})",
            now.title,
            local_hhmm(now.start),
            local_hhmm(now.stop)
        );
        if !now.description.trim().is_empty() {
            msg.push('\n');
            msg.push_str(now.description.trim());
        }
    } else if let Some(nxt) = next {
        let _ = write!(msg, "Starts at {}: {}", local_hhmm(nxt.start), nxt.title);
        if !nxt.description.trim().is_empty() {
            msg.push('\n');
            msg.push_str(nxt.description.trim());
        }
    } else {
        msg.push_str("No program currently airing.");
    }
    if let Some(nxt) = next {
        let _ = write!(
            msg,
            "\nNext: {} ({} – {})",
            nxt.title,
            local_hhmm(nxt.start),
            local_hhmm(nxt.stop)
        );
        if current.is_some() && !nxt.description.trim().is_empty() {
            msg.push('\n');
            msg.push_str(nxt.description.trim());
        }
    }
    msg
}

/// Port of `_now_playing_key`: the canonicalized channel name (or
/// the raw lowercased name when it canonicalizes to nothing),
/// disambiguated by the lowercased tvg-id when both exist.
#[must_use]
pub fn now_playing_key(channel: &Channel) -> String {
    let canonical = canonicalize_name(&channel.name);
    let name_key = if canonical.is_empty() {
        channel.name.trim().to_lowercase()
    } else {
        canonical
    };
    let tvg_id = channel.tvg_id.trim().to_lowercase();
    if !name_key.is_empty() && !tvg_id.is_empty() {
        format!("{name_key}\u{1f}{tvg_id}")
    } else {
        name_key
    }
}

/// Playlist-position → guide-id matches, computed once for a
/// playlist+guide pair (port of Python's program-match cache,
/// invalidated when either side is replaced). Matching a channel
/// is the expensive part of a row-guide build — tvg candidates,
/// word-number expansion, canonical name buckets — so a refresh
/// must never redo it per channel per tick (audit E12).
#[derive(Debug)]
pub struct GuideMatchCache {
    matches: Vec<Option<String>>,
}

impl GuideMatchCache {
    /// Match every channel once against the guide indexes.
    #[must_use]
    pub fn build(channels: &[Channel], indexes: &GuideIndexes) -> Self {
        let matches = channels
            .iter()
            .map(|channel| match_guide_channel(channel, indexes, Some(&indexes.known_ids)))
            .collect();
        Self { matches }
    }

    /// The guide id matched to a playlist position, if any.
    #[must_use]
    pub fn get(&self, position: usize) -> Option<&str> {
        self.matches.get(position).and_then(|id| id.as_deref())
    }

    /// Every match by playlist position.
    #[must_use]
    pub fn matches(&self) -> &[Option<String>] {
        &self.matches
    }
}

/// Suffix and on-air description maps from precomputed matches
/// and one bulk now/next snapshot: the steady-state refresh —
/// one hash lookup per matched channel, no matching work at all.
#[must_use]
pub fn row_guide_from_matches<S: std::hash::BuildHasher>(
    matches: &[Option<String>],
    bulk: &HashMap<String, NowNext, S>,
) -> (HashMap<usize, String>, HashMap<usize, String>) {
    let mut suffixes = HashMap::new();
    let mut descriptions = HashMap::new();
    for (index, guide_id) in matches.iter().enumerate() {
        let Some(entry) = guide_id.as_ref().and_then(|id| bulk.get(id)) else {
            continue;
        };
        let suffix = programme_suffix(entry.current.as_ref(), entry.next.as_ref());
        if !suffix.is_empty() {
            suffixes.insert(index, suffix);
        }
        if let Some(current) = &entry.current {
            let text = current.description.trim();
            if !text.is_empty() {
                descriptions.insert(index, text.to_string());
            }
        }
    }
    (suffixes, descriptions)
}

/// Suffix and on-air description maps for a whole catalogue,
/// built from one bulk now/next snapshot (audit E12): the guide
/// indexes are consulted once per channel against the snapshot,
/// never rebuilt per channel. Keys are playlist indexes. This is
/// the uncached form; recurring refreshes should go through
/// [`GuideMatchCache`] + [`row_guide_from_matches`].
#[must_use]
pub fn build_row_guide<S: std::hash::BuildHasher>(
    channels: &[Channel],
    indexes: &GuideIndexes,
    bulk: &HashMap<String, NowNext, S>,
) -> (HashMap<usize, String>, HashMap<usize, String>) {
    let cache = GuideMatchCache::build(channels, indexes);
    row_guide_from_matches(cache.matches(), bulk)
}

/// The index of the programme airing at `now` in a start-sorted
/// schedule, for the Channel EPG window's initial selection
/// (Python selects the airing programme instead of row zero).
#[must_use]
pub fn airing_index(programmes: &[Programme], now: i64) -> Option<usize> {
    programmes
        .iter()
        .position(|p| p.start <= now && now < p.stop)
}

/// One Channel EPG row's time text (Python `ChannelEPGDialog`):
/// clock times, prefixed with the date for rows not starting
/// today (local).
#[must_use]
pub fn epg_time_range(programme: &Programme, now: i64) -> String {
    let range = format!(
        "{} - {}",
        local_hhmm(programme.start),
        local_hhmm(programme.stop)
    );
    if local_ymd(programme.start) == local_ymd(now) {
        range
    } else {
        format!("{} {}", local_ymd(programme.start), range)
    }
}

/// Python's main-window EPG search constants
/// (`_SEARCH_EPG_MIN_CHARS`, `_SEARCH_EPG_BROAD_CHANNEL_LIMIT`,
/// `_SEARCH_EPG_RESULT_LIMIT`).
pub const SEARCH_EPG_MIN_CHARS: usize = 3;
pub const SEARCH_EPG_BROAD_CHANNEL_LIMIT: usize = 75;
pub const SEARCH_EPG_RESULT_LIMIT: usize = 100;

/// Port of `_should_run_epg_search`'s decision: programme rows
/// join a main-window search only for a sufficiently specific
/// channel-name query in All Channels while no import runs and a
/// guide store exists. Broad title search stays deliberately off
/// this route — a leading-wildcard title scan over a large guide
/// is the first-run CPU spike Python avoids.
#[must_use]
#[allow(clippy::fn_params_excessive_bools)] // flat predicate port of Python's guard
pub fn should_run_epg_search(
    epg_enabled: bool,
    in_all_channels: bool,
    import_running: bool,
    query: &str,
    channel_match_count: usize,
    store_available: bool,
) -> bool {
    epg_enabled
        && in_all_channels
        && !import_running
        && query.trim().chars().count() >= SEARCH_EPG_MIN_CHARS
        && channel_match_count <= SEARCH_EPG_BROAD_CHANNEL_LIMIT
        && store_available
}

/// One EPG search row's label (Python's search append):
/// "{channel} - {title} ({start}–{end})" in local clock times.
#[must_use]
pub fn epg_row_label(channel_name: &str, programme: &Programme) -> String {
    format!(
        "{} - {} ({}–{})",
        channel_name,
        programme.title,
        local_hhmm(programme.start),
        local_hhmm(programme.stop)
    )
}

// ---------------------------------------------------------------------------
// Channel-name vocabulary (port of channel_names.py matching subset)
// ---------------------------------------------------------------------------

pub(crate) const STRIP_TAGS: &[&str] = &[
    "hd", "sd", "hevc", "fhd", "uhd", "4k", "8k", "hdr", "dash", "hq", "st", "us", "usa", "ca",
    "canada", "uk", "u.k.", "u.k", "uk.", "u.s.", "u.s", "us.", "au", "aus", "nz", "ukhd", "uksd",
    "h.265", "h265", "h.264", "h264", "50fps", "60fps", "eu",
];

pub(crate) const NOISE_WORDS: &[&str] = &[
    "backup", "alt", "feed", "main", "extra", "mirror", "test", "temp", "1", "2", "3", "4", "5",
    "6", "7", "8", "9", "0", "sd", "hd", "fhd", "uhd", "4k", "8k", "plus", "live", "network",
];

const WORD_NUMBERS: &[(&str, &str)] = &[
    ("one", "1"),
    ("two", "2"),
    ("three", "3"),
    ("four", "4"),
    ("five", "5"),
    ("six", "6"),
    ("seven", "7"),
    ("eight", "8"),
    ("nine", "9"),
    ("ten", "10"),
];

const IGNORED_NUMBERS: &[&str] = &[
    "240", "360", "480", "540", "576", "720", "1080", "1440", "2160", "4320", "50", "60",
];

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace whole-word occurrences of `word` (case-insensitive, `\b`
/// semantics like the Python regexes) with `replacement`.
pub(crate) fn replace_word(text: &str, word: &str, replacement: &str) -> String {
    let lower = text.to_lowercase();
    let needle = word.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = lower.as_str();
    let mut original = text;
    while let Some(pos) = rest.find(&needle) {
        let before_ok = rest[..pos].chars().last().is_none_or(|c| !is_word_char(c));
        let after_index = pos + needle.len();
        let after_ok = rest[after_index..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            out.push_str(&original[..pos]);
            out.push_str(replacement);
            rest = &rest[after_index..];
            original = &original[after_index..];
        } else {
            out.push_str(&original[..=pos]);
            rest = &rest[pos + 1..];
            original = &original[pos + 1..];
        }
    }
    out.push_str(original);
    out
}

/// Port of `canonicalize_name`: strip quality/country tags at the edges
/// until stable, remove them as words everywhere, drop empty brackets,
/// collapse whitespace.
#[must_use]
pub fn canonicalize_name(name: &str) -> String {
    let mut current = name.trim().to_lowercase();
    loop {
        let stripped = strip_edge_tag(&current);
        if stripped == current {
            break;
        }
        current = stripped;
    }
    for tag in STRIP_TAGS {
        current = replace_word(&current, tag, "");
    }
    current = current.replace("()", "").replace("[]", "");
    current.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_edge_tag(name: &str) -> String {
    let separators = [' ', '-', ':', '(', ')', '[', ']'];
    let mut s = name.to_string();
    // Leading tag: tag at start, then a separator run.
    for tag in STRIP_TAGS {
        if let Some(rest) = s.to_lowercase().strip_prefix(&tag.to_lowercase()) {
            let boundary = rest.chars().next().is_none_or(|c| !is_word_char(c));
            if boundary {
                let trimmed = rest.trim_start_matches(separators);
                s = trimmed.to_string();
                break;
            }
        }
    }
    // Trailing tag: separator run, then tag at end.
    for tag in STRIP_TAGS {
        if let Some(head) = s.to_lowercase().strip_suffix(&tag.to_lowercase()) {
            let boundary = head.chars().last().is_none_or(|c| !is_word_char(c));
            if boundary {
                let trimmed = head.trim_end_matches(separators);
                return trimmed.to_string();
            }
        }
    }
    s
}

/// Port of `strip_noise_words`.
#[must_use]
pub fn strip_noise_words(text: &str) -> String {
    let mut current = text.to_lowercase();
    for word in NOISE_WORDS {
        current = replace_word(&current, word, "");
    }
    current
        .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Port of `replace_word_numbers`: "BBC Two" reads as "BBC 2".
#[must_use]
pub fn replace_word_numbers(text: &str) -> String {
    let mut current = text.to_lowercase();
    for (word, value) in WORD_NUMBERS {
        current = replace_word(&current, word, value);
    }
    current
}

/// Port of `significant_channel_numbers`.
#[must_use]
pub fn significant_channel_numbers(texts: &[&str]) -> BTreeSet<String> {
    let mut numbers = BTreeSet::new();
    for text in texts {
        let s = text.to_lowercase();
        if s.is_empty() {
            continue;
        }
        // Region+digits tokens (au1, uk2, ...) say nothing about the number.
        let mut cleaned = String::with_capacity(s.len());
        let words: Vec<&str> = s.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            if i > 0 {
                cleaned.push(' ');
            }
            let is_region_number = ["au", "ca", "ie", "uk", "gb", "us"].iter().any(|r| {
                word.strip_prefix(r).is_some_and(|rest| {
                    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
                })
            });
            if !is_region_number {
                cleaned.push_str(word);
            }
        }
        let mut run = String::new();
        for c in cleaned.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_digit() {
                run.push(c);
            } else if !run.is_empty() {
                let normalized = run.trim_start_matches('0');
                let normalized = if normalized.is_empty() {
                    "0"
                } else {
                    normalized
                };
                if !IGNORED_NUMBERS.contains(&normalized) && normalized.len() <= 3 {
                    numbers.insert(normalized.to_string());
                }
                run.clear();
            }
        }
        for (word, value) in WORD_NUMBERS {
            if contains_word(&s, word) {
                numbers.insert((*value).to_string());
            }
        }
    }
    numbers
}

fn contains_word(text: &str, word: &str) -> bool {
    replace_word(text, word, "\u{1}") != text
}

/// Port of `numbers_disagree`: only two names that both carry a number can
/// disagree about it.
#[must_use]
pub fn numbers_disagree(first: &BTreeSet<String>, second: &BTreeSet<String>) -> bool {
    !first.is_empty() && !second.is_empty() && first.is_disjoint(second)
}

// ---------------------------------------------------------------------------
// Guide indexes and matching (port of channel_identity.py)
// ---------------------------------------------------------------------------

/// Index the guide's channels by id, by name and by noise-stripped name.
#[derive(Clone, Debug, Default)]
pub struct GuideIndexes {
    pub display_names: HashMap<String, String>,
    /// Every guide channel id in lower case, built once with the
    /// indexes: callers pass it to `match_guide_channel` instead of
    /// rebuilding the set per channel (audit E12).
    pub known_ids: HashSet<String>,
    /// Per-channel region/group tag (Python stores `group_tag` on each
    /// guide channel at import; see `guide_match::guide_group_tag`).
    pub group_tags: HashMap<String, String>,
    by_id_lower: HashMap<String, String>,
    name_index: HashMap<String, Vec<String>>,
    stripped_index: HashMap<String, Vec<String>>,
    /// Significant display-name token -> ids, the pool source for the
    /// scored matcher (Python gathers its fuzzy rows with token `LIKE`
    /// queries over the guide's normalized names).
    token_index: HashMap<String, Vec<String>>,
    /// The guide's own id (lower case, per-source qualifier removed)
    /// -> every stored id carrying it, in guide order (Python
    /// `source_ids`).
    source_ids: HashMap<String, Vec<String>>,
    /// Guide ids two or more sources define differently (Python's
    /// collision cache over the known ids).
    collisions: HashSet<String>,
    /// Scoring data per guide channel, prepared once here instead of
    /// per (playlist, candidate) pair in the matcher.
    prepared: HashMap<String, crate::guide_match::CandidateSide>,
}

/// Python `channel_identity.xmltv_id`: the guide's own id, without
/// the per-source `epg:<40 hex>:` qualifier the import adds when two
/// sources disagree about one id.
#[must_use]
pub fn xmltv_id(identity: &str) -> &str {
    identity
        .strip_prefix("epg:")
        .and_then(|rest| rest.split_once(':'))
        .filter(|(hex, _)| hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or(identity, |(_, id)| id)
}

/// Python `choose_source_collision`: among guide channels sharing one
/// id, the single one whose name matches the playlist channel's (word
/// numbers as digits, numbers not disagreeing), or none.
#[must_use]
pub fn choose_source_collision(channel: &Channel, names: &[(String, String)]) -> Option<String> {
    let wanted: HashSet<String> = [channel.name.as_str(), channel.tvg_name.as_str()]
        .into_iter()
        .map(|text| canonicalize_name(&replace_word_numbers(text)))
        .filter(|key| !key.is_empty())
        .collect();
    let numbers = significant_channel_numbers(&[channel.name.as_str(), channel.tvg_name.as_str()]);
    let matches: Vec<&String> = names
        .iter()
        .filter(|(_, name)| {
            wanted.contains(&canonicalize_name(&replace_word_numbers(name)))
                && !numbers_disagree(&numbers, &significant_channel_numbers(&[name.as_str()]))
        })
        .map(|(id, _)| id)
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

/// Add one id to a name index bucket, keeping guide order. Callers
/// dedupe per channel (the only way one id could repeat in a
/// bucket); scanning the bucket per push made building the indexes
/// over a 100k-channel guide quadratic and hung startup for hours.
fn push_index(index: &mut HashMap<String, Vec<String>>, key: String, id: &str) {
    if !key.is_empty() {
        index.entry(key).or_default().push(id.to_string());
    }
}

impl GuideIndexes {
    #[must_use]
    pub fn build(channels: &[EpgChannel]) -> Self {
        let mut indexes = Self {
            display_names: channels
                .iter()
                .map(|c| (c.id.clone(), c.display_name.clone()))
                .collect(),
            known_ids: channels.iter().map(|c| c.id.to_lowercase()).collect(),
            group_tags: channels
                .iter()
                .map(|c| {
                    (
                        c.id.clone(),
                        crate::guide_match::guide_group_tag(&c.id, &c.display_name),
                    )
                })
                .collect(),
            by_id_lower: channels
                .iter()
                .map(|c| (c.id.to_lowercase(), c.id.clone()))
                .collect(),
            name_index: HashMap::new(),
            stripped_index: HashMap::new(),
            token_index: HashMap::new(),
            source_ids: HashMap::new(),
            collisions: HashSet::new(),
            prepared: channels
                .iter()
                .map(|c| {
                    (
                        c.id.clone(),
                        crate::guide_match::prepare_candidate(&c.id, &c.display_name),
                    )
                })
                .collect(),
        };
        let mut counts: HashMap<String, usize> = HashMap::new();
        for channel in channels {
            let original = xmltv_id(&channel.id).to_lowercase();
            *counts.entry(original.clone()).or_default() += 1;
            indexes
                .source_ids
                .entry(original)
                .or_default()
                .push(channel.id.clone());
        }
        indexes.collisions = counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(id, _)| id)
            .collect();
        // One channel can reach the same bucket twice (its plain and
        // word-number-spelled names often canonicalize alike, a token
        // can repeat); dedupe here, per channel, not per bucket scan.
        let mut seen: HashSet<(u8, String)> = HashSet::new();
        for channel in channels {
            seen.clear();
            let display = channel.display_name.as_str();
            for token in crate::guide_match::channel_tokens(display) {
                if seen.insert((0, token.clone())) {
                    push_index(&mut indexes.token_index, token, &channel.id);
                }
            }
            let spelled = replace_word_numbers(display);
            for (slot, key) in [
                (1, canonicalize_name(display)),
                (2, canonicalize_name(&strip_noise_words(display))),
                (1, canonicalize_name(&spelled)),
                (2, canonicalize_name(&strip_noise_words(&spelled))),
            ] {
                if seen.insert((slot, key.clone())) {
                    push_index(
                        if slot == 1 {
                            &mut indexes.name_index
                        } else {
                            &mut indexes.stripped_index
                        },
                        key,
                        &channel.id,
                    );
                }
            }
        }
        indexes
    }
}

/// A completed guide and the indexes built for it. The snapshot is
/// immutable so the UI and background workers can share it without
/// cloning the guide or rebuilding its channel indexes.
#[derive(Debug)]
pub struct EpgSnapshot {
    pub guide: EpgGuide,
    pub indexes: std::sync::Arc<GuideIndexes>,
    pub generation: u64,
}

/// Expand common XMLTV id variants (port of `expand_tvg_id_candidates`).
#[must_use]
pub fn expand_tvg_id_candidates(tvg_id: &str) -> Vec<String> {
    let raw = tvg_id.trim();
    let mut candidates: Vec<String> = Vec::new();
    let add = |value: &str, candidates: &mut Vec<String>| {
        let value = value.trim();
        if !value.is_empty() && !candidates.iter().any(|c| c.eq_ignore_ascii_case(value)) {
            candidates.push(value.to_string());
        }
    };
    if raw.is_empty() {
        return candidates;
    }
    add(raw, &mut candidates);
    let (base, suffix) = match raw.split_once('@') {
        Some((b, s)) => (b, Some(s)),
        None => (raw, None),
    };
    add_base_variants(base, &mut candidates);
    if let Some(suffix) = suffix {
        if !base.is_empty() {
            add(base, &mut candidates);
            add_base_variants(base, &mut candidates);
            let suffix_clean: String = suffix.chars().filter(|c| c.is_alphanumeric()).collect();
            if !suffix_clean.is_empty()
                && !["sd", "hd", "fhd", "uhd", "4k", "8k"]
                    .contains(&suffix_clean.to_lowercase().as_str())
            {
                if let Some((name, region)) = split_name_region(base) {
                    add(&format!("{name}{suffix_clean}.{region}"), &mut candidates);
                }
            }
        }
    }
    candidates
}

/// Split `Name.Region` the way Python's `^(.+)\.([A-Za-z]{2,3}\d*)$` does.
fn split_name_region(value: &str) -> Option<(&str, &str)> {
    let (name, region) = value.rsplit_once('.')?;
    if name.is_empty() || !(2..=6).contains(&region.len()) {
        return None;
    }
    let letters = region.chars().take_while(|c| c.is_alphabetic()).count();
    if !(2..=3).contains(&letters) {
        return None;
    }
    let tail: String = region.chars().skip(letters).collect();
    if !tail.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if letters + tail.len() != region.len() {
        return None;
    }
    Some((name, region))
}

fn add_base_variants(value: &str, candidates: &mut Vec<String>) {
    let Some((name, region)) = split_name_region(value) else {
        return;
    };
    let lowered = name.to_lowercase();
    for quality in ["fhd", "uhd", "hd", "sd", "4k", "8k"] {
        if lowered.ends_with(quality) && name.len() > quality.len() {
            let trimmed = &name[..name.len() - quality.len()];
            let variant = format!("{trimmed}.{region}");
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(&variant)) {
                candidates.push(variant);
            }
            break;
        }
    }
    if lowered.ends_with("sport") {
        let variant = format!("{name}s.{region}");
        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(&variant)) {
            candidates.push(variant);
        }
    }
}

/// The guide channel id for a playlist channel, or None (port of
/// `match_guide_channel`). `known_ids` holds every guide channel id in
/// lower case, including ones with nothing on air at the moment.
#[must_use]
#[allow(clippy::too_many_lines)] // Python's one matcher, step by step
pub fn match_guide_channel<S: std::hash::BuildHasher>(
    channel: &Channel,
    indexes: &GuideIndexes,
    known_ids: Option<&HashSet<String, S>>,
) -> Option<String> {
    // The user's assignment wins; one whose guide id vanished stays
    // unavailable until it is corrected (Python `channel_preferences`).
    let assigned = crate::channel_preferences::epg_id(channel);
    if !assigned.is_empty() {
        return indexes
            .display_names
            .contains_key(&assigned)
            .then_some(assigned);
    }
    let raw_id = channel.tvg_id.trim();
    // An id two sources define differently resolves by an exact,
    // number-safe name; one only a qualified copy carries is that copy.
    let raw_lower = raw_id.to_lowercase();
    let scoped = indexes
        .source_ids
        .get(&raw_lower)
        .map_or(&[][..], Vec::as_slice);
    if scoped.len() > 1 || indexes.collisions.contains(&raw_lower) {
        let names: Vec<(String, String)> = scoped
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    indexes.display_names.get(id).cloned().unwrap_or_default(),
                )
            })
            .collect();
        return choose_source_collision(channel, &names);
    }
    if let [only] = scoped {
        if xmltv_id(only) != only {
            return Some(only.clone());
        }
    }
    let mut candidates = expand_tvg_id_candidates(raw_id);
    candidates.push(raw_id.to_string());
    if let Some((head, _)) = raw_id.rsplit_once('.') {
        candidates.push(head.to_string());
    }
    for candidate in &candidates {
        let key = candidate.trim().to_lowercase();
        if let Some(id) = indexes.by_id_lower.get(&key) {
            return Some(id.clone());
        }
    }
    if let Some(known) = known_ids {
        if candidates
            .iter()
            .any(|c| known.contains(&c.trim().to_lowercase()))
        {
            return None;
        }
    }
    // Name phase (audit N11): pool the candidates from the name indexes,
    // remember which ones are Python's exact stripped-name hits (base 96
    // via the tvg-name, 92 via the name), then let the scored matcher
    // (call signs, brands, HBO variants, time shifts, zones, regions,
    // numbers) pick the winner instead of the first bucket hit.
    let side = crate::guide_match::PlaylistSide::new(channel);
    let mut pool: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut exact_base: HashMap<String, i32> = HashMap::new();
    for (source, base) in [(&channel.name, 92), (&channel.tvg_name, 96)] {
        let text = source.trim();
        if text.is_empty() {
            continue;
        }
        let spelled = replace_word_numbers(text);
        for key in [canonicalize_name(text), canonicalize_name(&spelled)] {
            if let Some(bucket) = indexes.name_index.get(&key) {
                for id in bucket {
                    if seen.insert(id.clone()) {
                        pool.push(id.clone());
                    }
                }
            }
        }
        for key in [
            canonicalize_name(&strip_noise_words(text)),
            canonicalize_name(&strip_noise_words(&spelled)),
        ] {
            if let Some(bucket) = indexes.stripped_index.get(&key) {
                for id in bucket {
                    if seen.insert(id.clone()) {
                        pool.push(id.clone());
                    }
                    let entry = exact_base.entry(id.clone()).or_insert(base);
                    *entry = (*entry).max(base);
                }
            }
        }
        // Python's fuzzy rows come from token matches over the guide's
        // names; pool the same way (first five tokens, as in Python).
        for token in crate::guide_match::channel_tokens(text).into_iter().take(5) {
            if let Some(bucket) = indexes.token_index.get(&token) {
                for id in bucket {
                    if seen.insert(id.clone()) {
                        pool.push(id.clone());
                    }
                }
            }
        }
    }
    let mut best: Option<(i32, i32, String)> = None;
    for id in &pool {
        let display = indexes.display_names.get(id).map_or("", String::as_str);
        let group_tag = indexes.group_tags.get(id).map_or("", String::as_str);
        let fuzzy = indexes.prepared.get(id).map_or_else(
            || side.score_candidate(id, display, group_tag),
            |cand| side.score_candidate_with(group_tag, cand),
        );
        let exact = exact_base.get(id).map(|base| {
            indexes.prepared.get(id).map_or_else(
                || side.exact_name_score(*base, id, display, group_tag),
                |cand| side.exact_name_score_with(*base, group_tag, cand),
            )
        });
        let (score, tiebreak) = match (exact, fuzzy) {
            (Some(exact_score), Some(fuzzy_score)) if fuzzy_score > exact_score => (fuzzy_score, 4),
            (Some(exact_score), _) => (
                exact_score,
                if exact_base.get(id) == Some(&96) {
                    2
                } else {
                    3
                },
            ),
            (None, Some(fuzzy_score)) => (fuzzy_score, 4),
            (None, None) => continue,
        };
        if exact.is_none() && score <= 0 {
            continue;
        }
        let better = match &best {
            None => true,
            Some((best_score, best_tiebreak, _)) => {
                score > *best_score || (score == *best_score && tiebreak < *best_tiebreak)
            }
        };
        if better {
            best = Some((score, tiebreak, id.clone()));
        }
    }
    best.map(|(_, _, id)| id)
}

// ---------------------------------------------------------------------------
// Background guide loading
// ---------------------------------------------------------------------------

enum EpgJob {
    Fetch {
        sources: Vec<String>,
        store: Option<std::path::PathBuf>,
    },
}

enum EpgLoadResult {
    /// PR #48: the load also reports how many of the sources
    /// actually came in, so the app can tell a complete import
    /// from a partial one.
    Loaded(Box<EpgGuide>, String, usize, usize),
    Failed(String),
}

enum EpgEvent {
    Ready(std::sync::Arc<EpgSnapshot>, String, usize, usize),
    Failed(String),
}

/// Off-UI-thread guide loader mirroring the browse/search worker shape.
/// What a finished guide load delivers: the snapshot, the
/// store note, and the loaded/total source counts (PR #48).
pub type EpgDelivery = Result<(std::sync::Arc<EpgSnapshot>, String, usize, usize), String>;

pub struct EpgWorker {
    jobs: std::sync::mpsc::Sender<EpgJob>,
    events: std::sync::Mutex<std::sync::mpsc::Receiver<EpgEvent>>,
}

impl Default for EpgWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl EpgWorker {
    #[must_use]
    pub fn new() -> Self {
        let (job_sender, job_receiver) = std::sync::mpsc::channel::<EpgJob>();
        let (event_sender, event_receiver) = std::sync::mpsc::channel::<EpgEvent>();
        std::thread::spawn(move || {
            let mut snapshot: Option<std::sync::Arc<EpgSnapshot>> = None;
            while let Ok(EpgJob::Fetch { sources, store }) = job_receiver.recv() {
                let event = match run_epg_load(&sources, store.as_deref()) {
                    EpgLoadResult::Loaded(guide, note, loaded, total) => {
                        let mut guide = *guide;
                        if let Some(previous) = &snapshot {
                            let mut merged = previous.guide.clone();
                            merged.merge(guide);
                            guide = merged;
                        }
                        let generation = snapshot
                            .as_ref()
                            .map_or(1, |previous| previous.generation + 1);
                        let next = std::sync::Arc::new(EpgSnapshot {
                            indexes: std::sync::Arc::new(GuideIndexes::build(&guide.channels)),
                            guide,
                            generation,
                        });
                        snapshot = Some(std::sync::Arc::clone(&next));
                        EpgEvent::Ready(next, note, loaded, total)
                    }
                    EpgLoadResult::Failed(error) => EpgEvent::Failed(error),
                };
                if event_sender.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs: job_sender,
            events: std::sync::Mutex::new(event_receiver),
        }
    }

    /// Fetch and parse the given guide sources (URLs or file paths),
    /// then merge it with the last successful guide, build its indexes,
    /// and mirror it into the `SQLite` store at `store` (when given), all
    /// on this worker's thread.
    pub fn load(&self, sources: Vec<String>, store: Option<std::path::PathBuf>) {
        let _ = self.jobs.send(EpgJob::Fetch { sources, store });
    }

    /// The next finished load, when one is waiting: the
    /// snapshot, the store note, and how many of the requested
    /// sources loaded out of the total (PR #48).
    #[must_use]
    pub fn try_recv(&self) -> Option<EpgDelivery> {
        let events = self.events.lock().ok()?;
        match events.try_recv().ok()? {
            EpgEvent::Ready(snapshot, note, loaded, total) => {
                Some(Ok((snapshot, note, loaded, total)))
            }
            EpgEvent::Failed(error) => Some(Err(error)),
        }
    }
}

/// Best-effort: drop the OS scheduling priority of the
/// *calling* thread only (port of Python's
/// `_lower_current_thread_priority`, `main.py:746`), so a long
/// guide import competes less aggressively with the UI thread
/// and the screen reader, without touching the whole process's
/// priority class. Windows uses `THREAD_MODE_BACKGROUND_BEGIN` —
/// it lowers CPU, disk-I/O and memory priority together, which
/// is what keeps the interface responsive while a
/// multi-gigabyte import churns the page cache — with
/// `THREAD_PRIORITY_LOWEST` as the fallback. A harmless no-op
/// everywhere else or if the call fails.
#[cfg(windows)]
#[allow(unsafe_code)] // audited exception: see Cargo.toml lints note
fn lower_current_thread_priority() {
    const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
    const THREAD_PRIORITY_LOWEST: i32 = -2;
    extern "system" {
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
    }
    // GetCurrentThread's pseudo-handle is exactly what
    // THREAD_MODE_BACKGROUND_BEGIN is valid on.
    // SAFETY: the pseudo-handle needs no closing and the call
    // only adjusts the calling thread's own priority.
    unsafe {
        if SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) == 0 {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        }
    }
}

#[cfg(not(windows))]
fn lower_current_thread_priority() {}

/// One load run, on the worker thread: fetch and check each
/// source, merge the good ones, and mirror each into the store
/// under its own source key. A source counts as loaded only when
/// it parsed AND defined channels (Python's `import_epg_xml`
/// return): a run where every source failed is a failure, and a
/// source that fails or is omitted never erases another source's
/// stored guide (audit E04, E05).
fn run_epg_load(sources: &[String], store_path: Option<&std::path::Path>) -> EpgLoadResult {
    // The import runs at background priority, like Python's
    // worker, and holds the cross-process import lock for the
    // whole run, exactly where Python's importer takes it: two
    // copies of the app must never write the guide store at
    // once. A lock that never frees fails the load with
    // Python's timeout message.
    lower_current_thread_priority();
    let _import_lock = match store_path {
        Some(path) => match crate::epgstore::wait_for_import_lock(path) {
            Ok(guard) => Some(guard),
            Err(error) => return EpgLoadResult::Failed(error),
        },
        None => None,
    };
    let mut merged = EpgGuide::default();
    let mut loaded = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    // Mirror to the SQLite store HERE, on the worker thread: at
    // real-world scale (800k+ programmes) the import takes
    // seconds, and doing it on the UI tick froze the whole window
    // (validation 0049).
    let mut store = store_path.and_then(|path| crate::epgstore::EpgStore::open(path).ok());
    let mut store_note = String::new();
    if store_path.is_some() && store.is_none() {
        store_note = " Guide database unavailable.".to_string();
    }
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    )
    .unwrap_or(0);
    for source in sources {
        match fetch_epg_source(source) {
            Ok(guide) if !guide.channels.is_empty() => {
                if let Some(store) = store.as_mut() {
                    if let Err(error) = store.import_source(&source_key(source), &guide, now) {
                        store_note = format!(" Guide database import failed: {error}");
                    }
                }
                merged.merge(guide);
                loaded += 1;
            }
            Ok(_) => failures.push(format!("{source}: guide defined no channels")),
            Err(error) => failures.push(error),
        }
    }
    if loaded == 0 {
        let first = failures
            .first()
            .cloned()
            .unwrap_or_else(|| "no guide sources were given".to_string());
        return EpgLoadResult::Failed(first);
    }
    let mut note = store_note;
    if !failures.is_empty() {
        use std::fmt::Write as _;
        let _ = write!(
            note,
            " {} of {} guide sources failed: {}",
            failures.len(),
            sources.len(),
            failures[0]
        );
    }
    EpgLoadResult::Loaded(Box::new(merged), note, loaded, sources.len())
}

// ---------------------------------------------------------------------------
// Background row-suffix refresh
// ---------------------------------------------------------------------------

/// One suffix rebuild request (validation 0070): the playlist
/// model whose rows the suffixes key, the guide store to read,
/// and the instant the snapshot answers for.
pub struct SuffixJob {
    pub generation: u64,
    pub guide_generation: u64,
    pub indexes: Option<std::sync::Arc<GuideIndexes>>,
    pub model: std::sync::Arc<crate::BrowseModel>,
    pub store_path: std::path::PathBuf,
    pub at: i64,
}

/// One finished suffix rebuild, for the model and generations it
/// was built from — the UI applies it only while both still
/// match. `suffixes` is None when the store could not be read:
/// no fresh data, keep what is on screen.
pub struct SuffixResult {
    pub generation: u64,
    pub guide_generation: u64,
    pub playlist_ptr: usize,
    pub suffixes: Option<std::collections::HashMap<usize, String>>,
    /// The playlist-wide guide matches this build computed (or
    /// reused), for the UI's per-row highlight: arrowing through
    /// Channels must not re-run the scored matcher per row when
    /// the background build already matched every channel.
    /// `None` exactly when `suffixes` is `None`.
    pub matches: Option<std::sync::Arc<GuideMatchCache>>,
}

/// Off-UI-thread builder for the channel rows' now/next
/// suffixes (validation 0070): the port of Python's background
/// `_refresh_now_playing_labels` (its issue #109 lane). The
/// whole pipeline — the store snapshot, the guide indexes, the
/// playlist-wide fuzzy match, the row build — runs here, never
/// on the UI tick: at real-world scale the match alone measured
/// 25 s worst case, paid as a frozen window on every refresh
/// that followed a model republish or a guide load. The worker
/// caches the indexes and the match by (guide generation,
/// playlist pointer), so the recurring refresh pays only the
/// store snapshot and the row build.
pub struct SuffixWorker {
    jobs: std::sync::mpsc::Sender<SuffixJob>,
    events: std::sync::Mutex<std::sync::mpsc::Receiver<SuffixResult>>,
}

/// A cold persisted-guide read, tagged so the UI can reject stale
/// completions without sharing `SQLite` connections across threads.
#[derive(Clone, Debug)]
pub enum EpgReadKind {
    UsableData {
        at: i64,
    },
    NowNext {
        channel: crate::Channel,
        at: i64,
    },
    Programmes {
        channel: crate::Channel,
        from: i64,
        to: i64,
    },
    Search {
        query: String,
        now: i64,
        limit: usize,
        model: std::sync::Arc<crate::BrowseModel>,
    },
    Snapshot {
        at: i64,
        model: std::sync::Arc<crate::BrowseModel>,
        snapshot: Option<std::sync::Arc<EpgSnapshot>>,
    },
}

#[derive(Clone, Debug)]
pub struct EpgReadJob {
    pub request_id: u64,
    pub guide_generation: u64,
    pub store_path: std::path::PathBuf,
    pub kind: EpgReadKind,
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // one transient value per guide read; boxing buys nothing
pub enum EpgReadValue {
    UsableData(bool),
    NowNext(Option<NowNext>),
    Programmes(Vec<Programme>),
    Search(Vec<EpgSearchHit>),
    Snapshot(Vec<(usize, Programme)>),
}

#[derive(Clone, Debug)]
pub struct EpgSearchHit {
    pub display_name: String,
    pub programme: Programme,
    pub playlist_index: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct EpgReadResult {
    pub request_id: u64,
    pub guide_generation: u64,
    pub result: Result<EpgReadValue, String>,
}

/// Worker-owned connection and indexes for cold `SQLite` guide reads.
pub struct EpgReadWorker {
    jobs: std::sync::mpsc::Sender<EpgReadJob>,
    events: std::sync::Mutex<std::sync::mpsc::Receiver<EpgReadResult>>,
}

impl Default for EpgReadWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl EpgReadWorker {
    /// Create a worker thread for cold guide reads.
    /// # Panics
    /// Panics if internal worker state violates its store or index initialization invariants.
    #[must_use]
    #[allow(clippy::too_many_lines)] // Keep the worker's ordered request dispatch in one place.
    pub fn new() -> Self {
        let (jobs, receiver) = std::sync::mpsc::channel::<EpgReadJob>();
        let (sender, events) = std::sync::mpsc::channel::<EpgReadResult>();
        std::thread::spawn(move || {
            let mut store: Option<(std::path::PathBuf, crate::epgstore::EpgStore)> = None;
            let mut indexes: Option<(u64, std::sync::Arc<GuideIndexes>)> = None;
            while let Ok(job) = receiver.recv() {
                let result = (|| {
                    let loaded_snapshot = match &job.kind {
                        EpgReadKind::Snapshot {
                            snapshot: Some(snapshot),
                            ..
                        } => Some(Arc::clone(snapshot)),
                        _ => None,
                    };
                    if loaded_snapshot.is_none()
                        && !matches!(store.as_ref(), Some((path, _)) if *path == job.store_path)
                    {
                        store = Some((
                            job.store_path.clone(),
                            crate::epgstore::EpgStore::open(&job.store_path)?,
                        ));
                        indexes = None;
                    }
                    match job.kind {
                        EpgReadKind::UsableData { at } => {
                            let db = &store.as_ref().expect("store opened for read").1;
                            Ok(EpgReadValue::UsableData(db.has_usable_data(at)?))
                        }
                        EpgReadKind::NowNext { channel, at } => {
                            let db = &store.as_ref().expect("store opened for read").1;
                            if !matches!(indexes.as_ref(), Some((generation, _)) if *generation == job.guide_generation)
                            {
                                indexes = Some((
                                    job.guide_generation,
                                    std::sync::Arc::new(GuideIndexes::build(&db.channels()?)),
                                ));
                            }
                            let indexes = &indexes.as_ref().expect("indexes just built").1;
                            let value = match match_guide_channel(
                                &channel,
                                indexes,
                                Some(&indexes.known_ids),
                            ) {
                                Some(id) => {
                                    let (current, next) = db.now_next(&id, at)?;
                                    Some(NowNext { current, next })
                                }
                                None => None,
                            };
                            Ok(EpgReadValue::NowNext(value))
                        }
                        EpgReadKind::Programmes { channel, from, to } => {
                            let db = &store.as_ref().expect("store opened for read").1;
                            // The channel's guide is the one now/next
                            // uses (Python resolves both through
                            // `resolve_best_channel_id`): a channel
                            // matched by name, not tvg-id, has one too.
                            if !matches!(indexes.as_ref(), Some((generation, _)) if *generation == job.guide_generation)
                            {
                                indexes = Some((
                                    job.guide_generation,
                                    std::sync::Arc::new(GuideIndexes::build(&db.channels()?)),
                                ));
                            }
                            let indexes = &indexes.as_ref().expect("indexes just built").1;
                            let matched =
                                match_guide_channel(&channel, indexes, Some(&indexes.known_ids));
                            if let Some(id) = &matched {
                                let programmes = db.programmes_between(id, from, to)?;
                                if !programmes.is_empty() {
                                    return Ok(EpgReadValue::Programmes(programmes));
                                }
                            }
                            // An assigned guide is the channel's only one.
                            if matched.is_some()
                                || !crate::channel_preferences::epg_id(&channel).is_empty()
                            {
                                return Ok(EpgReadValue::Programmes(Vec::new()));
                            }
                            let mut candidates = expand_tvg_id_candidates(channel.tvg_id.trim());
                            candidates.push(channel.tvg_id.trim().to_string());
                            for id in candidates {
                                let programmes = db.programmes_between(&id, from, to)?;
                                if !programmes.is_empty() {
                                    return Ok(EpgReadValue::Programmes(programmes));
                                }
                            }
                            Ok(EpgReadValue::Programmes(Vec::new()))
                        }
                        EpgReadKind::Search {
                            query,
                            now,
                            limit,
                            model,
                        } => {
                            let db = &store.as_ref().expect("store opened for read").1;
                            if !matches!(indexes.as_ref(), Some((generation, _)) if *generation == job.guide_generation)
                            {
                                indexes = Some((
                                    job.guide_generation,
                                    std::sync::Arc::new(GuideIndexes::build(&db.channels()?)),
                                ));
                            }
                            let indexes = &indexes.as_ref().expect("indexes just built").1;
                            let mut by_guide = std::collections::HashMap::new();
                            for (index, channel) in model.channels().iter().enumerate() {
                                if let Some(id) =
                                    match_guide_channel(channel, indexes, Some(&indexes.known_ids))
                                {
                                    by_guide.entry(id).or_insert(index);
                                }
                            }
                            let hits = db.channels_with_show(&query, now, limit)?;
                            Ok(EpgReadValue::Search(
                                hits.into_iter()
                                    .map(|(display_name, programme)| EpgSearchHit {
                                        playlist_index: by_guide
                                            .get(&programme.channel_id)
                                            .copied(),
                                        display_name,
                                        programme,
                                    })
                                    .collect(),
                            ))
                        }
                        EpgReadKind::Snapshot {
                            at,
                            model,
                            snapshot,
                        } => {
                            let (indexes_for_rows, bulk) = if let Some(snapshot) = snapshot {
                                (
                                    Arc::clone(&snapshot.indexes),
                                    snapshot.guide.bulk_now_next(at),
                                )
                            } else {
                                let db = &store.as_ref().expect("store opened for read").1;
                                if !matches!(indexes.as_ref(), Some((generation, _)) if *generation == job.guide_generation)
                                {
                                    indexes = Some((
                                        job.guide_generation,
                                        Arc::new(GuideIndexes::build(&db.channels()?)),
                                    ));
                                }
                                let bulk = db
                                    .all_now_next(at)?
                                    .into_iter()
                                    .map(|(channel, entry)| (channel.id, entry))
                                    .collect();
                                (
                                    Arc::clone(&indexes.as_ref().expect("indexes just built").1),
                                    bulk,
                                )
                            };
                            let mut rows = Vec::new();
                            for (index, channel) in model.channels().iter().enumerate() {
                                let Some(id) = match_guide_channel(
                                    channel,
                                    &indexes_for_rows,
                                    Some(&indexes_for_rows.known_ids),
                                ) else {
                                    continue;
                                };
                                if let Some(current) =
                                    bulk.get(&id).and_then(|entry| entry.current.clone())
                                {
                                    rows.push((index, current));
                                }
                            }
                            Ok(EpgReadValue::Snapshot(rows))
                        }
                    }
                })();
                if sender
                    .send(EpgReadResult {
                        request_id: job.request_id,
                        guide_generation: job.guide_generation,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            jobs,
            events: std::sync::Mutex::new(events),
        }
    }

    pub fn submit(&self, job: EpgReadJob) {
        let _ = self.jobs.send(job);
    }

    #[must_use]
    pub fn try_recv(&self) -> Option<EpgReadResult> {
        self.events.lock().ok()?.try_recv().ok()
    }
}

impl Default for SuffixWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl SuffixWorker {
    #[must_use]
    pub fn new() -> Self {
        let (job_sender, job_receiver) = std::sync::mpsc::channel::<SuffixJob>();
        let (event_sender, event_receiver) = std::sync::mpsc::channel::<SuffixResult>();
        std::thread::spawn(move || {
            let mut state = SuffixWorkerState::default();
            while let Ok(job) = job_receiver.recv() {
                if event_sender.send(state.run(&job)).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs: job_sender,
            events: std::sync::Mutex::new(event_receiver),
        }
    }

    /// Queue one rebuild. A newer job supersedes an older one
    /// still queued: the UI drops its result by generation.
    pub fn build(&self, job: SuffixJob) {
        let _ = self.jobs.send(job);
    }

    /// The next finished rebuild, when one is waiting.
    #[must_use]
    pub fn try_recv(&self) -> Option<SuffixResult> {
        let events = self.events.lock().ok()?;
        events.try_recv().ok()
    }
}

/// The suffix worker's caches, owned by its thread.
#[derive(Default)]
struct SuffixWorkerState {
    store: Option<(std::path::PathBuf, crate::epgstore::EpgStore)>,
    indexes: Option<(u64, std::sync::Arc<GuideIndexes>)>,
    matches: Option<(usize, u64, std::sync::Arc<GuideMatchCache>)>,
}

impl SuffixWorkerState {
    fn run(&mut self, job: &SuffixJob) -> SuffixResult {
        let playlist_ptr = std::sync::Arc::as_ptr(&job.model) as usize;
        let result = |suffixes, matches| SuffixResult {
            generation: job.generation,
            guide_generation: job.guide_generation,
            playlist_ptr,
            suffixes,
            matches,
        };
        if !matches!(self.store.as_ref(), Some((path, _)) if *path == job.store_path) {
            match crate::epgstore::EpgStore::open(&job.store_path) {
                Ok(store) => self.store = Some((job.store_path.clone(), store)),
                Err(_) => return result(None, None),
            }
            self.indexes = None;
            self.matches = None;
        }
        let store = &self.store.as_ref().expect("store just ensured").1;
        if let Some(indexes) = &job.indexes {
            if !matches!(self.indexes.as_ref(), Some((gen, cached)) if *gen == job.guide_generation && std::sync::Arc::ptr_eq(cached, indexes))
            {
                self.indexes = Some((job.guide_generation, std::sync::Arc::clone(indexes)));
                self.matches = None;
            }
        } else if !matches!(self.indexes.as_ref(), Some((gen, _)) if *gen == job.guide_generation) {
            let Ok(channels) = store.channels() else {
                return result(None, None);
            };
            self.indexes = Some((
                job.guide_generation,
                std::sync::Arc::new(GuideIndexes::build(&channels)),
            ));
            self.matches = None;
        }
        let bulk: std::collections::HashMap<String, NowNext> = match store.all_now_next(job.at) {
            Ok(entries) => entries
                .into_iter()
                .map(|(channel, entry)| (channel.id, entry))
                .collect(),
            Err(_) => return result(None, None),
        };
        if !matches!(self.matches.as_ref(), Some((ptr, gen, _)) if *ptr == playlist_ptr && *gen == job.guide_generation)
        {
            let indexes = &self.indexes.as_ref().expect("indexes just ensured").1;
            self.matches = Some((
                playlist_ptr,
                job.guide_generation,
                std::sync::Arc::new(GuideMatchCache::build(job.model.channels(), indexes)),
            ));
        }
        let cache =
            std::sync::Arc::clone(&self.matches.as_ref().expect("match cache just ensured").2);
        result(
            Some(row_guide_from_matches(cache.matches(), &bulk).0),
            Some(cache),
        )
    }
}

/// Whether re-opening the source is likely to succeed (port of
/// `_is_transient_epg_error`'s message hints: truncated transfers,
/// gzip damage, resets and timeouts are transient; a 404 or a
/// malformed document is not).
#[must_use]
pub fn is_transient_epg_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "end-of-stream marker",
        "compressed file ended",
        "unexpected end of data",
        "crc check failed",
        "incomplete read",
        "connection reset",
        "timed out",
        "timeout",
        "forcibly closed",
        "connection aborted",
        "broken pipe",
        "error decoding response body",
        "failed to read response body",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

/// Fetch one guide source with Python's bounded retries: up to
/// three attempts for transient transfer failures. The body must
/// decode and parse as XMLTV — an HTML error page or a truncated
/// document fails the source (audit E05).
fn fetch_epg_source(source: &str) -> Result<EpgGuide, String> {
    // Python's robust path for `.gz` sources over HTTP
    // (`_http_download_gz_with_resume`): download to a temp
    // file with Range resume and verify integrity, instead of
    // restarting a multi-hundred-MB transfer from zero after
    // every interruption. `EPG_GZ_DOWNLOAD=0` opts out, as in
    // Python.
    if (source.starts_with("http://") || source.starts_with("https://"))
        && source.to_lowercase().ends_with(".gz")
        && gz_download_enabled()
    {
        let bytes = download_gz_with_resume(source).map_err(|e| format!("{source}: {e}"))?;
        let text = decode_epg_bytes(&bytes).map_err(|e| format!("{source}: {e}"))?;
        return parse_xmltv_checked(&text).map_err(|e| format!("{source}: {e}"));
    }
    let mut attempt = 0;
    loop {
        attempt += 1;
        match fetch_epg_source_once(source) {
            Ok(guide) => return Ok(guide),
            Err(error) => {
                if attempt >= 3 || !is_transient_epg_error(&error) {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(400 * attempt));
            }
        }
    }
}

/// Python's `EPG_GZ_DOWNLOAD` switch: anything but 0/false
/// keeps the robust download.
fn gz_download_enabled() -> bool {
    !matches!(
        std::env::var("EPG_GZ_DOWNLOAD").unwrap_or_default().trim(),
        "0" | "false" | "False"
    )
}

/// A partial download is only resumed while it is fresh
/// (Python's `_EPG_PARTIAL_MAX_AGE_SECONDS`): resuming an old
/// partial against a feed that has since been regenerated
/// splices two different files.
const GZ_PARTIAL_MAX_AGE: std::time::Duration = std::time::Duration::from_mins(30);

/// The stable temp path for one guide URL, so a partial
/// download can be resumed by a later attempt or run.
fn gz_temp_path(url: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("epg_{}.xml.gz", crate::cache::cache_key(&[url])))
}

/// One in-process lock per temp download (Python's
/// `_DOWNLOAD_LOCKS`): two imports of the same source in this
/// process must never mutate the same partial file at once.
fn gz_download_lock(path: &std::path::Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<std::path::PathBuf, std::sync::Arc<std::sync::Mutex<()>>>,
        >,
    > = std::sync::OnceLock::new();
    let locks = LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::sync::Arc::clone(
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(()))),
    )
}

/// Download a gzip guide to its temp path with HTTP Range
/// resume and verify its integrity (port of
/// `_http_download_gz_with_resume`): up to four attempts,
/// each resuming where the last stopped, with a brief backoff
/// that grows per attempt. Returns the verified bytes; the
/// temp file is deleted on success unless `EPG_KEEP_TEMP_GZ`
/// asks to keep it (Python's stream-close rule).
fn download_gz_with_resume(url: &str) -> Result<Vec<u8>, String> {
    let temp_path = gz_temp_path(url);
    let lock = gz_download_lock(&temp_path);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(metadata) = std::fs::metadata(&temp_path) {
        let fresh = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age <= GZ_PARTIAL_MAX_AGE);
        if !fresh {
            let _ = std::fs::remove_file(&temp_path);
        }
    }
    let mut last_err: Option<String> = None;
    for attempt in 1..=4_u64 {
        match gz_download_attempt(url, &temp_path) {
            Ok(bytes) => {
                let keep = matches!(
                    std::env::var("EPG_KEEP_TEMP_GZ").unwrap_or_default().trim(),
                    "1" | "true" | "True"
                );
                if !keep {
                    let _ = std::fs::remove_file(&temp_path);
                }
                return Ok(bytes);
            }
            Err(error) => {
                last_err = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(500 * attempt));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "Failed to download gzip with resume".to_string()))
}

/// One resume attempt: download (or finish downloading) the
/// temp file, verify it, and return its bytes. A truncated
/// attempt leaves the partial file in place for the next one;
/// a range mismatch or a failed verification discards it
/// (PR #49), so the next attempt starts clean.
fn gz_download_attempt(url: &str, temp_path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::{Read as _, Write as _};
    let mut existing = std::fs::metadata(temp_path).map_or(0, |meta| meta.len());
    if existing > 0 && !has_gzip_magic(temp_path) {
        // A leftover that is not gzip at all: start over.
        let _ = std::fs::remove_file(temp_path);
        existing = 0;
    }
    let mut use_range = existing > 0;
    // A 416 means the saved offset is past the end of what the
    // server has now: drop the partial and restart clean,
    // inside this same attempt, as Python does.
    let mut response = loop {
        let mut request = ureq::get(url)
            .header("User-Agent", "Mozilla/5.0")
            .header("Accept", "application/gzip, application/xml, text/xml, */*");
        if use_range {
            request = request.header("Range", format!("bytes={existing}-"));
        }
        match request.call() {
            Ok(response) => break response,
            Err(ureq::Error::StatusCode(416)) if use_range => {
                let _ = std::fs::remove_file(temp_path);
                existing = 0;
                use_range = false;
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    let status = response.status().as_u16();
    if status == 200 && use_range {
        // The server ignored the Range request entirely;
        // restart clean rather than appending a second copy.
        use_range = false;
        existing = 0;
    }
    // The server-declared size, so completeness is proven by
    // byte count rather than trusting the gzip probe alone: a
    // truncated multi-hundred-MB download can still leave a
    // structurally valid gzip header and first block.
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let content_length = header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
    // PR #49: a resumed response is validated BEFORE the local
    // file is opened for append — the status must be 206 and
    // the Content-Range must start exactly at the saved offset,
    // or the assembled file could splice two different copies
    // of the guide. A mismatch discards the partial so the
    // next attempt starts clean.
    let mut expected_total: Option<u64> = None;
    let mut expected_end: Option<u64> = None;
    if use_range {
        let parsed = header("content-range").and_then(|value| parse_content_range(&value));
        match (status, parsed) {
            (206, Some((start, end, total)))
                if start == existing && end >= start && total.is_none_or(|t| end < t) =>
            {
                expected_total = total;
                expected_end = Some(end + 1);
            }
            (206, Some(_)) => {
                let _ = std::fs::remove_file(temp_path);
                return Err("Content-Range does not match the gzip download offset".to_string());
            }
            _ => {
                let _ = std::fs::remove_file(temp_path);
                return Err("Invalid Content-Range in gzip download".to_string());
            }
        }
    } else if let Some(length) = content_length {
        expected_total = Some(length);
        expected_end = Some(length);
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(use_range)
        .truncate(!use_range)
        .open(temp_path)
        .map_err(|e| e.to_string())?;
    let mut reader = response.body_mut().as_reader();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);
    let final_size = std::fs::metadata(temp_path).map_or(0, |meta| meta.len());
    if let Some(end) = expected_end {
        if final_size > end {
            let _ = std::fs::remove_file(temp_path);
            return Err("Gzip response exceeds its declared byte range".to_string());
        }
    }
    let minimum_size = expected_total.or(expected_end);
    if let Some(minimum) = minimum_size {
        if final_size < minimum {
            // Keep the partial bytes so a retry can resume.
            return Err(format!(
                "incomplete gzip download: {final_size}/{minimum} bytes"
            ));
        }
    }
    // Verify gzip integrity (PR #49). A resumed file combines
    // two responses: matching lengths do not prove the server
    // supplied one consistent gzip member, so resumed files —
    // and downloads with no declared size — are streamed to
    // EOF; only a fresh download with a declared size trusts
    // the byte count plus a quick header probe. A failed
    // verification discards the assembled file: it may be a
    // splice, and the next attempt starts clean.
    let verified = if use_range || expected_total.is_none() {
        gzip_probe(temp_path, true)
    } else {
        gzip_probe(temp_path, false)
    };
    if !verified {
        let _ = std::fs::remove_file(temp_path);
        return Err("Gzip verification failed; retrying from the beginning".to_string());
    }
    std::fs::read(temp_path).map_err(|e| e.to_string())
}

/// Parse a `Content-Range: bytes <start>-<end>/<total>` header
/// (PR #49); the total may be `*` for unknown. Anything else
/// is not a range this downloader can trust.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().to_ascii_lowercase();
    let rest = rest.strip_prefix("bytes ")?.to_string();
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    Some((
        start.trim().parse::<u64>().ok()?,
        end.trim().parse::<u64>().ok()?,
        total,
    ))
}

fn has_gzip_magic(path: &std::path::Path) -> bool {
    use std::io::Read as _;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0_u8; 2];
    file.read_exact(&mut magic).is_ok() && magic == [0x1f, 0x8b]
}

/// Probe a downloaded gzip: `full` streams the whole file to
/// EOF checking the end-of-stream marker; otherwise only the
/// first 16 KiB are read (Python's two probes).
fn gzip_probe(path: &std::path::Path, full: bool) -> bool {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut decoder = flate2::read::GzDecoder::new(file);
    if full {
        let mut buffer = vec![0_u8; 1 << 20];
        loop {
            match decoder.read(&mut buffer) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    } else {
        let mut buffer = vec![0_u8; 1 << 14];
        decoder.read(&mut buffer).is_ok()
    }
}

fn fetch_epg_source_once(source: &str) -> Result<EpgGuide, String> {
    let bytes = if source.starts_with("http://") || source.starts_with("https://") {
        let mut response = ureq::get(source)
            .call()
            .map_err(|e| format!("{source}: {e}"))?;
        crate::sources::read_body_unbounded(response.body_mut())
            .map_err(|e| format!("{source}: {e}"))?
    } else {
        std::fs::read(source).map_err(|e| format!("{source}: {e}"))?
    };
    let text = decode_epg_bytes(&bytes).map_err(|e| format!("{source}: {e}"))?;
    parse_xmltv_checked(&text).map_err(|e| format!("{source}: {e}"))
}

#[cfg(test)]
mod tests {

    /// Python `playlist.py` import: the `xmltv_ns` episode number
    /// wins over any other system; otherwise the first non-empty
    /// one is kept; the first non-empty sub-title is kept.
    #[test]
    fn parses_episode_and_subtitle() {
        let xml = r#"<tv>
<programme channel="a" start="20261123200000 +0000" stop="20261123210000 +0000">
<title>Show</title>
<sub-title>  </sub-title><sub-title> The Pilot </sub-title>
<episode-num system="onscreen">S01E05</episode-num>
<episode-num system="xmltv_ns"> 0.4. </episode-num>
</programme>
<programme channel="a" start="20261123210000 +0000" stop="20261123220000 +0000">
<title>Other</title>
<episode-num system="dd_progid"></episode-num>
<episode-num system="onscreen">S02E01</episode-num>
<episode-num system="dd_progid">EP123</episode-num>
</programme>
</tv>"#;
        let guide = super::parse_xmltv(xml);
        let rows = &guide.programmes["a"];
        assert_eq!(rows[0].episode, "0.4.");
        assert_eq!(rows[0].subtitle, "The Pilot");
        assert_eq!(rows[1].episode, "S02E01");
        assert_eq!(rows[1].subtitle, "");
    }

    /// A channel the guide matches by name (no tvg-id) gets its
    /// programmes, not only its now/next.
    #[test]
    fn channel_programmes_use_the_name_matcher() {
        use super::{EpgReadJob, EpgReadKind, EpgReadValue, EpgReadWorker};
        use crate::{
            epg::{EpgChannel, EpgGuide, Programme},
            epgstore::EpgStore,
            Channel,
        };
        let path = std::env::temp_dir().join(format!(
            "iptv-epg-byname-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = EpgStore::open(&path).unwrap();
        let programme = Programme {
            channel_id: "news.hu".into(),
            start: 100,
            stop: 200,
            title: "Híradó".into(),
            ..Programme::default()
        };
        let guide = EpgGuide {
            channels: vec![EpgChannel {
                id: "news.hu".into(),
                display_name: "Hír TV".into(),
            }],
            programmes: std::collections::HashMap::from([("news.hu".into(), vec![programme])]),
        };
        store.import_guide(&guide).unwrap();
        drop(store);
        let worker = EpgReadWorker::new();
        worker.submit(EpgReadJob {
            request_id: 1,
            guide_generation: 0,
            store_path: path.clone(),
            kind: EpgReadKind::Programmes {
                channel: Channel {
                    name: "Hír TV".into(),
                    ..Channel::default()
                },
                from: 0,
                to: 300,
            },
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let result = loop {
            if let Some(result) = worker.try_recv() {
                break result;
            }
            assert!(std::time::Instant::now() < deadline, "no read result");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let Ok(EpgReadValue::Programmes(rows)) = result.result else {
            panic!("unexpected result: {result:?}");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Híradó");
        drop(worker);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One end-to-end worker test covers all request variants.
    fn cold_read_worker_returns_channel_now_next_and_programmes_from_store() {
        use super::{EpgReadJob, EpgReadKind, EpgReadValue, EpgReadWorker};
        use crate::{
            epg::{EpgChannel, EpgGuide, Programme},
            epgstore::EpgStore,
            parse_m3u, Channel,
        };
        use std::{
            collections::HashMap,
            time::{Duration, Instant},
        };

        let path = std::env::temp_dir().join(format!(
            "iptv-epg-read-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = EpgStore::open(&path).unwrap();
        let guide = EpgGuide {
            channels: vec![EpgChannel {
                id: "guide.one".into(),
                display_name: "One News".into(),
            }],
            programmes: HashMap::from([(
                "guide.one".into(),
                vec![Programme {
                    channel_id: "guide.one".into(),
                    start: 100,
                    stop: 200,
                    title: "Evening News".into(),
                    description: "A full description.".into(),
                    episode: String::new(),
                    subtitle: String::new(),
                }],
            )]),
        };
        store.import_guide(&guide).unwrap();
        drop(store);
        let channel = Channel {
            name: "One News".into(),
            group: String::new(),
            url: String::new(),
            tvg_id: "guide.one".into(),
            tvg_name: String::new(),
            tvg_logo: String::new(),
            unknown_attributes: std::collections::BTreeMap::default(),
        };
        let model = std::sync::Arc::new(crate::BrowseModel::from_parts(
            parse_m3u("#EXTM3U\n#EXTINF:-1 tvg-id=\"guide.one\",One News\nhttp://one"),
            0,
        ));
        let worker = EpgReadWorker::new();
        worker.submit(EpgReadJob {
            request_id: 1,
            guide_generation: 0,
            store_path: path.clone(),
            kind: EpgReadKind::NowNext {
                channel: channel.clone(),
                at: 150,
            },
        });
        worker.submit(EpgReadJob {
            request_id: 2,
            guide_generation: 0,
            store_path: path.clone(),
            kind: EpgReadKind::Programmes {
                channel,
                from: 0,
                to: 300,
            },
        });
        worker.submit(EpgReadJob {
            request_id: 3,
            guide_generation: 0,
            store_path: path.clone(),
            kind: EpgReadKind::Search {
                query: "One".into(),
                now: 150,
                limit: 10,
                model: std::sync::Arc::clone(&model),
            },
        });
        worker.submit(EpgReadJob {
            request_id: 4,
            guide_generation: 0,
            store_path: path.clone(),
            kind: EpgReadKind::Snapshot {
                at: 150,
                model,
                snapshot: None,
            },
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut results = Vec::new();
        while results.len() < 4 && Instant::now() < deadline {
            if let Some(result) = worker.try_recv() {
                results.push(result);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let now_next = results
            .iter()
            .find(|result| result.request_id == 1)
            .unwrap();
        let EpgReadValue::NowNext(Some(entry)) = now_next.result.as_ref().unwrap() else {
            panic!("unexpected now/next result: {now_next:?}");
        };
        assert_eq!(entry.current.as_ref().unwrap().title, "Evening News");
        let programmes = results
            .iter()
            .find(|result| result.request_id == 2)
            .unwrap();
        let EpgReadValue::Programmes(rows) = programmes.result.as_ref().unwrap() else {
            panic!("unexpected programme result: {programmes:?}");
        };
        assert_eq!(
            rows.iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["Evening News"]
        );
        let search = results
            .iter()
            .find(|result| result.request_id == 3)
            .unwrap();
        let EpgReadValue::Search(hits) = search.result.as_ref().unwrap() else {
            panic!("unexpected search result: {search:?}");
        };
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].display_name, "One News");
        assert_eq!(hits[0].playlist_index, Some(0));
        let snapshot = results
            .iter()
            .find(|result| result.request_id == 4)
            .unwrap();
        let EpgReadValue::Snapshot(rows) = snapshot.result.as_ref().unwrap() else {
            panic!("unexpected snapshot result: {snapshot:?}");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[0].1.title, "Evening News");
        drop(worker);
        for _ in 0..100 {
            if std::fs::remove_file(&path).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// An XMLTV timestamp `hours` from now. The store-mirror
    /// tests build their programmes this way so they stay
    /// inside the store's 14-day programme prune window
    /// whatever the date is: the fixed 2026-11-01 fixtures
    /// aged out of that window, and the mirrored programmes
    /// were pruned again by the same import's maintenance.
    fn xmltv_hours_from_now(hours: i64) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .cast_signed();
        chrono::DateTime::from_timestamp(now + hours * 3600, 0)
            .unwrap()
            .format("%Y%m%d%H%M%S +0000")
            .to_string()
    }

    #[test]
    fn worker_mirrors_the_guide_to_the_store_on_its_own_thread() {
        let dir = std::env::temp_dir().join(format!("iptv-epg-worker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let xml = dir.join("guide.xml");
        std::fs::write(
            &xml,
            format!(
                "<?xml version=\"1.0\"?><tv><channel id=\"c1\"><display-name>One</display-name></channel><programme channel=\"c1\" start=\"{}\" stop=\"{}\"><title>Show</title></programme></tv>",
                xmltv_hours_from_now(1),
                xmltv_hours_from_now(2)
            ),
        )
        .unwrap();
        let store_path = dir.join("epg.db");
        let worker = EpgWorker::new();
        worker.load(
            vec![xml.to_string_lossy().into_owned()],
            Some(store_path.clone()),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let outcome = loop {
            if let Some(result) = worker.try_recv() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker never delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        let (guide, note, loaded, total) = outcome.unwrap();
        assert_eq!((loaded, total), (1, 1));
        assert_eq!(guide.guide.programme_count(), 1);
        assert_eq!(guide.generation, 1);
        assert!(guide.indexes.known_ids.contains("c1"));
        assert!(note.is_empty(), "{note}");
        let store = crate::epgstore::EpgStore::open(&store_path).unwrap();
        assert_eq!(store.counts().unwrap(), (1, 1));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn http_guide_over_ureq_default_cap_loads() {
        // Regression pair to the playlist cap: a full XMLTV for a
        // large provider runs to hundreds of MB, far over ureq's
        // 10 MiB read_to_vec cap.
        use std::io::{Read as _, Write as _};
        let mut body = String::from(
            "<?xml version=\"1.0\"?><tv><channel id=\"c1\"><display-name>One</display-name></channel>",
        );
        body.push_str("<!--");
        while body.len() <= 11 * 1024 * 1024 {
            body.push_str("0123456789abcdef");
        }
        body.push_str("-->");
        body.push_str(
            "<programme channel=\"c1\" start=\"20261101180000 +0000\" stop=\"20261101190000 +0000\"><title>Show</title></programme></tv>",
        );
        let bytes = body.into_bytes();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let guide = fetch_epg_source(&format!("http://127.0.0.1:{port}/guide.xml")).unwrap();
        assert_eq!(guide.programme_count(), 1);
    }

    fn gz_guide_bytes() -> Vec<u8> {
        use std::io::Write as _;
        let xml = "<?xml version=\"1.0\"?><tv><channel id=\"c1\"><display-name>One</display-name></channel><programme channel=\"c1\" start=\"20261101180000 +0000\" stop=\"20261101190000 +0000\"><title>Show</title></programme></tv>";
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(xml.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read as _;
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            request.push(byte[0]);
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    #[test]
    fn gz_download_resumes_an_interrupted_transfer() {
        // Python's robust gzip path: the first response stops
        // mid-body with a larger Content-Length promised, and
        // the retry resumes with a Range request instead of
        // starting the transfer over.
        use std::io::Write as _;
        let gz = gz_guide_bytes();
        let part = gz.len() / 3;
        assert!(part > 0 && part < gz.len());
        let full = gz.len();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let range_seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let range_clone = std::sync::Arc::clone(&range_seen);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {full}\r\nConnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&gz[..part]).unwrap();
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            *range_clone.lock().unwrap() = request;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {part}-{}/{full}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                full - 1,
                full - part
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&gz[part..]).unwrap();
        });
        let url = format!("http://127.0.0.1:{server_port}/guide.xml.gz");
        let guide = fetch_epg_source(&url).unwrap();
        assert_eq!(guide.programme_count(), 1);
        server.join().unwrap();
        let request = range_seen.lock().unwrap().to_lowercase();
        assert!(
            request.contains(&format!("range: bytes={part}-")),
            "the retry must resume at {part}: {request}"
        );
        assert!(
            !gz_temp_path(&url).exists(),
            "a verified download deletes its temp file"
        );
    }

    #[test]
    fn gz_download_restarts_when_the_server_ignores_range() {
        // A partial from an earlier attempt is on disk, but the
        // server answers the Range request with a plain 200:
        // the download restarts clean instead of appending a
        // second copy of the body.
        use std::io::Write as _;
        let gz = gz_guide_bytes();
        let part = gz.len() / 3;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let full = gz.len();
        let url = format!("http://127.0.0.1:{server_port}/guide.xml.gz");
        let temp = gz_temp_path(&url);
        std::fs::write(&temp, &gz[..part]).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {full}\r\nConnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&gz).unwrap();
        });
        let guide = fetch_epg_source(&url).unwrap();
        assert_eq!(guide.programme_count(), 1);
        server.join().unwrap();
        assert!(!temp.exists());
    }
    use super::*;
    use crate::Channel;
    use std::collections::BTreeMap;

    fn channel(name: &str, tvg_id: &str, tvg_name: &str) -> Channel {
        Channel {
            name: name.to_string(),
            group: String::new(),
            url: "https://example.com/s".to_string(),
            tvg_id: tvg_id.to_string(),
            tvg_name: tvg_name.to_string(),
            tvg_logo: String::new(),
            unknown_attributes: BTreeMap::new(),
        }
    }

    const GUIDE: &str = r#"<?xml version="1.0"?>
<tv>
  <channel id="bbc2.uk"><display-name>BBC Two</display-name></channel>
  <channel id="bbc3.uk"><display-name>BBC Three</display-name></channel>
  <programme channel="bbc2.uk" start="20261101180000 +0000" stop="20261101190000 +0000">
    <title>News Hour</title><desc>Evening news</desc>
  </programme>
  <programme channel="bbc2.uk" start="20261101190000 +0000" stop="20261101200000 +0000">
    <title>Quiz</title><desc></desc>
  </programme>
</tv>"#;

    #[test]
    fn xmltv_parses_channels_programmes_and_times() {
        let guide = parse_xmltv(GUIDE);
        assert_eq!(guide.channels.len(), 2);
        assert_eq!(guide.programme_count(), 2);
        let first = &guide.programmes["bbc2.uk"][0];
        assert_eq!(first.title, "News Hour");
        assert_eq!(
            first.start,
            parse_xmltv_time("20261101180000 +0000").expect("time")
        );
        let (now, next) = guide.now_next("bbc2.uk", first.start + 60);
        assert_eq!(now.expect("now").title, "News Hour");
        assert_eq!(next.expect("next").title, "Quiz");
        let hits = guide.search("quiz", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, "BBC Two");
    }

    #[test]
    fn xmltv_time_offsets() {
        let utc = parse_xmltv_time("20261101180000 +0000").expect("utc");
        let plus2 = parse_xmltv_time("20261101200000 +0200").expect("plus2");
        assert_eq!(utc, plus2);
        let no_offset = parse_xmltv_time("20261101180000").expect("naive");
        assert_eq!(utc, no_offset);
    }

    #[test]
    fn xmltv_time_ignores_non_ascii_garbage() {
        // Five bytes from the end lands inside a character here: slicing
        // there panicked and took the whole guide import down.
        assert_eq!(
            parse_xmltv_time("2026-11-01T19:00:00\u{20ac}\u{20ac}"),
            None
        );
        assert_eq!(parse_xmltv_time("T\u{e9}l\u{e9}"), None);
        assert_eq!(
            parse_xmltv_time("2026-11-01T20:00:00 +0200"),
            parse_xmltv_time("20261101180000 +0000")
        );
    }

    #[test]
    fn number_guard_keeps_bbc2_off_bbc3() {
        let guide = parse_xmltv(GUIDE);
        let indexes = GuideIndexes::build(&guide.channels);
        // Playlist says "BBC 2 HD": the name alone (number stripped by
        // noise rules) must not land on BBC Three.
        let hit = match_guide_channel(
            &channel("BBC 2 HD", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit.as_deref(), Some("bbc2.uk"));
        let hit3 = match_guide_channel(
            &channel("BBC Three", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit3.as_deref(), Some("bbc3.uk"));
    }

    #[test]
    fn tvg_id_variants_match() {
        let guide = parse_xmltv(GUIDE);
        let indexes = GuideIndexes::build(&guide.channels);
        let hit = match_guide_channel(
            &channel("Whatever", "bbc2.uk@City", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit.as_deref(), Some("bbc2.uk"));
        let cands = expand_tvg_id_candidates("ESPNHD.us");
        assert!(cands.iter().any(|c| c == "ESPN.us"), "{cands:?}");
    }

    #[test]
    fn plus_sibling_wins_on_numbers() {
        // Audit N11: "+1" siblings strip to the same name, so the
        // channel numbers (and the time-shift score) must decide.
        let guide = vec![
            EpgChannel {
                id: "skyone1.uk".to_string(),
                display_name: "Sky One +1".to_string(),
            },
            EpgChannel {
                id: "skyone2.uk".to_string(),
                display_name: "Sky One +2".to_string(),
            },
        ];
        let indexes = GuideIndexes::build(&guide);
        let hit = match_guide_channel(
            &channel("Sky One +1 HD", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit.as_deref(), Some("skyone1.uk"));
        let hit2 = match_guide_channel(
            &channel("Sky One +2 HD", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit2.as_deref(), Some("skyone2.uk"));
    }

    #[test]
    fn index_buckets_hold_each_channel_once() {
        // One channel reaches the same bucket through its plain name,
        // its word-number spelling and a repeated token; the bucket
        // must still list it once (the per-channel dedupe that
        // replaced the quadratic bucket scan in GuideIndexes::build).
        let guide = vec![EpgChannel {
            id: "one.uk".to_string(),
            display_name: "Channel One One HD".to_string(),
        }];
        let indexes = GuideIndexes::build(&guide);
        for bucket in indexes
            .name_index
            .values()
            .chain(indexes.stripped_index.values())
            .chain(indexes.token_index.values())
        {
            let mut ids: Vec<&String> = bucket.iter().collect();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), bucket.len(), "duplicate id in bucket {bucket:?}");
        }
        let hit = match_guide_channel(
            &channel("Channel One", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit.as_deref(), Some("one.uk"));
    }

    #[test]
    fn regional_name_matches_via_scored_tokens() {
        // Audit N11: a bare regional name ("Granada") has no exact
        // bucket; Python finds "ITV Granada" through its token rows.
        let guide = vec![
            EpgChannel {
                id: "itv.uk".to_string(),
                display_name: "ITV".to_string(),
            },
            EpgChannel {
                id: "itvgranada.uk".to_string(),
                display_name: "ITV Granada".to_string(),
            },
        ];
        let indexes = GuideIndexes::build(&guide);
        let hit = match_guide_channel(
            &channel("Granada", "", ""),
            &indexes,
            None::<&HashSet<String>>,
        );
        assert_eq!(hit.as_deref(), Some("itvgranada.uk"));
        // The plain name still lands on the plain channel.
        let hit = match_guide_channel(&channel("ITV", "", ""), &indexes, None::<&HashSet<String>>);
        assert_eq!(hit.as_deref(), Some("itv.uk"));
    }

    #[test]
    fn names_normalize_like_python() {
        assert_eq!(canonicalize_name("BBC Two HD"), "bbc two");
        assert_eq!(replace_word_numbers("BBC Two"), "bbc 2");
        assert_eq!(strip_noise_words("News Live HD"), "news");
        let nums = significant_channel_numbers(&["BBC 2", ""]);
        assert!(nums.contains("2"));
        assert!(!numbers_disagree(&nums, &nums));
    }
    #[test]
    fn sha1_matches_python_hashlib() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"The quick brown fox jumps over the lazy dog"),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
        assert_eq!(source_key("abc"), sha1_hex(b"abc"));
    }

    #[test]
    fn merged_sources_dedupe_and_respect_playlist_opt_out() {
        // Audit E01: own first, provider second, playlist last and
        // only when allowed; stripped-text duplicates collapse.
        let own = vec![" https://a/guide.xml ".to_string()];
        let provider = vec![
            "https://a/guide.xml".to_string(),
            "https://b/g.xml".to_string(),
        ];
        let playlist = vec!["https://c/g.xml".to_string()];
        let merged = merged_epg_sources(&own, &provider, &playlist, true);
        assert_eq!(
            merged,
            [
                " https://a/guide.xml ",
                "https://b/g.xml",
                "https://c/g.xml"
            ]
        );
        let merged = merged_epg_sources(&own, &provider, &playlist, false);
        assert_eq!(merged.len(), 2);
        // The hash ignores order and surrounding whitespace.
        assert_eq!(
            hash_epg_sources(&[" b ".to_string(), "a".to_string()]),
            hash_epg_sources(&["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn auto_import_decision_matches_python() {
        // Audit E03: interval, hash, usability and stamp rules.
        let sources = vec!["https://a/guide.xml".to_string()];
        let hash = hash_epg_sources(&sources);
        let now = 1_000_000;
        // Fresh usable guide, same sources, inside the interval: no load.
        assert!(!should_auto_import_epg(
            &sources,
            &hash,
            now - 60,
            now,
            6.0,
            true
        ));
        // Interval elapsed: load.
        assert!(should_auto_import_epg(
            &sources,
            &hash,
            now - 7 * 3600,
            now,
            6.0,
            true
        ));
        // Sources changed: load.
        assert!(should_auto_import_epg(
            &sources,
            "other",
            now - 60,
            now,
            6.0,
            true
        ));
        // Guide not usable: load.
        assert!(should_auto_import_epg(
            &sources,
            &hash,
            now - 60,
            now,
            6.0,
            false
        ));
        // Never imported / future stamp: load.
        assert!(should_auto_import_epg(&sources, &hash, 0, now, 6.0, true));
        assert!(should_auto_import_epg(
            &sources,
            &hash,
            now + 10_000,
            now,
            6.0,
            true
        ));
        // Non-positive interval means always.
        assert!(should_auto_import_epg(
            &sources,
            &hash,
            now - 60,
            now,
            0.0,
            true
        ));
    }

    #[test]
    #[allow(clippy::float_cmp)] // the sanitized outputs are exact constants
    fn auto_interval_sanitizes_like_python_pr49() {
        // Python's parametrized cases: "NaN", "inf", "-inf"
        // and 1e308 hours all fall back to the six-hour default.
        assert_eq!(epg_auto_interval_seconds(f64::NAN), 6.0 * 3600.0);
        assert_eq!(epg_auto_interval_seconds(f64::INFINITY), 6.0 * 3600.0);
        assert_eq!(epg_auto_interval_seconds(f64::NEG_INFINITY), 6.0 * 3600.0);
        assert_eq!(epg_auto_interval_seconds(1e308), 6.0 * 3600.0);
        assert_eq!(epg_auto_interval_seconds(6.0), 6.0 * 3600.0);
        assert_eq!(epg_auto_interval_seconds(-2.0), 0.0);
        // Elapsed rules: missing/future stamps count as elapsed.
        assert!(epg_import_interval_elapsed(0.0, 1_000, 21_600.0));
        assert!(epg_import_interval_elapsed(f64::NAN, 1_000, 21_600.0));
        assert!(epg_import_interval_elapsed(2_000.0, 1_000, 21_600.0));
        assert!(!epg_import_interval_elapsed(900.0, 1_000, 21_600.0));
        assert!(epg_import_interval_elapsed(900.0, 30_000, 21_600.0));
        // Content-Range parsing: only the strict shape is trusted.
        assert_eq!(
            parse_content_range("bytes 100-199/200"),
            Some((100, 199, Some(200)))
        );
        assert_eq!(parse_content_range("bytes 0-99/*"), Some((0, 99, None)));
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("bytes 5/9"), None);
    }

    #[test]
    fn nested_metadata_records_are_ignored_like_python_pr52() {
        // Python PR #52, test 1: a guide whose only channel lives
        // inside <metadata> defines no channels at all, so the
        // load's zero-channel rule refuses the source and stored
        // data survives.
        let guide = parse_xmltv_checked(
            "<tv><metadata><channel id=\"station\">\
             <display-name>Wrong Station</display-name></channel></metadata></tv>",
        )
        .expect("well-formed guide parses");
        assert!(guide.channels.is_empty());
        assert_eq!(guide.programme_count(), 0);

        // Test 2 (both namespace shapes): nested copies of the
        // real channel and programme — the nested channel placed
        // BEFORE the real one, as metadata blocks usually are —
        // leave the direct records intact.
        for ns in ["", " xmlns=\"urn:example:xmltv\""] {
            let xml = format!(
                "<tv{ns}><metadata><channel id=\"station\">\
                 <display-name>Wrong Station</display-name></channel></metadata>\
                 <channel id=\"station\"><display-name>Original Station</display-name></channel>\
                 <programme channel=\"station\" start=\"20261201180000 +0000\" \
                 stop=\"20261201190000 +0000\"><title>Original Station show</title></programme>\
                 <metadata><programme channel=\"station\" start=\"20261201180000 +0000\" \
                 stop=\"20261201190000 +0000\"><title>Wrong show</title></programme></metadata></tv>"
            );
            let guide = parse_xmltv_checked(&xml).expect("guide parses");
            assert_eq!(guide.channels.len(), 1, "namespace: {ns:?}");
            assert_eq!(guide.channels[0].display_name, "Original Station");
            assert_eq!(guide.programme_count(), 1);
            assert_eq!(
                guide.programmes["station"][0].title,
                "Original Station show"
            );
        }

        // A programme nested inside a real programme cannot
        // replace it, and a title nested below a record's direct
        // children is not the record's title.
        let guide = parse_xmltv_checked(
            "<tv><channel id=\"station\"><display-name>Station</display-name></channel>\
             <programme channel=\"station\" start=\"20261201180000 +0000\" \
             stop=\"20261201190000 +0000\"><extra><title>Nested title</title></extra>\
             <programme channel=\"station\" start=\"20261201200000 +0000\" \
             stop=\"20261201210000 +0000\"><title>Inner show</title></programme>\
             <title>Real title</title></programme></tv>",
        )
        .expect("guide parses");
        assert_eq!(guide.programme_count(), 1);
        assert_eq!(guide.programmes["station"][0].title, "Real title");
    }

    #[test]
    fn checked_parse_rejects_non_guides_and_truncation() {
        // Audit E05: HTML with HTTP 200, truncated XML and damaged
        // gzip fail the source instead of replacing a good guide.
        assert!(parse_xmltv_checked("<html><body>busy</body></html>").is_err());
        assert!(parse_xmltv_checked("<tv><channel id=\"c1\">").is_err());
        assert!(parse_xmltv_checked("<tv><channel id=\"c1\"></tv>").is_err());
        assert!(parse_xmltv_checked(GUIDE).is_ok());
        let damaged = [0x1f, 0x8b, 0x08, 0x00, 0x55];
        assert!(decode_epg_bytes(&damaged).is_err());
        let plain = decode_epg_bytes(GUIDE.as_bytes()).expect("plain guide decodes");
        assert!(plain.contains("BBC Two"));
    }

    #[test]
    fn merge_upserts_slots_and_enriches_descriptions() {
        // Audit E07: duplicate slots collapse, a corrected
        // overlapping slot replaces the old row, and an exact slot
        // keeps the longer description.
        let base = parse_xmltv(GUIDE);
        let mut merged = base.clone();
        merged.merge(parse_xmltv(GUIDE));
        assert_eq!(merged.programme_count(), 2, "re-import must not duplicate");
        // An exact slot with a longer description enriches in place.
        let richer = parse_xmltv(
            r#"<tv><channel id="bbc2.uk"><display-name>BBC Two</display-name></channel>
            <programme channel="bbc2.uk" start="20261101180000 +0000" stop="20261101190000 +0000">
            <title>News Hour</title><desc>Evening news, expanded with more detail.</desc></programme></tv>"#,
        );
        merged.merge(richer);
        let rows = &merged.programmes["bbc2.uk"];
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].description,
            "Evening news, expanded with more detail."
        );
        // A corrected slot overlapping stored rows replaces them:
        // both News Hour (18:00-19:00) and Quiz (19:00-20:00)
        // overlap 18:30-19:30, so only the correction remains.
        let corrected = parse_xmltv(
            r#"<tv><channel id="bbc2.uk"><display-name>BBC Two</display-name></channel>
            <programme channel="bbc2.uk" start="20261101183000 +0000" stop="20261101193000 +0000">
            <title>Corrected</title></programme></tv>"#,
        );
        merged.merge(corrected);
        let rows = &merged.programmes["bbc2.uk"];
        let titles: Vec<&str> = rows.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Corrected"], "{rows:?}");
    }

    fn programme(start: i64, stop: i64, title: &str, description: &str) -> Programme {
        Programme {
            channel_id: "x".to_string(),
            start,
            stop,
            title: title.to_string(),
            description: description.to_string(),
            episode: String::new(),
            subtitle: String::new(),
        }
    }

    /// The pre-0070 sequential upsert, kept as the merge
    /// equivalence oracle.
    fn reference_merge(
        rows: &[Programme],
        incoming: &[Programme],
    ) -> Vec<(i64, i64, String, String)> {
        let mut rows = rows.to_vec();
        for incoming in incoming {
            rows.retain(|p| {
                !(p.start < incoming.stop && p.stop > incoming.start)
                    || (p.start == incoming.start && p.stop == incoming.stop)
            });
            if let Some(existing) = rows
                .iter_mut()
                .find(|p| p.start == incoming.start && p.stop == incoming.stop)
            {
                if existing.title != incoming.title {
                    existing.title.clone_from(&incoming.title);
                    existing.description.clone_from(&incoming.description);
                } else if incoming.description.len() > existing.description.len() {
                    existing.description.clone_from(&incoming.description);
                }
            } else {
                rows.push(incoming.clone());
            }
        }
        rows.sort_by_key(|p| p.start);
        rows.iter()
            .map(|p| (p.start, p.stop, p.title.clone(), p.description.clone()))
            .collect()
    }

    #[test]
    fn merge_fast_path_matches_the_sequential_upserts() {
        // Validation 0070: the slot-map fast path and the
        // crossing fallback must both reproduce the sequential
        // upsert semantics exactly, in every order that matters.
        let guide_with = |rows: &[Programme]| {
            let mut guide = EpgGuide::default();
            guide.channels.push(EpgChannel {
                id: "x".to_string(),
                display_name: "X".to_string(),
            });
            guide.programmes.insert("x".to_string(), rows.to_vec());
            guide
        };
        let cases: Vec<(Vec<Programme>, Vec<Programme>)> = vec![
            // Identical re-import (the fast path's home case).
            (
                vec![programme(100, 200, "A", "d1"), programme(200, 300, "B", "")],
                vec![programme(100, 200, "A", "d1"), programme(200, 300, "B", "")],
            ),
            // Exact-slot enrichment plus a fresh append.
            (
                vec![programme(100, 200, "A", "short")],
                vec![
                    programme(100, 200, "A", "a longer description"),
                    programme(200, 300, "B", ""),
                ],
            ),
            // A crossing correction replaces both stored rows.
            (
                vec![programme(100, 200, "A", ""), programme(200, 300, "B", "")],
                vec![programme(150, 250, "C", "")],
            ),
            // An exact partner AND a crossing sibling, both orders.
            (
                vec![programme(100, 200, "A", "")],
                vec![programme(100, 200, "A2", ""), programme(150, 250, "C", "")],
            ),
            (
                vec![programme(100, 200, "A", "")],
                vec![programme(150, 250, "C", ""), programme(100, 200, "A2", "")],
            ),
            // A spanning stored row is dropped by the first
            // incoming row it crosses.
            (
                vec![programme(0, 1000, "Long", "")],
                vec![programme(100, 200, "A", ""), programme(200, 300, "B", "")],
            ),
            // Incoming rows crossing each other.
            (
                vec![programme(500, 600, "Z", "")],
                vec![programme(100, 300, "A", ""), programme(200, 400, "B", "")],
            ),
            // Same-slot duplicates within one incoming list.
            (
                vec![programme(100, 200, "A", "short")],
                vec![
                    programme(100, 200, "A", "mid length"),
                    programme(100, 200, "A", "the longest description"),
                ],
            ),
        ];
        for (rows, incoming) in &cases {
            let mut guide = guide_with(rows);
            guide.merge(guide_with(incoming));
            let got: Vec<(i64, i64, String, String)> = guide.programmes["x"]
                .iter()
                .map(|p| (p.start, p.stop, p.title.clone(), p.description.clone()))
                .collect();
            assert_eq!(
                got,
                reference_merge(rows, incoming),
                "rows {rows:?} + {incoming:?}"
            );
        }
    }

    #[test]
    fn suffix_worker_builds_suffixes_from_the_store() {
        // Validation 0070: the whole suffix pipeline (store
        // snapshot, indexes, fuzzy match, row build) answers
        // from the worker, keyed to the model it was given.
        let dir = std::env::temp_dir().join(format!("iptv-suffix-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("epg.db");
        let guide = parse_xmltv(GUIDE);
        let at = parse_xmltv_time("20261101183000 +0000").expect("time");
        {
            let mut store = crate::epgstore::EpgStore::open(&path).unwrap();
            store.import_source("test", &guide, at).unwrap();
        }
        let model = std::sync::Arc::new(crate::BrowseModel::from_parts(
            vec![channel("BBC Two", "bbc2.uk", ""), channel("Other", "", "")],
            0,
        ));
        let worker = SuffixWorker::new();
        worker.build(SuffixJob {
            generation: 7,
            guide_generation: 3,
            indexes: None,
            model: model.clone(),
            store_path: path.clone(),
            at,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            if let Some(result) = worker.try_recv() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "suffix worker timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(result.generation, 7);
        assert_eq!(result.guide_generation, 3);
        assert_eq!(result.playlist_ptr, std::sync::Arc::as_ptr(&model) as usize);
        // The matches ride along for the UI highlight: row 0's
        // guide id comes from the cache, row 1 has none.
        let matches = result.matches.expect("matches ride with suffixes");
        assert_eq!(matches.get(0), Some("bbc2.uk"));
        assert_eq!(matches.get(1), None);
        let suffixes = result.suffixes.expect("store read must succeed");
        assert!(suffixes[&0].contains("News Hour"), "{suffixes:?}");
        assert!(suffixes[&0].contains("Next: Quiz"), "{suffixes:?}");
        assert!(!suffixes.contains_key(&1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suffix_worker_reuses_shared_guide_indexes() {
        let dir =
            std::env::temp_dir().join(format!("iptv-suffix-shared-indexes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("epg.db");
        let guide = parse_xmltv(GUIDE);
        let at = parse_xmltv_time("20261101183000 +0000").expect("time");
        {
            let mut store = crate::epgstore::EpgStore::open(&path).unwrap();
            store.import_source("test", &guide, at).unwrap();
        }
        let indexes = std::sync::Arc::new(GuideIndexes::build(&guide.channels));
        let model = std::sync::Arc::new(crate::BrowseModel::from_parts(
            vec![channel("BBC Two", "bbc2.uk", "")],
            0,
        ));
        let mut worker = SuffixWorkerState::default();
        let result = worker.run(&SuffixJob {
            generation: 1,
            guide_generation: 1,
            indexes: Some(std::sync::Arc::clone(&indexes)),
            model,
            store_path: path,
            at,
        });
        assert!(result.suffixes.is_some());
        let cached = &worker.indexes.as_ref().expect("indexes cached").1;
        assert!(std::sync::Arc::ptr_eq(cached, &indexes));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bulk_snapshot_and_row_guide_match_single_lookups() {
        // Audit E12: the bulk build agrees with per-channel
        // now/next and needs no per-channel index rebuilds.
        let guide = parse_xmltv(GUIDE);
        let indexes = GuideIndexes::build(&guide.channels);
        let at = parse_xmltv_time("20261101183000 +0000").expect("time");
        let bulk = guide.bulk_now_next(at);
        let entry = &bulk["bbc2.uk"];
        assert_eq!(entry.current.as_ref().expect("now").title, "News Hour");
        assert_eq!(entry.next.as_ref().expect("next").title, "Quiz");
        let channels = vec![channel("BBC 2 HD", "", ""), channel("Unknown", "", "")];
        let (suffixes, descriptions) = build_row_guide(&channels, &indexes, &bulk);
        assert!(suffixes[&0].contains("News Hour"), "{suffixes:?}");
        assert!(suffixes[&0].contains("Next: Quiz"), "{suffixes:?}");
        assert_eq!(descriptions[&0], "Evening news");
        assert!(!suffixes.contains_key(&1));
        // The match-cache path (the recurring refresh) must agree
        // exactly with the uncached build.
        let cache = GuideMatchCache::build(&channels, &indexes);
        assert_eq!(cache.get(0), Some("bbc2.uk"));
        assert_eq!(cache.get(1), None);
        let cached = row_guide_from_matches(cache.matches(), &bulk);
        assert_eq!(cached, (suffixes, descriptions));
    }

    #[test]
    fn info_message_carries_now_next_and_gap_context() {
        // Audit E10: current title/times/description, then next;
        // in a gap the next start leads.
        let guide = parse_xmltv(GUIDE);
        let rows = &guide.programmes["bbc2.uk"];
        let message = epg_info_message(Some(&rows[0]), Some(&rows[1]));
        assert!(message.starts_with("Now: News Hour ("), "{message}");
        assert!(message.contains("Evening news"), "{message}");
        assert!(message.contains("\nNext: Quiz ("), "{message}");
        let gap = epg_info_message(None, Some(&rows[1]));
        assert!(gap.starts_with("Starts at "), "{gap}");
        assert!(gap.contains("Quiz"), "{gap}");
        assert_eq!(epg_info_message(None, None), "No program currently airing.");
    }

    #[test]
    fn epg_search_guard_keeps_broad_searches_out() {
        // Audit E08: min chars, broad-match cap, All Channels only,
        // no import running, store present, guide enabled.
        assert!(should_run_epg_search(true, true, false, "news", 3, true));
        assert!(!should_run_epg_search(true, true, false, "ne", 0, true));
        assert!(!should_run_epg_search(true, true, false, "news", 76, true));
        assert!(!should_run_epg_search(true, false, false, "news", 3, true));
        assert!(!should_run_epg_search(true, true, true, "news", 3, true));
        assert!(!should_run_epg_search(true, true, false, "news", 3, false));
        assert!(!should_run_epg_search(false, true, false, "news", 3, true));
        assert_eq!(
            epg_row_label("BBC Two", &parse_xmltv(GUIDE).programmes["bbc2.uk"][0]),
            "BBC Two - News Hour (18:00–19:00)"
                .replace(
                    "18:00",
                    &local_hhmm(parse_xmltv_time("20261101180000 +0000").unwrap())
                )
                .replace(
                    "19:00",
                    &local_hhmm(parse_xmltv_time("20261101190000 +0000").unwrap())
                )
        );
    }

    #[test]
    fn channel_epg_selection_and_date_labels() {
        // Audit E09: the airing programme is the initial selection;
        // non-today rows carry a date, today's do not.
        let guide = parse_xmltv(GUIDE);
        let rows = &guide.programmes["bbc2.uk"];
        let at = rows[1].start + 60;
        assert_eq!(airing_index(rows, at), Some(1));
        assert_eq!(airing_index(rows, rows[0].start - 10), None);
        let today = epg_time_range(&rows[0], rows[0].start);
        assert!(
            !today.contains('-') || today.matches('-').count() == 1,
            "{today}"
        );
        let later = epg_time_range(&rows[0], rows[0].start + 3 * 86_400);
        assert!(later.starts_with(&local_ymd(rows[0].start)), "{later}");
    }

    #[test]
    fn worker_partial_failure_keeps_loaded_sources_and_reports() {
        // Audits E04/E05 at the worker seam: one good + one broken
        // source loads the good one and says so; a later run with
        // only the good source leaves the other's stored rows.
        let dir = std::env::temp_dir().join(format!("iptv-epg-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.xml");
        std::fs::write(
            &good,
            format!(
                "<?xml version=\"1.0\"?><tv><channel id=\"bbc2.uk\"><display-name>BBC Two</display-name></channel><channel id=\"bbc3.uk\"><display-name>BBC Three</display-name></channel><programme channel=\"bbc2.uk\" start=\"{}\" stop=\"{}\"><title>News Hour</title></programme><programme channel=\"bbc2.uk\" start=\"{}\" stop=\"{}\"><title>Quiz</title></programme></tv>",
                xmltv_hours_from_now(1),
                xmltv_hours_from_now(2),
                xmltv_hours_from_now(2),
                xmltv_hours_from_now(3)
            ),
        )
        .unwrap();
        let other = dir.join("other.xml");
        std::fs::write(
            &other,
            format!(
                "<?xml version=\"1.0\"?><tv><channel id=\"x1\"><display-name>X One</display-name></channel><programme channel=\"x1\" start=\"{}\" stop=\"{}\"><title>X Show</title></programme></tv>",
                xmltv_hours_from_now(1),
                xmltv_hours_from_now(2)
            ),
        )
        .unwrap();
        let broken = dir.join("broken.xml");
        std::fs::write(&broken, "<html>provider busy</html>").unwrap();
        let store_path = dir.join("epg.db");
        let worker = EpgWorker::new();
        worker.load(
            vec![
                good.to_string_lossy().into_owned(),
                broken.to_string_lossy().into_owned(),
            ],
            Some(store_path.clone()),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (guide, note, loaded, total) = loop {
            if let Some(result) = worker.try_recv() {
                break result.expect("one good source loads");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker never delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        // PR #48: a partial load reports its counts (1 of 2).
        assert_eq!((loaded, total), (1, 2));
        assert_eq!(guide.guide.programme_count(), 2);
        assert_eq!(guide.generation, 1);
        assert!(note.contains("1 of 2 guide sources failed"), "{note}");
        // Second run imports the other source too; third run with
        // only the first must not erase the second from the store.
        worker.load(
            vec![other.to_string_lossy().into_owned()],
            Some(store_path.clone()),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (second, _, _, _) = loop {
            if let Some(result) = worker.try_recv() {
                break result.expect("second successful source load");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker never delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        assert_eq!(second.guide.programme_count(), 3);
        assert_eq!(second.generation, 2);
        worker.load(
            vec![good.to_string_lossy().into_owned()],
            Some(store_path.clone()),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (third, _, _, _) = loop {
            if let Some(result) = worker.try_recv() {
                break result.expect("third successful source load");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker never delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        assert_eq!(third.guide.programme_count(), 3);
        assert_eq!(third.generation, 3);
        let store = crate::epgstore::EpgStore::open(&store_path).unwrap();
        assert_eq!(store.counts().unwrap(), (3, 3));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn local_datetime_formats_like_python() {
        // 2026-11-02 00:00 UTC renders as a date + HH:MM in local
        // time; only the shape is asserted (timezone-dependent).
        let text = local_datetime(1_793_952_000);
        assert_eq!(text.len(), 16, "{text}");
        assert_eq!(&text[4..5], "-");
        assert_eq!(&text[13..14], ":");
        assert_eq!(local_datetime(i64::MAX), "Unknown time");
    }
}
