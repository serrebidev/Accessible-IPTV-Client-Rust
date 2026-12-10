//! Widget-free stable favorite identity and favorite-set behavior.
//!
//! Observable rules ported from the Python reference `favorites.py` (pinned
//! revision recorded in `tests/fixtures/README.md`): a favorite key is built
//! from provider-stable identity fields, never from a resolved stream URL, so
//! favorites survive playlist refreshes and never persist credentials. Plain
//! M3U channels fall back to their display name.
use crate::Channel;
use sha2::Digest as _;

/// Stored sentinel for the Favorites category. Compared and persisted in this
/// exact form; localization happens only where it is displayed.
pub const FAVORITES_SENTINEL: &str = "Favorites";

/// The name a channel is listed under: display name, then tvg-name, then
/// tvg-id, matching the Python reference's precedence.
#[must_use]
pub fn display_name(channel: &Channel) -> &str {
    for value in [&channel.name, &channel.tvg_name, &channel.tvg_id] {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    ""
}

/// The original display-metadata key used by older saved records
/// (Python `legacy_channel_key`): provider type, provider id,
/// stream id, tvg-id and display name, in that order, with blank
/// parts dropped. The stream URL is never a part, so
/// credential-bearing or refreshed URLs cannot leak into stored
/// favorite state.
#[must_use]
pub fn legacy_channel_key(channel: &Channel) -> String {
    let attribute = |key: &str| {
        channel
            .unknown_attributes
            .get(key)
            .map_or("", |value| value.trim())
    };
    let stream_id = match attribute("stream-id") {
        "" => attribute("stream_id"),
        value => value,
    };
    let mut key = String::new();
    for part in [
        attribute("provider-type"),
        attribute("provider-id"),
        stream_id,
        channel.tvg_id.trim(),
        display_name(channel),
    ] {
        if part.is_empty() {
            continue;
        }
        if !key.is_empty() {
            key.push('|');
        }
        // Most names need no escaping; borrow them instead of
        // allocating two fresh strings per part per channel.
        match escape_key_part(part) {
            std::borrow::Cow::Borrowed(clean) => key.push_str(clean),
            std::borrow::Cow::Owned(escaped) => key.push_str(&escaped),
        }
    }
    key
}

/// Keep the separator out of a field: playlists do name channels "A|B".
/// Backslashes are escaped first so an escaped separator stays unambiguous.
/// Borrowed when the part needs no escaping (the common case).
fn escape_key_part(part: &str) -> std::borrow::Cow<'_, str> {
    if part.contains('\\') {
        std::borrow::Cow::Owned(part.replace('\\', "\\\\").replace('|', "\\|"))
    } else if part.contains('|') {
        std::borrow::Cow::Owned(part.replace('|', "\\|"))
    } else {
        std::borrow::Cow::Borrowed(part)
    }
}

/// Stable identity for a channel (Python `channel_key`, PR #56):
/// a Stalker channel keys on its portal identity — two rows the
/// portal lists under one name with different play commands are
/// different channels — and everything else keeps the legacy
/// display-metadata key.
#[must_use]
pub fn channel_key(channel: &Channel) -> String {
    if crate::reminders::portal_identity(channel).is_some() {
        format!("stalker:{}", crate::reminders::station_key(channel))
    } else {
        legacy_channel_key(channel)
    }
}

