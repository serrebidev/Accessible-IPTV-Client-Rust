//! Casting protocol cores, ported from the Python Caster stack
//! (`caster_engine.py`, `caster_devices.py`, `caster_extras.py`): media
//! helpers, SSDP discovery, UPnP/DLNA control, Roku ECP, Kodi JSON-RPC,
//! the Sonos DIDL builder, and the stream proxy's header normalization.

use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use rust_cast::channels::media::{GenericMediaMetadata, Media, Metadata, StreamType};

// ---------------------------------------------------------------------------
// Media helpers (caster_engine.py)
// ---------------------------------------------------------------------------

/// The URL with query and fragment removed.
#[must_use]
pub fn url_path(url: &str) -> &str {
    url.split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url)
}

fn mime_by_extension(path: &str) -> Option<&'static str> {
    let lower = path.to_lowercase();
    let ext = lower.rsplit('.').next()?;
    if ext == lower {
        return None;
    }
    Some(match ext {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ts" | "m2ts" => "video/mp2t",
        "mpeg" | "mpg" => "video/mpeg",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "aac" => "audio/aac",
        "m4a" => "audio/x-m4a",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/x-wav",
        "m3u8" | "m3u" => "application/vnd.apple.mpegurl",
        _ => return None,
    })
}

/// Port of `guess_mime`: by extension, then the AAC hint, then the
/// radio-stream default.
#[must_use]
pub fn guess_mime(url: &str) -> String {
    if let Some(mime) = mime_by_extension(url_path(url)) {
        return mime.to_string();
    }
    if url.to_lowercase().contains("aac") {
        return "audio/aac".to_string();
    }
    "audio/mpeg".to_string()
}

/// The media type to tell Roku Media Player (port of `roku_mime`).
#[allow(clippy::case_sensitive_file_extension_comparisons)] // path is lowercased first
#[must_use]
pub fn roku_mime(url: &str) -> String {
    let path = url_path(url).to_lowercase();
    if path.ends_with(".m3u8") || path.ends_with(".m3u") {
        return "application/vnd.apple.mpegurl".to_string();
    }
    if let Some(mime) = mime_by_extension(&path) {
        return roku_mime_for_media(mime);
    }
    "video/mp4".to_string()
}

/// Roku's label for a known media type: HLS stays HLS, WAV takes
/// Roku's spelling, other audio passes through, and everything
/// else is presented as MP4 (the non-audio tail of `roku_mime`).
#[must_use]
pub fn roku_mime_for_media(mime: &str) -> String {
    if mime == "application/vnd.apple.mpegurl" {
        return mime.to_string();
    }
    if mime == "audio/x-wav" {
        return "audio/wav".to_string();
    }
    if mime.starts_with("audio/") {
        return mime.to_string();
    }
    "video/mp4".to_string()
}

/// The MIME a cast actually uses: the media type probed from the
/// original stream, carried independently of the playback URL
/// (port of `casting.py`'s probe-then-play split). The playback URL
/// may be an opaque proxy path (`/s/<hash>`) that says nothing
/// about the format; only without a probed type do we fall back to
/// the URL. The fallback differs from `guess_mime` in one place
/// that matters: `guess_mime` is only a guess (the reference keeps
/// it for labels), and its extensionless default is audio — but a
/// cast that treats an unknown source as audio sends a TV channel
/// to a receiver as sound alone. An unknown source with no
/// extension evidence is therefore treated as video-class
/// (`video/mp4`, the same default `roku_mime` uses), never audio.
#[must_use]
pub fn effective_mime(probed: Option<&str>, url: &str) -> String {
    match probed {
        Some(mime) if !mime.is_empty() => mime.to_string(),
        _ => match mime_by_extension(url_path(url)) {
            Some(mime) => mime.to_string(),
            None if url.to_lowercase().contains("aac") => "audio/aac".to_string(),
            None => "video/mp4".to_string(),
        },
    }
}

/// What a bounded probe learned about a stream (the Rust shape of
/// Python `probe_media`'s result plus `_probe_codecs`' codec
/// names): the container-level MIME, whether the stream is audio
/// alone (`None` = the probe could not tell, which the reference
/// is careful never to upgrade to a fact), whether it is live, and
/// the first video/audio codec names when a codec probe ran.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbedMedia {
    pub mime: String,
    pub is_audio: Option<bool>,
    pub is_live: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
}

impl ProbedMedia {
    /// The no-evidence description of a URL: the fallback MIME and
    /// everything else unknown. A failed probe must look like
    /// this, not like a measured audio stream.
    #[must_use]
    pub fn unknown(url: &str) -> Self {
        Self {
            mime: effective_mime(None, url),
            is_audio: None,
            is_live: false,
            video_codec: None,
            audio_codec: None,
        }
    }

    /// Whether the probe proved the stream carries sound alone.
    #[must_use]
    pub fn is_audio_only(&self) -> bool {
        self.is_audio == Some(true)
    }
}

/// Bytes read to identify a stream (Python's `PROBE_BYTES`):
/// enough to find the TS packet stride several times over even
/// when the response begins mid-packet.
pub const PROBE_BYTES: usize = 2048;

/// Decide a probe result from a response head and its
/// Content-Type (the decision half of Python `probe_media`, kept
/// pure so fixtures can drive it): magic bytes win over headers,
/// because IPTV servers lie about Content-Type. `guessed` is the
/// URL's `guess_mime`, used only when neither magic nor a known
/// Content-Type says anything — and then `is_audio` stays
/// `None`, unknown rather than guessed.
#[must_use]
pub fn probe_decision(url: &str, head: &[u8], content_type: &str) -> ProbedMedia {
    let mut result = ProbedMedia {
        mime: guess_mime(url),
        is_audio: None,
        is_live: false,
        video_codec: None,
        audio_codec: None,
    };
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if ct == "application/vnd.apple.mpegurl" || ct == "application/x-mpegurl" {
        result.mime = ct;
        result.is_audio = Some(false);
        result.is_live = true;
        return result;
    }
    let (is_audio, mime): (Option<bool>, Option<&str>) = if looks_like_mpegts(head) {
        (Some(false), Some("video/mp2t"))
    } else if head.starts_with(b"ID3")
        || head.starts_with(b"\xff\xfb")
        || head.starts_with(b"\xff\xf3")
    {
        (Some(true), Some("audio/mpeg"))
    } else if head.starts_with(b"OggS") {
        (Some(true), Some("audio/ogg"))
    } else if head.starts_with(b"fLaC") {
        (Some(true), Some("audio/flac"))
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE".as_slice()) {
        (Some(true), Some("audio/wav"))
    } else if head.get(4..8) == Some(b"ftyp".as_slice()) {
        (Some(false), Some("video/mp4"))
    } else if is_known_audio_type(&ct) {
        (Some(true), None)
    } else if is_known_video_type(&ct) {
        (Some(false), None)
    } else {
        (None, None)
    };
    if let Some(audio) = is_audio {
        result.is_audio = Some(audio);
        result.mime = mime.map_or_else(|| ct.clone(), ToString::to_string);
    }
    // MPEG-TS over HTTP is a live channel (segmented streams
    // aside); true VOD responses report Content-Length instead.
    result.is_live = result.mime == "video/mp2t";
    if head.is_empty() && ct.is_empty() {
        // Every attempt failed, so nothing was measured: the MIME
        // above is the URL guess, and calling the stream VOD on no
        // evidence drops the live protections. Treating it as
        // live only turns those protections on (the reference's
        // reasoning, kept verbatim in spirit).
        result.is_live = true;
    }
    result
}

fn is_known_audio_type(ct: &str) -> bool {
    matches!(
        ct,
        "audio/mpeg"
            | "audio/aac"
            | "audio/aacp"
            | "audio/mp4"
            | "audio/x-m4a"
            | "audio/ogg"
            | "audio/flac"
            | "audio/x-flac"
            | "audio/wav"
            | "audio/x-wav"
    )
}

fn is_known_video_type(ct: &str) -> bool {
    matches!(
        ct,
        "video/mp4"
            | "video/webm"
            | "video/mp2t"
            | "video/mpeg"
            | "video/x-matroska"
            | "video/quicktime"
            | "video/x-msvideo"
    )
}

/// Probe a URL for content type, audio-ness and live-ness (port
/// of Python `probe_media`): a bounded Range read — up to five
/// attempts inside an eight-second total budget, three seconds
/// each, because one sample from a load-balanced CDN is too
/// little evidence to decide on. Local files are decided from
/// extension plus magic bytes, as in the reference.
#[must_use]
pub fn probe_media(url: &str) -> ProbedMedia {
    if !url.to_lowercase().starts_with("http://") && !url.to_lowercase().starts_with("https://") {
        let mut result = ProbedMedia {
            mime: mime_by_extension(url_path(url))
                .unwrap_or("application/octet-stream")
                .to_string(),
            is_audio: None,
            is_live: false,
            video_codec: None,
            audio_codec: None,
        };
        result.is_audio = Some(result.mime.starts_with("audio/"));
        if let Ok(head) = read_file_head(url, PROBE_BYTES) {
            if looks_like_mpegts(&head) {
                result.mime = "video/mp2t".to_string();
                result.is_audio = Some(false);
            }
        }
        return result;
    }
    let agent: ureq::Agent = crate::http::http_agent_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut head: Vec<u8> = Vec::new();
    let mut ct = String::new();
    for attempt in 0..5 {
        if Instant::now() >= deadline {
            break;
        }
        let attempt_result = agent
            .get(url)
            .header("User-Agent", "caster/1.0")
            .header("Range", &format!("bytes=0-{}", PROBE_BYTES - 1))
            .call();
        if let Ok(mut response) = attempt_result {
            let body_ct = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = response
                .body_mut()
                .with_config()
                .limit(u64::try_from(PROBE_BYTES).unwrap_or(2048))
                .read_to_vec()
                .unwrap_or_default();
            if body.len() > head.len() {
                head = body;
                ct = body_ct;
            }
        }
        // Enough bytes to prove a packet stride is enough to
        // decide on; everything working answers in full first time.
        if head.len() > 3 * 188 {
            break;
        }
        if attempt < 4 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let backoff = Duration::from_millis(300 * (1 << attempt));
            std::thread::sleep(backoff.min(remaining));
        }
    }
    probe_decision(url, &head, &ct)
}

fn read_file_head(path: &str, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0_u8; limit];
    let read = file.read(&mut buffer)?;
    buffer.truncate(read);
    Ok(buffer)
}

/// The codec names in an `ffmpeg -i` banner, video first (port of
/// Python `_probe_codecs`' parse): lines shaped
/// `Stream #0:1[..](lang): Video: h264 ...`.
#[must_use]
pub fn parse_codec_banner(report: &str) -> (Option<String>, Option<String>) {
    let mut video = None;
    let mut audio = None;
    for line in report.lines() {
        let (at, is_video) = if let Some(at) = line.find(": Video: ") {
            (at, true)
        } else if let Some(at) = line.find(": Audio: ") {
            (at, false)
        } else {
            continue;
        };
        let rest = &line[at + 9..];
        let codec: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<String>()
            .to_lowercase();
        if codec.is_empty() {
            continue;
        }
        if is_video && video.is_none() {
            video = Some(codec);
        } else if !is_video && audio.is_none() {
            audio = Some(codec);
        }
    }
    (video, audio)
}

/// Run the bounded codec probe (port of Python `_probe_codecs`):
/// `ffmpeg -i` with small analyse/probe sizes and an eight-second
/// kill, parsing whatever banner arrived by then. Costs a whole
/// connection to the source — callers on one-stream providers run
/// it sequentially, never beside another probe (see the worker).
#[must_use]
pub fn probe_codecs(url: &str) -> (Option<String>, Option<String>) {
    let args = [
        "-hide_banner",
        "-analyzeduration",
        "2000000",
        "-probesize",
        "2000000",
        "-i",
        url,
    ];
    let spawned = crate::hidden_command(crate::ffmpeg::ffmpeg_path())
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        return (None, None);
    };
    let mut pipe = child.stderr.take();
    let drain = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buffer = Vec::new();
        if let Some(pipe) = &mut pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        String::from_utf8_lossy(&buffer).into_owned()
    });
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let _ = child.wait();
    let report = drain.join().unwrap_or_default();
    parse_codec_banner(&report)
}

