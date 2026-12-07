//! Subtitle cue parsing, ported from Python's `subtitle_cues.py`:
//! SRT/WebVTT blocks and ASS/SSA dialogue events, spoken-text cleanup,
//! the file-size cap, and playback-time cue lookup.

use std::path::Path;

pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
pub const SPEAKABLE_SUFFIXES: &[&str] = &[".srt", ".vtt", ".ass", ".ssa"];

/// One subtitle cue, times in milliseconds.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Cue {
    pub start: i64,
    pub end: i64,
    pub text: String,
}

fn ms(hours: &str, minutes: &str, seconds: &str, frac: &str) -> Option<i64> {
    if hours.len() > 19 {
        return None;
    }
    let m: i64 = minutes.parse().ok()?;
    let s: i64 = seconds.parse().ok()?;
    if m >= 60 || s >= 60 {
        return None;
    }
    let h: i64 = if hours.is_empty() {
        0
    } else {
        hours.parse().ok()?
    };
    let mut frac_text = frac.to_string();
    while frac_text.len() < 3 {
        frac_text.push('0');
    }
    let f: i64 = frac_text.parse().ok()?;
    let value = ((h * 60 + m) * 60 + s) * 1000 + f;
    Some(value)
}

/// Parse one `H:MM:SS.mmm` / `MM:SS.mmm` timestamp (comma or dot).
fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.trim();
    let (main, frac) = {
        let dot = text.rfind([',', '.'])?;
        (&text[..dot], &text[dot + 1..])
    };
    if frac.is_empty() || frac.len() > 3 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<&str> = main.split(':').collect();
    match parts.as_slice() {
        [h, m, s] => {
            if m.len() > 2 || s.len() != 2 {
                return None;
            }
            ms(h, m, s, frac)
        }
        [m, s] => {
            if m.len() > 2 || s.len() != 2 {
                return None;
            }
            ms("", m, s, frac)
        }
        _ => None,
    }
}

/// Parse a full timing line `start --> end [settings]`.
fn parse_timing_line(line: &str) -> Option<(i64, i64)> {
    let (left, right) = line.trim().split_once("-->")?;
    let start = parse_timestamp(left)?;
    let end_token = right.trim().split([' ', '\t']).next().unwrap_or("");
    let end = parse_timestamp(end_token)?;
    Some((start, end))
}

/// Strip closed inline tags, preserving unclosed fragments as literal
/// text (port of `_strip_markup`).
fn strip_markup(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let bytes = text.as_bytes();
    let mut offset = 0;
    let mut scan = 0;
    let mut exhausted: Vec<char> = Vec::new();
    while scan < bytes.len() {
        // Find the next '<' or '{\'.
        let mut found: Option<(usize, char)> = None;
        let mut i = scan;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                found = Some((i, '>'));
                break;
            }
            if bytes[i] == b'{' && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                found = Some((i, '}'));
                break;
            }
            i += 1;
        }
        let Some((start, closer)) = found else {
            break;
        };
        scan = if closer == '>' { start + 1 } else { start + 2 };
        if exhausted.contains(&closer) {
            continue;
        }
        let rest = &text[scan..];
        match rest.find(closer) {
            Some(end) => {
                parts.push(text[offset..start].to_string());
                if closer == '>' && is_br_tag(&text[start..=scan + end]) {
                    // Python: a line break becomes a space, not nothing.
                    parts.push(" ".to_string());
                }
                offset = scan + end + 1;
                scan = offset;
            }
            None => {
                exhausted.push(closer);
            }
        }
    }
    parts.push(text[offset..].to_string());
    parts.concat()
}

/// Python's `<br\\s*/?\\s*>` check, case-insensitive.
fn is_br_tag(tag: &str) -> bool {
    let inner = tag
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or("");
    let inner = inner.trim_end();
    let inner = inner.strip_suffix('/').unwrap_or(inner).trim_end();
    inner.trim().eq_ignore_ascii_case("br")
}

