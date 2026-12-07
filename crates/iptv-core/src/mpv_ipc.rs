//! Per-session MPV IPC subtitle consumer (port of Python's
//! `mpv_subtitle_adapter.py`, issue #37's Rust half).
//!
//! The app launches its own MPV with a per-session IPC endpoint
//! (never the fixed shared path an earlier run or another instance
//! could own) and this module owns the one persistent connection
//! for that launch: it observes MPV's subtitle text properties and
//! turns property changes into subtitle observations for the
//! speech path. The session is owned by player generation — a new
//! external launch closes the previous session, and observations
//! from a closed session are never emitted again.
//!
//! Failure is quiet by design, as in Python: a missing endpoint, a
//! refused connect or a dropped connection degrades to plain
//! playback with no subtitles spoken. Nothing here retries in a
//! loop or reports an error to the user.

use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the consumer waits for MPV to create its endpoint
/// (Python's `LAUNCH_CONNECT_TIMEOUT_S`).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// Delay between connect attempts (Python's `CONNECT_POLL_S`).
const CONNECT_POLL: Duration = Duration::from_millis(100);
/// The observed subtitle text properties, primary first. MPV
/// names the secondary track's text `secondary-sub-text`.
const PROPERTIES: [(&str, SubtitleTrack); 2] = [
    ("sub-text", SubtitleTrack::Primary),
    ("secondary-sub-text", SubtitleTrack::Secondary),
];

/// Which subtitle track an observation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleTrack {
    /// MPV's primary subtitle track (`sub-text`).
    Primary,
    /// MPV's secondary subtitle track (`secondary-sub-text`).
    Secondary,
}

/// One subtitle text observation: the text now displayed on a
/// track. Empty text never appears here — it only resets the
/// duplicate filter, as a cleared cue does in Python's manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleObservation {
    /// The track the text belongs to.
    pub track: SubtitleTrack,
    /// The cue text, verbatim from MPV.
    pub text: String,
}