/// A video id from a `YouTube` URL, when present (port of `youtube_id`):
/// after `v=`, `youtu.be/`, `/shorts/` or `/embed/`, 6+ id characters.
#[must_use]
pub fn youtube_id(url: &str) -> Option<String> {
    for marker in ["v=", "youtu.be/", "/shorts/", "/embed/"] {
        if let Some(at) = url.find(marker) {
            let rest = &url[at + marker.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if id.len() >= 6 {
                return Some(id);
            }
        }
    }
    None
}

/// Whether these bytes are really MPEG-TS (port of
/// `_looks_like_mpegts`): the sync byte repeating at the packet stride,
/// searched at any offset for mid-packet starts, four hits required.
#[must_use]
pub fn looks_like_mpegts(head: &[u8]) -> bool {
    if head.first() == Some(&0x47) {
        if head.len() >= 189 && head[188] == 0x47 {
            return true;
        }
        if head.len() >= 193 && head[192] == 0x47 {
            return true;
        }
    }
    for stride in [188_usize, 192] {
        for start in 1..stride {
            if start + 3 * stride >= head.len() {
                break;
            }
            if (0..4).all(|n| head[start + n * stride] == 0x47) {
                return true;
            }
        }
    }
    false
}

/// Escape text for XML content (`&`, `<`, `>`).
#[must_use]
pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---------------------------------------------------------------------------
// SSDP (caster_devices.py / caster_extras.py)
// ---------------------------------------------------------------------------

/// M-SEARCH for one search target; returns the LOCATION of each
/// responder, deduplicated (port of `_ssdp_search`): the search is
/// repeated up to three times across the window because SSDP is lossy.
#[must_use]
pub fn ssdp_search(search_target: &str, timeout_seconds: u64) -> Vec<String> {
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: {}\r\nST: {search_target}\r\n\r\n",
        timeout_seconds.saturating_sub(1).max(1)
    );
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(400)));
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut locations: Vec<String> = Vec::new();
    let mut searches = 0;
    let mut next_search = Instant::now();
    let mut buffer = vec![0_u8; 65536];
    while Instant::now() < deadline {
        if Instant::now() >= next_search && searches < 3 {
            let _ = socket.send_to(msg.as_bytes(), "239.255.255.250:1900");
            searches += 1;
            next_search = Instant::now() + Duration::from_secs(timeout_seconds) / 4;
        }
        if let Ok(n) = socket.recv(&mut buffer) {
            {
                let text = String::from_utf8_lossy(&buffer[..n]);
                for line in text.lines() {
                    if line.to_lowercase().starts_with("location:") {
                        let location = line.split_once(':').map(|(_, v)| v.trim().to_string());
                        if let Some(location) = location {
                            if !location.is_empty() && !locations.contains(&location) {
                                locations.push(location);
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
    locations
}

// ---------------------------------------------------------------------------
// UPnP / DLNA (caster_extras.py)
// ---------------------------------------------------------------------------

/// One discovered media renderer.
#[derive(Clone, Debug)]
pub struct CastDevice {
    pub name: String,
    pub control_url: String,
    pub manufacturer: String,
    pub sink_mimes: Vec<String>,
    pub kind: CastKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CastKind {
    Upnp,
    Roku,
    Chromecast,
    Kodi,
    Sonos,
    AirPlay,
}

fn tag_text(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)? + start;
    Some(unescape_basic(body[start..end].trim()))
}

fn unescape_basic(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Minimal URL resolution for control URLs (absolute, root-relative,
/// or relative to the description URL's directory).
#[must_use]
pub fn url_join(base: &str, relative: &str) -> String {
    if relative.starts_with("http://") || relative.starts_with("https://") {
        return relative.to_string();
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return relative.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if let Some(stripped) = relative.strip_prefix('/') {
        return format!("{scheme}://{authority}/{stripped}");
    }
    let path = &rest[authority_end..];
    let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
    format!("{scheme}://{authority}{dir}{relative}")
}

/// Parse a device description into (name, `AVTransport` control URL,
/// `ConnectionManager` control URL, manufacturer), per
/// `_upnp_fetch_control`.
#[must_use]
pub fn parse_device_description(
    location: &str,
    body: &str,
) -> Option<(String, String, String, String)> {
    let name = tag_text(body, "friendlyName").unwrap_or_else(|| location.to_string());
    let maker = tag_text(body, "manufacturer").unwrap_or_default();
    let mut av_url = String::new();
    let mut cm_url = String::new();
    for service in body.split("<service>").skip(1) {
        let Some(end) = service.find("</service>") else {
            continue;
        };
        let service = &service[..end];
        let Some(control) = tag_text(service, "controlURL") else {
            continue;
        };
        let url = url_join(location, &control);
        if service.contains("AVTransport") && av_url.is_empty() {
            av_url = url;
        } else if service.contains("ConnectionManager") && cm_url.is_empty() {
            cm_url = url;
        }
    }
    if av_url.is_empty() {
        return None;
    }
    Some((name, av_url, cm_url, maker))
}

fn soap_envelope(inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>{inner}</s:Body></s:Envelope>"
    )
}

fn soap_post(
    control_url: &str,
    service: &str,
    action: &str,
    inner: &str,
    timeout: Duration,
) -> Result<String, String> {
    let body = soap_envelope(inner);
    let _ = timeout; // per-call timeouts ride ureq defaults in this port
    let mut response = ureq::post(control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            &format!("\"urn:schemas-upnp-org:service:{service}:1#{action}\""),
        )
        .send(body.as_str())
        .map_err(|e| format!("Cast request failed: {e}"))?;
    response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Cast request failed: {e}"))
}

/// The renderer's accepted content types from `GetProtocolInfo` (port of
/// `upnp_sink_mimes`); empty means "did not say", not "nothing".
#[must_use]
pub fn upnp_sink_mimes(connection_manager_url: &str) -> Vec<String> {
    if connection_manager_url.is_empty() {
        return Vec::new();
    }
    let args = "<u:GetProtocolInfo xmlns:u=\"urn:schemas-upnp-org:service:ConnectionManager:1\"/>";
    let Ok(xml) = soap_post(
        connection_manager_url,
        "ConnectionManager",
        "GetProtocolInfo",
        args,
        Duration::from_secs(5),
    ) else {
        return Vec::new();
    };
    let Some(sink) = tag_text(&xml, "Sink") else {
        return Vec::new();
    };
    let mut mimes: Vec<String> = Vec::new();
    for entry in sink.split(',') {
        let parts: Vec<&str> = entry.trim().split(':').collect();
        if parts.len() >= 3 && parts[2].contains('/') {
            let mime = parts[2]
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if !mime.is_empty() && !mimes.contains(&mime) {
                mimes.push(mime);
            }
        }
    }
    mimes
}

/// Discover DLNA renderers: SSDP for `MediaRenderer`, then a description
/// fetch per location (port of `upnp_discover`).
#[must_use]
pub fn upnp_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let mut devices = Vec::new();
    for location in ssdp_search(
        "urn:schemas-upnp-org:device:MediaRenderer:1",
        timeout_seconds,
    ) {
        let Ok(mut response) = ureq::get(&location).call() else {
            continue;
        };
        let Ok(body) = response.body_mut().read_to_string() else {
            continue;
        };
        if let Some((name, av_url, cm_url, maker)) = parse_device_description(&location, &body) {
            let sink = upnp_sink_mimes(&cm_url);
            devices.push(CastDevice {
                name,
                control_url: av_url,
                manufacturer: maker,
                sink_mimes: sink,
                kind: CastKind::Upnp,
            });
        }
    }
    devices
}

/// The DIDL-Lite metadata for a cast (the `SetAVTransportURI` payload).
#[must_use]
pub fn upnp_didl(media_url: &str, title: &str, mime: &str, upnp_class: &str) -> String {
    let proto = if mime.is_empty() { "*" } else { mime };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>{upnp_class}</upnp:class><res protocolInfo=\"http-get:*:{proto}:DLNA.ORG_OP=01;DLNA.ORG_CI=0\">{}</res></item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(media_url)
    )
}

/// Send `SetAVTransportURI` + Play (port of `upnp_play`).
///
/// # Errors
///
/// Returns the transport failure text.
/// Whether a device is a Sonos speaker (its DIDL differs: an
/// audio item class, no video).
#[must_use]
pub fn is_sonos(device: &CastDevice) -> bool {
    device.manufacturer.to_ascii_lowercase().contains("sonos")
        || device.name.to_ascii_lowercase().contains("sonos")
}

/// Whether a discovered `AirPlay` or `UPnP` entry is really a Sonos
/// (port of `looks_like_sonos`): Sonos answers both, and neither
/// answer is usable — the `AirPlay` one needs hardware
/// authentication, and the `UPnP` one is a `ZonePlayer` that wants
/// Sonos' own transport handling. Hiding those duplicates also
/// stops one speaker appearing three times in the device list.
#[must_use]
pub fn looks_like_sonos(name: &str, extra: &str) -> bool {
    let blob = format!("{name} {extra}").to_lowercase();
    blob.contains("sonos") || blob.contains("rincon")
}

/// Whether sending this device a picture is worth doing (port of
/// Python `Device.supports_video`): a renderer that published its
/// accepted content types is believed outright; silence falls
/// back to the kind, because plenty of renderers answer
/// `GetProtocolInfo` badly or not at all.
#[must_use]
pub fn supports_video(device: &CastDevice) -> bool {
    if !device.sink_mimes.is_empty() {
        return device
            .sink_mimes
            .iter()
            .any(|mime| mime.starts_with("video/"));
    }
    matches!(
        device.kind,
        CastKind::Upnp | CastKind::Chromecast | CastKind::Roku | CastKind::Kodi
    )
}

/// Send a stream to a `UPnP` `AVTransport` renderer.
///
/// # Errors
/// Returns the SOAP failure text when the device refuses.
pub fn upnp_play(
    control_url: &str,
    media_url: &str,
    title: &str,
    mime: &str,
) -> Result<(), String> {
    let didl = upnp_didl(media_url, title, mime, "object.item.videoItem");
    upnp_play_with_didl(control_url, media_url, &didl)
}

/// `SetAVTransportURI` + Play with a caller-built DIDL document
/// (Sonos uses its own shape).
///
/// # Errors
/// Returns the SOAP failure text when the device refuses.
pub fn upnp_play_with_didl(control_url: &str, media_url: &str, didl: &str) -> Result<(), String> {
    let escaped = xml_escape(media_url);
    let didl_escaped = xml_escape(didl);
    let uri_args = format!(
        "<u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID><CurrentURI>{escaped}</CurrentURI><CurrentURIMetaData>{didl_escaped}</CurrentURIMetaData></u:SetAVTransportURI>"
    );
    soap_post(
        control_url,
        "AVTransport",
        "SetAVTransportURI",
        &uri_args,
        Duration::from_secs(10),
    )?;
    let play_args = "<u:Play xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID><Speed>1</Speed></u:Play>";
    soap_post(
        control_url,
        "AVTransport",
        "Play",
        play_args,
        Duration::from_secs(10),
    )?;
    Ok(())
}

/// Stop a renderer (port of `upnp_stop`; failures are ignored there too).
pub fn upnp_stop(control_url: &str) {
    let stop_args = "<u:Stop xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID></u:Stop>";
    let _ = soap_post(
        control_url,
        "AVTransport",
        "Stop",
        stop_args,
        Duration::from_secs(10),
    );
}

/// The renderer's `TransportState` (port of `upnp_state`).
///
/// # Errors
///
/// Returns the transport failure text.
pub fn upnp_state(control_url: &str) -> Result<String, String> {
    let args = "<u:GetTransportInfo xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID></u:GetTransportInfo>";
    let xml = soap_post(
        control_url,
        "AVTransport",
        "GetTransportInfo",
        args,
        Duration::from_secs(10),
    )?;
    Ok(tag_text(&xml, "CurrentTransportState").unwrap_or_else(|| "UNKNOWN".to_string()))
}

/// Set a renderer's volume through `RenderingControl` (port of
/// `upnp_set_volume`): the `AVTransport` control URL with the service
/// name swapped, as the reference does.
///
/// # Errors
///
/// Returns the transport failure text.
pub fn upnp_set_volume(control_url: &str, level: i64) -> Result<(), String> {
    let rendering_url = control_url.replace("AVTransport", "RenderingControl");
    let level = level.clamp(0, 100);
    let args = format!(
        "<u:SetVolume xmlns:u=\"urn:schemas-upnp-org:service:RenderingControl:1\"><InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{level}</DesiredVolume></u:SetVolume>"
    );
    soap_post(
        &rendering_url,
        "RenderingControl",
        "SetVolume",
        &args,
        Duration::from_secs(6),
    )?;
    Ok(())
}

/// The host part of a control URL (port of `upnp_host`).
#[must_use]
pub fn upnp_host(control_url: &str) -> String {
    let rest = control_url.split("://").nth(1).unwrap_or(control_url);
    rest.split(['/', ':']).next().unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// Roku ECP (caster_devices.py)
// ---------------------------------------------------------------------------

pub const ROKU_MEDIA_PLAYER: &str = "2213";

fn form_encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// The ECP launch URL for a cast (port of `roku_play`'s target).
#[must_use]
pub fn roku_play_url(base: &str, url: &str, mime: &str, title: &str) -> String {
    let audio = mime.starts_with("audio/");
    let mut params: Vec<(String, String)> = vec![
        ("t".to_string(), if audio { "a" } else { "v" }.to_string()),
        ("u".to_string(), url.to_string()),
    ];
    if audio {
        let format = match mime {
            "audio/wav" => "wav",
            _ => "mp3",
        };
        params.push(("audioName".to_string(), title.to_string()));
        params.push(("audioFormat".to_string(), format.to_string()));
    } else {
        let format = match mime {
            "application/vnd.apple.mpegurl" => "hls",
            _ => "mp4",
        };
        params.push(("videoName".to_string(), title.to_string()));
        params.push(("videoFormat".to_string(), format.to_string()));
    }
    let query: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{k}={}", form_encode(v)))
        .collect();
    format!("{base}/launch/{ROKU_MEDIA_PLAYER}?{}", query.join("&"))
}

fn http_post_empty(url: &str, timeout: Duration) -> Result<(), String> {
    let _ = timeout; // per-call timeouts ride ureq defaults in this port
    ureq::post(url)
        .send_empty()
        .map_err(|e| format!("Cast request failed: {e}"))?;
    Ok(())
}

/// Play on a Roku (port of `roku_play`).
///
/// # Errors
///
/// Returns the transport failure text.
pub fn roku_play(base: &str, url: &str, mime: &str, title: &str) -> Result<(), String> {
    http_post_empty(
        &roku_play_url(base, url, mime, title),
        Duration::from_secs(6),
    )
}

/// Leave the Roku media player (ECP has no stop; Home is the exit).
pub fn roku_stop(base: &str) {
    let _ = http_post_empty(&format!("{base}/keypress/Home"), Duration::from_secs(6));
}

/// Send one ECP keypress.
///
/// # Errors
///
/// Returns the transport failure text.
pub fn roku_key(base: &str, key: &str) -> Result<(), String> {
    http_post_empty(&format!("{base}/keypress/{key}"), Duration::from_secs(6))
}

/// Discover Rokus via SSDP (port of `roku_discover`): the base URL is
/// the description URL's origin; the name comes from its description.
#[must_use]
pub fn roku_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let mut devices = Vec::new();
    for location in ssdp_search("roku:ecp", timeout_seconds) {
        let base = match location.split("://").collect::<Vec<_>>().as_slice() {
            [scheme, rest] => {
                let authority = rest.split('/').next().unwrap_or(rest);
                format!("{scheme}://{authority}")
            }
            _ => continue,
        };
        let name = ureq::get(&location)
            .call()
            .ok()
            .and_then(|mut r| r.body_mut().read_to_string().ok())
            .and_then(|body| tag_text(&body, "friendlyName"))
            .unwrap_or_else(|| base.clone());
        devices.push(CastDevice {
            name,
            control_url: base,
            manufacturer: "Roku".to_string(),
            sink_mimes: Vec::new(),
            kind: CastKind::Roku,
        });
    }
    devices
}

// ---------------------------------------------------------------------------
// Kodi JSON-RPC and Sonos DIDL (caster_devices.py)
// ---------------------------------------------------------------------------

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// One Kodi JSON-RPC call (port of `_kodi_rpc`): an in-band error is a
/// failure, not a result.
///
/// # Errors
///
/// Returns the transport failure or Kodi's refusal text.
pub fn kodi_rpc(
    base: &str,
    method: &str,
    params: &serde_json::Value,
    auth: (&str, &str),
) -> Result<serde_json::Value, String> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut request =
        ureq::post(&format!("{base}/jsonrpc")).header("Content-Type", "application/json");
    if !auth.0.is_empty() {
        let token = base64_encode(format!("{}:{}", auth.0, auth.1).as_bytes());
        request = request.header("Authorization", &format!("Basic {token}"));
    }
    let mut response = request
        .send(payload.to_string().as_str())
        .map_err(|e| format!("Kodi request failed: {e}"))?;
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Kodi request failed: {e}"))?;
    let reply: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Kodi request failed: {e}"))?;
    if let Some(error) = reply.get("error") {
        if !error.is_null() {
            let detail = error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            return Err(format!(
                "Kodi refused {method}: {}",
                if detail.is_empty() {
                    error.to_string()
                } else {
                    detail.to_string()
                }
            ));
        }
    }
    Ok(reply)
}

/// Play a URL on Kodi (port of `kodi_play`).
///
/// # Errors
///
/// Returns the RPC failure text.
pub fn kodi_play(base: &str, url: &str, auth: (&str, &str)) -> Result<(), String> {
    kodi_rpc(
        base,
        "Player.Open",
        &serde_json::json!({"item": {"file": url}}),
        auth,
    )?;
    Ok(())
}

/// Stop every active Kodi player (port of `kodi_stop`): the
/// active players are asked first, then each is stopped. Like
/// the reference, a failure anywhere is swallowed — stopping
/// is best-effort cleanup, never a user-facing error.
pub fn kodi_stop(base: &str, auth: (&str, &str)) {
    let Ok(reply) = kodi_rpc(
        base,
        "Player.GetActivePlayers",
        &serde_json::json!({}),
        auth,
    ) else {
        return;
    };
    let Some(players) = reply.get("result").and_then(serde_json::Value::as_array) else {
        return;
    };
    for player in players {
        let id = player
            .get("playerid")
            .cloned()
            .unwrap_or(serde_json::json!(1));
        let _ = kodi_rpc(
            base,
            "Player.Stop",
            &serde_json::json!({"playerid": id}),
            auth,
        );
    }
}

/// The mDNS service type Kodi advertises its JSON-RPC over
/// (Python's `KODI_SERVICE`).
pub const KODI_SERVICE: &str = "_xbmc-jsonrpc-h._tcp.local.";

/// The port Kodi's web server listens on when the advertisement
/// does not say (Python's `info.port or 8080`).
pub const DEFAULT_KODI_PORT: u16 = 8080;

/// The device record for one resolved Kodi service. The control
/// URL is the JSON-RPC base URL (`http://host:port`) the RPC
/// helpers dial, IPv6 hosts bracketed like the reference.
#[must_use]
pub fn kodi_device(name: String, host: &str, port: u16) -> CastDevice {
    let netloc = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    CastDevice {
        name,
        control_url: format!("http://{netloc}:{port}"),
        manufacturer: "Kodi".to_string(),
        sink_mimes: Vec::new(),
        kind: CastKind::Kodi,
    }
}

/// Discover Kodi instances by browsing `_xbmc-jsonrpc-h._tcp`
/// for the window (port of `kodi_discover`): the label is the
/// service fullname's first label, the base is built from the
/// resolved host and port, duplicates collapse on the base URL,
/// and a same-name instance is disambiguated by host like the
/// Chromecast scan.
#[must_use]
pub fn kodi_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let Ok(daemon) = mdns_sd::ServiceDaemon::new() else {
        return Vec::new();
    };
    let Ok(receiver) = daemon.browse(KODI_SERVICE) else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut devices: Vec<CastDevice> = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let addresses: Vec<String> = info
                    .get_addresses()
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                let Some(host) = pick_cast_host(&addresses) else {
                    continue;
                };
                let port = if info.get_port() == 0 {
                    DEFAULT_KODI_PORT
                } else {
                    info.get_port()
                };
                let mut name = info
                    .get_fullname()
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if name.is_empty() {
                    name.clone_from(&host);
                }
                if devices.iter().any(|d| d.name == name) {
                    name = format!("{name} ({host})");
                }
                let device = kodi_device(name, &host, port);
                if !devices.iter().any(|d| d.control_url == device.control_url) {
                    devices.push(device);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(KODI_SERVICE);
    let _ = daemon.shutdown();
    devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.control_url.cmp(&b.control_url)));
    devices
}

/// DIDL-Lite for a Sonos live stream (port of `sonos_didl`): tagged as
/// a plain music track on purpose (see the reference's note).
#[must_use]
pub fn sonos_didl(title: &str, url: &str, mime: &str) -> String {
    format!(
        "<DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\"><item id=\"1\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo=\"http-get:*:{}:*\">{}</res></item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(mime),
        xml_escape(url)
    )
}

// ---------------------------------------------------------------------------
// Native Sonos (caster_devices.py's Sonos section)
// ---------------------------------------------------------------------------
//
// Sonos speaks UPnP AVTransport, but is not reachable through
// ordinary DLNA discovery: it answers SSDP as a ZonePlayer, not a
// MediaRenderer. It also advertises AirPlay 2, which needs MFi
// hardware authentication no client here can do. Both are why
// Sonos gets its own discovery, and why the UPnP scan's Sonos
// answers are filtered out (see `looks_like_sonos`).

/// The SSDP search target a Sonos `ZonePlayer` answers.
pub const SONOS_SEARCH_TARGET: &str = "urn:schemas-sonos-com:device:ZonePlayer:1";

/// The port every Sonos control endpoint lives on.
pub const SONOS_PORT: u16 = 1400;

/// One Sonos zone from the household topology: its display name,
/// its RINCON uuid, the host its description lives on, and the
/// uuid of its group's coordinator (itself when standalone).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SonosZone {
    pub name: String,
    pub uuid: String,
    pub host: String,
    pub coordinator_uuid: String,
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=\"");
    let start = tag.find(&marker)? + marker.len();
    let end = tag[start..].find('"')? + start;
    Some(unescape_basic(&tag[start..end]))
}

/// The host part of a Sonos description Location URL.
fn location_host(location: &str) -> String {
    upnp_host(location)
}

/// Parse a `GetZoneGroupState` reply into zones (the state value
/// is itself escaped XML inside the SOAP body, so unescape first
/// when it arrives that way).
#[must_use]
pub fn parse_zone_group_state(body: &str) -> Vec<SonosZone> {
    let text = if body.contains("&lt;ZoneGroup") {
        unescape_basic(body)
    } else {
        body.to_string()
    };
    let mut zones = Vec::new();
    for group in text.split("<ZoneGroup ").skip(1) {
        let Some(group_end) = group.find('>') else {
            continue;
        };
        let group_tag = &group[..group_end];
        let Some(coordinator) = xml_attr(group_tag, "Coordinator") else {
            continue;
        };
        let members = &group[group_end..];
        for member in members.split("<ZoneGroupMember ").skip(1) {
            let Some(end) = member.find('>') else {
                continue;
            };
            let tag = &member[..end];
            let (Some(name), Some(uuid), Some(location)) = (
                xml_attr(tag, "ZoneName"),
                xml_attr(tag, "UUID"),
                xml_attr(tag, "Location"),
            ) else {
                continue;
            };
            zones.push(SonosZone {
                name,
                uuid,
                host: location_host(&location),
                coordinator_uuid: coordinator.clone(),
            });
        }
    }
    zones
}

/// The `AVTransport` control URL for a Sonos host (the fixed path
/// every `ZonePlayer` serves it on).
#[must_use]
pub fn sonos_avtransport_url(host: &str) -> String {
    format!("http://{host}:{SONOS_PORT}/MediaRenderer/AVTransport/Control")
}

/// The device record for one Sonos zone.
#[must_use]
pub fn sonos_device(name: String, host: &str) -> CastDevice {
    CastDevice {
        name,
        control_url: sonos_avtransport_url(host),
        manufacturer: "Sonos".to_string(),
        sink_mimes: Vec::new(),
        kind: CastKind::Sonos,
    }
}

/// Fetch the household topology from one Sonos host.
///
/// # Errors
/// Returns the transport failure text.
pub fn sonos_zones(host: &str) -> Result<Vec<SonosZone>, String> {
    let control = format!("http://{host}:{SONOS_PORT}/ZoneGroupTopology/Control");
    let args =
        "<u:GetZoneGroupState xmlns:u=\"urn:schemas-upnp-org:service:ZoneGroupTopology:1\"/>"
            .to_string();
    let xml = soap_post(
        &control,
        "ZoneGroupTopology",
        "GetZoneGroupState",
        &args,
        Duration::from_secs(5),
    )?;
    Ok(parse_zone_group_state(&xml))
}

/// The zone that actually accepts transport commands for this
/// device's group (port of `_sonos_coordinator`): Sonos rejects
/// play and stop sent to a group member that is not the
/// coordinator. Falls back to the device itself whenever the
/// topology cannot be read.
#[must_use]
pub fn sonos_coordinator_url(device: &CastDevice) -> String {
    let host = upnp_host(&device.control_url);
    let Ok(zones) = sonos_zones(&host) else {
        return device.control_url.clone();
    };
    let Some(mine) = zones.iter().find(|zone| zone.host == host) else {
        return device.control_url.clone();
    };
    zones
        .iter()
        .find(|zone| zone.uuid == mine.coordinator_uuid)
        .map_or_else(
            || device.control_url.clone(),
            |coordinator| sonos_avtransport_url(&coordinator.host),
        )
}

/// Play on a Sonos zone, through its group coordinator, with the
/// Sonos DIDL shape (port of `sonos_play`).
///
/// # Errors
/// Returns the SOAP failure text when the speaker refuses.
pub fn sonos_play(device: &CastDevice, url: &str, title: &str, mime: &str) -> Result<(), String> {
    let coordinator = sonos_coordinator_url(device);
    let didl = sonos_didl(title, url, mime);
    upnp_play_with_didl(&coordinator, url, &didl)
}

/// Stop a Sonos zone, through its group coordinator (port of
/// `sonos_stop`; failures are swallowed there too).
pub fn sonos_stop(device: &CastDevice) {
    let coordinator = sonos_coordinator_url(device);
    upnp_stop(&coordinator);
}

/// Set a Sonos zone's own volume, 0-100 (port of
/// `sonos_set_volume`: the device itself, not the coordinator).
///
/// # Errors
/// Returns the SOAP failure text.
pub fn sonos_set_volume(device: &CastDevice, level: i64) -> Result<(), String> {
    upnp_set_volume(&device.control_url, level)
}

/// Join several Sonos zones into one group so they play in sync
/// (port of `sonos_group`): the first device becomes the
/// coordinator; followers leave their current group and are then
/// pointed at the coordinator's RINCON id. Returns the
/// coordinator's control URL, the only one that should then be
/// told to play — sending the same stream to each speaker
/// separately would leave them audibly out of step.
#[must_use]
pub fn sonos_group(devices: &[CastDevice]) -> String {
    let Some((coordinator, followers)) = devices.split_first() else {
        return String::new();
    };
    let coordinator_host = upnp_host(&coordinator.control_url);
    let zones = sonos_zones(&coordinator_host).unwrap_or_default();
    let uuid_for = |host: &str| {
        zones
            .iter()
            .find(|zone| zone.host == host)
            .map(|zone| zone.uuid.clone())
    };
    for follower in followers {
        let unjoin = "<u:BecomeCoordinatorOfStandaloneGroup xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID></u:BecomeCoordinatorOfStandaloneGroup>";
        let _ = soap_post(
            &follower.control_url,
            "AVTransport",
            "BecomeCoordinatorOfStandaloneGroup",
            unjoin,
            Duration::from_secs(5),
        );
    }
    if !followers.is_empty() {
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Some(coordinator_uuid) = uuid_for(&coordinator_host) {
        for follower in followers {
            let join = format!(
                "<u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID><CurrentURI>x-rincon:{coordinator_uuid}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData></u:SetAVTransportURI>"
            );
            let _ = soap_post(
                &follower.control_url,
                "AVTransport",
                "SetAVTransportURI",
                &join,
                Duration::from_secs(5),
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    coordinator.control_url.clone()
}

/// Discover Sonos zones natively (port of `sonos_discover`, over
/// the `ZonePlayer` SSDP answer `SoCo`'s multicast sweep relies on):
/// each responder's description names it, and the household
/// topology — when the first speaker answers it — supplies the
/// authoritative zone names. Sorted by name, duplicates collapsed
/// on the control URL.
#[must_use]
pub fn sonos_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let mut devices: Vec<CastDevice> = Vec::new();
    let mut hosts: Vec<String> = Vec::new();
    for location in ssdp_search(SONOS_SEARCH_TARGET, timeout_seconds) {
        let host = location_host(&location);
        if host.is_empty() || hosts.contains(&host) {
            continue;
        }
        hosts.push(host.clone());
        let Ok(mut response) = ureq::get(&location).call() else {
            continue;
        };
        let Ok(body) = response.body_mut().read_to_string() else {
            continue;
        };
        if let Some((name, av_url, _cm_url, maker)) = parse_device_description(&location, &body) {
            if !looks_like_sonos(&name, &maker) {
                continue;
            }
            devices.push(CastDevice {
                name,
                control_url: av_url,
                manufacturer: maker,
                sink_mimes: Vec::new(),
                kind: CastKind::Sonos,
            });
        }
    }
    // The topology renames zones authoritatively and can name
    // grouped members whose own SSDP answer was missed.
    if let Some(first) = hosts.first() {
        if let Ok(zones) = sonos_zones(first) {
            for zone in &zones {
                if let Some(device) = devices
                    .iter_mut()
                    .find(|device| upnp_host(&device.control_url) == zone.host)
                {
                    device.name.clone_from(&zone.name);
                } else {
                    devices.push(sonos_device(zone.name.clone(), &zone.host));
                }
            }
        }
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.control_url.cmp(&b.control_url)));
    devices
}

/// How a speaker target receives a source (the speaker half of
/// Python's per-receiver decision in `casting.py`): a stream the
/// probe proved is sound alone goes direct; anything else — a TV
/// channel above all — goes through the proxy's MP3 path, because
/// a speaker cannot decode the video stream it would otherwise
/// be handed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpeakerAudioPlan {
    /// Play the source URL as probed.
    Direct,
    /// Convert to MP3 through the stream proxy first.
    Mp3Proxy,
}

/// The speaker plan for a Sonos or audio-only target.
#[must_use]
pub fn speaker_audio_plan(probed: &ProbedMedia) -> SpeakerAudioPlan {
    if probed.is_audio_only() {
        SpeakerAudioPlan::Direct
    } else {
        SpeakerAudioPlan::Mp3Proxy
    }
}

/// The speaker plan for a `UPnP` renderer, when it is one (port
/// of `_play_upnp`'s speaker branch): only a raw TS source sent
/// to a renderer that cannot show video is diverted to sound;
/// every other source follows the normal `UPnP` path (`None`).
#[must_use]
pub fn upnp_speaker_plan(device: &CastDevice, probed: &ProbedMedia) -> Option<SpeakerAudioPlan> {
    if probed.mime == "video/mp2t" && !supports_video(device) {
        Some(SpeakerAudioPlan::Mp3Proxy)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Cast compatibility ladder and HLS relay (caster_engine.py's HlsRelay
// decision half, casting.py's per-receiver branches)
// ---------------------------------------------------------------------------

/// The MIME every relay output carries.
pub const HLS_MIME: &str = "application/vnd.apple.mpegurl";

/// Video codecs a Cast receiver will not decode from a relay
/// (Python's `bad_video` set in `_ffmpeg_cmd`).
pub const BAD_VIDEO_CODECS: &[&str] = &[
    "hevc",
    "h265",
    "av1",
    "mpeg2video",
    "mpeg4",
    "vp9",
    "vp8",
    "theora",
    "wmv1",
    "wmv2",
    "wmv3",
    "vc1",
    "msmpeg4v2",
    "msmpeg4v3",
    "mjpeg",
];

/// Audio codecs a receiver will not decode from a TS, or that
/// MPEG-TS cannot carry at all (Python's `bad_audio` set).
pub const BAD_AUDIO_CODECS: &[&str] = &[
    "opus",
    "vorbis",
    "flac",
    "alac",
    "wmav1",
    "wmav2",
    "wmapro",
    "pcm_s16le",
    "pcm_s24le",
    "dts",
    "truehd",
];

/// How the relay treats the video: stream copy (remux) or a full
/// re-encode to H.264 (transcode).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelayMode {
    Remux,
    Transcode,
}

/// The relay mode a probed stream needs: H.264 sources stay
/// bit-exact; anything in the bad-video set is re-encoded.
#[must_use]
pub fn relay_mode(probed: &ProbedMedia) -> RelayMode {
    match probed.video_codec.as_deref() {
        Some(codec) if BAD_VIDEO_CODECS.contains(&codec) => RelayMode::Transcode,
        _ => RelayMode::Remux,
    }
}

/// Whether the relay must re-encode the audio to AAC.
#[must_use]
pub fn relay_audio_transcode(probed: &ProbedMedia) -> bool {
    probed
        .audio_codec
        .as_deref()
        .is_some_and(|codec| BAD_AUDIO_CODECS.contains(&codec))
}

/// One decided cast route, from a probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CastPlan {
    /// Play the source URL as it is, with this MIME.
    Direct { mime: String },
    /// Serve the source through the HLS relay in this mode and
    /// play the relay's playlist.
    Relay { mode: RelayMode },
    /// Convert the source to MP3 through the proxy and play that.
    SpeakerMp3,
}

/// The Chromecast decision (port of `_play_chromecast`'s ladder):
/// audio goes direct, an HLS source goes direct, raw TS goes
/// through the relay (receivers reject it), and everything else
/// goes direct — a refused non-live direct load earns one relay
/// re-encode attempt at play time (see `play_on_device`).
#[must_use]
pub fn chromecast_plan(probed: &ProbedMedia) -> CastPlan {
    if probed.is_audio_only() {
        return CastPlan::Direct {
            mime: probed.mime.clone(),
        };
    }
    if probed.mime == "video/mp2t" {
        return CastPlan::Relay {
            mode: relay_mode(probed),
        };
    }
    CastPlan::Direct {
        mime: probed.mime.clone(),
    }
}

/// The `UPnP` decision (port of `_play_upnp`): a speaker renderer
/// gets sound alone, raw TS goes through the relay, and every
/// other source goes direct with its probed type.
#[must_use]
pub fn upnp_plan(device: &CastDevice, probed: &ProbedMedia) -> CastPlan {
    if let Some(SpeakerAudioPlan::Mp3Proxy) = upnp_speaker_plan(device, probed) {
        return CastPlan::SpeakerMp3;
    }
    if probed.mime == "video/mp2t" {
        return CastPlan::Relay {
            mode: relay_mode(probed),
        };
    }
    CastPlan::Direct {
        mime: probed.mime.clone(),
    }
}

/// The Roku decision (port of `_play_roku`): Roku Media Player
/// has no MPEG-TS, so TS goes through the relay; everything else
/// goes direct under Roku's own label for the probed type.
#[must_use]
pub fn roku_plan(probed: &ProbedMedia) -> CastPlan {
    if probed.mime == "video/mp2t" {
        return CastPlan::Relay {
            mode: relay_mode(probed),
        };
    }
    CastPlan::Direct {
        mime: roku_mime_for_media(&probed.mime),
    }
}

/// The Sonos decision (port of `_play_sonos`): a stream the probe
/// proved is sound alone goes direct; anything else is a TV
/// channel to a speaker, and goes as its sound.
#[must_use]
pub fn sonos_plan(probed: &ProbedMedia) -> CastPlan {
    match speaker_audio_plan(probed) {
        SpeakerAudioPlan::Direct => CastPlan::Direct {
            mime: probed.mime.clone(),
        },
        SpeakerAudioPlan::Mp3Proxy => CastPlan::SpeakerMp3,
    }
}

/// Whether an existing relay already serves this source in this
/// mode — the reuse half of the one-upstream-connection rule: a
/// relay is never doubled for a source it already reads.
#[must_use]
pub fn relay_reusable(
    existing_source: Option<&str>,
    existing_mode: Option<RelayMode>,
    source: &str,
    mode: RelayMode,
) -> bool {
    existing_source == Some(source) && existing_mode == Some(mode)
}

/// The `FFmpeg` argument list for one relay (the decision-relevant
/// half of Python `HlsRelay._ffmpeg_cmd`): copy for a remux,
/// H.264 for a transcode, AAC only when the audio needs it, and
/// HLS out with the reference's segment shape.
#[must_use]
pub fn relay_ffmpeg_args(
    ffmpeg: &str,
    source: &str,
    mode: RelayMode,
    audio_transcode: bool,
    playlist: &std::path::Path,
) -> Vec<String> {
    let mut args: Vec<String> = [ffmpeg, "-hide_banner", "-loglevel", "error"]
        .iter()
        .map(ToString::to_string)
        .collect();
    if source.to_lowercase().starts_with("http://") || source.to_lowercase().starts_with("https://")
    {
        // Playlist/raw HTTP sources only (the reference's rule):
        // a drop makes FFmpeg exit and the relay restarts it.
        args.extend(["-rw_timeout".to_string(), "5000000".to_string()]);
    }
    args.extend(
        [
            "-analyzeduration",
            "1000000",
            "-probesize",
            "1000000",
            "-fflags",
            "+genpts",
            "-i",
            source,
        ]
        .iter()
        .map(ToString::to_string),
    );
    let audio: &[&str] = if audio_transcode {
        &["-c:a", "aac", "-b:a", "192k"]
    } else {
        &["-c:a", "copy"]
    };
    match mode {
        RelayMode::Remux if !audio_transcode => {
            args.extend(["-c".to_string(), "copy".to_string()]);
        }
        RelayMode::Remux => {
            args.extend(["-c:v".to_string(), "copy".to_string()]);
            args.extend(audio.iter().map(ToString::to_string));
        }
        RelayMode::Transcode => {
            args.extend(
                ["-c:v", "libx264", "-preset", "veryfast"]
                    .iter()
                    .map(ToString::to_string),
            );
            args.extend(audio.iter().map(ToString::to_string));
        }
    }
    if mode == RelayMode::Remux {
        // H.264 parameter sets in front of every keyframe, so any
        // segment decodes on its own (the reference's rule).
        args.extend(
            ["-bsf:v", "dump_extra=freq=keyframe"]
                .iter()
                .map(ToString::to_string),
        );
    }
    let segments = playlist.with_file_name("seg%05d.ts");
    args.extend(
        [
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_list_size",
            "6",
            "-hls_flags",
            "delete_segments+temp_file",
            "-hls_segment_filename",
            &segments.to_string_lossy(),
            &playlist.to_string_lossy(),
        ]
        .iter()
        .map(ToString::to_string),
    );
    args
}

/// A running HLS relay: one `FFmpeg` reading the source (the one
/// upstream connection), a small file server handing the playlist
/// and segments to the receiver. Dropping it kills the encoder
/// and closes the connection. This is the minimal relay the
/// ladder needs — stream copy for a remux, H.264 for a
/// transcode — not the reference's full self-healing relay.
pub struct HlsRelay {
    source_url: String,
    mode: RelayMode,
    play_url: String,
    dir: std::path::PathBuf,
    child: Option<std::process::Child>,
    stop_server: std::sync::Arc<std::sync::atomic::AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl HlsRelay {
    /// The source this relay is reading.
    #[must_use]
    pub fn source_url(&self) -> &str {
        &self.source_url
    }

    /// The mode this relay is running in.
    #[must_use]
    pub fn mode(&self) -> RelayMode {
        self.mode
    }

    /// The playlist URL to hand the receiver.
    #[must_use]
    pub fn play_url(&self) -> &str {
        &self.play_url
    }

    /// Start a relay for a source, waiting until its playlist
    /// names a first segment.
    ///
    /// # Errors
    /// Returns the failure text when `FFmpeg` cannot start, exits
    /// early, or produces no playlist in time.
    #[allow(clippy::too_many_lines)] // one startup path: spawn, serve, prime-wait
    #[allow(clippy::case_sensitive_file_extension_comparisons)] // relay paths are generated lowercase
    pub fn start(source_url: &str, mode: RelayMode, audio_transcode: bool) -> Result<Self, String> {
        use std::io::{Read as _, Write as _};
        let dir = std::env::temp_dir().join(format!(
            "accessible-iptv-cast-relay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        ));
        std::fs::create_dir_all(&dir).map_err(|e| format!("Cast relay failed to start: {e}"))?;
        let playlist = dir.join("index.m3u8");
        let args = relay_ffmpeg_args(
            &crate::ffmpeg::ffmpeg_path(),
            source_url,
            mode,
            audio_transcode,
            &playlist,
        );
        let mut child = crate::hidden_command(&args[0])
            .args(&args[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("Cast relay failed to start: {e}"))?;
        let host = crate::proxy::advertised_host(crate::proxy::lan_ip());
        let listener = std::net::TcpListener::bind((host.as_str(), 0))
            .map_err(|e| format!("Cast relay failed to start: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Cast relay failed to start: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Cast relay failed to start: {e}"))?;
        let stop_server = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = std::sync::Arc::clone(&stop_server);
        let thread_dir = dir.clone();
        let server = std::thread::spawn(move || {
            while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0_u8; 2048];
                        let Ok(read) = stream.read(&mut request) else {
                            continue;
                        };
                        let text = String::from_utf8_lossy(&request[..read]);
                        let path = text
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .split('?')
                            .next()
                            .unwrap_or("");
                        let (file, content_type) = if path.ends_with(".m3u8") {
                            ("index.m3u8", HLS_MIME)
                        } else if path.ends_with(".ts") {
                            (path.rsplit('/').next().unwrap_or(""), "video/mp2t")
                        } else {
                            ("", "")
                        };
                        let body = if file.is_empty() {
                            Vec::new()
                        } else {
                            std::fs::read(thread_dir.join(file)).unwrap_or_default()
                        };
                        if body.is_empty() {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        } else {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(25)),
                }
            }
        });
        let play_url = format!("http://{host}:{port}/index.m3u8");
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Ok(text) = std::fs::read_to_string(&playlist) {
                if text.contains("#EXTINF") {
                    break;
                }
            }
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                let _ = child.kill();
                stop_server.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = server.join();
                let _ = std::fs::remove_dir_all(&dir);
                return Err("Cast relay encoder stopped before producing a playlist.".to_string());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                stop_server.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = server.join();
                let _ = std::fs::remove_dir_all(&dir);
                return Err("Cast relay did not produce a playlist in time.".to_string());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(Self {
            source_url: source_url.to_string(),
            mode,
            play_url,
            dir,
            child: Some(child),
            stop_server,
            server: Some(server),
        })
    }
}

impl Drop for HlsRelay {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stop_server
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The proxy URL for a source's sound alone, starting the
/// worker's proxy on first use.
fn proxy_audio_url(
    proxy: &mut Option<crate::proxy::ProxyServer>,
    target: &str,
) -> Result<String, String> {
    if proxy.is_none() {
        *proxy = Some(crate::proxy::ProxyServer::start()?);
    }
    let server = proxy.as_ref().expect("proxy just ensured");
    Ok(server.audio_url_for(target, &[]))
}

/// The relay playlist URL for a source: an existing relay for
/// the same source and mode is reused (never doubled); any other
/// relay is dropped first, closing its upstream connection
/// before the new one opens — the one-stream provider rule.
fn relay_url(
    relay: &mut Option<HlsRelay>,
    source: &str,
    mode: RelayMode,
    probed: &ProbedMedia,
) -> Result<String, String> {
    let reusable = relay.as_ref().is_some_and(|existing| {
        relay_reusable(
            Some(existing.source_url()),
            Some(existing.mode()),
            source,
            mode,
        )
    });
    if reusable {
        return Ok(relay
            .as_ref()
            .expect("relay checked above")
            .play_url()
            .to_string());
    }
    *relay = None;
    let started = HlsRelay::start(source, mode, relay_audio_transcode(probed))?;
    let url = started.play_url().to_string();
    *relay = Some(started);
    Ok(url)
}

// ---------------------------------------------------------------------------
// Frozen-receiver watchdog (casting.py's `_recover_live_cast`)
// ---------------------------------------------------------------------------

/// How long a frozen receiver position counts as a stall before
/// a recovery is attempted (Python's `CAST_STALL_TIMEOUT`).
pub const CAST_STALL_TIMEOUT_MS: i64 = 20_000;

/// How long to wait before a recovery may be attempted again —
/// and how long a still-frozen receiver gets after its one
/// recovery before the failure is reported (Python's
/// `CAST_RECOVERY_INTERVAL`).
pub const CAST_RECOVERY_INTERVAL_MS: i64 = 30_000;

/// A receiver's reported playback state, in the watchdog's terms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiverState {
    Playing,
    Buffering,
    Paused,
    Idle,
    Other,
}

/// The watchdog's verdict on one status report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrozenAction {
    /// Playback is healthy (or not enough evidence yet).
    None,
    /// Re-issue the play at the frozen position, once.
    Recover,
    /// The one recovery did not unfreeze it: report the failure.
    Fail,
}

/// Playback-progress tracking for one live cast (the state half
/// of Python's `_recover_live_cast`, with the task's one-recovery
/// rule): a position that does not advance across
/// `CAST_STALL_TIMEOUT_MS` of fresh reports is frozen. A
/// deliberate pause is left alone, and a position that advances
/// again clears the slate — including a spent recovery.
#[derive(Clone, Debug, Default)]
pub struct CastProgressTracker {
    last: Option<(i32, f64, i64)>,
    recovery_attempted: bool,
    next_recovery_at: i64,
}

impl CastProgressTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget all progress (a new cast starts here).
    pub fn reset(&mut self) {
        self.last = None;
        self.recovery_attempted = false;
        self.next_recovery_at = 0;
    }

    /// Feed one receiver status report. `now_ms` is any monotonic
    /// millisecond clock the caller keeps.
    pub fn observe(
        &mut self,
        state: ReceiverState,
        media_session_id: Option<i32>,
        position_seconds: Option<f64>,
        now_ms: i64,
    ) -> FrozenAction {
        match state {
            ReceiverState::Paused | ReceiverState::Other => {
                // A deliberate pause is left alone (the
                // reference's rule); progress restarts from the
                // next playing report.
                self.last = None;
                FrozenAction::None
            }
            ReceiverState::Idle => {
                // The receiver ended the live load on its own.
                self.last = None;
                self.recovery_verdict(now_ms)
            }
            ReceiverState::Playing | ReceiverState::Buffering => {
                let (Some(session), Some(position)) = (media_session_id, position_seconds) else {
                    return FrozenAction::None;
                };
                match self.last {
                    Some((last_session, last_position, _))
                        if last_session == session && (last_position - position).abs() < 0.01 =>
                    {
                        let since = self.last.map_or(now_ms, |(_, _, at)| at);
                        if now_ms - since < CAST_STALL_TIMEOUT_MS {
                            FrozenAction::None
                        } else {
                            self.recovery_verdict(now_ms)
                        }
                    }
                    _ => {
                        self.last = Some((session, position, now_ms));
                        self.recovery_attempted = false;
                        self.next_recovery_at = 0;
                        FrozenAction::None
                    }
                }
            }
        }
    }

    fn recovery_verdict(&mut self, now_ms: i64) -> FrozenAction {
        if now_ms < self.next_recovery_at {
            return FrozenAction::None;
        }
        if self.recovery_attempted {
            return FrozenAction::Fail;
        }
        self.recovery_attempted = true;
        self.next_recovery_at = now_ms + CAST_RECOVERY_INTERVAL_MS;
        FrozenAction::Recover
    }
}

// ---------------------------------------------------------------------------
// Stream proxy header normalization (stream_proxy.py)
// ---------------------------------------------------------------------------

const HEADER_NAME_MAP: &[(&str, &str)] = &[
    ("user-agent", "User-Agent"),
    ("ua", "User-Agent"),
    ("http-user-agent", "User-Agent"),
    ("referer", "Referer"),
    ("referrer", "Referer"),
    ("http-referrer", "Referer"),
    ("http-referer", "Referer"),
    ("origin", "Origin"),
    ("http-origin", "Origin"),
    ("cookie", "Cookie"),
    ("http-cookie", "Cookie"),
    ("authorization", "Authorization"),
    ("auth", "Authorization"),
    ("http-authorization", "Authorization"),
    ("accept", "Accept"),
    ("http-accept", "Accept"),
    ("range", "Range"),
    ("http-range", "Range"),
    ("host", "Host"),
    ("http-host", "Host"),
    ("x-forwarded-for", "X-Forwarded-For"),
    ("xff", "X-Forwarded-For"),
];

/// Canonicalize a header name (port of `_normalize_header_name`): the
/// alias map, else Title-Case per dash segment.
#[must_use]
pub fn normalize_header_name(name: &str) -> String {
    let key = name.trim().to_lowercase();
    if let Some((_, mapped)) = HEADER_NAME_MAP.iter().find(|(k, _)| *k == key) {
        return (*mapped).to_string();
    }
    name.trim()
        .split('-')
        .filter(|p| !p.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// Normalize a headers map into ordered pairs (port of
/// `normalize_request_headers`): names canonicalized, extra `Name:
/// value` lines folded in without overwriting, and the default
/// upstream User-Agent added when missing and requested.
#[must_use]
pub fn normalize_request_headers(
    entries: &[(String, String)],
    extra_lines: &[String],
    add_default_user_agent: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let set = |out: &mut Vec<(String, String)>, name: String, value: &str, overwrite: bool| {
        let value = value.trim();
        if name.is_empty() || value.is_empty() {
            return;
        }
        let lower = name.to_lowercase();
        if let Some(existing) = out.iter_mut().find(|(k, _)| k.to_lowercase() == lower) {
            if overwrite {
                existing.1 = value.to_string();
            }
            return;
        }
        out.push((name, value.to_string()));
    };
    for (name, value) in entries {
        if name.trim().to_lowercase() == "_extra" {
            continue;
        }
        let normalized = normalize_header_name(name);
        set(&mut out, normalized, value, true);
    }
    for line in extra_lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let normalized = normalize_header_name(name);
        set(&mut out, normalized, value, false);
    }
    if add_default_user_agent && !out.iter().any(|(k, _)| k.to_lowercase() == "user-agent") {
        out.push((
            "User-Agent".to_string(),
            crate::recording::DEFAULT_UPSTREAM_USER_AGENT.to_string(),
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Chromecast (casting.py's `_scan_chromecast` / `_play_chromecast`):
// mDNS discovery of `_googlecast._tcp`, Cast V2 control through the
// `rust_cast` crate. The crate has no
// discovery module, so discovery is ours (mdns-sd).
// ---------------------------------------------------------------------------

/// The mDNS service type Chromecast devices advertise.
pub const GOOGLECAST_SERVICE: &str = "_googlecast._tcp.local.";

/// The RAOP service type (pyatv scans it for `AirPlay` audio).
pub const RAOP_SERVICE: &str = "_raop._tcp.local.";

/// The `AirPlay` service type: pyatv scans it alongside RAOP
/// and merges the two advertisements of one receiver.
pub const AIRPLAY_SERVICE: &str = "_airplay._tcp.local.";

/// The port a Cast device listens on when the advertisement
/// does not say (Python's `info.port or 8009`).
pub const DEFAULT_CAST_PORT: u16 = 8009;

/// The host to dial for a resolved Cast service (port of
/// `mdns_host`): IPv4 first — the app's media server is IPv4 —
/// with a deterministic pick so repeat scans agree.
#[must_use]
pub fn pick_cast_host(addresses: &[String]) -> Option<String> {
    let mut v4: Vec<&String> = addresses
        .iter()
        .filter(|a| a.parse::<std::net::Ipv4Addr>().is_ok())
        .collect();
    v4.sort();
    if let Some(first) = v4.first() {
        return Some((*first).clone());
    }
    let mut all: Vec<&String> = addresses.iter().collect();
    all.sort();
    all.first().map(|first| (*first).clone())
}

/// A Cast service's display name: the TXT `fn` record, else
/// the service fullname's first label (Python's fallback).
#[must_use]
pub fn chromecast_display_name(fullname: &str, friendly: Option<&str>) -> String {
    match friendly {
        Some(name) if !name.trim().is_empty() => name.to_string(),
        _ => fullname.split('.').next().unwrap_or(fullname).to_string(),
    }
}

/// The device record for one resolved Cast service. The
/// control URL is the `host:port` endpoint the session dials.
#[must_use]
pub fn chromecast_device(name: String, host: &str, port: u16, model: &str) -> CastDevice {
    let endpoint = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    CastDevice {
        name,
        control_url: endpoint,
        manufacturer: if model.is_empty() {
            "Chromecast".to_string()
        } else {
            model.to_string()
        },
        sink_mimes: Vec::new(),
        kind: CastKind::Chromecast,
    }
}

/// The device record for one resolved RAOP service. The
/// control URL is the `host:port` endpoint the session dials;
/// a receiver that offered only clear streaming (its `et`
/// list was `0` alone) carries a `#clear` marker, since it
/// must not be sent a wrapped key it never asked for.
#[must_use]
pub fn airplay_device(
    name: String,
    host: &str,
    port: u16,
    model: &str,
    encrypt: bool,
) -> CastDevice {
    let endpoint = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    CastDevice {
        name,
        control_url: if encrypt {
            endpoint
        } else {
            format!("{endpoint}#clear")
        },
        manufacturer: if model.is_empty() {
            "AirPlay".to_string()
        } else {
            model.to_string()
        },
        sink_mimes: Vec::new(),
        kind: CastKind::AirPlay,
    }
}

/// Split an `AirPlay` device's stored endpoint into the host
/// and port to dial and whether the session wraps its key
/// (see `airplay_device`).
#[must_use]
pub fn airplay_endpoint(device: &CastDevice) -> Option<(String, u16, bool)> {
    let (endpoint, encrypt) = match device.control_url.split_once('#') {
        Some((endpoint, "clear")) => (endpoint, false),
        _ => (device.control_url.as_str(), true),
    };
    let (host, port) = parse_cast_endpoint(endpoint)?;
    Some((host, port, encrypt))
}

/// Split a stored `host:port` endpoint back into its parts; a
/// bare host takes the default Cast port.
#[must_use]
pub fn parse_cast_endpoint(control_url: &str) -> Option<(String, u16)> {
    let text = control_url.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(bracketed) = text.strip_prefix('[') {
        let (host, rest) = bracketed.split_once(']')?;
        let port = rest
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(DEFAULT_CAST_PORT);
        return Some((host.to_string(), port));
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => Some((
            host.to_string(),
            port.parse::<u16>().unwrap_or(DEFAULT_CAST_PORT),
        )),
        _ => Some((text.to_string(), DEFAULT_CAST_PORT)),
    }
}

/// Discover Chromecast devices by browsing `_googlecast._tcp`
/// for the window (port of `_scan_chromecast`): each resolved
/// service becomes a device, keyed by endpoint, with a
/// same-name service disambiguated by host like the reference.
#[must_use]
pub fn chromecast_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let Ok(daemon) = mdns_sd::ServiceDaemon::new() else {
        return Vec::new();
    };
    let Ok(receiver) = daemon.browse(GOOGLECAST_SERVICE) else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut devices: Vec<CastDevice> = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let addresses: Vec<String> = info
                    .get_addresses()
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                let Some(host) = pick_cast_host(&addresses) else {
                    continue;
                };
                let friendly = info.get_property_val_str("fn");
                let mut name = chromecast_display_name(info.get_fullname(), friendly);
                if devices.iter().any(|d| d.name == name) {
                    name = format!("{name} ({host})");
                }
                let model = info.get_property_val_str("md").unwrap_or("Chromecast");
                let device = chromecast_device(name, &host, info.get_port(), model);
                if !devices.iter().any(|d| d.control_url == device.control_url) {
                    devices.push(device);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(GOOGLECAST_SERVICE);
    let _ = daemon.shutdown();
    devices
}

/// Discover `AirPlay` receivers by browsing `_raop._tcp`
/// with `_airplay._tcp` read alongside (port of
/// `_scan_airplay`, which is pyatv's scan): a receiver is
/// offered only when its RAOP service needs no pairing (see
/// `raop::raop_usable`), a Sonos-shaped answer is dropped —
/// its `AirPlay` path needs `MFi` hardware authentication and
/// the native Sonos scan owns those speakers — and the
/// companion `AirPlay` advertisement supplies the model when
/// it names the same device id.
#[must_use]
pub fn airplay_discover(timeout_seconds: u64) -> Vec<CastDevice> {
    let Ok(daemon) = mdns_sd::ServiceDaemon::new() else {
        return Vec::new();
    };
    let Ok(receiver) = daemon.browse(RAOP_SERVICE) else {
        return Vec::new();
    };
    let airplay_receiver = daemon.browse(AIRPLAY_SERVICE).ok();
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut services: Vec<(crate::raop::RaopService, String, u16)> = Vec::new();
    let mut companions: Vec<(String, String)> = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        if let Some(airplay) = &airplay_receiver {
            while let Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) = airplay.try_recv() {
                let device_id = info.get_property_val_str("deviceid").unwrap_or("");
                let model = info.get_property_val_str("model").unwrap_or("");
                if !device_id.is_empty() {
                    companions.push((device_id.to_string(), model.to_string()));
                }
            }
        }
        match receiver.recv_timeout(remaining) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let mut properties = std::collections::BTreeMap::new();
                for key in ["et", "pw", "am", "md", "cn", "da", "tp", "vs", "vn"] {
                    if let Some(value) = info.get_property_val_str(key) {
                        properties.insert(key.to_string(), value.to_string());
                    }
                }
                let Some(service) = crate::raop::raop_service(info.get_fullname(), &properties)
                else {
                    continue;
                };
                let addresses: Vec<String> = info
                    .get_addresses()
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                let Some(host) = pick_cast_host(&addresses) else {
                    continue;
                };
                services.push((service, host, info.get_port()));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(RAOP_SERVICE);
    let _ = daemon.stop_browse(AIRPLAY_SERVICE);
    let _ = daemon.shutdown();
    let mut devices: Vec<CastDevice> = Vec::new();
    for (service, host, port) in services {
        if !crate::raop::raop_usable(&service) {
            continue;
        }
        let mut model = service.model.clone();
        if let Some((_, companion_model)) = companions
            .iter()
            .find(|(device_id, _)| crate::raop::airplay_matches_raop(device_id, &service))
        {
            if !companion_model.is_empty() {
                model.clone_from(companion_model);
            }
        }
        if looks_like_sonos(&service.name, &model) {
            continue;
        }
        let mut name = service.name.clone();
        if devices.iter().any(|d: &CastDevice| d.name == name) {
            name = format!("{name} ({host})");
        }
        let device = airplay_device(
            name,
            &host,
            port,
            &model,
            crate::raop::raop_encrypts(&service),
        );
        if !devices.iter().any(|d| d.control_url == device.control_url) {
            devices.push(device);
        }
    }
    devices
}

/// A live Chromecast session, owned by the cast worker thread.
/// The `rust_cast` device is confined to that thread: its
/// message manager holds the stream lock across a blocking
/// read, so no second thread may ever read from it.
struct ChromecastSession {
    endpoint: String,
    device: rust_cast::CastDevice<'static>,
    transport_id: String,
    session_id: String,
    media_session_id: Option<i32>,
    last_upkeep: Instant,
    /// The live load the frozen-receiver watchdog watches
    /// (url, mime, title), set only for live casts.
    live_load: Option<(String, String, String)>,
    tracker: CastProgressTracker,
    device_name: String,
    born: Instant,
}

/// Connect to a Cast endpoint and launch the Default Media
/// Receiver (the app Python's `CAST_APP_ID` names), returning
/// the ready session.
///
/// # Errors
///
/// Returns the transport failure text.
fn chromecast_connect(device: &CastDevice) -> Result<ChromecastSession, String> {
    let (host, port) = parse_cast_endpoint(&device.control_url)
        .ok_or_else(|| "Cast request failed: no address for this device".to_string())?;
    // rust_cast adds a second crypto provider to rustls, which then panics unless one is chosen.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let conn = rust_cast::CastDevice::connect_without_host_verification(host, port)
        .map_err(|e| format!("Cast request failed: {e}"))?;
    conn.connection
        .connect("receiver-0")
        .map_err(|e| format!("Cast request failed: {e}"))?;
    let _ = conn.heartbeat.ping();
    let app = conn
        .receiver
        .launch_app(&rust_cast::channels::receiver::CastDeviceApp::DefaultMediaReceiver)
        .map_err(|e| format!("Cast request failed: {e}"))?;
    conn.connection
        .connect(app.transport_id.as_str())
        .map_err(|e| format!("Cast request failed: {e}"))?;
    Ok(ChromecastSession {
        endpoint: device.control_url.clone(),
        device: conn,
        transport_id: app.transport_id,
        session_id: app.session_id,
        media_session_id: None,
        last_upkeep: Instant::now(),
        live_load: None,
        tracker: CastProgressTracker::new(),
        device_name: device.name.clone(),
        born: Instant::now(),
    })
}

/// Wait for the receiver to start playing (a bounded version
/// of Python's `_await_playing`): Playing settles it, an Idle
/// entry carrying an error/finish reason refuses it, and
/// Buffering counts as started once the wait runs out — a slow
/// live start is not a rejection.
///
/// # Errors
///
/// Returns Python's refusal sentence with the idle reason.
fn chromecast_await_playing(session: &ChromecastSession, name: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_buffering = false;
    loop {
        let status = session
            .device
            .media
            .get_status(session.transport_id.as_str(), None)
            .map_err(|e| format!("Cast request failed: {e}"))?;
        if let Some(entry) = status.entries.first() {
            match entry.player_state {
                rust_cast::channels::media::PlayerState::Playing => return Ok(()),
                rust_cast::channels::media::PlayerState::Idle => {
                    if let Some(idle) = &entry.idle_reason {
                        let reason = format!("{idle:?}").to_lowercase();
                        return Err(format!(
                            "{name} did not start playing the stream ({reason})."
                        ));
                    }
                }
                rust_cast::channels::media::PlayerState::Buffering
                | rust_cast::channels::media::PlayerState::Paused => {
                    saw_buffering = true;
                }
            }
        }
        if Instant::now() >= deadline {
            if saw_buffering {
                return Ok(());
            }
            return Err(format!(
                "{name} did not start playing the stream (no answer)."
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Play on a Chromecast through the worker's session (port of
/// `_play_chromecast`'s load, minus the probe/relay ladder the
/// engine owns): connect or reuse the session, load with the
/// live stream type, flip the type once when the load is
/// refused (Python's final retry), and confirm playback.
///
/// # Errors
///
/// Returns the failure text; a transport failure also drops
/// the session so the next Play reconnects.
fn chromecast_play(
    session: &mut Option<ChromecastSession>,
    device: &CastDevice,
    url: &str,
    title: &str,
    mime: &str,
    is_live: bool,
) -> Result<String, String> {
    if session
        .as_ref()
        .is_none_or(|live| live.endpoint != device.control_url)
    {
        *session = None;
        *session = Some(chromecast_connect(device)?);
    }
    let live = session.as_mut().expect("session just ensured");
    let mut stream_type = if mime == "application/vnd.apple.mpegurl" {
        StreamType::Live
    } else {
        StreamType::Buffered
    };
    let mut last_error = String::new();
    for _ in 0..2 {
        let media = Media {
            content_id: url.to_string(),
            stream_type,
            content_type: mime.to_string(),
            metadata: Some(Metadata::Generic(GenericMediaMetadata {
                title: Some(title.to_string()),
                subtitle: None,
                images: Vec::new(),
                release_date: None,
            })),
            duration: None,
        };
        let loaded =
            live.device
                .media
                .load(live.transport_id.as_str(), live.session_id.as_str(), &media);
        match loaded {
            Ok(status) => {
                live.media_session_id = status.entries.first().map(|entry| entry.media_session_id);
                match chromecast_await_playing(live, &device.name) {
                    Ok(()) => {
                        // A live cast is watched for a frozen
                        // receiver from here on (Python's
                        // `_live_load`); a buffered one is not.
                        if is_live {
                            live.live_load =
                                Some((url.to_string(), mime.to_string(), title.to_string()));
                            live.tracker.reset();
                        } else {
                            live.live_load = None;
                        }
                        return Ok(device.name.clone());
                    }
                    Err(error) => {
                        if error.starts_with("Cast request failed") {
                            *session = None;
                        }
                        return Err(error);
                    }
                }
            }
            Err(error) => {
                last_error = format!("Cast request failed: {error}");
                stream_type = match stream_type {
                    StreamType::Live => StreamType::Buffered,
                    _ => StreamType::Live,
                };
            }
        }
    }
    *session = None;
    Err(last_error)
}

/// Stop a Chromecast session (port of `_release_cast`: stop
/// the media, not the app, then close the connection).
fn chromecast_stop(session: &mut Option<ChromecastSession>, device: &CastDevice) {
    let Some(live) = session.take() else {
        return;
    };
    if live.endpoint != device.control_url {
        // A session to a different device is not this stop's
        // business; put it back.
        *session = Some(live);
        return;
    }
    if let Some(media_session_id) = live.media_session_id {
        let _ = live
            .device
            .media
            .stop(live.transport_id.as_str(), media_session_id);
    }
    let _ = live
        .device
        .connection
        .disconnect(live.transport_id.as_str());
    // Dropping the device closes the TLS stream.
}

/// Re-issue the live load on the same session (the watchdog's
/// one recovery: Python reloads the same url/mime on the same
/// receiver connection).
///
/// # Errors
/// Returns the load or confirmation failure text.
fn chromecast_reload(
    live: &mut ChromecastSession,
    url: &str,
    mime: &str,
    title: &str,
) -> Result<(), String> {
    let stream_type = if mime == HLS_MIME {
        StreamType::Live
    } else {
        StreamType::Buffered
    };
    let media = Media {
        content_id: url.to_string(),
        stream_type,
        content_type: mime.to_string(),
        metadata: Some(Metadata::Generic(GenericMediaMetadata {
            title: Some(title.to_string()),
            subtitle: None,
            images: Vec::new(),
            release_date: None,
        })),
        duration: None,
    };
    let name = live.device_name.clone();
    live.device
        .media
        .load(live.transport_id.as_str(), live.session_id.as_str(), &media)
        .map_err(|e| format!("Cast request failed: {e}"))?;
    chromecast_await_playing(live, &name)
}

/// Session upkeep between jobs (heartbeat): ping on a slow
/// cadence and answer the device's pings with pongs, exactly
/// the crate's documented receive pattern. Every receive here
/// is answered promptly in practice — our own ping guarantees
/// a pong is in flight — and a dead connection simply ends the
/// drain. A live session also feeds the frozen-receiver
/// watchdog: each upkeep asks the receiver for a fresh status
/// (the `get_status` reply is itself the fresh report the
/// reference waits for), and the tracker decides. A recovery
/// reloads the load once; a receiver still frozen after it
/// ends the session and reports through `CastEvent::RecoveryFailed`.
fn chromecast_upkeep(session: &mut Option<ChromecastSession>) -> Option<CastEvent> {
    let live = session.as_mut()?;
    if live.last_upkeep.elapsed() < Duration::from_secs(4) {
        return None;
    }
    live.last_upkeep = Instant::now();
    if live.device.heartbeat.ping().is_err() {
        *session = None;
        return None;
    }
    for _ in 0..4 {
        match live.device.receive() {
            Ok(rust_cast::ChannelMessage::Heartbeat(_)) => {
                let _ = live.device.heartbeat.pong();
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let (url, mime, title) = live.live_load.clone()?;
    let status = live
        .device
        .media
        .get_status(live.transport_id.as_str(), None)
        .ok()?;
    let entry = status.entries.first()?;
    let state = match entry.player_state {
        rust_cast::channels::media::PlayerState::Playing => ReceiverState::Playing,
        rust_cast::channels::media::PlayerState::Buffering => ReceiverState::Buffering,
        rust_cast::channels::media::PlayerState::Paused => ReceiverState::Paused,
        rust_cast::channels::media::PlayerState::Idle => ReceiverState::Idle,
    };
    let now_ms = i64::try_from(live.born.elapsed().as_millis()).unwrap_or(i64::MAX);
    match live.tracker.observe(
        state,
        Some(entry.media_session_id),
        entry.current_time.map(f64::from),
        now_ms,
    ) {
        FrozenAction::None => None,
        FrozenAction::Recover => {
            let _ = chromecast_reload(live, &url, &mime, &title);
            None
        }
        FrozenAction::Fail => {
            let name = live.device_name.clone();
            *session = None;
            Some(CastEvent::RecoveryFailed(
                name,
                "The receiver stopped playing the live stream and did not recover.".to_string(),
            ))
        }
    }
}

/// Session upkeep for a live RAOP cast, between jobs: a
/// stream that failed mid-cast reports through the same
/// recovery path as a frozen Chromecast; one that simply
/// ended (a finite stream) ends the session quietly, as
/// Python's runner ending does.
fn raop_upkeep(raop_session: &mut Option<crate::raop::RaopSession>) -> Option<CastEvent> {
    let live = raop_session.as_ref()?;
    let event = live
        .take_failure()
        .map(|failure| CastEvent::RecoveryFailed(live.device_name().to_string(), failure));
    if event.is_some() || live.is_finished() {
        *raop_session = None;
    }
    event
}

/// Play on an `AirPlay` receiver (the worker's dispatch arm
/// for the kind): Python's play stops the current playback
/// first, so a channel switch restarts the RAOP session on
/// the same receiver. The session runs on its own thread
/// from here; `start` returns once the receiver is playing,
/// as Python's does.
fn play_airplay(
    raop_session: &mut Option<crate::raop::RaopSession>,
    device: &CastDevice,
    probed: &ProbedMedia,
    url: &str,
) -> Result<(), String> {
    if let Some(old) = raop_session.take() {
        old.stop();
    }
    let Some((host, port, encrypt)) = airplay_endpoint(device) else {
        return Err("AirPlay device has no address".to_string());
    };
    // Python's `live`: a live source that is not audio-only
    // reopens on drops.
    let live = probed.is_live && probed.is_audio != Some(true);
    let started = crate::raop::RaopSession::start(&device.name, &host, port, encrypt, url, live)?;
    *raop_session = Some(started);
    Ok(())
}

/// Run one play job against a device (the worker's dispatch,
/// Python's per-kind branches in `CastingManager.play`): probe
/// the source (bounded), run the codec probe when the source is
/// a relay candidate — sequentially, never beside the media
/// probe, which is the one-stream provider rule — decide the
/// plan from the probe, and execute it.
#[allow(clippy::too_many_arguments)] // the worker's three session slots travel together
fn play_on_device(
    session: &mut Option<ChromecastSession>,
    proxy: &mut Option<crate::proxy::ProxyServer>,
    relay: &mut Option<HlsRelay>,
    raop_session: &mut Option<crate::raop::RaopSession>,
    device: &CastDevice,
    url: &str,
    title: &str,
    mime_hint: Option<&str>,
) -> Result<String, String> {
    let mut probed = probe_media(url);
    if let Some(hint) = mime_hint.filter(|hint| !hint.is_empty()) {
        // A caller-supplied type replaces the URL guess the probe
        // starts from, never a measured type.
        if probed.is_audio.is_none() && probed.mime == guess_mime(url) {
            probed.mime = hint.to_string();
        }
    }
    if probed.mime == "video/mp2t" {
        let (video, audio) = probe_codecs(url);
        probed.video_codec = video;
        probed.audio_codec = audio;
    }
    let name = device.name.clone();
    let played: Result<(), String> = match device.kind {
        CastKind::Sonos => match sonos_plan(&probed) {
            CastPlan::Direct { mime } => sonos_play(device, url, title, &mime),
            CastPlan::SpeakerMp3 => proxy_audio_url(proxy, url)
                .and_then(|audio| sonos_play(device, &audio, title, "audio/mpeg")),
            CastPlan::Relay { .. } => sonos_play(device, url, title, &probed.mime),
        },
        CastKind::Upnp if is_sonos(device) => match sonos_plan(&probed) {
            // A Sonos the UPnP scan shaped (pre-native-discovery
            // lists): Sonos DIDL over the UPnP transport.
            CastPlan::Direct { mime } => {
                upnp_play_with_didl(&device.control_url, url, &sonos_didl(title, url, &mime))
            }
            CastPlan::SpeakerMp3 => proxy_audio_url(proxy, url).and_then(|audio| {
                upnp_play_with_didl(
                    &device.control_url,
                    &audio,
                    &sonos_didl(title, &audio, "audio/mpeg"),
                )
            }),
            CastPlan::Relay { .. } => upnp_play(&device.control_url, url, title, &probed.mime),
        },
        CastKind::Upnp => match upnp_plan(device, &probed) {
            CastPlan::Direct { mime } => upnp_play(&device.control_url, url, title, &mime),
            CastPlan::SpeakerMp3 => proxy_audio_url(proxy, url).and_then(|audio| {
                let didl = upnp_didl(
                    &audio,
                    title,
                    "audio/mpeg",
                    "object.item.audioItem.musicTrack",
                );
                upnp_play_with_didl(&device.control_url, &audio, &didl)
            }),
            CastPlan::Relay { mode } => {
                relay_url(relay, url, mode, &probed).and_then(|relay_play| {
                    upnp_play(&device.control_url, &relay_play, title, HLS_MIME)
                })
            }
        },
        CastKind::Roku => match roku_plan(&probed) {
            CastPlan::Direct { mime } => roku_play(&device.control_url, url, &mime, title),
            CastPlan::Relay { mode } => {
                relay_url(relay, url, mode, &probed).and_then(|relay_play| {
                    roku_play(&device.control_url, &relay_play, HLS_MIME, title)
                })
            }
            CastPlan::SpeakerMp3 => roku_play(&device.control_url, url, &probed.mime, title),
        },
        CastKind::Chromecast => {
            let plan = chromecast_plan(&probed);
            let direct = match &plan {
                CastPlan::Direct { mime } => {
                    chromecast_play(session, device, url, title, mime, probed.is_live)
                }
                CastPlan::Relay { mode } => {
                    relay_url(relay, url, *mode, &probed).and_then(|relay_play| {
                        chromecast_play(
                            session,
                            device,
                            &relay_play,
                            title,
                            HLS_MIME,
                            probed.is_live,
                        )
                    })
                }
                CastPlan::SpeakerMp3 => Err("This receiver cannot play audio alone.".to_string()),
            };
            // Python's last fallback: a non-live direct load the
            // receiver refuses earns one relay re-encode attempt
            // (a container or codec this receiver cannot play).
            let settled = match direct {
                Err(error)
                    if matches!(plan, CastPlan::Direct { .. })
                        && !probed.is_live
                        && !error.starts_with("Cast request failed") =>
                {
                    match relay_url(relay, url, RelayMode::Transcode, &probed) {
                        Ok(relay_play) => {
                            chromecast_play(session, device, &relay_play, title, HLS_MIME, false)
                        }
                        Err(_) => Err(error),
                    }
                }
                other => other,
            };
            return settled;
        }
        CastKind::Kodi => kodi_play(&device.control_url, url, ("", "")),
        CastKind::AirPlay => play_airplay(raop_session, device, &probed, url),
    };
    played.map(|()| name)
}

// ---------------------------------------------------------------------------
// Cast worker
// ---------------------------------------------------------------------------

/// Jobs for the cast worker.
pub enum CastJob {
    Discover,
    Play {
        /// The caller's request token (Python PR #56): the
        /// completion carries it back, and a completion for a
        /// superseded request changes nothing.
        request: u64,
        device: CastDevice,
        url: String,
        title: String,
        /// The media type probed from the original stream, when the
        /// playback URL is an opaque proxy URL (S04).
        mime: Option<String>,
    },
    Stop {
        device: CastDevice,
    },
}

/// Events from the cast worker.
#[derive(Clone, Debug)]
pub enum CastEvent {
    Devices(Vec<CastDevice>),
    /// A live cast froze on the receiver and its one recovery
    /// did not unfreeze it: the session is over, and this is the
    /// normal cast error path's report of it (device name,
    /// failure text).
    RecoveryFailed(String, String),
    /// A play finished; the request token identifies which
    /// play it answers (Python PR #56).
    Played(u64, Result<String, String>),
    Stopped(String),
}

// ---------------------------------------------------------------------------
// Connected-receiver session (casting.py's CastingManager session)
// ---------------------------------------------------------------------------

/// One channel handed to a receiver: the title and the pre-proxy
/// source URL (what the one-stream provider check counts).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CastChannel {
    pub title: String,
    pub source_url: String,
}

/// Where a play request goes (the routing decision the app makes
/// at its play entry points, Python's `caster.is_connected()`
/// branch in `_launch_stream`).
#[derive(Clone, Debug)]
pub enum CastRoute {
    /// No receiver is selected: play locally.
    Local,
    /// A receiver is selected: the play goes to it, and local
    /// playback is given up only when the receiver confirms.
    Receiver(CastDevice),
}

/// The verdict on a finished cast play request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CastPlayOutcome {
    /// The completion names a superseded request (or none is
    /// pending): it changes nothing (Python PR #56).
    Stale,
    /// The receiver confirmed: the pending channel is now the
    /// live cast, and only now may local playback be given up.
    Adopted,
    /// The current request failed. Python's app-level cast
    /// request (`_start_cast_request`) answers a failed play by
    /// disconnecting from the receiver entirely, so the session
    /// is back to no device selected; local playback was never
    /// touched and keeps whatever it was doing.
    FailedDisconnected,
}

fn same_cast_device(a: &CastDevice, b: &CastDevice) -> bool {
    a.kind == b.kind && a.control_url == b.control_url
}

/// The persistent cast connection (port of the session half of
/// Python's `CastingManager`): Connect selects a receiver before
/// anything plays — nothing is sent — and while a receiver is
/// selected, plays route to it instead of opening a second local
/// stream. Selecting a different receiver stops the old one's
/// playback first; the caller performs that stop with the device
/// `connect`/`disconnect` hand back.
#[derive(Clone, Debug, Default)]
pub struct CastSession {
    device: Option<CastDevice>,
    current: Option<CastChannel>,
    pending: Option<(u64, CastChannel)>,
}

impl CastSession {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The selected receiver, connected or casting.
    #[must_use]
    pub fn selected_device(&self) -> Option<&CastDevice> {
        self.device.as_ref()
    }

    /// Python's `is_connected`: a receiver is selected, whether
    /// or not anything is playing on it yet.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.device.is_some()
    }

    /// The channel the receiver has confirmed it is playing.
    #[must_use]
    pub fn current_channel(&self) -> Option<&CastChannel> {
        self.current.as_ref()
    }

    /// Whether a confirmed cast is live on the receiver.
    #[must_use]
    pub fn is_casting(&self) -> bool {
        self.current.is_some()
    }

    /// Select a receiver (Python's `connect`/`_select_device`):
    /// nothing is sent to it. Returns the previous receiver when
    /// it differs and had playback or a pending play, so the
    /// caller can stop it; selecting the same receiver again
    /// keeps its cast.
    pub fn connect(&mut self, device: CastDevice) -> Option<CastDevice> {
        if let Some(current) = &self.device {
            if same_cast_device(current, &device) {
                self.device = Some(device);
                return None;
            }
        }
        let stop = if self.current.is_some() || self.pending.is_some() {
            self.device.clone()
        } else {
            None
        };
        self.device = Some(device);
        self.current = None;
        self.pending = None;
        stop
    }

    /// Deselect the receiver (Python's `disconnect`): playback
    /// stops and later plays route locally again. Returns the
    /// receiver the caller should stop, when one was selected.
    pub fn disconnect(&mut self) -> Option<CastDevice> {
        let device = self.device.take();
        self.current = None;
        self.pending = None;
        device
    }

    /// Stop the receiver's playback but keep it selected
    /// (Python's `stop_playback`). Returns the receiver the
    /// caller should stop, when one is selected.
    pub fn stop_playback(&mut self) -> Option<CastDevice> {
        self.current = None;
        self.pending = None;
        self.device.clone()
    }

    /// Where the next play goes.
    #[must_use]
    pub fn route_play(&self) -> CastRoute {
        self.device
            .clone()
            .map_or(CastRoute::Local, CastRoute::Receiver)
    }

    /// Record a play the worker has been asked to make, under
    /// the worker's request token. The confirmed cast is NOT
    /// replaced yet: the receiver still holds the old channel
    /// (and local playback keeps running) until `complete_play`
    /// adopts this one.
    pub fn note_pending(&mut self, request: u64, channel: CastChannel) {
        self.pending = Some((request, channel));
    }

    /// Settle a finished play request. A completion for any
    /// token but the pending one is stale and ignored. Success
    /// adopts the pending channel as the live cast; failure
    /// disconnects the session, mirroring the reference's
    /// app-level failure handling.
    pub fn complete_play(&mut self, request: u64, success: bool) -> CastPlayOutcome {
        let Some((pending_request, channel)) = self.pending.take() else {
            return CastPlayOutcome::Stale;
        };
        if pending_request != request {
            self.pending = Some((pending_request, channel));
            return CastPlayOutcome::Stale;
        }
        if success {
            self.current = Some(channel);
            CastPlayOutcome::Adopted
        } else {
            self.device = None;
            self.current = None;
            CastPlayOutcome::FailedDisconnected
        }
    }
}

/// Background casting worker: discovery and device control off the UI
/// thread (SSDP windows run for seconds).
pub struct CastWorker {
    jobs: std::sync::mpsc::Sender<CastJob>,
    events: std::sync::Mutex<std::sync::mpsc::Receiver<CastEvent>>,
    next_request: std::sync::atomic::AtomicU64,
}

impl Default for CastWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl CastWorker {
    #[must_use]
    pub fn new() -> Self {
        let (job_sender, job_receiver) = std::sync::mpsc::channel::<CastJob>();
        let (event_sender, event_receiver) = std::sync::mpsc::channel::<CastEvent>();
        std::thread::spawn(move || {
            // The Chromecast session lives here and only here:
            // its device handle is confined to this thread.
            let mut cc_session: Option<ChromecastSession> = None;
            // The AirPlay session likewise lives here: its
            // streaming thread is signalled only from this one.
            let mut raop_session: Option<crate::raop::RaopSession> = None;
            // The worker's own stream proxy (speaker MP3 routes)
            // and the single active relay: one upstream
            // connection at a time, by construction.
            let mut proxy: Option<crate::proxy::ProxyServer> = None;
            let mut relay: Option<HlsRelay> = None;
            loop {
                let job = match job_receiver.recv_timeout(Duration::from_millis(200)) {
                    Ok(job) => job,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(event) = chromecast_upkeep(&mut cc_session) {
                            if event_sender.send(event).is_err() {
                                break;
                            }
                        }
                        if let Some(event) = raop_upkeep(&mut raop_session) {
                            if event_sender.send(event).is_err() {
                                break;
                            }
                        }
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let event = match job {
                    CastJob::Discover => {
                        // Python's scan order: chromecast first.
                        // Sonos answers the UPnP scan as an
                        // unusable ZonePlayer duplicate, so the
                        // native Sonos scan replaces those entries.
                        let mut devices = chromecast_discover(4);
                        devices.extend(airplay_discover(4));
                        devices.extend(
                            upnp_discover(4)
                                .into_iter()
                                .filter(|device| !is_sonos(device)),
                        );
                        devices.extend(sonos_discover(4));
                        devices.extend(roku_discover(4));
                        devices.extend(kodi_discover(4));
                        CastEvent::Devices(devices)
                    }
                    CastJob::Play {
                        request,
                        device,
                        url,
                        title,
                        mime,
                    } => {
                        if device.kind != CastKind::AirPlay {
                            if let Some(old) = raop_session.take() {
                                old.stop();
                            }
                        }
                        let result = play_on_device(
                            &mut cc_session,
                            &mut proxy,
                            &mut relay,
                            &mut raop_session,
                            &device,
                            &url,
                            &title,
                            mime.as_deref(),
                        );
                        CastEvent::Played(request, result)
                    }
                    CastJob::Stop { device } => {
                        // Python drops the cast's relay on stop:
                        // its upstream connection closes with it.
                        relay = None;
                        match device.kind {
                            CastKind::Upnp => upnp_stop(&device.control_url),
                            CastKind::Roku => roku_stop(&device.control_url),
                            CastKind::Chromecast => {
                                chromecast_stop(&mut cc_session, &device);
                            }
                            CastKind::Kodi => kodi_stop(&device.control_url, ("", "")),
                            CastKind::Sonos => sonos_stop(&device),
                            CastKind::AirPlay => {
                                if let Some(live) = raop_session.take() {
                                    live.stop();
                                }
                            }
                        }
                        CastEvent::Stopped(device.name.clone())
                    }
                };
                if event_sender.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs: job_sender,
            events: std::sync::Mutex::new(event_receiver),
            next_request: std::sync::atomic::AtomicU64::new(1),
        }
    }

    pub fn discover(&self) {
        let _ = self.jobs.send(CastJob::Discover);
    }

    /// Queue a cast and return its request token: the caller
    /// keeps the token with its pending state and accepts only
    /// the completion carrying the same token (Python PR #56 —
    /// a superseded play's late completion, success or failure,
    /// must not adopt or clear the newer cast). `mime` is the
    /// media type probed from the original stream; pass it
    /// whenever `url` is a proxy URL, whose opaque path cannot
    /// reveal the format.
    pub fn play(
        &self,
        device: CastDevice,
        url: String,
        title: String,
        mime: Option<String>,
    ) -> u64 {
        let request = self
            .next_request
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.jobs.send(CastJob::Play {
            request,
            device,
            url,
            title,
            mime,
        });
        request
    }

    pub fn stop(&self, device: CastDevice) {
        let _ = self.jobs.send(CastJob::Stop { device });
    }

    /// The next cast event, when one is waiting.
    #[must_use]
    pub fn try_recv(&self) -> Option<CastEvent> {
        self.events.lock().ok()?.try_recv().ok()
    }
}

/// Keep the map type visible for callers building header lists.
pub type HeaderPairs = BTreeMap<String, String>;

#[cfg(test)]
mod tests {
    use super::{is_sonos, CastDevice, CastKind};

    #[test]
    fn play_requests_carry_distinct_tokens() {
        // Python PR #56 (test_old_cast_completion_cannot_
        // disconnect_or_replace_the_new_channel): each play is
        // its own request, so the app can tell a superseded
        // completion from the current one.
        let worker = CastWorker::new();
        let device = CastDevice {
            name: "TV".into(),
            control_url: "http://127.0.0.1:9/".into(),
            manufacturer: String::new(),
            sink_mimes: Vec::new(),
            kind: CastKind::Roku,
        };
        let first = worker.play(device.clone(), "http://x/1".into(), "One".into(), None);
        let second = worker.play(device, "http://x/2".into(), "Two".into(), None);
        assert_ne!(first, second);
        assert!(second > first);
    }

    #[test]
    fn airplay_devices_carry_their_endpoint_and_clear_marker() {
        let encrypted = airplay_device("Den".into(), "192.168.1.9", 5000, "AirPort10,115", true);
        assert_eq!(encrypted.kind, CastKind::AirPlay);
        assert_eq!(
            airplay_endpoint(&encrypted),
            Some(("192.168.1.9".to_string(), 5000, true))
        );
        let clear = airplay_device("Den".into(), "192.168.1.9", 5000, "", false);
        assert_eq!(clear.manufacturer, "AirPlay");
        assert_eq!(
            airplay_endpoint(&clear),
            Some(("192.168.1.9".to_string(), 5000, false))
        );
        // An AirPlay receiver in this port is a speaker:
        // sending it a picture is never worth doing.
        assert!(!supports_video(&encrypted));
    }

    #[test]
    fn sonos_detection_uses_manufacturer_or_name() {
        let sonos = CastDevice {
            name: "Living Room".into(),
            control_url: String::new(),
            manufacturer: "Sonos, Inc.".into(),
            sink_mimes: Vec::new(),
            kind: CastKind::Upnp,
        };
        assert!(is_sonos(&sonos));
        let tv = CastDevice {
            name: "TV".into(),
            manufacturer: "Samsung".into(),
            ..sonos.clone()
        };
        assert!(!is_sonos(&tv));
    }

    use super::*;

    #[test]
    fn mime_guesses_and_roku_labels() {
        assert_eq!(guess_mime("http://x/movie.mp4?tok=1"), "video/mp4");
        assert_eq!(guess_mime("http://x/stream"), "audio/mpeg");
        assert_eq!(guess_mime("http://x/aac"), "audio/aac");
        assert_eq!(
            roku_mime("http://x/list.m3u8"),
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(roku_mime("http://x/song.wav"), "audio/wav");
        assert_eq!(roku_mime("http://x/movie.mkv"), "video/mp4");
    }

    #[test]
    fn probed_mime_survives_the_opaque_proxy_url() {
        // S04 regression: the proxy path `/s/<hash>` has no format
        // in it; guessing from it lost HLS/TS metadata (UPnP fell
        // back to audio/mpeg, Roku to video/mp4).
        let proxy_url = "http://192.168.1.20:8080/s/0123456789abcdef0123";
        let hls = effective_mime(Some("application/vnd.apple.mpegurl"), proxy_url);
        assert_eq!(hls, "application/vnd.apple.mpegurl");
        assert_eq!(roku_mime_for_media(&hls), "application/vnd.apple.mpegurl");
        let ts = effective_mime(Some("video/mp2t"), proxy_url);
        assert_eq!(ts, "video/mp2t");
        // Without a probed type the fallback is the URL's
        // extension evidence, and an opaque proxy path has none:
        // the unknown source is treated as video-class, never
        // audio (the old guess sent TV channels to receivers as
        // sound alone). Roku's label for a probed type matches
        // guessing from the original URL.
        assert_eq!(effective_mime(None, proxy_url), "video/mp4");
        assert_eq!(effective_mime(Some(""), proxy_url), "video/mp4");
        for original in [
            "http://x/list.m3u8",
            "http://x/movie.mkv",
            "http://x/song.wav",
            "http://x/song.mp3",
            "http://x/movie.mp4?tok=1",
        ] {
            assert_eq!(
                roku_mime_for_media(&guess_mime(original)),
                roku_mime(original),
                "{original}"
            );
        }
    }

    #[test]
    fn probe_decisions_follow_magic_then_headers() {
        // Extensionless + probed video -> video type.
        let ts_head = {
            let mut head = vec![0_u8; 600];
            for n in 0..4 {
                head[n * 188] = 0x47;
            }
            head
        };
        let probed = probe_decision("http://x/stream", &ts_head, "audio/mpeg");
        assert_eq!(probed.mime, "video/mp2t");
        assert_eq!(probed.is_audio, Some(false));
        assert!(probed.is_live);
        // Extensionless + probed audio -> audio.
        let probed = probe_decision("http://x/stream", b"ID3\x03\x00", "");
        assert_eq!(probed.mime, "audio/mpeg");
        assert_eq!(probed.is_audio, Some(true));
        // Extensionless + no probe evidence -> video-class
        // default, audio-ness unknown (regression: the old
        // fallback called this audio/mpeg out of thin air).
        let unknown = ProbedMedia::unknown("http://x/stream");
        assert_eq!(unknown.mime, "video/mp4");
        assert_eq!(unknown.is_audio, None);
        assert_eq!(effective_mime(None, "http://x/stream"), "video/mp4");
        // A known extension still speaks for itself.
        assert_eq!(effective_mime(None, "http://x/song.mp3"), "audio/mpeg");
        assert_eq!(
            effective_mime(None, "http://x/movie.mkv"),
            "video/x-matroska"
        );
        // A failed probe (no head, no Content-Type) is live, not
        // VOD, and its audio-ness stays unknown.
        let failed = probe_decision("http://x/stream", &[], "");
        assert!(failed.is_live);
        assert_eq!(failed.is_audio, None);
        // Codec banner parse (Python `_probe_codecs`).
        let banner = "Input #0, mpegts, from 'http://x':\n  Stream #0:0: Video: hevc (Main), yuv420p, 1920x1080\n  Stream #0:1(eng): Audio: aac (LC), 48000 Hz\n";
        assert_eq!(
            parse_codec_banner(banner),
            (Some("hevc".to_string()), Some("aac".to_string()))
        );
        assert_eq!(parse_codec_banner(""), (None, None));
    }

    #[test]
    fn sonos_topology_parses_groups_and_coordinators() {
        // A GetZoneGroupState reply: the state is escaped XML
        // inside the SOAP body, two groups, one of two members.
        let body = "<ZoneGroupState>&lt;ZoneGroups&gt;&lt;ZoneGroup Coordinator=\"RINCON_AAA\" ID=\"RINCON_AAA:1\"&gt;&lt;ZoneGroupMember UUID=\"RINCON_AAA\" Location=\"http://192.168.1.11:1400/xml/device_description.xml\" ZoneName=\"Kitchen\"/&gt;&lt;ZoneGroupMember UUID=\"RINCON_BBB\" Location=\"http://192.168.1.12:1400/xml/device_description.xml\" ZoneName=\"Patio\"/&gt;&lt;/ZoneGroup&gt;&lt;ZoneGroup Coordinator=\"RINCON_CCC\" ID=\"RINCON_CCC:2\"&gt;&lt;ZoneGroupMember UUID=\"RINCON_CCC\" Location=\"http://192.168.1.13:1400/xml/device_description.xml\" ZoneName=\"Study\"/&gt;&lt;/ZoneGroup&gt;&lt;/ZoneGroups&gt;</ZoneGroupState>";
        let zones = parse_zone_group_state(body);
        assert_eq!(zones.len(), 3);
        assert_eq!(zones[0].name, "Kitchen");
        assert_eq!(zones[0].host, "192.168.1.11");
        assert_eq!(zones[1].coordinator_uuid, "RINCON_AAA");
        assert_eq!(zones[2].coordinator_uuid, "RINCON_CCC");
        assert!(looks_like_sonos("Sonos One", ""));
        assert!(looks_like_sonos("Speaker", "RINCON_123"));
        assert!(!looks_like_sonos("TV", "Samsung"));
        // supports_video: published sinks are believed, silence
        // falls back to the kind.
        let amp = CastDevice {
            name: "Amp".into(),
            control_url: String::new(),
            manufacturer: String::new(),
            sink_mimes: vec!["audio/mpeg".to_string()],
            kind: CastKind::Upnp,
        };
        assert!(!supports_video(&amp));
        let tv = CastDevice {
            sink_mimes: vec!["video/mp4".to_string()],
            ..amp.clone()
        };
        assert!(supports_video(&tv));
        let silent_tv = CastDevice {
            sink_mimes: Vec::new(),
            ..amp.clone()
        };
        assert!(supports_video(&silent_tv));
        assert!(!supports_video(&sonos_device("Den".into(), "192.168.1.9")));
    }

    #[test]
    fn speaker_plans_divert_video_to_mp3() {
        // A TV channel (probed TS video) to a speaker goes
        // through the MP3 path; a radio stream goes direct.
        let tv = ProbedMedia {
            mime: "video/mp2t".to_string(),
            is_audio: Some(false),
            is_live: true,
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
        };
        assert_eq!(speaker_audio_plan(&tv), SpeakerAudioPlan::Mp3Proxy);
        let radio = ProbedMedia {
            mime: "audio/mpeg".to_string(),
            is_audio: Some(true),
            is_live: true,
            video_codec: None,
            audio_codec: Some("mp3".to_string()),
        };
        assert_eq!(speaker_audio_plan(&radio), SpeakerAudioPlan::Direct);
        // The UPnP speaker branch only diverts raw TS to a
        // renderer that cannot show video.
        let amp = CastDevice {
            name: "Amp".into(),
            control_url: String::new(),
            manufacturer: String::new(),
            sink_mimes: vec!["audio/mpeg".to_string()],
            kind: CastKind::Upnp,
        };
        assert_eq!(
            upnp_speaker_plan(&amp, &tv),
            Some(SpeakerAudioPlan::Mp3Proxy)
        );
        let tv_device = CastDevice {
            sink_mimes: vec!["video/mp4".to_string()],
            ..amp.clone()
        };
        assert_eq!(upnp_speaker_plan(&tv_device, &tv), None);
        assert_eq!(upnp_speaker_plan(&amp, &radio), None);
    }

    #[test]
    fn sonos_play_and_stop_hit_the_coordinator_transport() {
        // Loopback SOAP server: the topology request is refused
        // (500), so the device is its own coordinator; capture
        // the AVTransport calls that follow.
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = std::sync::Arc::clone(&captured);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            let mut answered = 0;
            // The client pools keep-alive connections, so one
            // connection carries several requests. Answer each
            // request on its connection until the client closes
            // it or all three expected calls have been answered;
            // counting connections instead (or closing after
            // one answer) races the pool and aborts in-flight
            // requests under load.
            'outer: while answered < 3 && std::time::Instant::now() < deadline {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    continue;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                loop {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                request.extend_from_slice(&chunk[..n]);
                                let text = String::from_utf8_lossy(&request);
                                if let Some(split) = text.find("\r\n\r\n") {
                                    let length: usize = text[..split]
                                        .lines()
                                        .find_map(|line| {
                                            line.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    if text.len() >= split + 4 + length {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&request).into_owned();
                    if text.is_empty() {
                        // A connection that closed (or idled out)
                        // before sending anything; not a call.
                        break;
                    }
                    seen.lock().expect("lock").push(text.clone());
                    if text.contains("ZoneGroupTopology") {
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                        );
                    } else {
                        let body = "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"></s:Envelope>";
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    }
                    answered += 1;
                    if answered >= 3 {
                        break 'outer;
                    }
                }
            }
        });
        let device = CastDevice {
            name: "Den".into(),
            control_url: format!("http://127.0.0.1:{port}/MediaRenderer/AVTransport/Control"),
            manufacturer: "Sonos".into(),
            sink_mimes: Vec::new(),
            kind: CastKind::Sonos,
        };
        sonos_play(&device, "http://example.com/tv", "News", "audio/mpeg").expect("play");
        sonos_stop(&device);
        server.join().expect("server");
        let calls = captured.lock().expect("lock");
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains("SetAVTransportURI"), "{calls:?}");
        assert!(
            calls[0].contains("object.item.audioItem.musicTrack"),
            "{calls:?}"
        );
        assert!(calls[1].contains("<u:Play"), "{calls:?}");
        assert!(calls[2].contains("<u:Stop"), "{calls:?}");
    }

    #[test]
    fn ladder_decisions_match_the_reference_table() {
        let mut probed = ProbedMedia {
            mime: "video/mp2t".to_string(),
            is_audio: Some(false),
            is_live: true,
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
        };
        // Compatible TS (H.264/AAC): remux relay, never a transcode.
        assert_eq!(
            chromecast_plan(&probed),
            CastPlan::Relay {
                mode: RelayMode::Remux
            }
        );
        assert!(!relay_audio_transcode(&probed));
        // Incompatible video codec in the wrong container: transcode.
        probed.video_codec = Some("hevc".to_string());
        assert_eq!(
            chromecast_plan(&probed),
            CastPlan::Relay {
                mode: RelayMode::Transcode
            }
        );
        // Incompatible audio alone: remux video, re-encode audio.
        probed.video_codec = Some("h264".to_string());
        probed.audio_codec = Some("opus".to_string());
        assert_eq!(relay_mode(&probed), RelayMode::Remux);
        assert!(relay_audio_transcode(&probed));
        let args = relay_ffmpeg_args(
            "ffmpeg",
            "http://x/tv",
            RelayMode::Remux,
            true,
            std::path::Path::new("/tmp/index.m3u8"),
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:v copy"), "{joined}");
        assert!(joined.contains("-c:a aac"), "{joined}");
        let args = relay_ffmpeg_args(
            "ffmpeg",
            "http://x/tv",
            RelayMode::Remux,
            false,
            std::path::Path::new("/tmp/index.m3u8"),
        );
        assert!(args.join(" ").contains("-c copy"));
        let args = relay_ffmpeg_args(
            "ffmpeg",
            "http://x/tv",
            RelayMode::Transcode,
            false,
            std::path::Path::new("/tmp/index.m3u8"),
        );
        assert!(args.join(" ").contains("libx264"));
        // Compatible file: direct. Audio-only: direct audio.
        probed.mime = "video/mp4".to_string();
        assert_eq!(
            chromecast_plan(&probed),
            CastPlan::Direct {
                mime: "video/mp4".to_string()
            }
        );
        probed.mime = "audio/mpeg".to_string();
        probed.is_audio = Some(true);
        assert_eq!(
            chromecast_plan(&probed),
            CastPlan::Direct {
                mime: "audio/mpeg".to_string()
            }
        );
        // HLS source: direct.
        probed.mime = "application/vnd.apple.mpegurl".to_string();
        probed.is_audio = Some(false);
        assert!(matches!(chromecast_plan(&probed), CastPlan::Direct { .. }));
        // Roku: TS relays, MP4 goes direct under Roku's label.
        probed.mime = "video/mp2t".to_string();
        assert!(matches!(roku_plan(&probed), CastPlan::Relay { .. }));
        probed.mime = "video/mp4".to_string();
        assert_eq!(
            roku_plan(&probed),
            CastPlan::Direct {
                mime: "video/mp4".to_string()
            }
        );
        // One-connection rule at the decision level: same source
        // and mode reuses; anything else does not.
        assert!(relay_reusable(
            Some("http://x/tv"),
            Some(RelayMode::Remux),
            "http://x/tv",
            RelayMode::Remux
        ));
        assert!(!relay_reusable(
            Some("http://x/tv"),
            Some(RelayMode::Remux),
            "http://x/other",
            RelayMode::Remux
        ));
        assert!(!relay_reusable(
            Some("http://x/tv"),
            Some(RelayMode::Remux),
            "http://x/tv",
            RelayMode::Transcode
        ));
        assert!(!relay_reusable(None, None, "http://x/tv", RelayMode::Remux));
    }

    #[test]
    fn frozen_receiver_gets_one_recovery_then_a_failure() {
        let mut tracker = CastProgressTracker::new();
        // Advancing playback: no action.
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(10.0), 0),
            FrozenAction::None
        );
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(15.0), 5_000),
            FrozenAction::None
        );
        // Frozen, but not yet for the stall window.
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(15.0), 20_000),
            FrozenAction::None
        );
        // Frozen past the window: one recovery.
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(15.0), 26_000),
            FrozenAction::Recover
        );
        // Still frozen, inside the recovery interval: wait.
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(15.0), 40_000),
            FrozenAction::None
        );
        // Still frozen after the interval: failure surfaces.
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(15.0), 57_000),
            FrozenAction::Fail
        );
        // A position that advances again clears the slate: the
        // next freeze earns a fresh recovery, not a failure.
        let mut tracker = CastProgressTracker::new();
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(3.0), 0),
            FrozenAction::None
        );
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(3.0), 21_000),
            FrozenAction::Recover
        );
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(9.0), 25_000),
            FrozenAction::None
        );
        assert_eq!(
            tracker.observe(ReceiverState::Playing, Some(1), Some(9.0), 46_000),
            FrozenAction::Recover
        );
        // A deliberate pause is left alone indefinitely.
        assert_eq!(
            tracker.observe(ReceiverState::Paused, Some(1), Some(9.0), 90_000),
            FrozenAction::None
        );
        assert_eq!(
            tracker.observe(ReceiverState::Paused, Some(1), Some(9.0), 900_000),
            FrozenAction::None
        );
        // An idle (ended) live load recovers once, then fails.
        let mut tracker = CastProgressTracker::new();
        assert_eq!(
            tracker.observe(ReceiverState::Idle, Some(1), None, 0),
            FrozenAction::Recover
        );
        assert_eq!(
            tracker.observe(ReceiverState::Idle, Some(1), None, 31_000),
            FrozenAction::Fail
        );
    }

    #[test]
    fn youtube_ids_and_ts_detection() {
        assert_eq!(
            youtube_id("https://youtu.be/abcDEF123_-").as_deref(),
            Some("abcDEF123_-")
        );
        assert_eq!(
            youtube_id("https://www.youtube.com/watch?v=xyz123").as_deref(),
            Some("xyz123")
        );
        assert_eq!(youtube_id("https://example.com/"), None);
        let mut ts = vec![0_u8; 2048];
        for i in 0..10 {
            ts[i * 188] = 0x47;
        }
        assert!(looks_like_mpegts(&ts));
        // Mid-packet: sync at offset 5 with 188 stride.
        let mut mid = vec![0_u8; 2048];
        for n in 0..4 {
            mid[5 + n * 188] = 0x47;
        }
        assert!(looks_like_mpegts(&mid));
        assert!(!looks_like_mpegts(b"GXXXXXXXXXXXXXXXXXXXXXXX"));
    }

    #[test]
    fn description_parse_and_didl() {
        let body = "<device><friendlyName>Living Room TV</friendlyName><manufacturer>Acme</manufacturer><serviceList><service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/upnp/control/avt</controlURL></service><service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>cm</controlURL></service></serviceList></device>";
        let (name, av, cm, maker) =
            parse_device_description("http://192.168.1.5:1400/desc.xml", body).expect("parse");
        assert_eq!(name, "Living Room TV");
        assert_eq!(av, "http://192.168.1.5:1400/upnp/control/avt");
        assert_eq!(cm, "http://192.168.1.5:1400/cm");
        assert_eq!(maker, "Acme");
        let didl = upnp_didl(
            "http://x/s?a=1&b=2",
            "A & B",
            "video/mp4",
            "object.item.videoItem",
        );
        assert!(didl.contains("http://x/s?a=1&amp;b=2"));
        assert!(didl.contains("<dc:title>A &amp; B</dc:title>"));
    }

    #[test]
    fn chromecast_host_pick_prefers_ipv4() {
        // Python's mdns_host: IPv4 first, deterministic among
        // equals, IPv6 still discoverable on its own.
        let mixed = vec![
            "fe80::1".to_string(),
            "192.168.1.30".to_string(),
            "192.168.1.20".to_string(),
        ];
        assert_eq!(pick_cast_host(&mixed).as_deref(), Some("192.168.1.20"));
        assert_eq!(
            pick_cast_host(&["fe80::1".to_string()]).as_deref(),
            Some("fe80::1")
        );
        assert_eq!(pick_cast_host(&[]), None);
    }

    #[test]
    fn chromecast_names_endpoints_and_records() {
        assert_eq!(
            chromecast_display_name("Living Room._googlecast._tcp.local.", Some("TV")),
            "TV"
        );
        assert_eq!(
            chromecast_display_name("Living Room._googlecast._tcp.local.", None),
            "Living Room"
        );
        assert_eq!(
            chromecast_display_name("Living Room._googlecast._tcp.local.", Some("  ")),
            "Living Room"
        );
        let device = chromecast_device("TV".to_string(), "192.168.1.20", 8009, "Chromecast Ultra");
        assert_eq!(device.kind, CastKind::Chromecast);
        assert_eq!(device.control_url, "192.168.1.20:8009");
        assert_eq!(device.manufacturer, "Chromecast Ultra");
        let v6 = chromecast_device("TV".to_string(), "fe80::1", 8009, "");
        assert_eq!(v6.control_url, "[fe80::1]:8009");
        assert_eq!(v6.manufacturer, "Chromecast");
        assert_eq!(
            parse_cast_endpoint("192.168.1.20:8009"),
            Some(("192.168.1.20".to_string(), 8009))
        );
        assert_eq!(
            parse_cast_endpoint("[fe80::1]:8009"),
            Some(("fe80::1".to_string(), 8009))
        );
        assert_eq!(
            parse_cast_endpoint("castbox.local"),
            Some(("castbox.local".to_string(), DEFAULT_CAST_PORT))
        );
        assert_eq!(parse_cast_endpoint("  "), None);
    }

    #[test]
    fn roku_launch_url_and_header_normalization() {
        let url = roku_play_url(
            "http://roku:8060",
            "http://x/list.m3u8",
            "application/vnd.apple.mpegurl",
            "Show",
        );
        assert!(url.starts_with("http://roku:8060/launch/2213?"));
        assert!(url.contains("videoFormat=hls"));
        let headers = normalize_request_headers(
            &[
                ("ua".to_string(), "Agent".to_string()),
                ("x-custom-thing".to_string(), "1".to_string()),
            ],
            &["Referer: http://r/".to_string()],
            true,
        );
        assert!(headers.contains(&("User-Agent".to_string(), "Agent".to_string())));
        assert!(headers.contains(&("X-Custom-Thing".to_string(), "1".to_string())));
        assert!(headers.contains(&("Referer".to_string(), "http://r/".to_string())));
    }
    #[test]
    fn kodi_device_records_carry_the_rpc_base() {
        let device = kodi_device("Kodi".to_string(), "192.168.1.9", 8080);
        assert_eq!(device.kind, CastKind::Kodi);
        assert_eq!(device.control_url, "http://192.168.1.9:8080");
        assert_eq!(device.manufacturer, "Kodi");
        // IPv6 hosts are bracketed in the base URL, like the
        // reference's netloc build.
        let v6 = kodi_device("Kodi".to_string(), "fe80::5", DEFAULT_KODI_PORT);
        assert_eq!(v6.control_url, "http://[fe80::5]:8080");
    }

    /// A one-shot loopback HTTP server for JSON-RPC tests: it
    /// captures each request body and answers with the next
    /// canned response body.
    fn loopback_rpc_server(responses: Vec<String>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head_text = String::from_utf8_lossy(&head).to_lowercase();
                let length: usize = head_text
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0_u8; length];
                if stream.read_exact(&mut body).is_err() {
                    return;
                }
                let _ = sender.send(String::from_utf8_lossy(&body).into_owned());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}"), receiver)
    }

    #[test]
    fn kodi_play_and_stop_talk_json_rpc() {
        let (base, captured) = loopback_rpc_server(vec![
            r#"{"jsonrpc":"2.0","id":1,"result":"OK"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"result":[{"playerid":3,"type":"video"}]}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":1,"result":"OK"}"#.to_string(),
        ]);
        kodi_play(&base, "http://provider/movie.mkv", ("", "")).expect("play");
        let open = captured
            .recv_timeout(Duration::from_secs(5))
            .expect("open request");
        assert!(open.contains(r#""method":"Player.Open""#), "{open}");
        assert!(
            open.contains(r#""file":"http://provider/movie.mkv""#),
            "{open}"
        );
        kodi_stop(&base, ("", ""));
        let query = captured
            .recv_timeout(Duration::from_secs(5))
            .expect("players request");
        assert!(query.contains("Player.GetActivePlayers"), "{query}");
        let stop = captured
            .recv_timeout(Duration::from_secs(5))
            .expect("stop request");
        assert!(stop.contains(r#""method":"Player.Stop""#), "{stop}");
        assert!(stop.contains(r#""playerid":3"#), "{stop}");
    }

    #[test]
    fn a_chromecast_that_hangs_up_is_an_error_not_a_panic() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let server = std::thread::spawn(move || drop(listener.accept()));
        let device = CastDevice {
            control_url: format!("127.0.0.1:{port}"),
            kind: CastKind::Chromecast,
            ..session_device("Den")
        };
        assert!(chromecast_connect(&device).is_err());
        server.join().expect("server");
    }

    fn session_device(name: &str) -> CastDevice {
        CastDevice {
            name: name.into(),
            control_url: format!("http://{name}.local:8080"),
            manufacturer: "Kodi".into(),
            sink_mimes: Vec::new(),
            kind: CastKind::Kodi,
        }
    }

    fn session_channel(title: &str) -> CastChannel {
        CastChannel {
            title: title.into(),
            source_url: format!("http://provider/{title}"),
        }
    }

    #[test]
    fn cast_session_connect_then_play_routes_to_the_receiver() {
        // Python: connect() selects the receiver and sends
        // nothing; the next play routes to it, and the cast is
        // only live once the receiver confirms.
        let mut session = CastSession::new();
        assert!(matches!(session.route_play(), CastRoute::Local));
        let device = session_device("kodi");
        assert!(session.connect(device.clone()).is_none());
        assert!(session.is_connected());
        assert!(!session.is_casting());
        let CastRoute::Receiver(routed) = session.route_play() else {
            panic!("connected session must route to the receiver");
        };
        assert_eq!(routed.control_url, device.control_url);
        session.note_pending(7, session_channel("A"));
        // Not yet confirmed: nothing is the live cast, so local
        // playback has not been given up.
        assert!(!session.is_casting());
        assert_eq!(session.complete_play(7, true), CastPlayOutcome::Adopted);
        assert_eq!(session.current_channel(), Some(&session_channel("A")));
    }

    #[test]
    fn cast_session_switch_keeps_the_old_cast_until_confirmation() {
        let mut session = CastSession::new();
        session.connect(session_device("kodi"));
        session.note_pending(1, session_channel("A"));
        assert_eq!(session.complete_play(1, true), CastPlayOutcome::Adopted);
        // Enter on channel B: the receiver still holds A until
        // B is confirmed.
        session.note_pending(2, session_channel("B"));
        assert_eq!(session.current_channel(), Some(&session_channel("A")));
        assert_eq!(session.complete_play(2, true), CastPlayOutcome::Adopted);
        assert_eq!(session.current_channel(), Some(&session_channel("B")));
    }

    #[test]
    fn cast_session_failed_play_disconnects_like_the_reference() {
        // Python's _start_cast_request answers a failed play by
        // disconnecting from the receiver: after B fails the
        // session is unselected and plays route locally again.
        // (The receiver itself was already stopped by play(),
        // and local playback was never touched.)
        let mut session = CastSession::new();
        session.connect(session_device("kodi"));
        session.note_pending(1, session_channel("A"));
        assert_eq!(session.complete_play(1, true), CastPlayOutcome::Adopted);
        session.note_pending(2, session_channel("B"));
        assert_eq!(
            session.complete_play(2, false),
            CastPlayOutcome::FailedDisconnected
        );
        assert!(!session.is_connected());
        assert!(matches!(session.route_play(), CastRoute::Local));
    }

    #[test]
    fn cast_session_stale_completions_change_nothing() {
        // Python PR #56's token rule, at the session level: a
        // superseded request finishing late adopts and clears
        // nothing.
        let mut session = CastSession::new();
        session.connect(session_device("kodi"));
        session.note_pending(1, session_channel("A"));
        session.note_pending(2, session_channel("B"));
        assert_eq!(session.complete_play(1, true), CastPlayOutcome::Stale);
        assert_eq!(session.complete_play(9, false), CastPlayOutcome::Stale);
        assert!(!session.is_casting());
        assert_eq!(session.complete_play(2, true), CastPlayOutcome::Adopted);
        assert_eq!(session.current_channel(), Some(&session_channel("B")));
        // A disconnect also retires any pending completion.
        session.note_pending(3, session_channel("C"));
        let stopped = session.disconnect().expect("selected device");
        assert_eq!(stopped.name, "kodi");
        assert_eq!(session.complete_play(3, true), CastPlayOutcome::Stale);
        assert!(matches!(session.route_play(), CastRoute::Local));
    }

    #[test]
    fn cast_session_reselect_and_stop_playback_semantics() {
        let mut session = CastSession::new();
        let first = session_device("kodi-one");
        let second = session_device("kodi-two");
        session.connect(first.clone());
        session.note_pending(1, session_channel("A"));
        assert_eq!(session.complete_play(1, true), CastPlayOutcome::Adopted);
        // Re-selecting the same receiver keeps its cast and
        // stops nothing.
        assert!(session.connect(first.clone()).is_none());
        assert_eq!(session.current_channel(), Some(&session_channel("A")));
        // Selecting a different receiver hands the old one back
        // for stopping and starts unselected-but-connected.
        let stop = session.connect(second).expect("old receiver");
        assert_eq!(stop.control_url, first.control_url);
        assert!(!session.is_casting());
        // stop_playback keeps the selection; disconnect drops it.
        session.note_pending(2, session_channel("B"));
        assert_eq!(session.complete_play(2, true), CastPlayOutcome::Adopted);
        assert!(session.stop_playback().is_some());
        assert!(session.is_connected());
        assert!(!session.is_casting());
    }
}