/// The common HTML entities plus numeric references (the spoken-text
/// the named references `html.unescape` knows, via
/// `crate::subtitle_entities`).
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let Some(semi) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let entity = &tail[1..semi];
        let replacement: Option<String> = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" => Some("'".to_string()),
            "nbsp" => Some("\u{a0}".to_string()),
            _ => {
                if let Some(replacement) = crate::subtitle_entities::NAMED_ENTITIES
                    .binary_search_by_key(&entity, |(name, _)| name)
                    .ok()
                    .map(|index| crate::subtitle_entities::NAMED_ENTITIES[index].1)
                {
                    Some(replacement.to_string())
                } else if let Some(num) = entity.strip_prefix('#') {
                    let code = if let Some(hex) =
                        num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    code.and_then(char::from_u32).map(|c| c.to_string())
                } else {
                    None
                }
            }
        };
        if let Some(text) = replacement {
            out.push_str(&text);
            rest = &tail[semi + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn ass_timestamp(text: &str) -> Option<i64> {
    let text = text.trim();
    let (main, frac) = text.rsplit_once('.')?;
    if frac.is_empty() || frac.len() > 3 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<&str> = main.split(':').collect();
    if parts.len() != 3 || parts[1].len() != 2 || parts[2].len() != 2 {
        return None;
    }
    ms(parts[0], parts[1], parts[2], frac)
}

/// Whether an ASS override body switches drawing mode on.
fn drawing_mode_in(body: &str) -> Option<bool> {
    let bytes = body.as_bytes();
    let mut mode: Option<bool> = None;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1] == b'p' {
            let mut j = i + 2;
            let digits_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > digits_start
                && (j >= bytes.len() || bytes[j] == b'\\' || bytes[j].is_ascii_whitespace())
            {
                let digits = &body[digits_start..j];
                mode = Some(!digits.trim_start_matches('0').is_empty());
                i = j;
                continue;
            }
        }
        i += 1;
    }
    mode
}

/// ASS spoken text (port of `_ass_plain_text`): overrides and drawing
/// dropped, escapes become spaces.
fn ass_plain_text(text: &str) -> String {
    let mut drawing = false;
    let mut parts: Vec<String> = Vec::new();
    let mut offset = 0;
    loop {
        let opening = text[offset..].find('{').map(|i| offset + i);
        let body_end = opening.unwrap_or(text.len());
        if !drawing {
            parts.push(
                text[offset..body_end]
                    .replace('}', "")
                    .replace("\\N", " ")
                    .replace("\\n", " ")
                    .replace("\\h", " "),
            );
        }
        let Some(opening) = opening else {
            break;
        };
        let Some(closing) = text[opening + 1..].find('}').map(|i| opening + 1 + i) else {
            break;
        };
        if let Some(mode) = drawing_mode_in(&text[opening + 1..closing]) {
            drawing = mode;
        }
        offset = closing + 1;
    }
    parts
        .concat()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read ASS/SSA Dialogue events using the declared event format (port
/// of `parse_ass`).
#[must_use]
pub fn parse_ass(text: &str) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut in_events = false;
    let mut fields: Option<Vec<String>> = None;
    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.to_lowercase() == "[events]";
            fields = None;
            continue;
        }
        if !in_events {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_lowercase();
        if name == "format" {
            let declared: Vec<String> = value.split(',').map(|f| f.trim().to_lowercase()).collect();
            let unique = {
                let mut seen: Vec<&String> = Vec::new();
                let mut ok = true;
                for f in &declared {
                    if seen.contains(&f) {
                        ok = false;
                        break;
                    }
                    seen.push(f);
                }
                ok
            };
            fields = if !declared.is_empty()
                && declared.last().map(String::as_str) == Some("text")
                && unique
                && declared.iter().any(|f| f == "start")
                && declared.iter().any(|f| f == "end")
            {
                Some(declared)
            } else {
                None
            };
        } else if name == "dialogue" {
            let Some(fields) = &fields else {
                continue;
            };
            let parts: Vec<&str> = value.trim_start().splitn(fields.len(), ',').collect();
            if parts.len() != fields.len() {
                continue;
            }
            let get = |key: &str| -> &str {
                fields
                    .iter()
                    .position(|f| f == key)
                    .map_or("", |i| parts[i])
            };
            let start = ass_timestamp(get("start"));
            let end = ass_timestamp(get("end"));
            let body = ass_plain_text(get("text"));
            if let (Some(start), Some(end)) = (start, end) {
                if end > start && !body.is_empty() {
                    cues.push(Cue {
                        start,
                        end,
                        text: body,
                    });
                }
            }
        }
    }
    cues.sort();
    cues
}