/// Upgrade stored legacy Stalker keys to portal keys (Python
/// `resolve_legacy_keys`): a legacy key is replaced only when
/// every current Stalker row carrying it resolves to the SAME
/// portal key; an ambiguous legacy key stays as it is, and the
/// surviving order is preserved without duplicates.
#[must_use]
pub fn resolve_legacy_keys(keys: &[String], channels: &[Channel]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};
    let wanted: HashSet<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|key| key.starts_with("stalker|"))
        .collect();
    if wanted.is_empty() {
        return keys.to_vec();
    }
    let mut matches: HashMap<String, Option<String>> = HashMap::new();
    for channel in channels {
        if attribute(channel, "provider-type") != "stalker" {
            continue;
        }
        let old = legacy_channel_key(channel);
        if !wanted.contains(old.as_str()) {
            continue;
        }
        let new = channel_key(channel);
        match matches.entry(old) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Some(new));
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if slot.get().as_deref() != Some(new.as_str()) {
                    slot.insert(None);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    keys.iter()
        .map(|key| {
            matches
                .get(key)
                .cloned()
                .flatten()
                .unwrap_or_else(|| key.clone())
        })
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

/// Coerce stored favorite values into an ordered, duplicate-free key list:
/// blank values are dropped, duplicates collapse to their first occurrence,
/// and the surviving order is preserved. Hand-edited or stale configuration
/// data therefore degrades to fewer favorites, never to an error.
#[must_use]
pub fn normalize_keys(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|key| !key.is_empty() && seen.insert(key.clone()))
        .collect()
}

/// The persisted recent-channels MRU cap (Python keeps 20).
pub const MAX_RECENT_CHANNELS: usize = 20;

fn attribute<'a>(channel: &'a Channel, key: &str) -> &'a str {
    channel
        .unknown_attributes
        .get(key)
        .map_or("", |value| value.trim())
}

/// Python `history_key`: qualify ordinary M3U entries by
/// their playlist source, without changing default favourite
/// keys. Provider channels keep the plain key; an M3U channel
/// (playlist-id but no provider-id) is keyed
/// "m3u-history:<sha256 of playlist-id>:<channel key>", so
/// the same channel name from two playlists stays distinct
/// in the recently-watched history.
#[must_use]
pub fn history_key(channel: &Channel) -> String {
    history_key_for(channel, &channel_key(channel))
}

/// [`history_key`] for a key computed by the caller (Python
/// `_history_key`).
fn history_key_for(channel: &Channel, key: &str) -> String {
    let key = key.to_string();
    if key.is_empty()
        || !attribute(channel, "provider-id").is_empty()
        || attribute(channel, "playlist-id").is_empty()
    {
        return key;
    }
    let digest = sha2::Sha256::digest(attribute(channel, "playlist-id").as_bytes());
    let source: String = digest.iter().fold(String::with_capacity(64), |mut out, b| {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
        out
    });
    format!("m3u-history:{source}:{key}")
}

/// The legacy (plain channel key) form of a stored history
/// key: for "m3u-history:" keys, everything after the second
/// colon; any other key is itself.
fn legacy_history_name(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("m3u-history:") {
        return match rest.split_once(':') {
            Some((_, tail)) => tail.to_string(),
            None => rest.to_string(),
        };
    }
    key.to_string()
}

/// Python `history_channels`: resolve stored history keys
/// against the current channels. A key matching two distinct
/// streams resolves to nothing (ambiguity is dropped, never
/// guessed); legacy plain keys recorded before source
/// qualification still resolve. Order follows the keys, and
/// one channel appears at most once.
#[must_use]
pub fn history_channels(keys: &[String], channels: &[Channel]) -> Vec<Channel> {
    use std::collections::{HashMap, HashSet};
    let wanted: HashSet<&str> = keys.iter().map(String::as_str).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let legacy_names: HashSet<String> = keys.iter().map(|k| legacy_history_name(k)).collect();
    let mut matches: HashMap<String, Option<Channel>> = HashMap::new();
    for channel in channels {
        // Python PR #56: a Stalker row matches under both its
        // legacy key and its portal key; other rows under their
        // channel key and its source-qualified history form.
        let (old, current) = if attribute(channel, "provider-type") == "stalker" {
            (legacy_channel_key(channel), channel_key(channel))
        } else {
            let old = channel_key(channel);
            if !legacy_names.contains(&old) {
                continue;
            }
            let current = history_key_for(channel, &old);
            (old, current)
        };
        for key in [old, current.clone()] {
            if !wanted.contains(key.as_str()) {
                continue;
            }
            match matches.entry(key) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Some(channel.clone()));
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if let Some(previous) = slot.get() {
                        // Portal keys already distinguish the
                        // rows, so the URL is not compared for
                        // them (a Stalker row has no stable URL).
                        if history_key(previous) != current
                            || (!current.starts_with("stalker:") && previous.url != channel.url)
                        {
                            slot.insert(None);
                        }
                    }
                }
            }
        }
    }
    let mut result = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for key in keys {
        if let Some(Some(channel)) = matches.get(key) {
            let identity = (channel_key(channel), channel.url.clone());
            if seen.insert(identity) {
                result.push(channel.clone());
            }
        }
    }
    result
}

