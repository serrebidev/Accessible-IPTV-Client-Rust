//! `AirPlay` audio (RAOP), the protocol behind Python's
//! `CastingManager._play_airplay`.
//!
//! Python delegates the wire protocol to pyatv, so this module
//! ports what pyatv's RAOP client does on the wire, at exactly
//! Python's scope:
//!
//! - Discovery is pyatv's scan: `_raop._tcp` (with `_airplay._tcp`
//!   read alongside for the model and pairing evidence). A device
//!   is offered only when it has a RAOP service that needs no
//!   pairing — Python has no pairing flow, so a device that wants
//!   one can only fail — and a Sonos-shaped answer is dropped:
//!   its `AirPlay` path demands `MFi` hardware authentication, and
//!   the native Sonos protocol owns those speakers.
//! - Playback is audio only. Python pipes the source through
//!   `FFmpeg` to FLAC because pyatv decodes whatever it is handed
//!   to PCM before streaming; the wire format is that PCM —
//!   `L16/44100/2`, 352 frames per packet — so this port pipes
//!   `FFmpeg` straight to `s16le` PCM and streams it. A video
//!   source contributes its sound, exactly as in Python.
//! - The session is the classic RAOP one: RTSP `OPTIONS`,
//!   `ANNOUNCE` (with the AES key RSA-wrapped when the receiver
//!   advertises RSA encryption), `SETUP`, `RECORD`, RTP audio
//!   with control-port sync and retransmission answers, and
//!   `TEARDOWN` on stop. Volume rides `SET_PARAMETER`, as
//!   pyatv's `audio.set_volume` does.
//! - A live source whose `FFmpeg` ends cleanly is reopened at
//!   the live edge on the same session, under Python's reopen
//!   rule; a source that failed is not reopened for ever.
//!
//! What Python does not do, this port does not do: no video
//! `AirPlay` (the HTTP `/play` path), no pairing, no password
//! authentication, no metadata or artwork (Python's runner
//! passes none to pyatv).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aes::cipher::KeyIvInit as _;
use base64::Engine as _;
use cbc::cipher::{block_padding::NoPadding, BlockModeEncrypt as _};

/// How long `AirPlay` may take to begin streaming before `play`
/// gives up on it (Python's `AIRPLAY_START_TIMEOUT`).
pub const AIRPLAY_START_TIMEOUT: Duration = Duration::from_secs(25);

/// A live attempt shorter than this counts as a quick drop
/// (Python's `LIVE_QUICK_DROP_SECONDS`).
const LIVE_QUICK_DROP_SECONDS: f64 = 5.0;

/// How many quick drops a live source may make in a row before
/// the session gives up (Python's `LIVE_REOPEN_LIMIT`).
const LIVE_REOPEN_LIMIT: u32 = 3;

/// PCM frames per RTP packet (pyatv's `FRAMES_PER_PACKET`, and
/// the first `fmtp` field of the announced SDP).
pub const FRAMES_PER_PACKET: usize = 352;

/// The announced sample rate: Python's `aresample=44100` filter
/// makes every source 44.1 kHz before pyatv sees it.
pub const SAMPLE_RATE: u32 = 44_100;

/// Bytes in one packet of stereo `s16le` PCM.
const PACKET_PCM_BYTES: usize = FRAMES_PER_PACKET * 2 * 2;

/// The RTSP user agent pyatv sends.
const USER_AGENT: &str = "AirPlay/550.10";

// ---------------------------------------------------------------------------
// Discovery records
// ---------------------------------------------------------------------------

/// The RAOP half of one discovered receiver, read from its
/// `_raop._tcp` advertisement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RaopService {
    /// The device identifier: the part of the service name
    /// before the `@` (the receiver's MAC, colon-free).
    pub device_id: String,
    /// The display name: the part after the `@`.
    pub name: String,
    /// The `et` encryption types the receiver advertises
    /// (0 = none, 1 = RSA, 2 = `FairPlay`, 3 = `MFiSAP`).
    pub encryption_types: Vec<u8>,
    /// The `pw` flag: the receiver asks for a password.
    pub password_required: bool,
    /// The `am`/`md` model text, when advertised.
    pub model: String,
}

/// Split a `_raop._tcp` service fullname (`<id>@<name>` before
/// the service suffix) into device id and display name. A name
/// with no `@` is its own id-less label, as pyatv tolerates.
#[must_use]
pub fn parse_raop_fullname(fullname: &str) -> Option<(String, String)> {
    let label = fullname.split('.').next().unwrap_or("");
    if label.is_empty() {
        return None;
    }
    match label.split_once('@') {
        Some((id, name)) if !name.is_empty() => Some((id.to_string(), name.to_string())),
        _ => Some((String::new(), label.to_string())),
    }
}

/// Read one `_raop._tcp` service's TXT properties into a
/// [`RaopService`]. Returns `None` when the service has no
/// usable name.
#[must_use]
pub fn raop_service(fullname: &str, properties: &BTreeMap<String, String>) -> Option<RaopService> {
    let (device_id, name) = parse_raop_fullname(fullname)?;
    let encryption_types = properties
        .get("et")
        .map(|et| {
            et.split(',')
                .filter_map(|part| part.trim().parse::<u8>().ok())
                .collect()
        })
        .unwrap_or_default();
    let model = properties
        .get("am")
        .or_else(|| properties.get("md"))
        .cloned()
        .unwrap_or_default();
    Some(RaopService {
        device_id,
        name,
        encryption_types,
        password_required: properties.get("pw").is_some_and(|pw| pw == "true"),
        model,
    })
}

/// Whether this port can stream to the receiver at all (the
/// TXT-level reading of Python's scan filter): Python keeps a
/// device only when its RAOP service needs no pairing, because
/// the app has no pairing flow. A password flag, or an
/// encryption offer with neither clear (0) nor RSA (1) in it —
/// `FairPlay` or `MFiSAP` only, which are pairing by another name —
/// means the device can only fail, so it is not offered.
#[must_use]
pub fn raop_usable(service: &RaopService) -> bool {
    if service.password_required {
        return false;
    }
    service.encryption_types.is_empty()
        || service.encryption_types.contains(&0)
        || service.encryption_types.contains(&1)
}

/// Whether the session wraps its AES key for this receiver:
/// RSA is used when it is offered, or when the advertisement
/// says nothing at all (the classic `AirPort` Express offer).
/// A receiver offering only clear streaming gets clear audio.
#[must_use]
pub fn raop_encrypts(service: &RaopService) -> bool {
    service.encryption_types.is_empty() || service.encryption_types.contains(&1)
}

/// Whether an `_airplay._tcp` advertisement belongs to the
/// same receiver as a RAOP service: pyatv merges the two
/// services of one config, keyed by the device id the `AirPlay`
/// TXT carries (`deviceid`, colon-separated) against the RAOP
/// service name's id part.
#[must_use]
pub fn airplay_matches_raop(airplay_device_id: &str, raop: &RaopService) -> bool {
    if raop.device_id.is_empty() || airplay_device_id.is_empty() {
        return false;
    }
    let normalized: String = airplay_device_id
        .chars()
        .filter(|c| *c != ':')
        .collect::<String>()
        .to_ascii_uppercase();
    normalized == raop.device_id.to_ascii_uppercase()
}