/// Parse subtitle text into sorted cues (port of `parse`): ASS when the
/// hint or the content says so, otherwise SRT/WebVTT blocks.
#[must_use]
pub fn parse_cues(text: &str, format_hint: &str) -> Vec<Cue> {
    let hint = format_hint.to_lowercase();
    let hint = hint.trim_start_matches('.');
    if matches!(hint, "ass" | "ssa") {
        return parse_ass(text);
    }
    if format_hint.is_empty() {
        let head = text.trim_start_matches(['\u{feff}', ' ', '\t', '\n']);
        let lower = head.to_lowercase();
        if lower.starts_with("[script info]") || lower.starts_with("[events]") {
            return parse_ass(text);
        }
    }
    let normalized = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let is_vtt = hint == "vtt" || normalized.starts_with("WEBVTT");
    let mut cues: Vec<Cue> = Vec::new();
    for block in normalized.split("\n\n") {
        let block = block.trim_matches('\n');
        if block.is_empty() {
            continue;
        }
        let lines: Vec<&str> = block.split('\n').collect();
        if is_vtt {
            let first = lines[0];
            let metadata = first == "WEBVTT"
                || first.starts_with("WEBVTT ")
                || first.starts_with("WEBVTT\t")
                || first == "NOTE"
                || first.starts_with("NOTE ")
                || first.starts_with("NOTE\t")
                || first.trim_end_matches([' ', '\t']) == "STYLE"
                || first.trim_end_matches([' ', '\t']) == "REGION";
            if metadata {
                continue;
            }
        }
        for i in 0..lines.len().min(2) {
            let Some((start, end)) = parse_timing_line(lines[i]) else {
                continue;
            };
            let body = lines[i + 1..]
                .iter()
                .map(|part| unescape(&strip_markup(part)).trim().to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
            if !body.is_empty() && end > start {
                cues.push(Cue {
                    start,
                    end,
                    text: body,
                });
            }
            break;
        }
    }
    cues.sort();
    cues
}

/// Windows-1250 decode table for bytes 0x80..=0xFF (the
/// WHATWG index; undefined slots decode as the replacement
/// character, as Python's `errors="replace"` does).
const CP1250_HIGH: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{FFFD}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{FFFD}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{015A}', '\u{0164}', '\u{017D}', '\u{0179}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{015B}', '\u{0165}', '\u{017E}', '\u{017A}',
    '\u{00A0}', '\u{02C7}', '\u{02D8}', '\u{0141}', '\u{00A4}', '\u{0104}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{015E}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{017B}',
    '\u{00B0}', '\u{00B1}', '\u{02DB}', '\u{0142}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{0105}', '\u{015F}', '\u{00BB}', '\u{013D}', '\u{02DD}', '\u{013E}', '\u{017C}',
    '\u{0154}', '\u{00C1}', '\u{00C2}', '\u{0102}', '\u{00C4}', '\u{0139}', '\u{0106}', '\u{00C7}',
    '\u{010C}', '\u{00C9}', '\u{0118}', '\u{00CB}', '\u{011A}', '\u{00CD}', '\u{00CE}', '\u{010E}',
    '\u{0110}', '\u{0143}', '\u{0147}', '\u{00D3}', '\u{00D4}', '\u{0150}', '\u{00D6}', '\u{00D7}',
    '\u{0158}', '\u{016E}', '\u{00DA}', '\u{0170}', '\u{00DC}', '\u{00DD}', '\u{0162}', '\u{00DF}',
    '\u{0155}', '\u{00E1}', '\u{00E2}', '\u{0103}', '\u{00E4}', '\u{013A}', '\u{0107}', '\u{00E7}',
    '\u{010D}', '\u{00E9}', '\u{0119}', '\u{00EB}', '\u{011B}', '\u{00ED}', '\u{00EE}', '\u{010F}',
    '\u{0111}', '\u{0144}', '\u{0148}', '\u{00F3}', '\u{00F4}', '\u{0151}', '\u{00F6}', '\u{00F7}',
    '\u{0159}', '\u{016F}', '\u{00FA}', '\u{0171}', '\u{00FC}', '\u{00FD}', '\u{0163}', '\u{02D9}',
];