/// Python `history_labels`: display names for the history
/// list, disambiguated only when needed. A name shared by
/// several channels gains " — {source alias or Source
/// {number}}"; a label still repeated after that gains
/// "({Source {number}})". Source numbers are assigned in
/// first-appearance order across both passes, as Python's
/// shared counter does. `source_template` is the translated
/// "Source {number}" and `fallback_name` the translated
/// "IPTV Stream", supplied by the app.
#[must_use]
pub fn history_labels(
    channels: &[Channel],
    aliases: &std::collections::BTreeMap<String, String>,
    source_template: &str,
    fallback_name: &str,
    variant_template: &str,
) -> Vec<String> {
    let source_of = |channel: &Channel| -> Option<String> {
        let provider = attribute(channel, "provider-id");
        if !provider.is_empty() {
            return Some(provider.to_string());
        }
        let playlist = attribute(channel, "playlist-id");
        if playlist.is_empty() {
            None
        } else {
            Some(playlist.to_string())
        }
    };
    let names: Vec<String> = channels
        .iter()
        .map(|channel| {
            let name = display_name(channel);
            if name.is_empty() {
                fallback_name.to_string()
            } else {
                name.to_string()
            }
        })
        .collect();
    let sources: Vec<Option<String>> = channels.iter().map(source_of).collect();
    label_passes(names, &sources, aliases, source_template, variant_template)
}

/// The disambiguation passes shared by history rows and VOD
/// listings (Python `history_labels`): a name shared by several
/// rows gains its source label; a label still repeated after
/// that gains a source number; a label STILL repeated gains
/// " — Variant {number}" (Python PR #56), numbered per repeated
/// label in row order.
#[must_use]
pub fn label_passes(
    mut names: Vec<String>,
    sources: &[Option<String>],
    aliases: &std::collections::BTreeMap<String, String>,
    source_template: &str,
    variant_template: &str,
) -> Vec<String> {
    use std::collections::HashMap;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in &names {
        *counts.entry(name.to_lowercase()).or_default() += 1;
    }
    let mut source_numbers: HashMap<Option<String>, usize> = HashMap::new();
    let number_for = |numbers: &mut HashMap<Option<String>, usize>, source: Option<String>| {
        let next = numbers.len() + 1;
        *numbers.entry(source).or_insert(next)
    };
    for (index, source) in sources.iter().enumerate() {
        if counts[&names[index].to_lowercase()] > 1 {
            let number = number_for(&mut source_numbers, source.clone());
            let label = source
                .as_ref()
                .and_then(|key| aliases.get(key))
                .filter(|alias| !alias.is_empty())
                .cloned()
                .unwrap_or_else(|| source_template.replace("{number}", &number.to_string()));
            names[index] = format!("{} — {}", names[index], label);
        }
    }
    let mut repeated: HashMap<String, usize> = HashMap::new();
    for name in &names {
        *repeated.entry(name.to_lowercase()).or_default() += 1;
    }
    for (index, source) in sources.iter().enumerate() {
        if repeated[&names[index].to_lowercase()] > 1 {
            let number = number_for(&mut source_numbers, source.clone());
            let number_label = source_template.replace("{number}", &number.to_string());
            names[index] = format!("{} ({})", names[index], number_label);
        }
    }
    let mut repeated: HashMap<String, usize> = HashMap::new();
    for name in &names {
        *repeated.entry(name.to_lowercase()).or_default() += 1;
    }
    let mut variants: HashMap<String, usize> = HashMap::new();
    for name in &mut names {
        let folded = name.to_lowercase();
        if repeated[&folded] > 1 {
            let number = {
                let entry = variants.entry(folded).or_default();
                *entry += 1;
                *entry
            };
            let number_label = variant_template.replace("{number}", &number.to_string());
            *name = format!("{name} — {number_label}");
        }
    }
    names
}