/// Why a live source cannot be reopened, or `None` when it can
/// (port of Python's `_live_source_error`): a clean `FFmpeg`
/// exit is a drop and reopens at the live edge; an error exit
/// is a failed source, and reopening it for ever would report
/// success while holding the provider's stream slot.
#[must_use]
pub fn live_source_error(exit_code: Option<i32>, reopen_attempts: u32) -> Option<String> {
    if let Some(code) = exit_code {
        if code != 0 {
            return Some(format!(
                "ffmpeg could not read the stream (exit code {code})"
            ));
        }
    }
    if reopen_attempts >= LIVE_REOPEN_LIMIT {
        return Some("the live source kept dropping".to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// RSA key wrap (et 1)
// ---------------------------------------------------------------------------

/// The `AirPort` Express RSA public modulus, big-endian (2048
/// bits, exponent 65537). This is the one public key every
/// RAOP receiver holds the private half of; it has been
/// published by every open sender since 2004. Only the public
/// half is needed (or held) here: a sender wraps, never
/// unwraps.
const AIRPORT_EXPRESS_MODULUS: [u8; 256] = [
    0xe7, 0xd7, 0x44, 0xf2, 0xa2, 0xe2, 0x78, 0x8b, 0x6c, 0x1f, 0x55, 0xa0, 0x8e, 0xb7, 0x05, 0x44,
    0xa8, 0xfa, 0x79, 0x45, 0xaa, 0x8b, 0xe6, 0xc6, 0x2c, 0xe5, 0xf5, 0x1c, 0xbd, 0xd4, 0xdc, 0x68,
    0x42, 0xfe, 0x3d, 0x10, 0x83, 0xdd, 0x2e, 0xde, 0xc1, 0xbf, 0xd4, 0x25, 0x2d, 0xc0, 0x2e, 0x6f,
    0x39, 0x8b, 0xdf, 0x0e, 0x61, 0x48, 0xea, 0x84, 0x85, 0x5e, 0x2e, 0x44, 0x2d, 0xa6, 0xd6, 0x26,
    0x64, 0xf6, 0x74, 0xa1, 0xf3, 0x04, 0x92, 0x9a, 0xde, 0x4f, 0x68, 0x93, 0xef, 0x2d, 0xf6, 0xe7,
    0x11, 0xa8, 0xc7, 0x7a, 0x0d, 0x91, 0xc9, 0xd9, 0x80, 0x82, 0x2e, 0x50, 0xd1, 0x29, 0x22, 0xaf,
    0xea, 0x40, 0xea, 0x9f, 0x0e, 0x14, 0xc0, 0xf7, 0x69, 0x38, 0xc5, 0xf3, 0x88, 0x2f, 0xc0, 0x32,
    0x3d, 0xd9, 0xfe, 0x55, 0x15, 0x5f, 0x51, 0xbb, 0x59, 0x21, 0xc2, 0x01, 0x62, 0x9f, 0xd7, 0x33,
    0x52, 0xd5, 0xe2, 0xef, 0xaa, 0xbf, 0x9b, 0xa0, 0x48, 0xd7, 0xb8, 0x13, 0xa2, 0xb6, 0x76, 0x7f,
    0x6c, 0x3c, 0xcf, 0x1e, 0xb4, 0xce, 0x67, 0x3d, 0x03, 0x7b, 0x0d, 0x2e, 0xa3, 0x0c, 0x5f, 0xff,
    0xeb, 0x06, 0xf8, 0xd0, 0x8a, 0xdd, 0xe4, 0x09, 0x57, 0x1a, 0x9c, 0x68, 0x9f, 0xef, 0x10, 0x72,
    0x88, 0x55, 0xdd, 0x8c, 0xfb, 0x9a, 0x8b, 0xef, 0x5c, 0x89, 0x43, 0xef, 0x3b, 0x5f, 0xaa, 0x15,
    0xdd, 0xe6, 0x98, 0xbe, 0xdd, 0xf3, 0x59, 0x96, 0x03, 0xeb, 0x3e, 0x6f, 0x61, 0x37, 0x2b, 0xb6,
    0x28, 0xf6, 0x55, 0x9f, 0x59, 0x9a, 0x78, 0xbf, 0x50, 0x06, 0x87, 0xaa, 0x7f, 0x49, 0x76, 0xc0,
    0x56, 0x2d, 0x41, 0x29, 0x56, 0xf8, 0x98, 0x9e, 0x18, 0xa6, 0x35, 0x5b, 0xd8, 0x15, 0x97, 0x82,
    0x5e, 0x0f, 0xc8, 0x75, 0x34, 0x3e, 0xc7, 0x82, 0x11, 0x76, 0x25, 0xcd, 0xbf, 0x98, 0x44, 0x7b,
];

/// Base64 (RFC 4648) with the `=` padding left off, as RAOP
/// senders write SDP key material.
#[must_use]
pub fn base64_unpadded(bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    encoded.trim_end_matches('=').to_string()
}

/// MGF1 (RFC 8017 B.2.1) with SHA-1.
fn mgf1_sha1(seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 20);
    let mut counter = 0_u32;
    while out.len() < len {
        let mut hash = sha1_smol::Sha1::new();
        hash.update(seed);
        hash.update(&counter.to_be_bytes());
        out.extend_from_slice(&hash.digest().bytes());
        counter += 1;
    }
    out.truncate(len);
    out
}

/// RSAES-OAEP encryption (RFC 8017 7.1.1) with SHA-1,
/// MGF1-SHA-1 and an empty label, under the `AirPort` Express
/// public key: how the session's AES key is wrapped for the
/// `a=rsaaeskey` SDP line, as pyatv wraps it. The `seed` is
/// the OAEP seed, taken as a parameter so tests are
/// deterministic.
#[must_use]
pub fn wrap_aes_key(aes_key: &[u8; 16], seed: &[u8; 20]) -> Vec<u8> {
    let modulus = num_bigint::BigUint::from_bytes_be(&AIRPORT_EXPRESS_MODULUS);
    let exponent = num_bigint::BigUint::from(65_537_u32);
    let k = AIRPORT_EXPRESS_MODULUS.len();
    // DB = lHash || PS || 0x01 || M, k - hLen - 1 bytes.
    let mut db = vec![0_u8; k - 20 - 1];
    db[..20].copy_from_slice(&sha1_smol::Sha1::from(&[][..]).digest().bytes());
    let one_at = db.len() - aes_key.len() - 1;
    db[one_at] = 0x01;
    db[one_at + 1..].copy_from_slice(aes_key);
    let db_mask = mgf1_sha1(seed, k - 20 - 1);
    for (byte, mask) in db.iter_mut().zip(&db_mask) {
        *byte ^= mask;
    }
    let seed_mask = mgf1_sha1(&db, 20);
    let mut masked_seed = *seed;
    for (byte, mask) in masked_seed.iter_mut().zip(&seed_mask) {
        *byte ^= mask;
    }
    // EM = 0x00 || maskedSeed || maskedDB.
    let mut em = Vec::with_capacity(k);
    em.push(0);
    em.extend_from_slice(&masked_seed);
    em.extend_from_slice(&db);
    let c = num_bigint::BigUint::from_bytes_be(&em).modpow(&exponent, &modulus);
    let bytes = c.to_bytes_be();
    let mut out = vec![0_u8; k - bytes.len()];
    out.extend_from_slice(&bytes);
    out
}

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

/// One RAOP session's AES key and IV.
#[derive(Clone)]
pub struct RaopAesKey {
    key: [u8; 16],
    iv: [u8; 16],
}

impl RaopAesKey {
    /// A fresh key and IV from the OS random source.
    #[must_use]
    pub fn generate() -> Self {
        let mut key = [0_u8; 16];
        let mut iv = [0_u8; 16];
        let _ = getrandom::fill(&mut key);
        let _ = getrandom::fill(&mut iv);
        Self { key, iv }
    }

    /// A given key and IV (tests).
    #[must_use]
    pub fn new(key: [u8; 16], iv: [u8; 16]) -> Self {
        Self { key, iv }
    }

    /// The IV, which travels in the clear in the SDP.
    #[must_use]
    pub fn iv(&self) -> &[u8; 16] {
        &self.iv
    }

    /// Encrypt one packet's audio in place: AES-128-CBC from
    /// this session's IV over the whole 16-byte blocks, the IV
    /// reset for every packet and the trailing remainder left
    /// clear — the RAOP audio encryption, as pyatv applies it.
    pub fn encrypt_payload(&self, payload: &mut [u8]) {
        let whole = payload.len() / 16 * 16;
        if whole == 0 {
            return;
        }
        let _ = Aes128CbcEnc::new((&self.key).into(), (&self.iv).into())
            .encrypt_padded::<NoPadding>(&mut payload[..whole], whole);
    }

    /// The two SDP lines for an encrypted announce:
    /// `a=rsaaeskey:` (this key, OAEP-wrapped) and `a=aesiv:`,
    /// both unpadded base64, each ending CRLF.
    #[must_use]
    pub fn sdp_lines(&self) -> String {
        let mut seed = [0_u8; 20];
        let _ = getrandom::fill(&mut seed);
        format!(
            "a=rsaaeskey:{}\r\na=aesiv:{}\r\n",
            base64_unpadded(&wrap_aes_key(&self.key, &seed)),
            base64_unpadded(&self.iv)
        )
    }
}

/// The `FFmpeg` argument list that turns a source into the PCM
/// this port streams (port of Python's `_raop_source`, with the
/// FLAC hop removed: that hop existed because pyatv decodes to
/// PCM itself, and PCM is what reaches the wire either way).
/// Live HTTP sources get no reconnect flags — a byte-offset
/// resume would splice replayed media in; a drop ends the pipe
/// and the session reopens it.
#[must_use]
pub fn raop_ffmpeg_args(ffmpeg: &str, url: &str, live: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        ffmpeg.to_string(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if url.to_lowercase().starts_with("http://") || url.to_lowercase().starts_with("https://") {
        if live {
            args.push("-seekable".into());
            args.push("0".into());
        }
        args.push("-rw_timeout".into());
        args.push("5000000".into());
    }
    for arg in [
        "-analyzeduration",
        "1000000",
        "-probesize",
        "1000000",
        "-fflags",
        "+genpts+nobuffer",
        "-flags",
        "+low_delay",
        "-i",
    ] {
        args.push(arg.into());
    }
    args.push(url.to_string());
    for arg in [
        "-vn",
        "-map",
        "a:0?",
        // Absorb the receiver's clock drifting from the source's.
        "-af",
        "aresample=44100:async=1000:first_pts=0",
        "-ac",
        "2",
        "-f",
        "s16le",
        "-c:a",
        "pcm_s16le",
        "-",
    ] {
        args.push(arg.into());
    }
    args
}

/// The volume `SET_PARAMETER` value for a 0..=1 level (pyatv's
/// `audio.set_volume` conversion): decibels, `30 * log10(level)`,
/// with silence at the RAOP floor of -144 dB.
#[must_use]
pub fn raop_volume_db(level: f32) -> f64 {
    if level <= 0.0 {
        return -144.0;
    }
    f64::from(level.clamp(0.0, 1.0)).log10() * 30.0
}

// ---------------------------------------------------------------------------
// RTSP session and RTP streaming
// ---------------------------------------------------------------------------

/// One RTSP response.
#[derive(Debug)]
struct RtspResponse {
    code: u32,
    headers: BTreeMap<String, String>,
}

impl RtspResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Parse one RTSP response head (status line plus headers).
fn parse_rtsp_response(text: &str) -> Option<RtspResponse> {
    let mut lines = text.lines();
    let status = lines.next()?;
    let code: u32 = status.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Some(RtspResponse { code, headers })
}

/// Parse the `server_port`/`control_port`/`timing_port` fields
/// of a SETUP response's `Transport` header.
#[must_use]
pub fn parse_setup_transport(header: &str) -> (Option<u16>, Option<u16>, Option<u16>) {
    let mut ports = (None, None, None);
    for part in header.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("server_port=") {
            ports.0 = value.parse().ok();
        } else if let Some(value) = part.strip_prefix("control_port=") {
            ports.1 = value.parse().ok();
        } else if let Some(value) = part.strip_prefix("timing_port=") {
            ports.2 = value.parse().ok();
        }
    }
    ports
}

/// The SDP body of the ANNOUNCE (pyatv's `ANNOUNCE_PAYLOAD`):
/// L16 stereo at the announced rate, with the key lines
/// appended when the session is encrypted.
#[must_use]
pub fn announce_body(session_id: u32, local_ip: &str, remote_ip: &str, key_lines: &str) -> String {
    format!(
        "v=0\r\n\
         o=iTunes {session_id} 0 IN IP4 {local_ip}\r\n\
         s=iTunes\r\n\
         c=IN IP4 {remote_ip}\r\n\
         t=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\n\
         a=rtpmap:96 L16/{SAMPLE_RATE}/2\r\n\
         a=fmtp:96 {FRAMES_PER_PACKET} 0 16 40 10 14 2 255 0 0 {SAMPLE_RATE}\r\n\
         {key_lines}"
    )
}

/// NTP timestamp (seconds, fraction) for a wall-clock
/// instant: RAOP sync and timing packets speak NTP.
fn ntp_timestamp(now: std::time::SystemTime) -> (u32, u32) {
    let since_epoch = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = u32::try_from(since_epoch.as_secs() + 2_208_988_800).unwrap_or(u32::MAX);
    let nanos = u128::from(since_epoch.subsec_nanos());
    let fraction = u32::try_from(nanos * (1 << 32) / 1_000_000_000).unwrap_or(u32::MAX);
    (seconds, fraction)
}

/// A minimal synchronous RTSP client: one request at a time,
/// every read bounded by the stream's read timeout, so no
/// receiver can hold the cast worker for ever.
struct RtspClient {
    stream: TcpStream,
    cseq: u32,
    session_id: u32,
    dacp_id: String,
    uri: String,
    local_ip: String,
    remote_ip: String,
}

impl RtspClient {
    fn connect(host: &str, port: u16) -> Result<Self, String> {
        let stream = TcpStream::connect((host, port))
            .map_err(|e| format!("AirPlay could not connect: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("AirPlay could not connect: {e}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("AirPlay could not connect: {e}"))?;
        let local_ip = stream
            .local_addr()
            .map_err(|e| format!("AirPlay could not connect: {e}"))?
            .ip()
            .to_string();
        let remote_ip = stream
            .peer_addr()
            .map_err(|e| format!("AirPlay could not connect: {e}"))?
            .ip()
            .to_string();
        let mut seed = [0_u8; 12];
        let _ = getrandom::fill(&mut seed);
        let session_id = u32::from_be_bytes([seed[0], seed[1], seed[2], seed[3]]);
        let dacp_id = format!(
            "{:016X}",
            u64::from_be_bytes([
                seed[4], seed[5], seed[6], seed[7], seed[8], seed[9], seed[10], seed[11]
            ])
        );
        let uri = format!("rtsp://{local_ip}/{session_id}");
        Ok(Self {
            stream,
            cseq: 0,
            session_id,
            dacp_id,
            uri,
            local_ip,
            remote_ip,
        })
    }

    /// Send one request and read its response.
    fn exchange(
        &mut self,
        method: &str,
        extra: &[(&str, &str)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<RtspResponse, String> {
        let cseq = self.cseq;
        self.cseq += 1;
        let mut request = format!(
            "{method} {} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: {USER_AGENT}\r\n\
             DACP-ID: {}\r\nActive-Remote: {}\r\nClient-Instance: {}\r\n",
            self.uri, self.dacp_id, self.session_id, self.dacp_id
        );
        for (name, value) in extra {
            let _ = write!(request, "{name}: {value}\r\n");
        }
        if let Some(content_type) = content_type {
            let _ = write!(request, "Content-Type: {content_type}\r\n");
        }
        if !body.is_empty() || content_type.is_some() {
            let _ = write!(request, "Content-Length: {}\r\n", body.len());
        }
        request.push_str("\r\n");
        self.stream
            .write_all(request.as_bytes())
            .and_then(|()| self.stream.write_all(body))
            .map_err(|e| format!("AirPlay request failed: {e}"))?;
        self.read_response()
    }

    fn read_response(&mut self) -> Result<RtspResponse, String> {
        let mut raw: Vec<u8> = Vec::new();
        let mut chunk = [0_u8; 2048];
        let head_end = loop {
            if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                break pos + 4;
            }
            if raw.len() > 64 * 1024 {
                return Err("AirPlay response was too large".to_string());
            }
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("AirPlay response failed: {e}"))?;
            if read == 0 {
                return Err("the receiver closed the connection".to_string());
            }
            raw.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let response = parse_rtsp_response(&head)
            .ok_or_else(|| "the receiver sent an unreadable response".to_string())?;
        // Discard any body: a chatty receiver must not poison
        // the next read.
        let length: usize = response
            .header("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut have = raw.len() - head_end;
        while have < length {
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("AirPlay response failed: {e}"))?;
            if read == 0 {
                break;
            }
            have += read;
        }
        Ok(response)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Commands the session handle sends its streaming thread.
enum RaopCommand {
    SetVolume(f32),
}

/// Shared session state between the handle and its thread.
struct RaopShared {
    stop: AtomicBool,
    finished: AtomicBool,
    failure: Mutex<Option<String>>,
    started: Mutex<Option<Result<(), String>>>,
    started_cv: std::sync::Condvar,
}

/// A live RAOP session, owned by whoever started it (the cast
/// worker). The streaming thread owns the RTSP connection,
/// the UDP sockets and the `FFmpeg` process; the handle only
/// signals.
pub struct RaopSession {
    shared: Arc<RaopShared>,
    commands: std::sync::mpsc::Sender<RaopCommand>,
    thread: Option<std::thread::JoinHandle<()>>,
    device_name: String,
}

struct StreamerConfig {
    host: String,
    port: u16,
    encrypt: bool,
    source_url: String,
    live_reopen: bool,
}

impl RaopSession {
    /// Start streaming `source_url` to the receiver at
    /// `host:port`, blocking until the session is playing,
    /// the streamer fails, or [`AIRPLAY_START_TIMEOUT`]
    /// passes — Python's `play()` contract. `live_reopen` is
    /// Python's `live` flag: a live (non-audio) source
    /// reopens on drops.
    ///
    /// # Errors
    /// Returns the failure text when the receiver refuses,
    /// the source cannot be read, or the start times out.
    pub fn start(
        device_name: &str,
        host: &str,
        port: u16,
        encrypt: bool,
        source_url: &str,
        live_reopen: bool,
    ) -> Result<Self, String> {
        let shared = Arc::new(RaopShared {
            stop: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            failure: Mutex::new(None),
            started: Mutex::new(None),
            started_cv: std::sync::Condvar::new(),
        });
        let (command_sender, command_receiver) = std::sync::mpsc::channel::<RaopCommand>();
        let thread_shared = Arc::clone(&shared);
        let config = StreamerConfig {
            host: host.to_string(),
            port,
            encrypt,
            source_url: source_url.to_string(),
            live_reopen,
        };
        let thread = std::thread::spawn(move || {
            run_streamer(&config, &thread_shared, &command_receiver);
            thread_shared.finished.store(true, Ordering::Relaxed);
        });
        let mut session = Self {
            shared,
            commands: command_sender,
            thread: Some(thread),
            device_name: device_name.to_string(),
        };
        // Wait for the streamer's verdict, as Python waits on
        // its started event.
        let deadline = Instant::now() + AIRPLAY_START_TIMEOUT;
        let verdict = {
            let mut slot = session
                .shared
                .started
                .lock()
                .map_err(|_| "AirPlay session state was poisoned".to_string())?;
            loop {
                if let Some(result) = slot.take() {
                    break Some(result);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break None;
                };
                let (guard, _) = session
                    .shared
                    .started_cv
                    .wait_timeout(slot, remaining)
                    .map_err(|_| "AirPlay session state was poisoned".to_string())?;
                slot = guard;
            }
        };
        match verdict {
            Some(Ok(())) => {
                // A receiver that refuses the audio does so at
                // once; give an immediate failure the same
                // chance Python's 1.5-second grace gives it.
                let grace = Instant::now() + Duration::from_millis(1500);
                loop {
                    if let Some(failure) = session.failure() {
                        let error = format!("AirPlay could not play the stream: {failure}");
                        session.abandon();
                        return Err(error);
                    }
                    if session.is_finished() || Instant::now() >= grace {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(session)
            }
            Some(Err(error)) => {
                session.abandon();
                Err(error)
            }
            None => {
                let error = format!("{device_name} did not start playing in time.");
                session.abandon();
                Err(error)
            }
        }
    }

    /// The receiver's display name.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// The stream's failure, once it has failed (taken once).
    #[must_use]
    pub fn take_failure(&self) -> Option<String> {
        self.shared.failure.lock().ok()?.take()
    }

    /// The stream's failure, without taking it.
    fn failure(&self) -> Option<String> {
        self.shared.failure.lock().ok()?.clone()
    }

    /// Whether the streaming thread has ended.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }

    /// Set the receiver's volume (0..=1) over `SET_PARAMETER`,
    /// as pyatv's `audio.set_volume` does. Best effort: the
    /// streaming thread applies it between packets.
    pub fn set_volume(&self, level: f32) {
        let _ = self.commands.send(RaopCommand::SetVolume(level));
    }

    /// Stop the session: the streamer kills its `FFmpeg`,
    /// sends `TEARDOWN` and closes, and this call joins it.
    /// Every wait inside the streamer is bounded, so the
    /// join is too.
    pub fn stop(mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Signal a stop without joining: the failed-start paths
    /// must not wait out the streamer's bounded network
    /// timeouts on top of the start timeout. The thread ends
    /// on its own; it owns everything it touches.
    fn abandon(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.thread.take();
    }
}

fn report_started(shared: &RaopShared, result: Result<(), String>) {
    if let Ok(mut slot) = shared.started.lock() {
        if slot.is_none() {
            *slot = Some(result);
        }
    }
    shared.started_cv.notify_all();
}

fn report_failure(shared: &RaopShared, message: &str) {
    if let Ok(mut slot) = shared.failure.lock() {
        if slot.is_none() {
            *slot = Some(message.to_string());
        }
    }
}

/// The static Curve25519 public key pyatv's `auth-setup`
/// sends to say the session proceeds unencrypted (the step
/// only satisfies receivers that demand it; nothing is
/// verified with it).
const AUTH_SETUP_PUBLIC_KEY: [u8; 32] = [
    0x59, 0x02, 0xed, 0xe9, 0x0d, 0x4e, 0xf2, 0xbd, 0x4c, 0xb6, 0x8a, 0x63, 0x30, 0x03, 0x82, 0x07,
    0xa9, 0x4d, 0xbd, 0x50, 0xd8, 0xaa, 0x46, 0x5b, 0x5d, 0x8c, 0x01, 0x2a, 0x0c, 0x7e, 0x1d, 0x4e,
];

/// The streaming thread's whole life: handshake, stream,
/// teardown. Failures land in the shared slot; the started
/// verdict is reported exactly once, when the first packet
/// is on the wire (or the attempt has failed).
#[allow(clippy::too_many_lines)]
fn run_streamer(
    config: &StreamerConfig,
    shared: &RaopShared,
    commands: &std::sync::mpsc::Receiver<RaopCommand>,
) {
    let mut client = match RtspClient::connect(&config.host, config.port) {
        Ok(client) => client,
        Err(error) => {
            report_started(shared, Err(error.clone()));
            report_failure(shared, &error);
            return;
        }
    };
    let aes = config.encrypt.then(RaopAesKey::generate);
    let key_lines = aes.as_ref().map_or_else(String::new, RaopAesKey::sdp_lines);
    let body = announce_body(
        client.session_id,
        &client.local_ip,
        &client.remote_ip,
        &key_lines,
    );
    // OPTIONS first (pyatv's session opens with one), then the
    // ANNOUNCE. A 403 to the ANNOUNCE earns the one auth-setup
    // retry some receivers demand before they will announce
    // at all.
    let attempt = client
        .exchange("OPTIONS", &[], None, &[])
        .and_then(|_| client.exchange("ANNOUNCE", &[], Some("application/sdp"), body.as_bytes()))
        .and_then(|response| {
            if response.code == 403 {
                let mut payload = vec![0x01_u8];
                payload.extend_from_slice(&AUTH_SETUP_PUBLIC_KEY);
                let _ = client.exchange("POST", &[], Some("application/octet-stream"), &payload);
                client.exchange("ANNOUNCE", &[], Some("application/sdp"), body.as_bytes())
            } else {
                Ok(response)
            }
        });
    match attempt {
        Ok(response) if (200..300).contains(&response.code) => {}
        Ok(response) => {
            let error = format!("the receiver refused the stream (RTSP {})", response.code);
            report_started(shared, Err(error.clone()));
            report_failure(shared, &error);
            return;
        }
        Err(error) => {
            report_started(shared, Err(error.clone()));
            report_failure(shared, &error);
            return;
        }
    }

    // UDP sockets: data from an ephemeral port, control and
    // timing on two more, all announced in the SETUP
    // transport.
    let bind = |socket: &UdpSocket| socket.local_addr().map_or(0, |addr| addr.port());
    let sockets = (
        UdpSocket::bind((client.local_ip.as_str(), 0)),
        UdpSocket::bind((client.local_ip.as_str(), 0)),
        UdpSocket::bind((client.local_ip.as_str(), 0)),
    );
    let (Ok(data_socket), Ok(control_socket), Ok(timing_socket)) = sockets else {
        report_started(shared, Err("AirPlay could not open its UDP sockets".into()));
        return;
    };
    let transport = format!(
        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={};timing_port={}",
        bind(&control_socket),
        bind(&timing_socket)
    );
    let setup = client.exchange("SETUP", &[("Transport", transport.as_str())], None, &[]);
    let (server_data, server_control, server_timing, rtsp_session) = match setup {
        Ok(response) if (200..300).contains(&response.code) => {
            let header = response.header("transport").unwrap_or("").to_string();
            let (data, control, timing) = parse_setup_transport(&header);
            let session = response.header("session").unwrap_or("1").to_string();
            (data, control, timing, session)
        }
        Ok(response) => {
            let error = format!(
                "the receiver refused the stream setup (RTSP {})",
                response.code
            );
            report_started(shared, Err(error.clone()));
            report_failure(shared, &error);
            return;
        }
        Err(error) => {
            report_started(shared, Err(error.clone()));
            report_failure(shared, &error);
            return;
        }
    };
    let Some(server_data_port) = server_data else {
        report_started(shared, Err("the receiver named no audio port".into()));
        return;
    };
    let record = client.exchange(
        "RECORD",
        &[
            ("Session", rtsp_session.as_str()),
            ("RTP-Info", "seq=0;rtptime=0"),
        ],
        None,
        &[],
    );
    if let Err(error) = record {
        report_started(shared, Err(error.clone()));
        report_failure(shared, &error);
        return;
    }

    let mut pump = PacketPump {
        data_socket: &data_socket,
        control_socket: &control_socket,
        timing_socket: &timing_socket,
        receiver: (config.host.clone(), server_data_port),
        control_target: server_control.map(|port| (config.host.clone(), port)),
        timing_target: server_timing.map(|port| (config.host.clone(), port)),
        aes: aes.as_ref(),
        seq: 0,
        frames_sent: 0,
        ssrc: client.session_id,
        anchor: None,
        sent_packets: std::collections::VecDeque::new(),
        next_sync: Instant::now(),
    };
    stream_audio(
        config,
        shared,
        commands,
        &mut client,
        &rtsp_session,
        &mut pump,
    );
    // Teardown is best effort and brief: the receiver drops
    // the session when the connection closes either way.
    let _ = client.stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = client.exchange("TEARDOWN", &[("Session", rtsp_session.as_str())], None, &[]);
}

/// The outcome of one `FFmpeg` attempt.
enum AttemptEnd {
    /// The session was stopped.
    Stopped,
    /// The source ended (`FFmpeg`'s exit code comes from
    /// waiting on the child).
    Ended,
    /// A send-side failure ended the attempt.
    Failed(String),
}

/// Sends the audio until the source ends, the session is
/// stopped, or a failure lands, applying Python's live
/// reopen rule between attempts. `FFmpeg`'s pipe is read on
/// a helper thread so a stalled source can never wedge the
/// stop path: the loop below only ever waits in bounded
/// steps.
#[allow(clippy::too_many_lines)]
fn stream_audio(
    config: &StreamerConfig,
    shared: &RaopShared,
    commands: &std::sync::mpsc::Receiver<RaopCommand>,
    client: &mut RtspClient,
    session_header: &str,
    pump: &mut PacketPump<'_>,
) {
    let mut reopen_attempts: u32 = 0;
    let mut started_reported = false;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let attempt_started = Instant::now();
        let args = raop_ffmpeg_args(
            &crate::ffmpeg::ffmpeg_path(),
            &config.source_url,
            config.live_reopen,
        );
        let mut child = match crate::hidden_command(&args[0])
            .args(&args[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let message = format!("ffmpeg could not start: {error}");
                if !started_reported {
                    report_started(shared, Err(message.clone()));
                }
                report_failure(shared, &message);
                return;
            }
        };
        let Some(pipe) = child.stdout.take() else {
            let message = "ffmpeg gave no audio pipe".to_string();
            if !started_reported {
                report_started(shared, Err(message.clone()));
            }
            report_failure(shared, &message);
            return;
        };
        let (packet_sender, packet_receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(pipe);
            let mut pcm = vec![0_u8; PACKET_PCM_BYTES];
            while reader.read_exact(&mut pcm).is_ok() {
                if packet_sender.send(pcm.clone()).is_err() {
                    break;
                }
            }
        });
        let end = pump_attempt(
            pump,
            &packet_receiver,
            commands,
            client,
            session_header,
            shared,
            &mut started_reported,
        );
        let exit_code = match end {
            AttemptEnd::Stopped => {
                let _ = child.kill();
                return;
            }
            AttemptEnd::Failed(error) => {
                let _ = child.kill();
                if !started_reported {
                    report_started(shared, Err(error.clone()));
                }
                report_failure(shared, &error);
                return;
            }
            AttemptEnd::Ended => match child.wait() {
                Ok(status) => status.code(),
                Err(_) => None,
            },
        };
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        if !config.live_reopen {
            // A finite stream ended, or its source failed:
            // Python raises the ffmpeg failure for a non-live
            // cast, and a clean end simply ends the session. A
            // source that produced nothing at all never
            // started, and says so.
            match live_source_error(exit_code, 0) {
                Some(error) if exit_code != Some(0) => {
                    if !started_reported {
                        report_started(shared, Err(error.clone()));
                    }
                    report_failure(shared, &error);
                }
                _ if !started_reported => {
                    report_started(shared, Err("the source produced no audio".into()));
                }
                _ => {}
            }
            return;
        }
        // Live: a clean end is a drop to reopen at the live
        // edge; a failure is final, and so is a source that
        // keeps dropping.
        if attempt_started.elapsed().as_secs_f64() < LIVE_QUICK_DROP_SECONDS {
            reopen_attempts += 1;
        } else {
            reopen_attempts = 0;
        }
        if let Some(error) = live_source_error(exit_code, reopen_attempts) {
            if !started_reported {
                report_started(shared, Err(error.clone()));
            }
            report_failure(shared, &error);
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// One attempt's packet loop: wait for each PCM packet,
/// pace it onto the wire at its scheduled slot, and service
/// the volume commands and the control/timing channels
/// while waiting.
#[allow(clippy::too_many_arguments)]
fn pump_attempt(
    pump: &mut PacketPump<'_>,
    packets: &std::sync::mpsc::Receiver<Vec<u8>>,
    commands: &std::sync::mpsc::Receiver<RaopCommand>,
    client: &mut RtspClient,
    session_header: &str,
    shared: &RaopShared,
    started_reported: &mut bool,
) -> AttemptEnd {
    let mut pending: Option<Vec<u8>> = None;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return AttemptEnd::Stopped;
        }
        while let Ok(command) = commands.try_recv() {
            match command {
                RaopCommand::SetVolume(level) => {
                    let value = format!("{:.2}", raop_volume_db(level));
                    let _ = client.exchange(
                        "SET_PARAMETER",
                        &[("Session", session_header)],
                        Some("text/parameters"),
                        format!("volume: {value}").as_bytes(),
                    );
                }
            }
        }
        pump.service_channels();
        if pending.is_none() {
            match packets.try_recv() {
                Ok(pcm) => pending = Some(pcm),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return AttemptEnd::Ended;
                }
            }
        }
        let due = pump.next_due();
        if Instant::now() < due {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let Some(pcm) = pending.take() else {
            continue;
        };
        if !*started_reported {
            report_started(shared, Ok(()));
            *started_reported = true;
        }
        if let Err(error) = pump.send_packet(&pcm) {
            return AttemptEnd::Failed(error);
        }
    }
}

/// The RTP sender: packet building, pacing, encryption, the
/// control channel (sync out, retransmission answers in) and
/// the timing channel.
struct PacketPump<'a> {
    data_socket: &'a UdpSocket,
    control_socket: &'a UdpSocket,
    timing_socket: &'a UdpSocket,
    receiver: (String, u16),
    control_target: Option<(String, u16)>,
    timing_target: Option<(String, u16)>,
    aes: Option<&'a RaopAesKey>,
    seq: u16,
    frames_sent: u64,
    ssrc: u32,
    anchor: Option<Instant>,
    sent_packets: std::collections::VecDeque<(u16, Vec<u8>)>,
    next_sync: Instant,
}

impl PacketPump<'_> {
    /// When the next packet is due: the schedule anchors on
    /// the first packet and advances at the sample rate.
    fn next_due(&mut self) -> Instant {
        let anchor = *self.anchor.get_or_insert_with(Instant::now);
        let frames = u128::from(self.frames_sent);
        let nanos = frames * 1_000_000_000 / u128::from(SAMPLE_RATE);
        anchor + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    /// Build and send one PCM packet, and the periodic sync
    /// packet when one falls due.
    fn send_packet(&mut self, pcm: &[u8]) -> Result<(), String> {
        let mut payload = pcm.to_vec();
        if let Some(aes) = self.aes {
            aes.encrypt_payload(&mut payload);
        }
        let mut packet = Vec::with_capacity(12 + payload.len());
        packet.push(0x80);
        packet.push(if self.frames_sent == 0 { 0xE0 } else { 0x60 });
        packet.extend_from_slice(&self.seq.to_be_bytes());
        let timestamp = u32::try_from(self.frames_sent).unwrap_or(u32::MAX);
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&self.ssrc.to_be_bytes());
        packet.extend_from_slice(&payload);
        self.data_socket
            .send_to(&packet, (self.receiver.0.as_str(), self.receiver.1))
            .map_err(|e| format!("AirPlay audio send failed: {e}"))?;
        self.sent_packets.push_back((self.seq, packet));
        while self.sent_packets.len() > 512 {
            self.sent_packets.pop_front();
        }
        self.seq = self.seq.wrapping_add(1);
        self.frames_sent += u64::try_from(FRAMES_PER_PACKET).unwrap_or(352);
        if Instant::now() >= self.next_sync {
            self.send_sync();
            self.next_sync = Instant::now() + Duration::from_secs(1);
        }
        Ok(())
    }

    /// Service the control and timing channels once.
    fn service_channels(&mut self) {
        self.service_control();
        self.service_timing();
    }

    /// The periodic sync packet on the control channel: the
    /// receiver's clock mapping for the next frame (NTP time
    /// against RTP timestamp).
    fn send_sync(&self) {
        let Some(target) = &self.control_target else {
            return;
        };
        let (seconds, fraction) = ntp_timestamp(std::time::SystemTime::now());
        let mut packet = Vec::with_capacity(20);
        packet.push(0x80);
        packet.push(0xD4);
        packet.extend_from_slice(&0_u16.to_be_bytes());
        packet.extend_from_slice(&seconds.to_be_bytes());
        packet.extend_from_slice(&fraction.to_be_bytes());
        let timestamp = u32::try_from(self.frames_sent).unwrap_or(u32::MAX);
        packet.extend_from_slice(&timestamp.to_be_bytes());
        let _ = self
            .control_socket
            .send_to(&packet, (target.0.as_str(), target.1));
    }

    /// Answer retransmission requests from the sent-packet
    /// ring; ignore everything else on the control channel.
    fn service_control(&mut self) {
        let _ = self.control_socket.set_nonblocking(true);
        let mut buffer = [0_u8; 2048];
        while let Ok((read, _)) = self.control_socket.recv_from(&mut buffer) {
            {
                let packet = &buffer[..read];
                if packet.len() >= 8 && (packet[1] & 0x7F) == 85 {
                    let first_missing = u16::from_be_bytes([packet[4], packet[5]]);
                    let count = u16::from_be_bytes([packet[6], packet[7]]);
                    for offset in 0..count.min(64) {
                        let wanted = first_missing.wrapping_add(offset);
                        if let Some((_, original)) =
                            self.sent_packets.iter().find(|(seq, _)| *seq == wanted)
                        {
                            let mut resend = Vec::with_capacity(original.len());
                            resend.push(0x80);
                            resend.push(0xD5);
                            resend.extend_from_slice(&wanted.to_be_bytes());
                            resend.extend_from_slice(&original[4..]);
                            let _ = self
                                .control_socket
                                .send_to(&resend, (self.receiver.0.as_str(), self.receiver.1));
                        }
                    }
                }
            }
        }
    }

    /// Answer timing requests: the reply carries the
    /// request's transmit stamp as its origin, and our
    /// receive/send stamps, in NTP form.
    fn service_timing(&self) {
        let _ = self.timing_socket.set_nonblocking(true);
        let mut buffer = [0_u8; 2048];
        while let Ok((read, from)) = self.timing_socket.recv_from(&mut buffer) {
            {
                let packet = &buffer[..read];
                if packet.len() >= 32 && (packet[1] & 0x7F) == 82 {
                    let (seconds, fraction) = ntp_timestamp(std::time::SystemTime::now());
                    let mut reply = Vec::with_capacity(32);
                    reply.push(0x80);
                    reply.push(0xD3);
                    reply.extend_from_slice(&packet[2..4]);
                    reply.extend_from_slice(&[0, 0, 0, 0]);
                    reply.extend_from_slice(&packet[24..32]);
                    reply.extend_from_slice(&seconds.to_be_bytes());
                    reply.extend_from_slice(&fraction.to_be_bytes());
                    reply.extend_from_slice(&seconds.to_be_bytes());
                    reply.extend_from_slice(&fraction.to_be_bytes());
                    let target = self.timing_target.as_ref().map_or(from, |(_, port)| {
                        std::net::SocketAddr::new(from.ip(), *port)
                    });
                    let _ = self.timing_socket.send_to(&reply, target);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn raop_names_split_on_the_at_sign() {
        assert_eq!(
            parse_raop_fullname("A1B2C3D4E5F6@Living Room._raop._tcp.local."),
            Some(("A1B2C3D4E5F6".to_string(), "Living Room".to_string()))
        );
        assert_eq!(
            parse_raop_fullname("Kitchen._raop._tcp.local."),
            Some((String::new(), "Kitchen".to_string()))
        );
        assert_eq!(parse_raop_fullname("._raop._tcp.local."), None);
    }

    #[test]
    fn raop_services_follow_pythons_scan_filter() {
        // The classic AirPort Express offer: RSA encryption,
        // no password — kept, and streamed encrypted.
        let express = raop_service(
            "A1B2@Office._raop._tcp.local.",
            &props(&[("et", "0,1"), ("md", "0"), ("pw", "false")]),
        )
        .expect("service");
        assert!(raop_usable(&express));
        assert!(raop_encrypts(&express));
        assert_eq!(express.name, "Office");
        // Clear-only software receiver: kept, streamed clear.
        let clear =
            raop_service("A1B2@Den._raop._tcp.local.", &props(&[("et", "0")])).expect("service");
        assert!(raop_usable(&clear));
        assert!(!raop_encrypts(&clear));
        // A password receiver can only fail: no pairing flow.
        let locked = raop_service(
            "A1B2@Den._raop._tcp.local.",
            &props(&[("et", "0,1"), ("pw", "true")]),
        )
        .expect("service");
        assert!(!raop_usable(&locked));
        // FairPlay/MFiSAP only is pairing by another name.
        let mfisap =
            raop_service("A1B2@Den._raop._tcp.local.", &props(&[("et", "3")])).expect("service");
        assert!(!raop_usable(&mfisap));
        // The AirPlay companion merges by device id.
        assert!(airplay_matches_raop("a1:b2", &express));
        assert!(!airplay_matches_raop("00:11", &express));
    }

    #[test]
    fn live_source_error_matches_pythons_reopen_rule() {
        // Port of test_a_live_source_that_failed_is_not_reopened_for_good.
        assert!(live_source_error(Some(1), 0).is_some());
        assert!(live_source_error(Some(0), 0).is_none());
        assert!(live_source_error(None, 0).is_none());
        assert!(live_source_error(Some(0), LIVE_REOPEN_LIMIT).is_some());
    }

    #[test]
    fn the_airport_key_wraps_deterministically_under_a_seed() {
        // The modulus is the published AirPort Express one:
        // its base64 begins with the well-known prefix.
        assert!(base64_unpadded(&AIRPORT_EXPRESS_MODULUS).starts_with("59dE8qLieItsH1Wgjr"));
        let key = RaopAesKey::new([7_u8; 16], [9_u8; 16]);
        let seed = [3_u8; 20];
        let wrapped = wrap_aes_key(&key.key, &seed);
        assert_eq!(wrapped.len(), 256);
        assert_eq!(wrapped, wrap_aes_key(&key.key, &seed));
        assert_ne!(wrapped, wrap_aes_key(&key.key, &[4_u8; 20]));
        let lines = key.sdp_lines();
        assert!(lines.contains("a=rsaaeskey:"));
        assert!(lines.contains("a=aesiv:"));
        assert!(!lines.contains("=\r\n"));
    }

    #[test]
    fn payload_encryption_is_aes_cbc_over_whole_blocks_only() {
        let aes = RaopAesKey::new([1_u8; 16], [2_u8; 16]);
        let mut payload = vec![0_u8; 1408];
        aes.encrypt_payload(&mut payload);
        assert!(payload.iter().any(|b| *b != 0));
        // The trailing partial block stays clear.
        let mut odd = vec![5_u8; 16 + 8];
        aes.encrypt_payload(&mut odd);
        assert_eq!(&odd[16..], &[5_u8; 8]);
        assert_ne!(&odd[..16], &[5_u8; 16]);
    }

    #[test]
    fn setup_transport_and_announce_body_parse() {
        let (data, control, timing) = parse_setup_transport(
            "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;server_port=5000;control_port=5001;timing_port=5002",
        );
        assert_eq!(
            (data, control, timing),
            (Some(5000), Some(5001), Some(5002))
        );
        let body = announce_body(42, "192.168.1.2", "192.168.1.3", "");
        assert!(body.contains("o=iTunes 42 0 IN IP4 192.168.1.2"));
        assert!(body.contains("a=rtpmap:96 L16/44100/2"));
        assert!(body.contains("a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100"));
        assert!((raop_volume_db(1.0) - 0.0).abs() < 0.01);
        assert!((raop_volume_db(0.5) - -9.03).abs() < 0.01);
        assert!((raop_volume_db(0.0) - -144.0).abs() < 0.01);
    }

    #[test]
    fn ffmpeg_args_match_the_python_pipe() {
        let args = raop_ffmpeg_args("ffmpeg", "http://x/live", true);
        let text = args.join(" ");
        assert!(text.contains("-seekable 0"));
        assert!(text.contains("-rw_timeout 5000000"));
        assert!(text.contains("aresample=44100:async=1000:first_pts=0"));
        assert!(text.contains("-f s16le"));
        let vod = raop_ffmpeg_args("ffmpeg", "http://x/movie", false);
        assert!(!vod.join(" ").contains("-seekable"));
    }

    /// One request the fake receiver captured.
    #[derive(Clone, Debug)]
    struct CapturedRequest {
        method: String,
        headers: String,
        body: String,
    }

    /// A loopback fake RAOP receiver: an RTSP server on TCP
    /// plus the three UDP sockets a real receiver answers on.
    /// It records every request, hands the streamer real
    /// ports, and counts the audio packets it receives.
    struct FakeReceiver {
        port: u16,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        audio: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    fn fake_receiver(refuse_announce: bool) -> FakeReceiver {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let data_socket = UdpSocket::bind("127.0.0.1:0").expect("data udp");
        let control_socket = UdpSocket::bind("127.0.0.1:0").expect("control udp");
        let timing_socket = UdpSocket::bind("127.0.0.1:0").expect("timing udp");
        let data_port = data_socket.local_addr().expect("addr").port();
        let control_port = control_socket.local_addr().expect("addr").port();
        let timing_port = timing_socket.local_addr().expect("addr").port();
        let requests: Arc<Mutex<Vec<CapturedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let audio: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let audio_seen = Arc::clone(&audio);
        std::thread::spawn(move || {
            let _ = data_socket.set_read_timeout(Some(Duration::from_secs(15)));
            let mut buffer = [0_u8; 4096];
            while let Ok(read) = data_socket.recv(&mut buffer) {
                audio_seen
                    .lock()
                    .expect("audio lock")
                    .push(buffer[..read].to_vec());
            }
        });
        let captured = Arc::clone(&requests);
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
            let mut pending: Vec<u8> = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let head_end = loop {
                    if let Some(pos) = find_subslice(&pending, b"\r\n\r\n") {
                        break pos + 4;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(read) => pending.extend_from_slice(&chunk[..read]),
                    }
                };
                let head = String::from_utf8_lossy(&pending[..head_end]).into_owned();
                let method = head.split_whitespace().next().unwrap_or("").to_string();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while pending.len() < head_end + length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(read) => pending.extend_from_slice(&chunk[..read]),
                    }
                }
                let body =
                    String::from_utf8_lossy(&pending[head_end..head_end + length]).into_owned();
                pending.drain(..head_end + length);
                captured
                    .lock()
                    .expect("capture lock")
                    .push(CapturedRequest {
                        method: method.clone(),
                        headers: head.clone(),
                        body,
                    });
                let (code, extra) = if method == "ANNOUNCE" && refuse_announce {
                    (500, String::new())
                } else if method == "SETUP" {
                    (
                        200,
                        format!(
                            "Transport: RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;server_port={data_port};control_port={control_port};timing_port={timing_port}\r\nSession: 42424242\r\n"
                        ),
                    )
                } else {
                    (200, String::new())
                };
                let response = format!("RTSP/1.0 {code} OK\r\nCSeq: 1\r\n{extra}\r\n");
                if stream.write_all(response.as_bytes()).is_err() {
                    return;
                }
            }
        });
        FakeReceiver {
            port,
            requests,
            audio,
        }
    }

    /// A few seconds of silent stereo WAV in a temp file:
    /// the streamer's `FFmpeg` source.
    fn silent_wav(seconds: u32) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "accessible-iptv-raop-test-{}-{seconds}.wav",
            std::process::id()
        ));
        let frames = SAMPLE_RATE * seconds;
        let data_len = frames * 4;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        wav.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
        wav.extend_from_slice(&4_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        std::fs::write(&path, wav).expect("write wav");
        path
    }

    fn wait_for<F: Fn() -> bool>(what: &str, check: F) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn a_session_handshakes_streams_and_tears_down() {
        let receiver = fake_receiver(false);
        let wav = silent_wav(4);
        let session = RaopSession::start(
            "Fake",
            "127.0.0.1",
            receiver.port,
            true,
            &wav.to_string_lossy(),
            false,
        )
        .expect("session starts");
        let methods: Vec<String> = receiver
            .requests
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r.method.clone())
            .collect();
        assert_eq!(methods[0], "OPTIONS");
        assert_eq!(methods[1], "ANNOUNCE");
        assert_eq!(methods[2], "SETUP");
        assert_eq!(methods[3], "RECORD");
        let announce = receiver.requests.lock().expect("lock")[1].clone();
        assert!(
            announce.body.contains("a=rtpmap:96 L16/44100/2"),
            "{}",
            announce.body
        );
        assert!(announce.body.contains("a=rsaaeskey:"), "{}", announce.body);
        assert!(announce.body.contains("a=aesiv:"), "{}", announce.body);
        let setup = receiver.requests.lock().expect("lock")[2].clone();
        assert!(setup.headers.contains("mode=record"), "{}", setup.headers);
        // Audio arrives, encrypted: silence in, non-silence out.
        wait_for("audio packets", || {
            !receiver.audio.lock().expect("lock").is_empty()
        });
        let first = receiver.audio.lock().expect("lock")[0].clone();
        assert_eq!(first.len(), 12 + PACKET_PCM_BYTES);
        assert_eq!(first[1], 0xE0);
        assert!(
            first[12..].iter().any(|b| *b != 0),
            "payload must be encrypted"
        );
        // Volume rides SET_PARAMETER in decibels.
        session.set_volume(0.5);
        wait_for("volume parameter", || {
            receiver
                .requests
                .lock()
                .expect("lock")
                .iter()
                .any(|r| r.method == "SET_PARAMETER" && r.body == "volume: -9.03")
        });
        session.stop();
        wait_for("teardown", || {
            receiver
                .requests
                .lock()
                .expect("lock")
                .iter()
                .any(|r| r.method == "TEARDOWN")
        });
        let _ = std::fs::remove_file(wav);
    }

    #[test]
    fn a_refusing_receiver_fails_the_play_not_hangs_it() {
        let receiver = fake_receiver(true);
        let wav = silent_wav(1);
        let started = Instant::now();
        let result = RaopSession::start(
            "Fake",
            "127.0.0.1",
            receiver.port,
            false,
            &wav.to_string_lossy(),
            false,
        );
        let error = result.err().expect("refusal is an error");
        assert!(error.contains("refused"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
        let _ = std::fs::remove_file(wav);
    }
}