const CP1252_HIGH: [char; 128] = [
    '\u{20ac}', '\u{fffd}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{fffd}', '\u{17d}', '\u{fffd}',
    '\u{fffd}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{fffd}', '\u{17e}', '\u{178}',
    '\u{a0}', '\u{a1}', '\u{a2}', '\u{a3}', '\u{a4}', '\u{a5}', '\u{a6}', '\u{a7}', '\u{a8}',
    '\u{a9}', '\u{aa}', '\u{ab}', '\u{ac}', '\u{ad}', '\u{ae}', '\u{af}', '\u{b0}', '\u{b1}',
    '\u{b2}', '\u{b3}', '\u{b4}', '\u{b5}', '\u{b6}', '\u{b7}', '\u{b8}', '\u{b9}', '\u{ba}',
    '\u{bb}', '\u{bc}', '\u{bd}', '\u{be}', '\u{bf}', '\u{c0}', '\u{c1}', '\u{c2}', '\u{c3}',
    '\u{c4}', '\u{c5}', '\u{c6}', '\u{c7}', '\u{c8}', '\u{c9}', '\u{ca}', '\u{cb}', '\u{cc}',
    '\u{cd}', '\u{ce}', '\u{cf}', '\u{d0}', '\u{d1}', '\u{d2}', '\u{d3}', '\u{d4}', '\u{d5}',
    '\u{d6}', '\u{d7}', '\u{d8}', '\u{d9}', '\u{da}', '\u{db}', '\u{dc}', '\u{dd}', '\u{de}',
    '\u{df}', '\u{e0}', '\u{e1}', '\u{e2}', '\u{e3}', '\u{e4}', '\u{e5}', '\u{e6}', '\u{e7}',
    '\u{e8}', '\u{e9}', '\u{ea}', '\u{eb}', '\u{ec}', '\u{ed}', '\u{ee}', '\u{ef}', '\u{f0}',
    '\u{f1}', '\u{f2}', '\u{f3}', '\u{f4}', '\u{f5}', '\u{f6}', '\u{f7}', '\u{f8}', '\u{f9}',
    '\u{fa}', '\u{fb}', '\u{fc}', '\u{fd}', '\u{fe}', '\u{ff}',
];