/// Python `_remember_played_channel` (P17): record a played
/// channel under its history key. The plain channel key is
/// removed from the tail too, so a channel recorded before
/// source qualification does not appear twice.
#[must_use]
pub fn remember_recent_history(keys: &[String], channel: &Channel) -> Vec<String> {
    let key = history_key(channel);
    if key.is_empty() || keys.first().is_some_and(|front| front == &key) {
        return keys.to_vec();
    }
    let plain = legacy_channel_key(channel);
    let mut next = vec![key.clone()];
    next.extend(
        keys.iter()
            .filter(|existing| existing.as_str() != key && existing.as_str() != plain)
            .cloned(),
    );
    next.truncate(MAX_RECENT_CHANNELS);
    next
}

/// Record one played channel in the recent-channels MRU
/// (Python `_remember_played_channel`, P17): the key moves to
/// the front, duplicates collapse to the single front entry,
/// and the list truncates at [`MAX_RECENT_CHANNELS`]. A key
/// already at the front changes nothing; an empty key records
/// nothing. A/B/A therefore yields exactly `[A, B]`.
#[must_use]
pub fn remember_recent(keys: &[String], key: &str) -> Vec<String> {
    if key.is_empty() || keys.first().is_some_and(|front| front == key) {
        return keys.to_vec();
    }
    let mut next = vec![key.to_string()];
    next.extend(
        keys.iter()
            .filter(|existing| existing.as_str() != key)
            .cloned(),
    );
    next.truncate(MAX_RECENT_CHANNELS);
    next
}

/// The outcome of toggling one channel in a [`FavoriteSet`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Toggle {
    Added,
    Removed,
    /// The channel has no stable key; the set was left unchanged.
    Unchanged,
}

/// An ordered set of stable favorite keys.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FavoriteSet {
    keys: Vec<String>,
    /// Hash index over `keys` (B19): membership tests during category
    /// synchronization were O(keys) per channel, which stalls the UI
    /// thread on large playlists with many favorites. Kept in sync by
    /// every mutation; equality and storage use `keys` alone.
    index: std::collections::HashSet<String>,
}

impl FavoriteSet {
    /// Build a set from stored values, normalized defensively.
    #[must_use]
    pub fn from_stored(values: impl IntoIterator<Item = String>) -> Self {
        let keys = normalize_keys(values);
        let index = keys.iter().cloned().collect();
        Self { keys, index }
    }

    #[must_use]
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// A cheap content hash of the key list, for caches keyed on
    /// the favorite set: toggling, replacing or legacy-resolving
    /// keys changes it, untouched keys keep it. Hashing the keys
    /// (a handful) beats rescanning every channel to re-derive
    /// which rows are favorited on each UI tick.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.keys.len().hash(&mut hasher);
        for key in &self.keys {
            key.hash(&mut hasher);
        }
        hasher.finish()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    #[must_use]
    pub fn is_favorite(&self, channel: &Channel) -> bool {
        let key = channel_key(channel);
        !key.is_empty() && self.index.contains(&key)
    }

