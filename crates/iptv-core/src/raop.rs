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