const CP1251_HIGH: [char; 128] = [
    '\u{402}', '\u{403}', '\u{201a}', '\u{453}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{20ac}', '\u{2030}', '\u{409}', '\u{2039}', '\u{40a}', '\u{40c}', '\u{40b}', '\u{40f}',
    '\u{452}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{fffd}', '\u{2122}', '\u{459}', '\u{203a}', '\u{45a}', '\u{45c}', '\u{45b}', '\u{45f}',
    '\u{a0}', '\u{40e}', '\u{45e}', '\u{408}', '\u{a4}', '\u{490}', '\u{a6}', '\u{a7}', '\u{401}',
    '\u{a9}', '\u{404}', '\u{ab}', '\u{ac}', '\u{ad}', '\u{ae}', '\u{407}', '\u{b0}', '\u{b1}',
    '\u{406}', '\u{456}', '\u{491}', '\u{b5}', '\u{b6}', '\u{b7}', '\u{451}', '\u{2116}',
    '\u{454}', '\u{bb}', '\u{458}', '\u{405}', '\u{455}', '\u{457}', '\u{410}', '\u{411}',
    '\u{412}', '\u{413}', '\u{414}', '\u{415}', '\u{416}', '\u{417}', '\u{418}', '\u{419}',
    '\u{41a}', '\u{41b}', '\u{41c}', '\u{41d}', '\u{41e}', '\u{41f}', '\u{420}', '\u{421}',
    '\u{422}', '\u{423}', '\u{424}', '\u{425}', '\u{426}', '\u{427}', '\u{428}', '\u{429}',
    '\u{42a}', '\u{42b}', '\u{42c}', '\u{42d}', '\u{42e}', '\u{42f}', '\u{430}', '\u{431}',
    '\u{432}', '\u{433}', '\u{434}', '\u{435}', '\u{436}', '\u{437}', '\u{438}', '\u{439}',
    '\u{43a}', '\u{43b}', '\u{43c}', '\u{43d}', '\u{43e}', '\u{43f}', '\u{440}', '\u{441}',
    '\u{442}', '\u{443}', '\u{444}', '\u{445}', '\u{446}', '\u{447}', '\u{448}', '\u{449}',
    '\u{44a}', '\u{44b}', '\u{44c}', '\u{44d}', '\u{44e}', '\u{44f}',
];

/// Decode raw subtitle bytes with one of the single-byte
/// codepage tables above (bytes below 0x80 are ASCII; undefined
/// slots decode as the replacement character, as Python's
/// `errors="replace"` does).
fn decode_codepage(raw: &[u8], table: &[char; 128]) -> String {
    raw.iter()
        .map(|byte| {
            if *byte < 0x80 {
                *byte as char
            } else {
                table[usize::from(*byte) - 0x80]
            }
        })
        .collect()
}