    /// Add the channel when absent, remove it when present. Toggling the
    /// same channel twice restores the original set exactly.
    /// `channels` is the current channel list, used to retire a
    /// Stalker channel's legacy key alongside its portal key
    /// (Python `toggle(..., channels=...)`, PR #56).
    pub fn toggle(&mut self, channel: &Channel, channels: &[Channel]) -> Toggle {
        let key = channel_key(channel);
        if key.is_empty() {
            return Toggle::Unchanged;
        }
        let mut remove = vec![key.clone()];
        if key.starts_with("stalker:") {
            let old = legacy_channel_key(channel);
            if self.index.contains(&old)
                && resolve_legacy_keys(std::slice::from_ref(&old), channels)
                    == std::slice::from_ref(&key)
            {
                remove.push(old);
            }
        }
        if remove.iter().any(|stored| self.index.contains(stored)) {
            self.keys.retain(|stored| !remove.contains(stored));
            for stored in &remove {
                self.index.remove(stored);
            }
            Toggle::Removed
        } else {
            self.index.insert(key.clone());
            self.keys.push(key);
            Toggle::Added
        }
    }

    /// Rewrite stored legacy Stalker keys to their portal keys
    /// against the current channels (Python resolves them when
    /// the favorites cache is invalidated, PR #56).
    pub fn resolve_legacy(&mut self, channels: &[Channel]) {
        let resolved = resolve_legacy_keys(&self.keys, channels);
        if resolved != self.keys {
            self.index = resolved.iter().cloned().collect();
            self.keys = resolved;
        }
    }