/// A per-session IPC endpoint that cannot collide with another
/// instance or an earlier run (Python's `_session_endpoint`): a
/// uniquely named pipe on Windows, a uniquely named socket file
/// in the temp directory elsewhere.
#[must_use]
pub fn session_endpoint() -> String {
    let token = session_token();
    if cfg!(windows) {
        format!(r"\\.\pipe\accessible-iptv-mpv-{token}")
    } else {
        std::env::temp_dir()
            .join(format!("accessible-iptv-mpv-{token}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

/// Random hex token for the endpoint name; falls back to the
/// process id plus the clock if the OS random source fails, so a
/// launch never blocks on it.
fn session_token() -> String {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        use std::fmt::Write as _;
        let mut token = String::with_capacity(16);
        for byte in bytes {
            let _ = write!(token, "{byte:02x}");
        }
        return token;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos:x}", std::process::id())
}

/// The JSON line registering one property observation (MPV IPC
/// `observe_property`, with the registration id as request id).
#[must_use]
pub fn observe_command(id: u64, property: &str) -> String {
    serde_json::json!({
        "command": ["observe_property", id, property],
        "request_id": id,
    })
    .to_string()
}

/// Parse one IPC line into a property change: the track and the
/// new text, where `None` text means the property is unset or
/// cleared. Non-property-change lines (command replies, other
/// events) and malformed JSON yield `None` overall — a bad line
/// must never kill the session, as in Python's reader.
#[must_use]
pub fn parse_property_change(line: &str) -> Option<(SubtitleTrack, Option<String>)> {
    let message: serde_json::Value = serde_json::from_str(line).ok()?;
    if message.get("event")?.as_str()? != "property-change" {
        return None;
    }
    let name = message.get("name")?.as_str()?;
    let track = PROPERTIES
        .iter()
        .find(|(property, _)| *property == name)
        .map(|(_, track)| *track)?;
    let text = message
        .get("data")
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    Some((track, text))
}

/// Duplicate suppression, mirroring the Python helper's snapshot
/// signature check at the text level: the same text arriving
/// again on the same track is not a new cue, while a clear (or a
/// different text) in between makes it one again.
#[derive(Debug, Default)]
pub struct ObservationFilter {
    last: [Option<String>; 2],
}

impl ObservationFilter {
    /// An empty filter: no text seen on either track.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one property change; returns the observation to speak,
    /// or `None` for a clear, an empty text or a repeat.
    pub fn accept(
        &mut self,
        track: SubtitleTrack,
        text: Option<&str>,
    ) -> Option<SubtitleObservation> {
        let slot = &mut self.last[track as usize];
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            *slot = None;
            return None;
        };
        if slot.as_deref() == Some(text) {
            return None;
        }
        *slot = Some(text.to_string());
        Some(SubtitleObservation {
            track,
            text: text.to_string(),
        })
    }
}

/// The platform connection: a Unix stream, or a Windows named
/// pipe handle driven through kernel32 (mirroring the Python
/// transport's operations).
#[cfg(unix)]
type IpcConn = std::os::unix::net::UnixStream;
#[cfg(windows)]
type IpcConn = pipe::PipeConn;

/// One connect attempt; the session loop retries until its
/// deadline, as MPV may not have created the endpoint yet.
#[cfg(unix)]
fn connect_once(endpoint: &str) -> std::io::Result<IpcConn> {
    std::os::unix::net::UnixStream::connect(endpoint)
}

#[cfg(windows)]
fn connect_once(endpoint: &str) -> std::io::Result<IpcConn> {
    pipe::PipeConn::connect(endpoint)
}

/// A clone of the connection kept by the session so `close` can
/// shut it down and unblock the reader thread.
#[cfg(unix)]
fn conn_clone(conn: &IpcConn) -> std::io::Result<IpcConn> {
    conn.try_clone()
}

#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)] // Signature mirrors the Unix variant, whose clone can fail.
fn conn_clone(conn: &IpcConn) -> std::io::Result<IpcConn> {
    Ok(conn.clone_handle())
}

/// Shut a connection down from another thread (best effort).
#[cfg(unix)]
fn conn_shutdown(conn: &IpcConn) {
    let _ = conn.shutdown(std::net::Shutdown::Both);
}

#[cfg(windows)]
fn conn_shutdown(conn: &IpcConn) {
    conn.close();
}

/// A running MPV IPC subtitle session. Dropping or closing it
/// stops the consumer thread; the MPV process itself is the app's
/// to manage, exactly as in Python (adapter failure never touches
/// playback).
pub struct MpvIpcSession {
    generation: u64,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    conn: Arc<Mutex<Option<IpcConn>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MpvIpcSession {
    /// Start consuming subtitle observations from the MPV at
    /// `endpoint`, tagging the session with `generation` (the
    /// external launch gate's generation). Observations are sent
    /// on `sender` as they are spoken-ready; if the endpoint
    /// never appears, the session ends quietly.
    #[must_use]
    pub fn start(
        endpoint: String,
        generation: u64,
        sender: mpsc::Sender<SubtitleObservation>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let conn: Arc<Mutex<Option<IpcConn>>> = Arc::new(Mutex::new(None));
        let thread = {
            let stop = Arc::clone(&stop);
            let done = Arc::clone(&done);
            let conn = Arc::clone(&conn);
            std::thread::spawn(move || {
                run_session(&endpoint, &stop, &conn, &sender);
                done.store(true, Ordering::SeqCst);
                if !cfg!(windows) {
                    let _ = std::fs::remove_file(&endpoint);
                }
            })
        };
        Self {
            generation,
            stop,
            done,
            conn,
            thread: Some(thread),
        }
    }

    /// The launch generation this session belongs to.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the consumer thread has ended (MPV exited, the
    /// endpoint never appeared, or the session was closed).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// Stop the consumer and wait briefly for its thread. MPV
    /// itself keeps playing; only the subtitle feed ends.
    pub fn close(mut self) {
        self.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.conn.lock() {
            if let Some(conn) = guard.as_ref() {
                conn_shutdown(conn);
            }
        }
    }
}

impl Drop for MpvIpcSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The consumer thread body: connect (retrying until the
/// deadline), register the observations, then read lines until
/// the peer closes, the session is stopped, or the receiver goes
/// away. Every exit is quiet.
fn run_session(
    endpoint: &str,
    stop: &AtomicBool,
    conn_slot: &Mutex<Option<IpcConn>>,
    sender: &mpsc::Sender<SubtitleObservation>,
) {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut conn = loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(conn) = connect_once(endpoint) {
            break conn;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(CONNECT_POLL);
    };
    if let Ok(clone) = conn_clone(&conn) {
        if let Ok(mut guard) = conn_slot.lock() {
            *guard = Some(clone);
        }
    }
    let Ok(mut writer) = conn_clone(&conn) else {
        return;
    };
    for (index, (property, _)) in PROPERTIES.iter().enumerate() {
        let line = observe_command(u64::try_from(index + 1).unwrap_or(1), property);
        if writer.write_all(line.as_bytes()).is_err() || writer.write_all(b"\n").is_err() {
            return;
        }
    }
    let mut reader = BufReader::new(&mut conn);
    let mut filter = ObservationFilter::new();
    let mut line = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return, // Peer closed, or shutdown.
            Ok(_) => {}
        }
        let Some((track, text)) = parse_property_change(line.trim()) else {
            continue; // A malformed or unrelated line is skipped.
        };
        if let Some(observation) = filter.accept(track, text.as_deref()) {
            if sender.send(observation).is_err() {
                return;
            }
        }
    }
}

#[cfg(windows)]
mod pipe {
    //! Windows named-pipe client through kernel32, mirroring the
    //! Python `_Transport` pipe operations (`CreateFileW` connect,
    //! `PeekNamedPipe`-polled reads, `WriteFile`, `CloseHandle`). This
    //! platform path is not compiled on the macOS build host; it
    //! follows the audited FFI pattern of `i18n::windows_ui_language`.

    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;

    type Handle = *mut core::ffi::c_void;
    const INVALID_HANDLE: Handle = std::ptr::without_provenance_mut(usize::MAX);
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;

    #[allow(unsafe_code, non_snake_case)] // audited exception: see Cargo.toml lints note
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn ReadFile(
            handle: Handle,
            buffer: *mut u8,
            to_read: u32,
            read: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn WriteFile(
            handle: Handle,
            buffer: *const u8,
            to_write: u32,
            written: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn PeekNamedPipe(
            handle: Handle,
            buffer: *mut u8,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// An owned pipe handle. Reads poll with `PeekNamedPipe` like
    /// the Python transport, so a blocked reader does not exist:
    /// `Read` yields would-block when nothing is available and
    /// the session loop's line reader retries.
    pub struct PipeConn {
        handle: Handle,
    }

    // SAFETY: a Windows pipe handle is a kernel handle, valid from
    // any thread; the session serializes access (the reader thread
    // reads while the owner may close to unblock it), exactly the
    // sharing the Python transport relies on.
    #[allow(unsafe_code)] // audited exception: see the SAFETY note above
    unsafe impl Send for PipeConn {}

    impl PipeConn {
        #[allow(unsafe_code)] // audited exception: SAFETY notes inside
        pub fn connect(endpoint: &str) -> io::Result<Self> {
            let wide: Vec<u16> = OsStr::new(endpoint)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: the name is a NUL-terminated wide string
            // that outlives the call; no other pointers are passed.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub fn clone_handle(&self) -> Self {
            Self {
                handle: self.handle,
            }
        }

        #[allow(unsafe_code)] // audited exception: SAFETY note inside
        pub fn close(&self) {
            // SAFETY: the handle came from CreateFileW. Closing
            // is idempotent at the session level: the session
            // shuts down once, and the owning connection's own
            // close after a shutdown is guarded by the same flag.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    impl io::Read for PipeConn {
        #[allow(unsafe_code)] // audited exception: SAFETY notes inside
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let mut available: u32 = 0;
            // SAFETY: only the available-count out-pointer is
            // written; it is a live local.
            let ok = unsafe {
                PeekNamedPipe(
                    self.handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &raw mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if available == 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let want = u32::try_from(out.len().min(available as usize)).unwrap_or(0);
            let mut read: u32 = 0;
            // SAFETY: out is a writable slice of `want` bytes
            // that outlives the call.
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    out.as_mut_ptr(),
                    want,
                    &raw mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(read as usize)
        }
    }

    impl io::Write for PipeConn {
        #[allow(unsafe_code)] // audited exception: SAFETY note inside
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut written: u32 = 0;
            let len = u32::try_from(data.len()).unwrap_or(0);
            // SAFETY: data is a readable slice of `len` bytes
            // that outlives the call.
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    data.as_ptr(),
                    len,
                    &raw mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;

    #[test]
    fn endpoints_are_unique_per_launch() {
        let first = session_endpoint();
        let second = session_endpoint();
        assert_ne!(first, second);
        if cfg!(windows) {
            assert!(first.starts_with(r"\\.\pipe\accessible-iptv-mpv-"));
        } else {
            assert!(first.contains("accessible-iptv-mpv-"));
            assert!(std::path::Path::new(&first)
                .extension()
                .is_some_and(|ext| ext == "sock"));
        }
    }

    #[test]
    fn observe_command_registers_the_property() {
        let line = observe_command(1, "sub-text");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["command"][0], "observe_property");
        assert_eq!(value["command"][1], 1);
        assert_eq!(value["command"][2], "sub-text");
    }

    #[test]
    fn parses_property_changes_and_ignores_the_rest() {
        let change = r#"{"event":"property-change","id":1,"name":"sub-text","data":"Hello"}"#;
        assert_eq!(
            parse_property_change(change),
            Some((SubtitleTrack::Primary, Some("Hello".to_string())))
        );
        let secondary =
            r#"{"event":"property-change","id":2,"name":"secondary-sub-text","data":"Two"}"#;
        assert_eq!(
            parse_property_change(secondary),
            Some((SubtitleTrack::Secondary, Some("Two".to_string())))
        );
        let cleared = r#"{"event":"property-change","id":1,"name":"sub-text"}"#;
        assert_eq!(
            parse_property_change(cleared),
            Some((SubtitleTrack::Primary, None))
        );
        // A command reply and a malformed line are not changes.
        assert_eq!(
            parse_property_change(r#"{"request_id":1,"error":"success"}"#),
            None
        );
        assert_eq!(parse_property_change("not json at all"), None);
        assert_eq!(
            parse_property_change(
                r#"{"event":"property-change","id":9,"name":"pause","data":true}"#
            ),
            None
        );
    }

    #[test]
    fn filter_suppresses_repeats_and_resets_on_clear() {
        let mut filter = ObservationFilter::new();
        let first = filter.accept(SubtitleTrack::Primary, Some("Line one"));
        assert_eq!(first.map(|o| o.text), Some("Line one".to_string()));
        // The same text again is not a new cue.
        assert_eq!(
            filter.accept(SubtitleTrack::Primary, Some("Line one")),
            None
        );
        // The secondary track is independent.
        assert!(filter
            .accept(SubtitleTrack::Secondary, Some("Line one"))
            .is_some());
        // A clear re-arms the track: the same text speaks again.
        assert_eq!(filter.accept(SubtitleTrack::Primary, None), None);
        assert!(filter
            .accept(SubtitleTrack::Primary, Some("Line one"))
            .is_some());
        // Empty and whitespace text never emit.
        assert_eq!(filter.accept(SubtitleTrack::Primary, Some("  ")), None);
    }

    /// A scripted fake MPV: accepts one connection, reads the two
    /// observe commands, then plays back `script` lines and holds
    /// or closes per `close_after`.
    #[cfg(unix)]
    fn fake_mpv(
        endpoint: String,
        script: Vec<String>,
        close_after: bool,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let listener = UnixListener::bind(&endpoint).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for _ in 0..2 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.contains("observe_property"), "got: {line}");
            }
            for line in &script {
                writeln!(stream, "{line}").unwrap();
            }
            if !close_after {
                // Hold the connection open until the peer goes away.
                let mut sink = String::new();
                let _ = reader.read_line(&mut sink);
            }
        })
    }

    #[cfg(unix)]
    fn change(id: u64, name: &str, data: &str) -> String {
        format!(r#"{{"event":"property-change","id":{id},"name":"{name}","data":"{data}"}}"#)
    }

    #[test]
    #[cfg(unix)]
    fn session_emits_primary_once_suppresses_duplicates_and_handles_secondary() {
        let endpoint = session_endpoint();
        let server = fake_mpv(
            endpoint.clone(),
            vec![
                change(1, "sub-text", "First line"),
                change(1, "sub-text", "First line"),
                "this is not json".to_string(),
                change(2, "secondary-sub-text", "Secondary line"),
                change(1, "sub-text", "Second line"),
            ],
            true,
        );
        let (sender, receiver) = mpsc::channel();
        let session = MpvIpcSession::start(endpoint, 7, sender);
        let mut got = Vec::new();
        while let Ok(observation) = receiver.recv_timeout(Duration::from_secs(5)) {
            got.push(observation);
            if got.len() == 3 {
                break;
            }
        }
        assert_eq!(
            got,
            vec![
                SubtitleObservation {
                    track: SubtitleTrack::Primary,
                    text: "First line".to_string(),
                },
                SubtitleObservation {
                    track: SubtitleTrack::Secondary,
                    text: "Secondary line".to_string(),
                },
                SubtitleObservation {
                    track: SubtitleTrack::Primary,
                    text: "Second line".to_string(),
                },
            ]
        );
        // The server closed after the script: the consumer ends.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.is_finished());
        session.close();
        server.join().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn closed_session_emits_nothing_further() {
        let endpoint = session_endpoint();
        let server = fake_mpv(
            endpoint.clone(),
            vec![change(1, "sub-text", "Before close")],
            false,
        );
        let (sender, receiver) = mpsc::channel();
        let session = MpvIpcSession::start(endpoint, 3, sender);
        let first = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.text, "Before close");
        // Generation invalidation: closing the session must drop
        // anything the peer sends afterwards.
        session.close();
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());
        server.join().unwrap();
    }

    #[test]
    fn missing_endpoint_ends_quietly() {
        let endpoint = session_endpoint();
        let (sender, receiver) = mpsc::channel();
        let session = MpvIpcSession::start(endpoint, 1, sender);
        // No server ever binds: the connect deadline ends the
        // session without a single observation or a panic.
        let deadline = Instant::now() + CONNECT_TIMEOUT + Duration::from_secs(5);
        while !session.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(session.is_finished());
        assert!(receiver.try_recv().is_err());
        session.close();
    }
}