/// Decode raw subtitle bytes honoring BOMs (UTF-32/16 before UTF-8).
/// `language_pref` is the stored language preference
/// (`"automatic"` resolves to the system language): bytes that
/// are not valid UTF-8 are read as the legacy codepage the UI
/// language implies — Windows-1250 for Hungarian (Python
/// PR #53), Windows-1251 for Cyrillic languages, Windows-1252
/// otherwise (Python's own fallback when detection fails).
fn decode_bytes(raw: &[u8], language_pref: &str) -> String {
    if raw.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || raw.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        let little = raw[0] == 0xFF;
        let units: Vec<u32> = raw[4..]
            .chunks_exact(4)
            .map(|c| {
                if little {
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]])
                } else {
                    u32::from_be_bytes([c[0], c[1], c[2], c[3]])
                }
            })
            .collect();
        return units
            .iter()
            .map(|u| char::from_u32(*u).unwrap_or('\u{fffd}'))
            .collect();
    }
    if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) {
        let little = raw[0] == 0xFF;
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| {
                if little {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return char::decode_utf16(units)
            .map(|r| r.unwrap_or('\u{fffd}'))
            .collect();
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }
    // Not valid UTF-8: a legacy single-byte file. Python runs
    // chardet and falls back to Windows-1252 when detection
    // fails; chardet's statistical choice is not reproducible
    // here, so the UI language picks the codepage instead --
    // Hungarian Windows-1250 (the PR #53 second opinion, whose
    // double-acute markers are exactly the bytes cp1250 and
    // cp1252 disagree on), Cyrillic Windows-1251, and
    // Windows-1252 for everything else, matching Python's
    // default fallback.
    let language = crate::i18n::resolve_candidates(language_pref)
        .and_then(|candidates| candidates.into_iter().next())
        .unwrap_or_default();
    let table = match language.as_str() {
        "hu" => &CP1250_HIGH,
        "ru" | "uk" | "bg" | "be" | "sr" | "mk" => &CP1251_HIGH,
        _ => &CP1252_HIGH,
    };
    decode_codepage(raw, table)
}

/// Parse a subtitle file (port of `load`): the size cap is enforced
/// while reading, and decoding follows the BOM. `language_pref`
/// is the stored language preference, used only for the
/// Hungarian Windows-1250 second opinion.
///
/// # Errors
///
/// Returns the OS error for unreadable files and the reference's
/// message for oversized ones.
pub fn load_cues(path: &Path, language_pref: &str) -> Result<Vec<Cue>, String> {
    let raw = std::fs::read(path).map_err(|e| e.to_string())?;
    if raw.len() > MAX_FILE_BYTES {
        return Err("subtitle file too large".to_string());
    }
    let text = decode_bytes(&raw, language_pref);
    let hint = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string();
    Ok(parse_cues(&text, &hint))
}

/// Index of the latest cue that has started by `ms` (port of
/// `started`).
#[must_use]
pub fn started(cues: &[Cue], ms: i64) -> Option<usize> {
    let count = cues.partition_point(|cue| cue.start <= ms);
    count.checked_sub(1)
}

/// Index of the cue showing at `ms`; the latest-starting one wins on
/// overlap (port of `active`).
#[must_use]
pub fn active(cues: &[Cue], ms: i64) -> Option<usize> {
    let mut i = started(cues, ms)?;
    loop {
        if cues[i].start <= ms && ms < cues[i].end {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

/// The subtitle review cursor (P11, Python
/// `_subtitle_review_text`): review traverses only cues that
/// have actually been shown — never the file's unplayed tail —
/// and the last shown cue stays readable through gaps.
#[derive(Clone, Debug, Default)]
pub struct ReviewCursor {
    cursor: Option<usize>,
}

impl ReviewCursor {
    /// New source, stop or track change: review starts empty.
    pub fn reset(&mut self) {
        self.cursor = None;
    }

    /// Per-sample maintenance: a newly active cue becomes the
    /// cursor; the cursor never passes the latest shown cue
    /// (a rewind pulls it back), and nothing shown means no
    /// cursor.
    pub fn on_sample(
        &mut self,
        active: Option<usize>,
        last_shown: Option<usize>,
        active_changed: bool,
    ) {
        if active_changed {
            if let Some(index) = active {
                self.cursor = Some(index);
            }
        }
        match last_shown {
            None => self.cursor = None,
            Some(last) => {
                if self.cursor.is_some_and(|cursor| cursor > last) {
                    self.cursor = Some(last);
                }
            }
        }
    }

    /// Speakable review text for one step: 0 = current (or the
    /// last shown cue, named as such, during a gap), -1 =
    /// previous, +1 = next. The cursor moves only when a cue
    /// is actually read.
    pub fn review(
        &mut self,
        cues: &[Cue],
        active: Option<usize>,
        last_shown: Option<usize>,
        step: i32,
    ) -> String {
        if cues.is_empty() {
            return "No subtitle text to read. Load a supported subtitle file.".to_string();
        }
        let Some(last) = last_shown else {
            return "No subtitle has been shown yet.".to_string();
        };
        if step == 0 {
            if let Some(index) = active {
                self.cursor = Some(index);
                return cues[index].text.clone();
            }
            self.cursor = Some(last);
            return format!("Last subtitle: {}", cues[last].text);
        }
        let base = self.cursor.unwrap_or(last);
        let target = i64::try_from(base).unwrap_or(0) + i64::from(step);
        if target < 0 {
            return "No earlier subtitle.".to_string();
        }
        let target = usize::try_from(target).unwrap_or(usize::MAX);
        if target > last {
            return "No later subtitle.".to_string();
        }
        self.cursor = Some(target);
        cues[target].text.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "iptv-sub-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::write(&path, bytes).expect("temp subtitle");
        path
    }

    #[test]
    fn hungarian_legacy_file_decodes_windows_1250() {
        // Python test_hungarian_legacy_file_with_weak_detection
        // (PR #53): "Ő is eljött." as cp1250 bytes under a
        // Hungarian UI reads as Hungarian, not replacement
        // characters.
        let body = b"1\n00:00:01,000 --> 00:00:03,000\n\xd5 is elj\xf6tt.\n";
        let path = write_temp("hu", body);
        let cues = load_cues(&path, "hu").expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            cues,
            vec![Cue {
                start: 1000,
                end: 3000,
                text: "Ő is eljött.".to_string(),
            }]
        );
    }

    #[test]
    fn hungarian_second_opinion_needs_the_hungarian_ui() {
        // The same bytes under an English UI read as
        // Windows-1252 Western accents instead: the cp1250
        // reading is Hungarian-only.
        let body = b"1\n00:00:01,000 --> 00:00:03,000\n\xd5 is elj\xf6tt.\n";
        let path = write_temp("en", body);
        let cues = load_cues(&path, "en").expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(cues.len(), 1);
        assert_ne!(cues[0].text, "Ő is eljött.");
    }

    #[test]
    fn western_legacy_file_decodes_windows_1252() {
        // BOM-less cp1252 under a Western UI: 0xE9 is é and
        // 0x97 is the em dash, where lossy UTF-8 used to emit
        // replacement characters.
        let body = b"1\n00:00:01,000 --> 00:00:03,000\nCaf\xe9 \x97 ferm\xe9\n";
        let path = write_temp("cp1252", body);
        let cues = load_cues(&path, "en").expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(cues[0].text, "Café — fermé");
    }

    #[test]
    fn cyrillic_legacy_file_decodes_windows_1251() {
        // BOM-less cp1251 under a Russian UI.
        let body = b"1\n00:00:01,000 --> 00:00:03,000\n\xcf\xf0\xe8\xe2\xe5\xf2, \xec\xe8\xf0\n";
        let path = write_temp("cp1251", body);
        let cues = load_cues(&path, "ru").expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(cues[0].text, "Привет, мир");
    }

    #[test]
    fn legacy_codepage_follows_the_ui_language() {
        // Byte 0xD5 is Ő in cp1250 and Õ in cp1252: the UI
        // language, not a detector, makes the choice.
        assert_eq!(decode_bytes(&[0xD5], "hu"), "Ő");
        assert_eq!(decode_bytes(&[0xD5], "en"), "Õ");
        assert_eq!(decode_bytes(&[0xD5], "de"), "Õ");
    }

    #[test]
    fn named_entities_beyond_the_basic_six_unescape() {
        assert_eq!(unescape("caf&eacute;"), "café");
        assert_eq!(unescape("Stra&szlig;e"), "Straße");
        assert_eq!(unescape("l&rsquo;homme"), "l’homme");
        assert_eq!(unescape("&ouml;ffnen"), "öffnen");
        // The original six and numeric references still work,
        // and unknown names pass through untouched.
        assert_eq!(unescape("a &amp; b &#8212; c"), "a & b — c");
        assert_eq!(unescape("&nosuchentity;"), "&nosuchentity;");
    }

    #[test]
    fn valid_utf8_is_untouched_by_the_second_opinion() {
        let body = "1\n00:00:01,000 --> 00:00:03,000\nŐ is eljött.\n";
        let path = write_temp("utf8", body.as_bytes());
        let cues = load_cues(&path, "hu").expect("load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(cues[0].text, "Ő is eljött.");
    }

    fn three_cues() -> Vec<Cue> {
        vec![
            Cue {
                start: 0,
                end: 1_000,
                text: "one".to_string(),
            },
            Cue {
                start: 2_000,
                end: 3_000,
                text: "two".to_string(),
            },
            Cue {
                start: 4_000,
                end: 5_000,
                text: "three".to_string(),
            },
        ]
    }

    #[test]
    fn review_cursor_walks_shown_history_only() {
        let cues = three_cues();
        let mut review = ReviewCursor::default();
        // Nothing shown yet, whatever the step.
        assert_eq!(
            review.review(&cues, None, None, 0),
            "No subtitle has been shown yet."
        );
        assert_eq!(
            review.review(&cues, None, None, -1),
            "No subtitle has been shown yet."
        );
        // No cues at all.
        assert_eq!(
            review.review(&[], None, None, 0),
            "No subtitle text to read. Load a supported subtitle file."
        );
        // Cues 0 and 1 have been shown; cue 1 is active.
        review.on_sample(Some(1), Some(1), true);
        // Next must stop at the latest shown cue, never read
        // the file's unplayed tail.
        assert_eq!(
            review.review(&cues, Some(1), Some(1), 1),
            "No later subtitle."
        );
        // Previous walks back one cue per press, to cue 0.
        assert_eq!(review.review(&cues, Some(1), Some(1), -1), "one");
        assert_eq!(
            review.review(&cues, Some(1), Some(1), -1),
            "No earlier subtitle."
        );
        // And forward again over shown history.
        assert_eq!(review.review(&cues, Some(1), Some(1), 1), "two");
    }

    #[test]
    fn review_cursor_retains_the_last_shown_cue_through_gaps() {
        let cues = three_cues();
        let mut review = ReviewCursor::default();
        review.on_sample(Some(0), Some(0), true);
        // A gap: no active cue, cue 0 remains the last shown.
        review.on_sample(None, Some(0), true);
        assert_eq!(review.review(&cues, None, Some(0), 0), "Last subtitle: one");
        // Current with an active cue reads it bare and moves
        // the cursor to it.
        assert_eq!(review.review(&cues, Some(0), Some(0), 0), "one");
        // A rewind pulls the cursor back to the rewound-to
        // latest shown cue.
        review.on_sample(Some(1), Some(1), true);
        review.on_sample(Some(0), Some(0), false);
        assert_eq!(
            review.review(&cues, Some(0), Some(0), 1),
            "No later subtitle."
        );
        review.reset();
        assert_eq!(
            review.review(&cues, Some(0), Some(0), -1),
            "No earlier subtitle."
        );
    }

    #[test]
    fn srt_and_vtt_blocks_parse() {
        let srt = "1\n00:00:01,000 --> 00:00:03,500\nHello <i>world</i> &amp; friends\n\n2\n00:00:04.000 --> 00:00:05.000\nSecond line\n";
        let cues = parse_cues(srt, "srt");
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, 1000);
        assert_eq!(cues[0].end, 3500);
        assert_eq!(cues[0].text, "Hello world & friends");
        let vtt = "WEBVTT\n\nNOTE a comment\n00:00:01.000 --> 00:00:02.000\n\n00:00:06.000 --> 00:00:07.000\nSpoken\n";
        let cues = parse_cues(vtt, "");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Spoken");
    }

    #[test]
    fn ass_dialogue_uses_declared_format() {
        let ass = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Text\nDialogue: 0,0:00:01.00,0:00:03.50,{\\pos(1,2)}Hello, world\\Nagain\nComment: 0,0:00:01.00,0:00:02.00,not spoken\n";
        let cues = parse_cues(ass, "");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start, 1000);
        assert_eq!(cues[0].text, "Hello, world again");
    }

    #[test]
    fn active_lookup_prefers_latest_start() {
        let cues = parse_cues(
            "00:00:01.000 --> 00:00:09.000\nLong\n\n00:00:03.000 --> 00:00:04.000\nShort\n",
            "srt",
        );
        assert_eq!(
            active(&cues, 3500).map(|i| cues[i].text.as_str()),
            Some("Short")
        );
        assert_eq!(
            active(&cues, 5000).map(|i| cues[i].text.as_str()),
            Some("Long")
        );
        assert_eq!(active(&cues, 500), None);
    }
}