    /// Playlist indexes of favorited channels, in current playlist order.
    /// Keys with no matching channel are ignored.
    #[must_use]
    pub fn favorite_indexes(&self, channels: &[Channel]) -> Vec<usize> {
        if self.keys.is_empty() {
            return Vec::new();
        }
        channels
            .iter()
            .enumerate()
            .filter(|(_, channel)| self.is_favorite(channel))
            .map(|(index, _)| index)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_m3u;

    fn channel(text: &str) -> Channel {
        parse_m3u(text).into_iter().next().unwrap()
    }

    fn station(source: &str, name: &str) -> Channel {
        channel(&format!(
            "#EXTINF:-1 playlist-id=\"{source}\" tvg-id=\"{name}\",{name}\nhttps://example.invalid/{source}/regular\n"
        ))
    }

    #[test]
    fn history_key_qualifies_plain_m3u_only() {
        let a = station("a", "Concert");
        let b = station("b", "Concert");
        assert_eq!(channel_key(&a), channel_key(&b));
        assert_ne!(history_key(&a), history_key(&b));
        assert!(history_key(&a).starts_with("m3u-history:"));
        assert!(history_key(&a).ends_with(&channel_key(&a)));
        // Provider channels keep the plain key.
        let provider = channel(
            "#EXTINF:-1 provider-id=\"acct\" playlist-id=\"p1\" tvg-id=\"x\",Chan\nhttp://a/1\n",
        );
        assert_eq!(history_key(&provider), channel_key(&provider));
    }

    #[test]
    fn history_channels_drop_ambiguity_and_keep_legacy_keys() {
        // Mirrors Python's test_previous_and_legacy_history.
        let a = station("a", "Concert");
        let b = station("b", "Concert");
        let news = station("a", "News");
        // A legacy plain key matching two sources resolves to nothing.
        assert!(history_channels(&[channel_key(&a)], &[a.clone(), b.clone()]).is_empty());
        assert_eq!(
            history_channels(&[channel_key(&a)], std::slice::from_ref(&a)),
            vec![a.clone()]
        );
        // Recorded history keys resolve per source.
        let keys = remember_recent_history(&[], &a);
        let keys = remember_recent_history(&keys, &news);
        assert_eq!(
            history_channels(&keys, &[b.clone(), news.clone()]),
            vec![news.clone()]
        );
        // Previous channel: keys[1..] resolves the earlier channel.
        assert_eq!(
            history_channels(&keys[1..], &[a.clone(), b.clone()]),
            vec![a.clone()]
        );
    }

    #[test]
    fn history_labels_disambiguate_by_source() {
        let a = station("a", "Concert");
        let b = station("b", "Concert");
        let aliases: std::collections::BTreeMap<String, String> = [
            ("a".to_string(), "First".to_string()),
            ("b".to_string(), "Second".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            history_labels(
                &[a.clone(), b.clone()],
                &aliases,
                "Source {number}",
                "IPTV Stream",
                "Variant {number}"
            ),
            vec!["Concert — First", "Concert — Second"]
        );
        let same: std::collections::BTreeMap<String, String> = [
            ("a".to_string(), "Home".to_string()),
            ("b".to_string(), "Home".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            history_labels(
                &[a, b],
                &same,
                "Source {number}",
                "IPTV Stream",
                "Variant {number}"
            ),
            vec!["Concert — Home (Source 1)", "Concert — Home (Source 2)"]
        );
    }

    #[test]
    fn history_labels_number_still_repeated_labels_as_variants() {
        // Python PR #56: two rows from the SAME source with one
        // name stay identical through the source passes, so the
        // variant pass numbers them.
        let a = station("a", "Concert");
        let b = station("a", "Concert");
        let aliases = std::collections::BTreeMap::new();
        assert_eq!(
            history_labels(
                &[a, b],
                &aliases,
                "Source {number}",
                "IPTV Stream",
                "Variant {number}"
            ),
            vec![
                "Concert — Source 1 (Source 1) — Variant 1",
                "Concert — Source 1 (Source 1) — Variant 2"
            ]
        );
    }

    #[test]
    fn remember_recent_history_replaces_the_plain_key() {
        let a = station("a", "Concert");
        let keys = vec![channel_key(&a), "other".to_string()];
        let keys = remember_recent_history(&keys, &a);
        assert_eq!(keys, vec![history_key(&a), "other".to_string()]);
        // Already at the front: unchanged.
        assert_eq!(remember_recent_history(&keys, &a), keys);
    }

    #[test]
    fn plain_m3u_channels_key_on_display_name_only() {
        let entry = channel("#EXTINF:-1,BBC One\nhttp://a/1\n");
        assert_eq!(channel_key(&entry), "BBC One");
        // Same name in another group shares one favorite, as in Python.
        let other_group = channel("#EXTINF:-1 group-title=\"News\",BBC One\nhttp://b/2\n");
        assert_eq!(channel_key(&other_group), "BBC One");
    }

    #[test]
    fn provider_fields_and_tvg_id_form_the_key_before_the_name() {
        let entry = channel(
            "#EXTINF:-1 provider-type=\"xtream\" provider-id=\"acct\" stream-id=\"42\" tvg-id=\"bbc.uk\",BBC One\nhttp://a/1\n",
        );
        assert_eq!(channel_key(&entry), "xtream|acct|42|bbc.uk|BBC One");
    }

    #[test]
    fn url_changes_never_change_the_key_and_credentials_never_enter_it() {
        let first = channel("#EXTINF:-1 tvg-id=\"bbc.uk\",BBC One\nhttp://user:pass@a/1\n");
        let refreshed = channel("#EXTINF:-1 tvg-id=\"bbc.uk\",BBC One\nhttp://other:secret@b/9\n");
        assert_eq!(channel_key(&first), channel_key(&refreshed));
        assert!(!channel_key(&first).contains("pass"));
        assert!(!channel_key(&first).contains("http"));
        // A changed tvg-id is a changed identity.
        let moved = channel("#EXTINF:-1 tvg-id=\"bbc.us\",BBC One\nhttp://a/1\n");
        assert_ne!(channel_key(&first), channel_key(&moved));
    }

    #[test]
    fn separators_and_backslashes_in_names_are_escaped() {
        let entry = channel("#EXTINF:-1,A|B \\ C\nhttp://a/1\n");
        assert_eq!(channel_key(&entry), "A\\|B \\\\ C");
        let plain = channel("#EXTINF:-1,A\nhttp://a/1\n");
        let piped = channel("#EXTINF:-1,A|B\nhttp://a/1\n");
        assert_ne!(channel_key(&plain), channel_key(&piped));
    }

    #[test]
    fn display_name_falls_back_to_tvg_name_then_tvg_id() {
        let named = channel("#EXTINF:-1 tvg-id=\"id1\" tvg-name=\"Tvg Name\",\nhttp://a\n");
        assert_eq!(display_name(&named), "Tvg Name");
        let id_only = channel("#EXTINF:-1 tvg-id=\"id2\",\nhttp://a\n");
        assert_eq!(display_name(&id_only), "id2");
        let bare = channel("http://a\n");
        assert_eq!(display_name(&bare), "");
        assert_eq!(channel_key(&bare), "");
    }

    #[test]
    fn normalization_drops_blanks_and_duplicates_preserving_order() {
        let stored = vec![
            "  BBC One ".to_owned(),
            String::new(),
            "   ".to_owned(),
            "CNN".to_owned(),
            "BBC One".to_owned(),
        ];
        assert_eq!(normalize_keys(stored), ["BBC One", "CNN"]);
    }

    #[test]
    fn toggle_is_exactly_once_and_unkeyable_channels_do_not_change_the_set() {
        let mut set = FavoriteSet::default();
        let entry = channel("#EXTINF:-1,BBC One\nhttp://a/1\n");
        assert_eq!(set.toggle(&entry, &[]), Toggle::Added);
        assert!(set.is_favorite(&entry));
        assert_eq!(set.toggle(&entry, &[]), Toggle::Removed);
        assert!(!set.is_favorite(&entry));
        assert!(set.is_empty());
        let bare = channel("http://a\n");
        assert_eq!(set.toggle(&bare, &[]), Toggle::Unchanged);
        assert!(set.is_empty());
    }

    fn stalker_row(id: &str, cmd: &str) -> Channel {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("provider-type".to_string(), "stalker".to_string());
        attrs.insert("provider-id".to_string(), "portal-a".to_string());
        attrs.insert("cmd".to_string(), cmd.to_string());
        attrs.insert("id".to_string(), id.to_string());
        Channel {
            name: "Portal One".to_string(),
            group: String::new(),
            url: String::new(),
            tvg_id: String::new(),
            tvg_name: String::new(),
            tvg_logo: String::new(),
            unknown_attributes: attrs,
        }
    }

    #[test]
    fn stalker_favorites_distinguish_same_name_rows_and_keep_safe_legacy_keys() {
        // Python test_stalker_favorites_and_history_distinguish_same_name_
        // and_keep_safe_legacy_keys (PR #56): same-name portal rows
        // key apart by portal identity; a legacy key upgrades only
        // when it names exactly one current row.
        let one = stalker_row("17", "ffmpeg http://portal/live/17");
        let two = stalker_row("18", "ffmpeg http://portal/live/18");
        assert_eq!(legacy_channel_key(&one), legacy_channel_key(&two));
        assert_ne!(channel_key(&one), channel_key(&two));
        assert!(channel_key(&one).starts_with("stalker:"));
        let legacy = legacy_channel_key(&one);
        // Ambiguous while both rows are present: the legacy key stays.
        assert_eq!(
            resolve_legacy_keys(std::slice::from_ref(&legacy), &[one.clone(), two.clone()]),
            vec![legacy.clone()]
        );
        // Unambiguous with one row: it upgrades, and history
        // resolves the stored legacy key to that row.
        assert_eq!(
            resolve_legacy_keys(std::slice::from_ref(&legacy), std::slice::from_ref(&one)),
            vec![channel_key(&one)]
        );
        assert_eq!(
            history_channels(std::slice::from_ref(&legacy), std::slice::from_ref(&one)),
            vec![one.clone()]
        );
        // Toggling retires the legacy alias with the portal key.
        let mut set = FavoriteSet::from_stored([legacy.clone()]);
        set.resolve_legacy(std::slice::from_ref(&one));
        assert_eq!(set.keys(), [channel_key(&one)]);
        assert_eq!(
            set.toggle(&one, std::slice::from_ref(&one)),
            Toggle::Removed
        );
        assert!(set.is_empty());
        let mut set = FavoriteSet::from_stored([legacy]);
        assert_eq!(
            set.toggle(&one, std::slice::from_ref(&one)),
            Toggle::Removed
        );
        assert!(set.is_empty());
    }

    #[test]
    fn membership_index_stays_in_sync_with_toggles() {
        // B19 regression: the hash index must agree with the key list
        // after every toggle, or favorites silently vanish.
        let mut set = FavoriteSet::from_stored(["Alpha".to_owned(), "Bravo".to_owned()]);
        let alpha = channel("#EXTINF:-1,Alpha\nu1\n");
        let bravo = channel("#EXTINF:-1,Bravo\nu2\n");
        assert!(set.is_favorite(&alpha));
        assert_eq!(set.toggle(&alpha, &[]), Toggle::Removed);
        assert!(!set.is_favorite(&alpha));
        assert!(set.is_favorite(&bravo));
        assert_eq!(set.toggle(&alpha, &[]), Toggle::Added);
        assert!(set.is_favorite(&alpha));
        assert_eq!(
            set,
            FavoriteSet::from_stored(["Bravo".to_owned(), "Alpha".to_owned()])
        );
    }

    #[test]
    fn fingerprint_tracks_set_changes() {
        // The browser's favorite-rows cache keys on this: equal
        // sets share it, every toggle changes it.
        let mut set = FavoriteSet::from_stored(["Alpha".to_owned()]);
        let before = set.fingerprint();
        assert_eq!(
            before,
            FavoriteSet::from_stored(["Alpha".to_owned()]).fingerprint()
        );
        let alpha = channel("#EXTINF:-1,Alpha\nu1\n");
        assert_eq!(set.toggle(&alpha, &[]), Toggle::Removed);
        assert_ne!(set.fingerprint(), before);
        assert_eq!(set.toggle(&alpha, &[]), Toggle::Added);
        assert_eq!(set.fingerprint(), before);
    }

    #[test]
    fn recent_history_is_a_deduped_twenty_entry_mru() {
        let keys: Vec<String> = Vec::new();
        let keys = remember_recent(&keys, "A");
        let keys = remember_recent(&keys, "B");
        // A/B/A: A promoted to the front, still a single entry.
        let keys = remember_recent(&keys, "A");
        assert_eq!(keys, ["A", "B"]);
        // Already at the front: no reorder, no growth.
        assert_eq!(remember_recent(&keys, "A"), ["A", "B"]);
        // Empty keys record nothing.
        assert_eq!(remember_recent(&keys, ""), ["A", "B"]);
        // The cap holds at 20, newest first.
        let mut keys: Vec<String> = Vec::new();
        for n in 0..25 {
            keys = remember_recent(&keys, &format!("K{n}"));
        }
        assert_eq!(keys.len(), 20);
        assert_eq!(keys[0], "K24");
        assert_eq!(keys[19], "K5");
    }

    #[test]
    fn filtering_uses_playlist_order_and_ignores_unknown_keys() {
        let channels =
            parse_m3u("#EXTINF:-1,Alpha\nu1\n#EXTINF:-1,Bravo\nu2\n#EXTINF:-1,Charlie\nu3\n");
        let set = FavoriteSet::from_stored([
            "Charlie".to_owned(),
            "Ghost".to_owned(),
            "Alpha".to_owned(),
        ]);
        assert_eq!(set.favorite_indexes(&channels), [0, 2]);
    }
}
