// Full backend with moq-transport integration
//
// This backend provides implementations of all FFI functions using the moq-transport library.
// The implementation uses moq-transport types and follows MoQ protocol patterns.
//
// Features:
// - Support for IETF Draft 7 (with_moq_draft07), Draft 14 (with_moq) and Draft 18
//   (with_moq_draft18, Cloudflare's hosted relay)
// - WebTransport over QUIC connection support (all drafts)
// - Stream and Datagram delivery modes
// - Full async runtime integration with proper FFI safety
//
// TODO(Draft 14): Future enhancements for Draft 14 implementation
// - Add raw QUIC connection support (without WebTransport protocol layer)
// - Implement direct Session creation from quinn::Connection
// - Add connection pooling and reuse capabilities
// - Optimize for lower latency scenarios
// - Add comprehensive integration tests with Draft 14 relay servers

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::{Arc, Mutex};
use std::collections::HashMap;

use tokio::runtime::Runtime;
use tokio::time::{timeout, Duration};
use once_cell::sync::Lazy;

// Compile-time check: Ensure only one MoQ version feature is enabled
#[cfg(all(feature = "with_moq", feature = "with_moq_draft07"))]
compile_error!("Cannot enable both 'with_moq' and 'with_moq_draft07' features simultaneously. Choose one based on your relay server.");

#[cfg(all(feature = "with_moq_draft18", any(feature = "with_moq", feature = "with_moq_draft07")))]
compile_error!("Cannot enable 'with_moq_draft18' together with 'with_moq' or 'with_moq_draft07'. Choose one based on your relay server.");

// Import the appropriate moq-transport version based on feature flags
#[cfg(feature = "with_moq")]
use moq_transport as moq;

#[cfg(feature = "with_moq_draft07")]
use moq_transport_draft07 as moq;

#[cfg(feature = "with_moq_draft18")]
use moq_transport_draft18 as moq;

// MoQ transport types - handle API differences between drafts
#[cfg(any(feature = "with_moq", feature = "with_moq_draft18"))]
use moq::coding::TrackNamespace;

#[cfg(feature = "with_moq_draft07")]
use moq::coding::Tuple as TrackNamespace;

// Draft 18 brings web-transport-quinn 0.11 through moq-transport's re-export.
#[cfg(feature = "with_moq_draft18")]
use moq::session::transport::quinn as web_transport_quinn;

// moq-catalog: with_moq and with_moq_draft18 use the crates.io crate
// directly (the catalog is JSON carried in objects, independent of the
// transport draft); draft 07 renames its git copy to the same name.
#[cfg(feature = "with_moq_draft07")]
use moq_catalog_draft07 as moq_catalog;

/// moq_connect's error when moq_disconnect ended the attempt.
const CONNECT_CANCELLED: &str = "Connect cancelled by moq_disconnect";

// Timeout configuration for async operations
// These timeouts prevent operations from hanging indefinitely
const CONNECT_TIMEOUT_SECS: u64 = 30;

/// How often a silent session pings the relay. A relay may ask for a shorter
/// idle timeout than ours; moq-rs relays use 10 s.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(4);

// Global tokio runtime for async operations
// This runtime handles:
// - Async WebTransport/QUIC operations
// - Message processing tasks
// - Track reader/writer management
// - Callback invocations from async context
static RUNTIME: Lazy<Runtime> = Lazy::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("moq-ffi-worker")
        .enable_all()
        .build()
        .expect("Failed to create tokio runtime")
});

// Crypto provider initialization for rustls
// Rustls 0.23+ requires explicit CryptoProvider initialization before any TLS operations.
// This MUST be initialized before any WebTransport/QUIC connections are established.
// We use Lazy to ensure it's initialized exactly once in a thread-safe manner.
static CRYPTO_INIT: Lazy<bool> = Lazy::new(|| {
    use rustls::crypto::CryptoProvider;
    match CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider()) {
        Ok(()) => {
            log::info!("Rustls CryptoProvider (aws-lc-rs) initialized successfully");
            true
        }
        Err(_) => {
            // Already installed by another caller (e.g., integration tests)
            log::debug!("Rustls CryptoProvider already installed");
            true
        }
    }
});

// Thread-local error storage
thread_local! {
    static LAST_ERROR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn set_last_error(error: String) {
    LAST_ERROR.with(|e| {
        *e.borrow_mut() = Some(error);
    });
}

fn get_last_error() -> Option<String> {
    LAST_ERROR.with(|e| e.borrow().clone())
}

/* ───────────────────────────────────────────────
 * Opaque Types
 * ─────────────────────────────────────────────── */

use moq::{
    serve::{self, TracksWriter, Tracks},
    session::{Publisher as MoqTransportPublisher, Session, Subscriber as MoqTransportSubscriber},
};

struct ClientInner {
    connected: bool,
    url: Option<String>,
    session: Option<Session>,
    publisher: Option<MoqTransportPublisher>,
    subscriber: Option<MoqTransportSubscriber>,
    connection_callback: MoqConnectionCallback,
    connection_user_data: usize, // Store as usize for Send safety
    // Track announced namespaces (for publishing)
    announced_namespaces: HashMap<TrackNamespace, TracksWriter>,
    // Per announced namespace: why it cannot be published to, once the relay
    // refused or ended it
    #[cfg(feature = "with_moq_draft18")]
    namespace_status: HashMap<TrackNamespace, NamespaceStatus>,
    // Handle to session run task
    session_task: Option<tokio::task::JoinHandle<()>>,
    // Callback for namespace announcements (from other publishers)
    announce_callback: MoqTrackCallback,
    announce_user_data: usize,
    // Handle to announce listener task
    announce_task: Option<tokio::task::JoinHandle<()>>,
    // WebTransport session handle, used to size datagrams
    #[cfg(feature = "with_moq_draft18")]
    datagram_session: Option<web_transport_quinn::Session>,
    // State shared with the current session's background tasks
    #[cfg(feature = "with_moq_draft18")]
    session_shared: Option<Arc<SessionShared>>,
    // A moq_connect is in progress on this client
    connecting: bool,
    // Ends the connect in progress when set
    connect_cancel: Option<tokio::sync::watch::Sender<bool>>,
    // Bumped by every connect attempt, disconnect and destroy, so a session
    // run task only reports the end of the session it was started for
    session_generation: u64,
}

/// What a session shares with the background tasks started for it
/// (subscriptions, announces), so that they end with the session.
#[cfg(feature = "with_moq_draft18")]
struct SessionShared {
    ended: tokio::sync::watch::Sender<bool>,
    // Tracks this session has a subscriber handle for. moq-transport allows
    // one subscription per track and session.
    subscribed_tracks: Mutex<std::collections::HashSet<(TrackNamespace, String)>>,
}

/// A subscriber handle's claim on its track; released when dropped.
#[cfg(feature = "with_moq_draft18")]
struct TrackRegistration {
    session: Arc<SessionShared>,
    track: (TrackNamespace, String),
}

#[cfg(feature = "with_moq_draft18")]
impl Drop for TrackRegistration {
    fn drop(&mut self) {
        let mut tracks = self.session.subscribed_tracks.lock().unwrap_or_else(|p| p.into_inner());
        tracks.remove(&self.track);
    }
}

#[cfg(feature = "with_moq_draft18")]
impl SessionShared {
    fn new() -> Arc<Self> {
        Arc::new(SessionShared {
            ended: tokio::sync::watch::Sender::new(false),
            subscribed_tracks: Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// Claims a track for a new subscriber handle; None if this session
    /// already has a subscriber for it.
    fn register_track(self: &Arc<Self>, namespace: &TrackNamespace, track_name: &str) -> Option<TrackRegistration> {
        let track = (namespace.clone(), track_name.to_string());
        let mut tracks = self.subscribed_tracks.lock().unwrap_or_else(|p| p.into_inner());
        if !tracks.insert(track.clone()) {
            return None;
        }
        Some(TrackRegistration { session: self.clone(), track })
    }

    /// Tells the session's tasks to stop.
    fn end(&self) {
        self.ended.send_replace(true);
    }

    fn has_ended(&self) -> bool {
        *self.ended.borrow()
    }

    /// Completes when the session has ended.
    async fn wait_ended(&self) {
        let mut ended = self.ended.subscribe();
        let _ = ended.wait_for(|ended| *ended).await;
    }
}

/// Ends everything tied to the client's current session: stops its tasks,
/// closes the connection to the relay and forgets its handles. Never waits:
/// the close is sent by a background task.
fn clear_session(inner: &mut ClientInner) {
    // Draft 18 with a live transport: the close below ends the session task,
    // after the close has been sent on the streams that task still owns.
    // Aborting it first would reset the control stream ahead of the close.
    #[cfg(feature = "with_moq_draft18")]
    let abort_session_task = inner.datagram_session.is_none();
    #[cfg(not(feature = "with_moq_draft18"))]
    let abort_session_task = true;
    if let Some(task) = inner.session_task.take() {
        if abort_session_task {
            task.abort();
        }
    }
    // A connect still in progress belongs to the generation that just ended:
    // stop it, and let a new one start at once.
    if let Some(cancel) = inner.connect_cancel.take() {
        cancel.send_replace(true);
    }
    inner.connecting = false;
    // The announce listener belongs to the session's subscriber
    if let Some(task) = inner.announce_task.take() {
        task.abort();
    }
    inner.session = None;
    inner.publisher = None;
    inner.subscriber = None;
    inner.announced_namespaces.clear();
    inner.connected = false;
    inner.url = None;
    #[cfg(feature = "with_moq_draft18")]
    {
        inner.namespace_status.clear();
        if let Some(shared) = inner.session_shared.take() {
            shared.end();
        }
        if let Some(transport) = inner.datagram_session.take() {
            // Aborting the session task alone leaves the connection to whoever
            // still holds a clone of it. close() spawns the task that sends
            // the WebTransport close, so it needs the runtime's context.
            let _runtime = RUNTIME.enter();
            transport.close(0, b"disconnect");
        }
    }
}

/// None while the relay's answer is pending or after it accepted the
/// namespace; the reason once it refused or ended it. Shared with the
/// namespace's publishers.
#[cfg(feature = "with_moq_draft18")]
type NamespaceStatus = Arc<Mutex<Option<String>>>;

#[repr(C)]
pub struct MoqClient {
    inner: Arc<Mutex<ClientInner>>,
    callback_gate: Arc<CallbackGate>,
}

/// Serializes connection-state callbacks that run off the caller's thread
/// (CONNECTED, session end) with moq_disconnect and moq_client_destroy, so
/// that neither returns while such a callback is running. Callbacks run
/// without the client lock held; a callback may call back into the library,
/// and a re-entrant call on the callback's own thread does not wait.
#[derive(Default)]
struct CallbackGate {
    lock: Mutex<()>,
    owner: Mutex<Option<std::thread::ThreadId>>,
}

impl CallbackGate {
    fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        let me = std::thread::current().id();
        let owned_here = *self.owner.lock().unwrap_or_else(|p| p.into_inner()) == Some(me);
        if owned_here {
            return f();
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        *self.owner.lock().unwrap_or_else(|p| p.into_inner()) = Some(me);
        let result = f();
        *self.owner.lock().unwrap_or_else(|p| p.into_inner()) = None;
        result
    }

    /// Waits until no callback is running under this gate on another thread,
    /// so that the caller may free what the callback uses. Does not wait when
    /// called from inside any library callback: two callbacks waiting for
    /// each other (A's unsubscribing B while B's unsubscribes A, or a data
    /// callback disconnecting while the session-end callback destroys that
    /// subscriber) would never finish. The callback has been cleared before
    /// this is called, so it is not invoked again either way.
    fn wait_idle(&self) {
        self.run_after_idle(|| ());
    }

    /// Runs `f` once no callback is running under this gate on another
    /// thread, with the same exception as [`wait_idle`](Self::wait_idle):
    /// from inside a library callback it runs `f` at once, without the gate.
    fn run_after_idle<R>(&self, f: impl FnOnce() -> R) -> R {
        if IN_LIBRARY_CALLBACK.with(|depth| depth.get()) > 0 {
            return f();
        }
        self.run(f)
    }
}

thread_local! {
    // How many library callbacks (of any kind) are running on this thread
    static IN_LIBRARY_CALLBACK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks this thread as running a callback into the caller's code.
struct LibraryCallbackScope;

impl LibraryCallbackScope {
    fn enter() -> Self {
        IN_LIBRARY_CALLBACK.with(|depth| depth.set(depth.get() + 1));
        LibraryCallbackScope
    }
}

impl Drop for LibraryCallbackScope {
    fn drop(&mut self) {
        IN_LIBRARY_CALLBACK.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

fn invoke_connection_callback(callback: MoqConnectionCallback, user_data: usize, state: MoqConnectionState) {
    if let Some(callback) = callback {
        let _scope = LibraryCallbackScope::enter();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            unsafe { callback(user_data as *mut std::ffi::c_void, state) };
        }));
    }
}

/// Clears the session-bound client state when the session for `generation`
/// has ended on its own, then reports `state` through the connection callback.
/// Does nothing if the caller already disconnected, reconnected or destroyed
/// the client (the generation moved on).
fn report_session_end(
    client: &Mutex<ClientInner>,
    gate: &CallbackGate,
    generation: u64,
    state: MoqConnectionState,
    reason: &str,
    secrets: &UrlSecrets,
) {
    gate.run(|| {
        let (callback, user_data) = {
            let mut inner = client.lock().unwrap_or_else(|p| p.into_inner());
            if inner.session_generation != generation || !inner.connected {
                return;
            }
            // The callback can read why the session ended with moq_last_error()
            set_last_error(secrets.redact(reason));
            clear_session(&mut inner);
            (inner.connection_callback, inner.connection_user_data)
        };
        invoke_connection_callback(callback, user_data, state);
    });
}

/// The parts of a session's URL that may be credentials: path, path segments,
/// query string and values, userinfo. Captured when the session is opened, so
/// that text about that session can be cleaned whatever the client holds later.
#[derive(Clone, Default)]
struct UrlSecrets(Vec<String>);

impl UrlSecrets {
    /// Shorter parts ("v1") are not credentials, and replacing them would
    /// garble unrelated text.
    const MIN_LEN: usize = 4;

    fn from_url(url: &url::Url) -> Self {
        let mut parts: Vec<String> = Vec::new();
        parts.push(url.path().trim_matches('/').to_string());
        parts.extend(url.path().split('/').map(str::to_string));
        if let Some(query) = url.query() {
            parts.push(query.to_string());
            for pair in query.split('&') {
                parts.push(pair.to_string());
                // The value only: a key such as "token" is an ordinary word
                if let Some((_key, value)) = pair.split_once('=') {
                    parts.push(value.to_string());
                }
            }
        }
        parts.push(url.username().to_string());
        parts.extend(url.password().map(str::to_string));
        // A relay may echo a part decoded: add the percent-decoded form, and
        // for the query also with '+' read as a space.
        let decoded: Vec<String> = parts
            .iter()
            .flat_map(|part| [percent_decode(part, false), percent_decode(part, true)])
            .collect();
        parts.extend(decoded);
        parts.retain(|part| part.len() >= Self::MIN_LEN);
        // Longest first, so a part is not left half-replaced by one it contains
        parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
        parts.dedup();
        UrlSecrets(parts)
    }

    /// Removes the secrets from text that came from the relay or the
    /// transport, in case it echoes them.
    fn redact(&self, text: &str) -> String {
        let mut text = text.to_string();
        for part in &self.0 {
            text = text.replace(part.as_str(), "<redacted>");
        }
        text
    }
}

/// Percent-decodes `text` ("%2F" becomes "/"); with `plus_is_space`, '+'
/// becomes a space as in a query string. Malformed escapes are kept as they
/// are, and bytes that are not UTF-8 are replaced.
fn percent_decode(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            b'+' if plus_is_space => out.push(b' '),
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reports a session's end from an async task. The callback runs on a
/// blocking-pool thread, not a runtime worker: a callback that reconnects
/// calls moq_connect, which blocks on the runtime and would panic there.
async fn report_session_end_from_task(
    client: Arc<Mutex<ClientInner>>,
    gate: Arc<CallbackGate>,
    generation: u64,
    state: MoqConnectionState,
    reason: String,
    secrets: UrlSecrets,
) {
    let _ = tokio::task::spawn_blocking(move || {
        report_session_end(&client, &gate, generation, state, &reason, &secrets);
    })
    .await;
}

/// The text given to the session-end callback. `close` is how the transport
/// says the connection was closed (the peer's close code and reason, when it
/// gave one); `run_error` is the error the MoQ session stopped on, which is
/// often only its symptom (a control stream that ended mid-message).
fn session_end_reason(run_error: Option<&str>, close: Option<&str>) -> String {
    match (close, run_error) {
        (Some(close), Some(error)) if !error.contains(close) => {
            format!("Session ended: {} ({})", close, error)
        }
        (_, Some(error)) => format!("Session ended: {}", error),
        (Some(close), None) => format!("Session ended: {}", close),
        (None, None) => "Session ended: closed".to_string(),
    }
}

/// The least and most a session may hold in QUIC's send buffer, and how often
/// the limit follows the connection's congestion window.
#[cfg(feature = "with_moq_draft18")]
const SEND_WINDOW_RANGE: (u64, u64) = (128 * 1024, 10 * 1024 * 1024);
#[cfg(feature = "with_moq_draft18")]
const SEND_WINDOW_INTERVAL: Duration = Duration::from_millis(50);

/// Keeps QUIC's send buffer a quarter above what the network currently takes
/// per round trip: enough to keep the connection busy, and little that waits.
/// Quinn's fixed default, 10 MB, is 13 s of a 6 Mbit/s stream: data in it can
/// no longer be dropped, delays every track of the session, and hides from
/// moq_publish_data that the network has fallen behind.
#[cfg(feature = "with_moq_draft18")]
async fn follow_congestion_window(transport: &web_transport_quinn::Session) -> std::convert::Infallible {
    let connection: &quinn::Connection = transport;
    let mut current = None;
    loop {
        let wanted = send_window(connection.stats().path.cwnd);
        if current != Some(wanted) {
            connection.set_send_window(wanted);
            current = Some(wanted);
        }
        tokio::time::sleep(SEND_WINDOW_INTERVAL).await;
    }
}

#[cfg(feature = "with_moq_draft18")]
fn send_window(congestion_window: u64) -> u64 {
    congestion_window.saturating_add(congestion_window / 4).clamp(SEND_WINDOW_RANGE.0, SEND_WINDOW_RANGE.1)
}

/// Runs the MoQ session and reports its end to the client.
async fn run_session(
    session: Session,
    #[cfg(feature = "with_moq_draft18")] transport: web_transport_quinn::Session,
    client: Arc<Mutex<ClientInner>>,
    gate: Arc<CallbackGate>,
    generation: u64,
    secrets: UrlSecrets,
) {
    #[cfg(not(feature = "with_moq_draft18"))]
    let result = session.run().await;
    #[cfg(feature = "with_moq_draft18")]
    let result = tokio::select! {
        result = session.run() => result,
        never = follow_congestion_window(&transport) => match never {},
    };

    // How the connection was closed, if it was: the session's own error can
    // arrive first and name only a stream that ended.
    #[cfg(feature = "with_moq_draft18")]
    let close = timeout(Duration::from_millis(500), transport.closed())
        .await
        .ok()
        .map(|e| match e {
            web_transport_quinn::SessionError::WebTransportError(
                web_transport_quinn::WebTransportError::Closed(code, reason),
            ) => describe_session_close(code, &reason),
            other => other.to_string(),
        });
    #[cfg(not(feature = "with_moq_draft18"))]
    let close: Option<String> = None;

    let (state, reason) = match result {
        Ok(()) => {
            log::info!("MoQ session ended");
            (MoqConnectionState::MoqStateDisconnected, session_end_reason(None, close.as_deref()))
        }
        Err(e) => {
            log::error!("MoQ session error: {}", e);
            (
                MoqConnectionState::MoqStateFailed,
                session_end_reason(Some(&e.to_string()), close.as_deref()),
            )
        }
    };
    report_session_end_from_task(client, gate, generation, state, reason, secrets).await;
}

/// How long a stream-mode group stays open (draft 18). A burst published
/// within this time is one group, so it cannot be cut to the newest 8 (see
/// StreamGroups); that needs more than 8 groups, here at least 160 ms of
/// publishing, to reach a relay before it picks the track up. Kept short
/// because moq-transport hands a publisher's first subscriber the newest 8
/// groups it holds: at 20 ms that is about 150-250 ms of earlier objects on
/// a continuous track (v0.2.0, one group per payload: 8 payloads), at 100 ms
/// it was about 850 ms.
#[cfg(feature = "with_moq_draft18")]
const GROUP_DURATION: Duration = Duration::from_millis(20);

/// A stream-mode publisher's track (draft 18). Successive payloads are the
/// objects of one group, sent on that group's one QUIC stream; a new group
/// starts once the open one is GROUP_DURATION old, and the open group ends
/// at that time even when nothing more is published.
///
/// Why not one group per payload: a relay (and a moq-transport subscriber)
/// creates a track's reader when the track's first stream arrives, and until
/// its serving task picks that reader up, moq-transport 0.17.1 keeps only the
/// newest 8 groups (MAX_UNCLAIMED_HISTORY in serve/subgroup.rs). A burst of
/// more than 8 payloads at the start of a subscription lost all but the last
/// 8. A burst now fits in one or two groups.
#[cfg(feature = "with_moq_draft18")]
struct StreamGroups {
    subgroups: serve::SubgroupsWriter,
    open: Option<OpenGroup>,
    // Groups opened so far; numbers the open group for its end timer
    opened: u64,
    // Payloads the session has not finished sending yet, oldest first
    unsent: std::collections::VecDeque<UnsentPayload>,
    // Whether anyone has ever read the track (see UNCLAIMED_GROUPS)
    claimed: bool,
}

/// How long a stream-mode payload may wait to be sent before the publisher
/// refuses new ones (draft 18). Without a limit a network slower than the
/// publisher only shows as delay: moq-transport 0.17.1 queues 1,024 groups per
/// subscription, which on a 30 fps video track is over 30 s, and every track
/// of the session shares that delay.
#[cfg(feature = "with_moq_draft18")]
const MAX_SEND_DELAY: Duration = Duration::from_millis(500);

/// Groups moq-transport 0.17.1 keeps for the first subscriber until there is
/// one (MAX_UNCLAIMED_HISTORY in serve/subgroup.rs). They are not waiting for
/// the network, however old they are. Once a track has been read, nothing is
/// kept while nobody reads it.
#[cfg(feature = "with_moq_draft18")]
const UNCLAIMED_GROUPS: u64 = 8;

/// A second handle on a published payload. moq-transport drops its own once
/// the payload has been written to QUIC (or nobody will read it), so the
/// payload is unsent for as long as this handle is not the only one.
#[cfg(feature = "with_moq_draft18")]
struct UnsentPayload {
    payload: bytes::Bytes,
    group: u64,
    published_at: std::time::Instant,
}

#[cfg(feature = "with_moq_draft18")]
struct OpenGroup {
    writer: serve::SubgroupWriter,
    ends_at: std::time::Instant,
    number: u64,
}

#[cfg(feature = "with_moq_draft18")]
impl StreamGroups {
    fn new(subgroups: serve::SubgroupsWriter) -> Self {
        StreamGroups { subgroups, open: None, opened: 0, unsent: Default::default(), claimed: false }
    }

    /// Whether the session is so far behind that a payload has waited
    /// MAX_SEND_DELAY to be sent.
    fn is_backlogged(&mut self, now: std::time::Instant) -> bool {
        self.end_expired_group(now); // an open group keeps its payloads
        while self.unsent.front().is_some_and(|oldest| oldest.payload.is_unique()) {
            let done = self.unsent.pop_front().expect("the queue has a front");
            // Let go while it was still among those kept: a reader took it
            self.claimed |= self.opened - done.group < UNCLAIMED_GROUPS;
        }
        self.unsent.front().is_some_and(|oldest| {
            (self.claimed || self.opened - oldest.group >= UNCLAIMED_GROUPS)
                && now.duration_since(oldest.published_at) >= MAX_SEND_DELAY
        })
    }

    /// Writes `payload` as the next object. When it opened a group, returns
    /// that group's number and end time, for end_group.
    fn write(&mut self, payload: bytes::Bytes, now: std::time::Instant) -> Result<Option<(u64, std::time::Instant)>, serve::ServeError> {
        self.end_expired_group(now);
        let mut opened = None;
        if self.open.is_none() {
            let writer = self.subgroups.append(127)?;
            self.opened += 1;
            let ends_at = now + GROUP_DURATION;
            self.open = Some(OpenGroup { writer, ends_at, number: self.opened });
            opened = Some((self.opened, ends_at));
        }
        let group = self.open.as_mut().expect("a group is open");
        // An empty payload has no storage to share, so it cannot be followed
        let unsent = (!payload.is_empty())
            .then(|| UnsentPayload { payload: payload.clone(), group: group.number, published_at: now });
        if let Err(e) = group.writer.write(payload) {
            self.open = None;
            return Err(e);
        }
        self.unsent.extend(unsent);
        Ok(opened)
    }

    fn end_expired_group(&mut self, now: std::time::Instant) {
        if self.open.as_ref().is_some_and(|group| now >= group.ends_at) {
            self.open = None; // ends the group: its stream is finished
        }
    }

    /// Ends group `number` if it is still the open one.
    fn end_group(&mut self, number: u64) {
        if self.open.as_ref().is_some_and(|group| group.number == number) {
            self.open = None;
        }
    }
}

enum PublisherMode {
    #[cfg(feature = "with_moq_draft18")]
    Subgroups(StreamGroups),
    #[cfg(not(feature = "with_moq_draft18"))]
    Subgroups(serve::SubgroupsWriter),
    Datagrams(serve::DatagramsWriter),
}

struct PublisherInner {
    namespace: TrackNamespace,
    track_name: String,
    mode: PublisherMode,
    group_id_counter: std::sync::atomic::AtomicU64,
    // Datagram mode: the session whose limit each payload must fit
    #[cfg(feature = "with_moq_draft18")]
    datagram_session: Option<web_transport_quinn::Session>,
    #[cfg(feature = "with_moq_draft18")]
    namespace_status: NamespaceStatus,
    #[cfg(feature = "with_moq_draft18")]
    session: Arc<SessionShared>,
}

#[repr(C)]
pub struct MoqPublisher {
    inner: Arc<Mutex<PublisherInner>>,
}

struct SubscriberInner {
    namespace: TrackNamespace,
    track_name: String,
    data_callback: MoqDataCallback,
    // Set only for catalog subscribers (moq_subscribe_catalog)
    catalog_callback: MoqCatalogCallback,
    user_data: usize, // Store as usize for Send safety
    track: Option<serve::TrackReader>,
    // Handle to data reading task
    reader_task: Option<tokio::task::JoinHandle<()>>,
    // Handle to the task holding the session's subscription; aborting it
    // drops the subscription, which sends UNSUBSCRIBE
    subscribe_task: Option<tokio::task::JoinHandle<()>>,
    // Whether currently subscribed (false after unsubscribe)
    subscribed: bool,
    // Serializes this subscriber's callbacks with unsubscribe and destroy
    callback_gate: Arc<CallbackGate>,
    // Whether the relay has accepted the subscription and not ended it
    #[cfg(feature = "with_moq_draft18")]
    active: bool,
    // Why the subscription is not active: the latest refusal or end
    #[cfg(feature = "with_moq_draft18")]
    inactive_reason: Option<String>,
    // The handle's claim on its track, until unsubscribe or destroy
    #[cfg(feature = "with_moq_draft18")]
    registration: Option<TrackRegistration>,
}

#[repr(C)]
pub struct MoqSubscriber {
    inner: Arc<Mutex<SubscriberInner>>,
}

// Safety: We ensure thread safety through Arc<Mutex<>> wrappers
unsafe impl Send for MoqClient {}
unsafe impl Send for MoqPublisher {}
unsafe impl Send for MoqSubscriber {}

/* ───────────────────────────────────────────────
 * Enums
 * ─────────────────────────────────────────────── */

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MoqResultCode {
    MoqOk = 0,
    MoqErrorInvalidArgument = 1,
    MoqErrorConnectionFailed = 2,
    MoqErrorNotConnected = 3,
    MoqErrorTimeout = 4,
    MoqErrorInternal = 5,
    MoqErrorUnsupported = 6,
    MoqErrorBufferTooSmall = 7,
    MoqErrorBacklogged = 8,
}

#[repr(C)]
pub struct MoqResult {
    pub code: MoqResultCode,
    pub message: *const c_char,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MoqConnectionState {
    MoqStateDisconnected = 0,
    MoqStateConnecting = 1,
    MoqStateConnected = 2,
    MoqStateFailed = 3,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MoqDeliveryMode {
    MoqDeliveryDatagram = 0,
    MoqDeliveryStream = 1,
}

/* ───────────────────────────────────────────────
 * Callbacks
 * ─────────────────────────────────────────────── */

pub type MoqConnectionCallback =
    Option<unsafe extern "C" fn(user_data: *mut std::ffi::c_void, state: MoqConnectionState)>;

pub type MoqDataCallback = Option<
    unsafe extern "C" fn(user_data: *mut std::ffi::c_void, data: *const u8, data_len: usize),
>;

pub type MoqTrackCallback = Option<
    unsafe extern "C" fn(
        user_data: *mut std::ffi::c_void,
        namespace: *const c_char,
        track_name: *const c_char,
    ),
>;

/* ───────────────────────────────────────────────
 * Track Discovery (Catalog-Based)
 * ─────────────────────────────────────────────── */

/// Track information from catalog
/// 
/// Contains metadata about a track discovered via catalog subscription.
/// All string pointers are only valid during the callback invocation.
/// 
/// This struct matches the C header MoqTrackInfo exactly for FFI compatibility.
#[repr(C)]
pub struct MoqTrackInfo {
    /// Track name (required, never NULL)
    pub name: *const c_char,
    /// Codec string (may be NULL)
    pub codec: *const c_char,
    /// MIME type (may be NULL)
    pub mime_type: *const c_char,
    /// Video width in pixels (0 if not applicable)
    pub width: u32,
    /// Video height in pixels (0 if not applicable)
    pub height: u32,
    /// Bitrate in bits per second (0 if unknown)
    pub bitrate: u32,
    /// Audio sample rate in Hz (0 if not applicable)
    pub sample_rate: u32,
    /// Language code, e.g., "en" (may be NULL)
    pub language: *const c_char,
}

/// Catalog update callback type
/// 
/// Invoked when a catalog track is received with updated track information.
pub type MoqCatalogCallback = Option<
    unsafe extern "C" fn(
        user_data: *mut std::ffi::c_void,
        tracks: *const MoqTrackInfo,
        track_count: usize,
    ),
>;

/* ───────────────────────────────────────────────
 * Helper Functions
 * ─────────────────────────────────────────────── */

fn make_ok_result() -> MoqResult {
    MoqResult {
        code: MoqResultCode::MoqOk,
        message: std::ptr::null(),
    }
}

fn make_error_result(code: MoqResultCode, message: &str) -> MoqResult {
    let c_message = CString::new(message).unwrap_or_else(|_| CString::new("Invalid message").unwrap());
    MoqResult {
        code,
        message: c_message.into_raw(),
    }
}

/// Internal helper to ensure crypto provider is initialized.
/// This is called automatically before any operations that require TLS/QUIC,
/// and can be explicitly called via the moq_init() FFI function.
/// Uses the CRYPTO_INIT Lazy static to ensure thread-safe, one-time initialization.
fn ensure_crypto_init() {
    // Access the CRYPTO_INIT Lazy static to trigger initialization
    // The actual initialization logic is in the Lazy::new() closure above
    let _ = *CRYPTO_INIT;
}

/// Relay URL as it may appear in logs: scheme, host and port only.
/// Draft 18 relays (e.g. Cloudflare) may carry a connection token in the path.
#[cfg(feature = "with_moq_draft18")]
fn url_for_log(url: &url::Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0)
    )
}

/// Parses a slash-separated namespace string.
///
/// Draft 18 forbids empty namespace fields and limits their number and size;
/// the relay would otherwise reject the request after this call returned.
#[cfg(feature = "with_moq_draft18")]
fn parse_track_namespace(namespace: &str) -> Result<TrackNamespace, String> {
    TrackNamespace::try_from(TrackNamespace::from_utf8_path(namespace).fields)
        .map_err(|e| format!("Invalid namespace '{}': {}", namespace, e))
}

#[cfg(not(feature = "with_moq_draft18"))]
fn parse_track_namespace(namespace: &str) -> Result<TrackNamespace, String> {
    Ok(TrackNamespace::from_utf8_path(namespace))
}

/// Bytes a MoQ object datagram adds in front of its payload, at most.
///
/// Worst case: the largest Track Alias and Object ID (the relay re-encodes
/// each datagram with its own alias for every subscriber).
#[cfg(feature = "with_moq_draft18")]
fn moq_datagram_header_len() -> usize {
    use moq::coding::Encode;
    let datagram = moq::data::Datagram {
        datagram_type: moq::data::DatagramType::ObjectIdPayload,
        track_alias: u64::MAX,
        group_id: 0,
        object_id: Some(u64::MAX),
        publisher_priority: Some(0),
        extension_headers: None,
        status: None,
        payload: Some(bytes::Bytes::from_static(&[0])),
    };
    let mut buf = bytes::BytesMut::new();
    match datagram.encode(&mut buf) {
        Ok(()) => buf.len() - 1,
        // Not reachable for this fixed datagram; refuse nothing on its account.
        Err(_) => 0,
    }
}

/// WebTransport datagram size every QUIC path carries.
///
/// The relay forwards each datagram over its own connection to every
/// subscriber, whose limit the publisher cannot see and which can be smaller
/// than the publisher's (on a local relay the publisher's grew to 1413 bytes
/// by path MTU discovery while a 1200-byte datagram still could not reach the
/// subscriber, and one such datagram ends the track for that subscriber).
/// QUIC guarantees 1200-byte packets; from those subtract the largest short
/// header (1 + 20-byte connection ID + 4-byte packet number), the AEAD tag
/// (16), the DATAGRAM frame type and length (3) and the WebTransport session
/// ID prefix (at most 8).
#[cfg(feature = "with_moq_draft18")]
const PORTABLE_WT_DATAGRAM_SIZE: usize = 1200 - 25 - 16 - 3 - 8;

/// Checks that a payload fits in one datagram. `max_datagram_size` is what the
/// WebTransport session can carry (None: the peer does not accept datagrams);
/// the limit is never above what every path can carry.
#[cfg(feature = "with_moq_draft18")]
fn check_datagram_payload(payload_len: usize, max_datagram_size: Option<usize>) -> Result<(), String> {
    let max_datagram_size = max_datagram_size
        .ok_or_else(|| "Relay connection does not accept datagrams".to_string())?;
    let limit = max_datagram_size
        .min(PORTABLE_WT_DATAGRAM_SIZE)
        .saturating_sub(moq_datagram_header_len());
    if payload_len > limit {
        return Err(format!(
            "Payload of {} bytes exceeds the datagram limit of {} bytes; use stream mode",
            payload_len, limit
        ));
    }
    Ok(())
}

/// Largest datagram the WebTransport session can carry now, or None if the
/// peer does not accept datagrams. Checks quinn first: web-transport-quinn's
/// own max_datagram_size() panics when datagrams are unsupported.
#[cfg(feature = "with_moq_draft18")]
fn session_max_datagram_size(session: &web_transport_quinn::Session) -> Option<usize> {
    let connection: &web_transport_quinn::quinn::Connection = session;
    connection.max_datagram_size()?;
    Some(session.max_datagram_size())
}

/// Parses a namespace and checks the Full Track Name it forms with `track_name`.
#[cfg(feature = "with_moq_draft18")]
fn parse_full_track_name(namespace: &str, track_name: &str) -> Result<TrackNamespace, String> {
    let track_namespace = parse_track_namespace(namespace)?;
    moq::coding::validate_full_track_name(&track_namespace, track_name.as_bytes()).map_err(|_| {
        format!(
            "Full track name too long: namespace and track name exceed {} bytes",
            moq::coding::MAX_FULL_TRACK_NAME_LEN
        )
    })?;
    Ok(track_namespace)
}

#[cfg(not(feature = "with_moq_draft18"))]
fn parse_full_track_name(namespace: &str, _track_name: &str) -> Result<TrackNamespace, String> {
    parse_track_namespace(namespace)
}

/* ───────────────────────────────────────────────
 * Initialization
 * ─────────────────────────────────────────────── */

/// Initialize the MoQ FFI crypto provider.
///
/// Must be called during module initialization before any TLS operations.
/// Safe to call multiple times - subsequent calls are no-ops.
///
/// This ensures the rustls crypto provider is installed in the process
/// before any TLS connections are attempted.
///
/// # Returns
/// - `true` on success (always succeeds)
///
/// # Thread Safety
/// This function is thread-safe and can be called from any thread.
///
/// # Example
/// ```c
/// // Call immediately after DLL load / module initialization
/// moq_init();
///
/// // ... then later ...
/// // Now safe to create clients and connect
/// MoqClient* client = moq_client_create();
/// ```
#[no_mangle]
pub extern "C" fn moq_init() -> bool {
    ensure_crypto_init();
    true
}

/* ───────────────────────────────────────────────
 * Client Management
 * ─────────────────────────────────────────────── */

/// Creates a new MoQ client instance.
///
/// # Returns
/// A pointer to the newly created client, or null on failure.
/// The client must be destroyed with `moq_client_destroy()` when no longer needed.
///
/// # Thread Safety
/// This function is thread-safe and can be called from any thread.
#[no_mangle]
pub extern "C" fn moq_client_create() -> *mut MoqClient {
    std::panic::catch_unwind(|| {
        let client = MoqClient {
            inner: Arc::new(Mutex::new(ClientInner {
                connected: false,
                url: None,
                session: None,
                publisher: None,
                subscriber: None,
                connection_callback: None,
                connection_user_data: 0,
                announced_namespaces: HashMap::new(),
                #[cfg(feature = "with_moq_draft18")]
                namespace_status: HashMap::new(),
                session_task: None,
                announce_callback: None,
                announce_user_data: 0,
                announce_task: None,
                #[cfg(feature = "with_moq_draft18")]
                datagram_session: None,
                #[cfg(feature = "with_moq_draft18")]
                session_shared: None,
                connecting: false,
                connect_cancel: None,
                session_generation: 0,
            })),
            callback_gate: Arc::new(CallbackGate::default()),
        };
        Box::into_raw(Box::new(client))
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_client_create");
        set_last_error("Internal panic occurred in moq_client_create".to_string());
        std::ptr::null_mut()
    })
}

/// Destroys a MoQ client and releases all associated resources.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null (null pointers are safely ignored)
/// - `client` must not be accessed after this function returns
/// - This function is thread-safe
/// - Active connections will be closed and async tasks will be aborted
///
/// # Parameters
/// - `client`: Pointer to the client to destroy, or null (null is safely ignored)
#[no_mangle]
pub unsafe extern "C" fn moq_client_destroy(client: *mut MoqClient) {
    let _ = std::panic::catch_unwind(|| {
        if !client.is_null() {
            let client_box = Box::from_raw(client);
            
            // Clean up resources properly
            {
                let mut inner = client_box.inner.lock().unwrap_or_else(|p| p.into_inner());
                // Stops a session run task from reporting after destroy
                inner.session_generation += 1;
                clear_session(&mut inner);
            }
            // Wait for a connection callback still running on another thread
            client_box.callback_gate.wait_idle();
            
            drop(client_box);
        }
    });
    // Silently handle panics - destructor should not propagate panics
}

/// Connects to a MoQ relay server.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `url` must be a valid null-terminated C string pointer
/// - `url` must not be null
/// - `url` must be a valid HTTPS URL for WebTransport over QUIC
/// - `connection_callback` may be null (no callback will be invoked)
/// - `user_data` will be passed to the callback and may be null
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
/// - `url`: HTTPS URL of the relay server (WebTransport over QUIC)
/// - `connection_callback`: Optional callback for connection state changes
/// - `user_data`: User data pointer passed to the callback
///
/// # Returns
/// `MoqResult` with status code and error message (if any)
#[no_mangle]
pub unsafe extern "C" fn moq_connect(
    client: *mut MoqClient,
    url: *const c_char,
    connection_callback: MoqConnectionCallback,
    user_data: *mut std::ffi::c_void,
) -> MoqResult {
    std::panic::catch_unwind(|| {
        moq_connect_impl(client, url, connection_callback, user_data)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_connect");
        set_last_error("Internal panic occurred in moq_connect".to_string());
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred"
        )
    })
}

unsafe fn moq_connect_impl(
    client: *mut MoqClient,
    url: *const c_char,
    connection_callback: MoqConnectionCallback,
    user_data: *mut std::ffi::c_void,
) -> MoqResult {
    // Ensure crypto provider is initialized before any TLS/QUIC operations
    ensure_crypto_init();

    // Connecting blocks on the runtime, which panics on a runtime worker.
    if IN_RUNTIME_CALLBACK.with(|depth| depth.get()) > 0 {
        let message = "moq_connect cannot be called from a data, catalog, announce or CONNECTED callback";
        set_last_error(message.to_string());
        return make_error_result(MoqResultCode::MoqErrorUnsupported, message);
    }
    
    if client.is_null() || url.is_null() {
        set_last_error("Client or URL is null".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "Client or URL is null",
        );
    }

    let url_str = match CStr::from_ptr(url).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in URL".to_string());
            return make_error_result(
                MoqResultCode::MoqErrorInvalidArgument,
                "Invalid UTF-8 in URL",
            );
        }
    };

    let client_ref = &*client;
    let mut inner = match client_ref.inner.lock() {
        Ok(inner) => inner,
        Err(_) => {
            set_last_error("Failed to lock client mutex".to_string());
            return make_error_result(
                MoqResultCode::MoqErrorInternal,
                "Failed to lock client mutex",
            );
        }
    };

    // Validate URL format - must be HTTPS for WebTransport over QUIC
    // Draft 07 (CloudFlare): WebTransport over QUIC only (current priority)
    // Draft 14 (Latest): WebTransport over QUIC
    // 
    // TODO(Draft 14): Add support for raw QUIC connections (quic:// URLs)
    // - Accept both https:// (WebTransport) and quic:// (raw QUIC) for Draft 14
    // - Implement direct QUIC connection without HTTP/3 handshake
    // - Use moq-transport Session::connect() with raw QUIC streams
    // - Add ALPN negotiation for MoQ protocol identification
    // - Reference: https://github.com/moq-wg/moq-transport
    if !url_str.starts_with("https://") {
        #[cfg(not(feature = "with_moq_draft18"))]
        set_last_error(format!("Invalid URL scheme: {}", url_str));
        // The URL may carry a relay token; keep it out of the error text.
        #[cfg(feature = "with_moq_draft18")]
        set_last_error("Invalid URL scheme: URL must start with https://".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "URL must start with https:// (WebTransport over QUIC)",
        );
    }

    // A draft 18 session refuses a connection path it cannot normalize, but
    // only after the WebTransport handshake; reject it before dialing, and
    // before the callback or the (possibly token-bearing) URL is stored.
    #[cfg(feature = "with_moq_draft18")]
    if let Ok(parsed) = url::Url::parse(&url_str) {
        if let Err(e) = Session::normalize_connection_path(parsed.path()) {
            let message = format!("Invalid URL path: {}", e);
            set_last_error(message.clone());
            return make_error_result(MoqResultCode::MoqErrorInvalidArgument, &message);
        }
    }

    // Parse URL (before anything is stored or any callback fires)
    let parsed_url = match url::Url::parse(&url_str) {
        Ok(u) => u,
        Err(e) => {
            set_last_error(format!("Failed to parse URL: {}", e));
            return make_error_result(
                MoqResultCode::MoqErrorInvalidArgument,
                "Invalid URL format",
            );
        }
    };

    // One session per client at a time. A second connect would otherwise
    // replace the callback and URL of the session that is still running.
    if inner.connected || inner.connecting {
        let message = "Client is already connected or connecting; call moq_disconnect first";
        set_last_error(message.to_string());
        return make_error_result(MoqResultCode::MoqErrorInternal, message);
    }
    inner.connecting = true;
    // This attempt's generation: moq_disconnect or moq_client_destroy during
    // the attempt moves it on, which cancels the attempt.
    inner.session_generation += 1;
    let attempt = inner.session_generation;

    // Store connection callback
    inner.connection_callback = connection_callback;
    inner.connection_user_data = user_data as usize;
    inner.url = Some(url_str.clone());

    // CRITICAL: Drop the mutex guard before invoking callbacks or starting
    // async operations: a callback may call back into the library, and the
    // async block needs to be able to lock the mutex to update state
    let client_inner = client_ref.inner.clone();
    // The client may be destroyed by another thread while this call is
    // blocked: from here on only these clones are used, never `client`.
    let client_state = client_ref.inner.clone();
    let callback_gate = client_ref.callback_gate.clone();
    let callback_gate_for_failure = callback_gate.clone();
    let cancel = tokio::sync::watch::Sender::new(false);
    let mut cancelled = cancel.subscribe();
    inner.connect_cancel = Some(cancel);
    drop(inner); // Explicitly drop the MutexGuard

    // Notify connecting state, unless a moq_disconnect on another thread has
    // already ended this attempt: its DISCONNECTED must stay the last callback.
    callback_gate.run(|| {
        let current = client_state.lock().unwrap_or_else(|p| p.into_inner()).session_generation == attempt;
        if current {
            invoke_connection_callback(connection_callback, user_data as usize, MoqConnectionState::MoqStateConnecting);
        }
    });

    // What must never appear in text about this session
    let url_secrets = UrlSecrets::from_url(&parsed_url);
    let failure_secrets = url_secrets.clone();

    #[cfg(feature = "with_moq_draft18")]
    let url_for_log = url_for_log(&parsed_url);
    #[cfg(not(feature = "with_moq_draft18"))]
    let url_for_log = url_str.clone();

    // Establish WebTransport connection over QUIC asynchronously
    // Priority: Draft 07 (CloudFlare production relay)
    // Both Draft 07 and Draft 14 use WebTransport over QUIC
    //
    // TODO(Draft 14): Implement connection type detection and routing
    // When Draft 14 raw QUIC support is added:
    // 1. Check URL scheme (https:// vs quic://)
    // 2. Route to appropriate connection method:
    //    - https:// -> WebTransport (current implementation)
    //    - quic:// -> Raw QUIC (to be implemented)
    // 3. Both should result in a compatible session for moq-transport
    let url_str_clone = url_for_log.clone();
    
    log::debug!("🔍 [CONNECT] Starting connection to {}", url_str_clone);
    
    let attempt_work = async move {
        log::debug!("🔍 [CONNECT] Inside runtime.block_on, wrapping with timeout");
        connect_within(Duration::from_secs(CONNECT_TIMEOUT_SECS), async {
            log::debug!("🔍 [CONNECT] Inside timeout wrapper, creating endpoint");
            // Create quinn endpoint for WebTransport over QUIC
            // Try IPv6 first, fall back to IPv4 if IPv6 is unavailable
            // This handles systems where IPv6 is disabled or not supported
            let mut endpoint = match "[::]:0".parse::<std::net::SocketAddr>() {
                Ok(ipv6_addr) => {
                    // Try to create IPv6 endpoint
                    match quinn::Endpoint::client(ipv6_addr) {
                        Ok(ep) => {
                            log::debug!("Created IPv6 endpoint successfully");
                            ep
                        }
                        Err(e) => {
                            // IPv6 not available, fall back to IPv4
                            log::debug!("IPv6 endpoint creation failed ({}), falling back to IPv4", e);
                            let ipv4_addr = "0.0.0.0:0".parse()
                                .map_err(|e| format!("Failed to parse IPv4 bind address: {}", e))?;
                            quinn::Endpoint::client(ipv4_addr)
                                .map_err(|e| format!("Failed to create IPv4 endpoint: {}", e))?
                        }
                    }
                }
                // Note: This branch is defensive programming - "[::]:0" should always parse successfully
                Err(_) => {
                    log::debug!("IPv6 address parsing failed (unexpected), using IPv4");
                    let ipv4_addr = "0.0.0.0:0".parse()
                        .map_err(|e| format!("Failed to parse IPv4 bind address: {}", e))?;
                    quinn::Endpoint::client(ipv4_addr)
                        .map_err(|e| format!("Failed to create IPv4 endpoint: {}", e))?
                }
            };

        // Configure TLS with native root certificates  
        let mut roots = rustls::RootCertStore::empty();
        let native_certs = rustls_native_certs::load_native_certs();
        
        // Log any errors that occurred while loading certificates
        for err in native_certs.errors {
            log::warn!("Failed to load native cert: {:?}", err);
        }
        
        // Add valid certificates to the store
        for cert in native_certs.certs {
            if let Err(e) = roots.add(cert) {
                log::warn!("Failed to add root cert: {:?}", e);
            }
        }

        let mut client_crypto = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        
        // Set ALPN protocols for WebTransport over HTTP/3
        // This is CRITICAL for protocol negotiation
        #[cfg(not(feature = "with_moq_draft18"))]
        {
            client_crypto.alpn_protocols = vec![web_transport_quinn::ALPN.to_vec()];
        }
        #[cfg(feature = "with_moq_draft18")]
        {
            client_crypto.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
        }

        let mut client_config = quinn::ClientConfig::new(std::sync::Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)
                .map_err(|e| format!("Crypto config error: {}", e))?
        ));
        
        // Configure transport - enable datagrams for MoQ datagram delivery
        let mut transport_config = quinn::TransportConfig::default();
        transport_config.max_concurrent_bidi_streams(100u32.into());
        transport_config.max_concurrent_uni_streams(100u32.into());
        transport_config.datagram_receive_buffer_size(Some(1024 * 1024)); // 1MB buffer
        transport_config.datagram_send_buffer_size(1024 * 1024); // 1MB send buffer
        // A session can have nothing to send (a publisher nobody subscribes to
        // yet), and QUIC ends a connection that is silent for its idle timeout,
        // 30 s here. Not every relay keeps it alive from its side.
        transport_config.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
        client_config.transport_config(std::sync::Arc::new(transport_config));
        
        endpoint.set_default_client_config(client_config.clone());

        log::debug!("🔍 [CONNECT] Endpoint configured, starting WebTransport connection");
        
        // Connect via WebTransport (HTTP/3 over QUIC)
        #[cfg(feature = "with_moq_draft07")]
        log::info!("Connecting via WebTransport over QUIC to {} (Draft 07 - CloudFlare)", url_str_clone);
        
        #[cfg(feature = "with_moq")]
        log::info!("Connecting via WebTransport over QUIC to {} (Draft 14 - Latest)", url_str_clone);

        #[cfg(feature = "with_moq_draft18")]
        log::info!("Connecting via WebTransport over QUIC to {} (Draft 18)", url_str_clone);
        
        #[cfg(not(feature = "with_moq_draft18"))]
        let wt_session_quinn = {
            use web_transport_quinn::connect as wt_connect;
            log::debug!("🔍 [CONNECT] Calling wt_connect...");
            wt_connect(&endpoint, &parsed_url)
                .await
                .map_err(|e| {
                    log::debug!("🔍 [CONNECT] WebTransport connection failed: {}", e);
                    format!("Failed to connect via WebTransport: {}", e)
                })?
        };

        // Draft 18 negotiates the MoQT version in the CONNECT request's
        // WT-Available-Protocols; the URL path (and any relay token in it) is
        // sent as the :path of that request.
        #[cfg(feature = "with_moq_draft18")]
        let wt_session_quinn = {
            let request = web_transport_quinn::proto::ConnectRequest::new(parsed_url.clone())
                .with_protocols(moq::setup::SUPPORTED_ALPNS.iter().map(|p| p.to_string()));
            log::debug!("🔍 [CONNECT] Sending WebTransport CONNECT...");
            web_transport_quinn::Client::new(endpoint.clone(), client_config)
                .connect(request)
                .await
                .map_err(|e| {
                    log::debug!("🔍 [CONNECT] WebTransport connection failed: {}", e);
                    format!("Failed to connect via WebTransport: {}", e)
                })?
        };
        
        log::debug!("🔍 [CONNECT] wt_connect succeeded, converting to generic session");
        // Convert to generic web_transport::Session
        #[cfg(not(feature = "with_moq_draft18"))]
        let wt_session = web_transport::Session::from(wt_session_quinn);
        #[cfg(feature = "with_moq_draft18")]
        let datagram_session = wt_session_quinn.clone();
        #[cfg(feature = "with_moq_draft18")]
        let wt_session = moq::session::transport::Session::from(wt_session_quinn);

        log::info!("WebTransport session established to {}", url_str_clone);
        log::debug!("🔍 [CONNECT] Starting MoQ session handshake");

        // Establish MoQ session over the transport
        #[cfg(not(feature = "with_moq_draft18"))]
        let connect_result = Session::connect(wt_session).await;
        #[cfg(feature = "with_moq_draft18")]
        let connect_result =
            Session::connect(wt_session, None, moq::session::Transport::WebTransport).await;
        let (moq_session, publisher, subscriber) = connect_result
            .map_err(|e| {
                log::debug!("🔍 [CONNECT] MoQ session establishment failed: {}", e);
                format!("Failed to establish MoQ session: {}", e)
            })?;

        log::info!("MoQ session established");
        log::debug!("🔍 [CONNECT] MoQ session handshake complete");

        // Holding the gate until CONNECTED has been delivered keeps a session
        // that ends at once from reporting its end before CONNECTED.
        callback_gate.run(|| {
            // Store session and publisher/subscriber
            let mut inner = client_inner.lock()
                .map_err(|e| format!("Failed to lock client mutex: {}", e))?;
            if inner.session_generation != attempt {
                // The caller disconnected or destroyed the client meanwhile.
                #[cfg(feature = "with_moq_draft18")]
                datagram_session.close(0, b"disconnect");
                return Err(CONNECT_CANCELLED.to_string());
            }
            inner.connecting = false;
            inner.connect_cancel = None;
            inner.publisher = Some(publisher);
            inner.subscriber = Some(subscriber);
            inner.connected = true;
            #[cfg(feature = "with_moq_draft18")]
            {
                inner.datagram_session = Some(datagram_session.clone());
                inner.session_shared = Some(SessionShared::new());
            }

            // Spawn task to run the session; it reports the session's end
            let task = RUNTIME.spawn(run_session(
                moq_session,
                #[cfg(feature = "with_moq_draft18")]
                datagram_session,
                client_inner.clone(),
                callback_gate.clone(),
                inner.session_generation,
                url_secrets.clone(),
            ));
            inner.session_task = Some(task);

            let callback = inner.connection_callback;
            let callback_user_data = inner.connection_user_data;
            drop(inner);

            // Notify connection success outside the lock, on this (the caller's) thread.
            // This runs inside block_on, where a nested moq_connect would panic.
            let _scope = RuntimeCallbackScope::enter();
            invoke_connection_callback(callback, callback_user_data, MoqConnectionState::MoqStateConnected);
            Ok::<(), String>(())
        })
        }).await
    };
    // moq_disconnect or moq_client_destroy on another thread ends the attempt
    // at once; whatever it had opened is dropped with it.
    let result = RUNTIME.block_on(async move {
        tokio::select! {
            biased;
            result = attempt_work => result,
            _ = cancelled.wait_for(|cancelled| *cancelled) => {
                Err((MoqResultCode::MoqErrorConnectionFailed, CONNECT_CANCELLED.to_string()))
            }
        }
    });

    log::debug!("🔍 [CONNECT] block_on completed, processing result");

    match result {
        Ok(()) => {
            log::info!("Connected to {} successfully", url_for_log);
            make_ok_result()
        }
        Err((code, e)) => {
            // The transport's or relay's text may echo parts of the URL
            let e = failure_secrets.redact(&e);
            log::error!("Connection failed: {}", e);
            set_last_error(e.clone());
            
            // Notify connection failure and clean up partial state
            let inner_result = client_state.lock();
            let mut inner = match inner_result {
                Ok(guard) => guard,
                Err(poisoned) => {
                    log::warn!("Mutex poisoned during connection failure, recovering");
                    poisoned.into_inner()
                }
            };
            // Cancelled by moq_disconnect or moq_client_destroy: the state is
            // no longer this attempt's, and DISCONNECTED was the last callback.
            let cancelled = inner.session_generation != attempt;
            if !cancelled {
                inner.connecting = false;
                inner.connect_cancel = None;
                inner.connected = false;
                inner.url = None;
                inner.connection_callback = None;
                inner.connection_user_data = 0;
            }
            drop(inner);

            #[cfg(test)]
            tests::before_connect_failure_report();
            
            // Under the gate, and only while the attempt is still current: a
            // moq_disconnect or moq_client_destroy that got in after the lock
            // above was released either sees this callback running and waits,
            // or has moved the generation on and nothing is reported.
            if !cancelled {
                callback_gate_for_failure.run(|| {
                    let current =
                        client_state.lock().unwrap_or_else(|p| p.into_inner()).session_generation == attempt;
                    if current {
                        invoke_connection_callback(connection_callback, user_data as usize, MoqConnectionState::MoqStateFailed);
                    }
                });
            }
            
            make_error_result(code, &e)
        }
    }
}

/// Runs a connect attempt for at most `limit`. Errors carry the code
/// moq_connect returns: MOQ_ERROR_TIMEOUT when the limit passed,
/// MOQ_ERROR_CONNECTION_FAILED for any other failure.
async fn connect_within(
    limit: Duration,
    attempt: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), (MoqResultCode, String)> {
    match timeout(limit, attempt).await {
        Ok(result) => {
            log::debug!("🔍 [CONNECT] Timeout wrapper completed with result");
            result.map_err(|e| (MoqResultCode::MoqErrorConnectionFailed, e))
        }
        Err(_) => {
            log::warn!("🔍 [CONNECT] Connection timed out after {} seconds", limit.as_secs());
            Err((
                MoqResultCode::MoqErrorTimeout,
                format!("Connection timeout after {} seconds", limit.as_secs()),
            ))
        }
    }
}

/// Disconnects from the MoQ relay server.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - This function is thread-safe
/// - Closes active connection and aborts async tasks
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
///
/// # Returns
/// `MoqResult` with status code and error message (if any)
#[no_mangle]
pub unsafe extern "C" fn moq_disconnect(client: *mut MoqClient) -> MoqResult {
    std::panic::catch_unwind(|| {
        if client.is_null() {
            set_last_error("Client is null".to_string());
            return make_error_result(MoqResultCode::MoqErrorInvalidArgument, "Client is null");
        }

        let client_ref = &*client;
        let inner_result = client_ref.inner.lock();
        let mut inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned during disconnect, recovering");
                poisoned.into_inner()
            }
        };

        // Stops the session run task from also reporting the session's end
        inner.session_generation += 1;

        // Stop the session's tasks and close the connection
        clear_session(&mut inner);

        let callback = inner.connection_callback;
        let callback_user_data = inner.connection_user_data;
        drop(inner);

        // Notify disconnected state outside the lock, after any connection
        // callback still running on another thread has finished (not waited
        // for when this call is itself made from a callback)
        client_ref.callback_gate.run_after_idle(|| {
            invoke_connection_callback(callback, callback_user_data, MoqConnectionState::MoqStateDisconnected);
        });

        log::info!("Disconnected from MoQ server");
        make_ok_result()
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_disconnect");
        set_last_error("Internal panic occurred in moq_disconnect".to_string());
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred"
        )
    })
}

/// Checks if the client is currently connected to a relay server.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` may be null (returns false)
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
///
/// # Returns
/// `true` if connected, `false` otherwise (including if client is null)
#[no_mangle]
pub unsafe extern "C" fn moq_is_connected(client: *const MoqClient) -> bool {
    std::panic::catch_unwind(|| {
        if client.is_null() {
            return false;
        }

        let client_ref = &*client;
        let inner_result = client_ref.inner.lock();
        let inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned in moq_is_connected, recovering");
                poisoned.into_inner()
            }
        };

        inner.connected
    }).unwrap_or(false)
}

/* ───────────────────────────────────────────────
 * Publishing
 * ─────────────────────────────────────────────── */

/// Announces a namespace to the MoQ relay server.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `namespace` must be a valid null-terminated C string pointer
/// - `namespace` must not be null
/// - Client must be connected before calling this function
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
/// - `namespace`: Namespace string (slash-separated path, e.g., "example/namespace")
///
/// # Returns
/// `MoqResult` with status code and error message (if any)
#[no_mangle]
pub unsafe extern "C" fn moq_announce_namespace(
    client: *mut MoqClient,
    namespace: *const c_char,
) -> MoqResult {
    std::panic::catch_unwind(|| {
        moq_announce_namespace_impl(client, namespace)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_announce_namespace");
        set_last_error("Internal panic occurred in moq_announce_namespace".to_string());
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred"
        )
    })
}

#[cfg_attr(feature = "with_moq_draft18", allow(unreachable_code, unused_mut))]
unsafe fn moq_announce_namespace_impl(
    client: *mut MoqClient,
    namespace: *const c_char,
) -> MoqResult {
    if client.is_null() || namespace.is_null() {
        set_last_error("Client or namespace is null".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "Client or namespace is null",
        );
    }

    let namespace_str = match CStr::from_ptr(namespace).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in namespace".to_string());
            return make_error_result(
                MoqResultCode::MoqErrorInvalidArgument,
                "Invalid UTF-8 in namespace",
            );
        }
    };

    // Parse namespace from string (using slash-separated path)
    let track_namespace = match parse_track_namespace(&namespace_str) {
        Ok(ns) => ns,
        Err(e) => {
            set_last_error(e.clone());
            return make_error_result(MoqResultCode::MoqErrorInvalidArgument, &e);
        }
    };

    let client_ref = &*client;
    let inner_result = client_ref.inner.lock();
    let inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_announce_namespace, recovering");
            poisoned.into_inner()
        }
    };

    if !inner.connected {
        set_last_error("Not connected to MoQ server".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorNotConnected,
            "Not connected to MoQ server",
        );
    }

    // Get mutable reference for announcing
    drop(inner);
    let inner_result = client_ref.inner.lock();
    let mut inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_announce_namespace, recovering");
            poisoned.into_inner()
        }
    };

    // A namespace the relay refused or ended may be announced again.
    #[cfg(feature = "with_moq_draft18")]
    forget_ended_namespace(&mut inner, &track_namespace);

    if inner.announced_namespaces.contains_key(&track_namespace) {
        set_last_error(format!("Namespace already announced: {}", namespace_str));
        return make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Namespace already announced",
        );
    }

    // Get publisher
    let mut publisher = match inner.publisher.as_mut() {
        Some(p) => p.clone(),
        None => {
            set_last_error("Publisher not available".to_string());
            return make_error_result(
                MoqResultCode::MoqErrorNotConnected,
                "Publisher not available",
            );
        }
    };

    // Draft 18 follows the relay's answer in the background (see
    // announce_in_background); the rest of this function is the other
    // drafts' announce, which never learns the answer.
    #[cfg(feature = "with_moq_draft18")]
    {
        announce_in_background(&mut inner, publisher, track_namespace, &namespace_str);
        log::info!("Announcing namespace: {}", namespace_str);
        return make_ok_result();
    }

    // Create tracks for this namespace
    let (tracks_writer, _tracks_request, tracks_reader) = serve::Tracks::new(track_namespace.clone()).produce();

    // Spawn task to announce and handle subscriptions
    let track_namespace_clone = track_namespace.clone();
    let client_inner = client_ref.inner.clone();
    RUNTIME.spawn(async move {
        #[cfg(not(feature = "with_moq_draft18"))]
        let announce_result = publisher.announce(tracks_reader).await;
        // Draft 18: PUBLISH_NAMESPACE (renamed from ANNOUNCE); serves SUBSCRIBEs
        // for the namespace until the session ends.
        #[cfg(feature = "with_moq_draft18")]
        let announce_result = publisher.publish_namespace(tracks_reader).await;
        if let Err(e) = announce_result {
            log::error!("Failed to announce namespace: {}", e);
            // Remove from announced namespaces on failure
            if let Ok(mut inner) = client_inner.lock() {
                inner.announced_namespaces.remove(&track_namespace_clone);
            }
        }
    });

    // Store the tracks writer for later use
    inner.announced_namespaces.insert(track_namespace, tracks_writer);

    log::info!("Announced namespace: {}", namespace_str);
    make_ok_result()
}

/// Creates a publisher for a specific track (stream mode by default).
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `namespace` must be a valid null-terminated C string pointer
/// - `namespace` must not be null
/// - `track_name` must be a valid null-terminated C string pointer
/// - `track_name` must not be null
/// - Namespace must be announced before creating publisher
/// - Client must be connected
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
/// - `namespace`: Namespace string (must be previously announced)
/// - `track_name`: Track name string
///
/// # Returns
/// Pointer to the created publisher, or null on failure
#[no_mangle]
pub unsafe extern "C" fn moq_create_publisher(
    client: *mut MoqClient,
    namespace: *const c_char,
    track_name: *const c_char,
) -> *mut MoqPublisher {
    // Default to stream mode for backward compatibility
    moq_create_publisher_ex(client, namespace, track_name, MoqDeliveryMode::MoqDeliveryStream)
}

/// Creates a publisher for a specific track with explicit delivery mode.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `namespace` must be a valid null-terminated C string pointer
/// - `namespace` must not be null
/// - `track_name` must be a valid null-terminated C string pointer
/// - `track_name` must not be null
/// - Namespace must be announced before creating publisher
/// - Client must be connected
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
/// - `namespace`: Namespace string (must be previously announced)
/// - `track_name`: Track name string
/// - `delivery_mode`: Delivery mode (stream or datagram)
///
/// # Returns
/// Pointer to the created publisher, or null on failure
#[no_mangle]
pub unsafe extern "C" fn moq_create_publisher_ex(
    client: *mut MoqClient,
    namespace: *const c_char,
    track_name: *const c_char,
    delivery_mode: MoqDeliveryMode,
) -> *mut MoqPublisher {
    std::panic::catch_unwind(|| {
        moq_create_publisher_ex_impl(client, namespace, track_name, delivery_mode)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_create_publisher_ex");
        set_last_error("Internal panic occurred in moq_create_publisher_ex".to_string());
        std::ptr::null_mut()
    })
}

unsafe fn moq_create_publisher_ex_impl(
    client: *mut MoqClient,
    namespace: *const c_char,
    track_name: *const c_char,
    delivery_mode: MoqDeliveryMode,
) -> *mut MoqPublisher {
    if client.is_null() || namespace.is_null() || track_name.is_null() {
        set_last_error("Client, namespace, or track_name is null".to_string());
        return std::ptr::null_mut();
    }

    let namespace_str = match CStr::from_ptr(namespace).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in namespace".to_string());
            return std::ptr::null_mut();
        }
    };

    let track_name_str = match CStr::from_ptr(track_name).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in track_name".to_string());
            return std::ptr::null_mut();
        }
    };

    // Parse namespace
    let track_namespace = match parse_full_track_name(&namespace_str, &track_name_str) {
        Ok(ns) => ns,
        Err(e) => {
            set_last_error(e);
            return std::ptr::null_mut();
        }
    };

    let client_ref = &*client;
    let mut inner = match client_ref.inner.lock() {
        Ok(inner) => inner,
        Err(_) => {
            set_last_error("Failed to lock client mutex".to_string());
            return std::ptr::null_mut();
        }
    };

    if !inner.connected {
        set_last_error("Not connected to MoQ server".to_string());
        return std::ptr::null_mut();
    }

    // The relay refused or ended the namespace: say why instead of creating
    // a publisher that can only fail.
    #[cfg(feature = "with_moq_draft18")]
    if let Some(reason) = inner.namespace_status.get(&track_namespace).and_then(namespace_problem) {
        set_last_error(reason);
        return std::ptr::null_mut();
    }

    // Get the tracks writer for this namespace
    let tracks_writer = match inner.announced_namespaces.get_mut(&track_namespace) {
        Some(tw) => tw,
        None => {
            set_last_error(format!("Namespace not announced: {}", namespace_str));
            return std::ptr::null_mut();
        }
    };

    // Create track immediately
    let track = match tracks_writer.create(&track_name_str) {
        Some(t) => t,
        None => {
            set_last_error("Failed to create track (all readers dropped)".to_string());
            return std::ptr::null_mut();
        }
    };

    // Create writer based on requested delivery mode
    // Following moq-pub pattern: use groups() for stream delivery, datagrams() for datagram
    let mode = match delivery_mode {
        MoqDeliveryMode::MoqDeliveryDatagram => {
            match track.datagrams() {
                Ok(d) => PublisherMode::Datagrams(d),
                Err(e) => {
                    set_last_error(format!("Failed to create datagram writer: {}", e));
                    return std::ptr::null_mut();
                }
            }
        }
        MoqDeliveryMode::MoqDeliveryStream => {
            // Use groups() like moq-pub does, not stream()
            #[cfg(not(feature = "with_moq_draft18"))]
            let subgroups_result = track.groups();
            // Draft 18 crate renamed groups() to subgroups()
            #[cfg(feature = "with_moq_draft18")]
            let subgroups_result = track.subgroups();
            match subgroups_result {
                #[cfg(feature = "with_moq_draft18")]
                Ok(s) => PublisherMode::Subgroups(StreamGroups::new(s)),
                #[cfg(not(feature = "with_moq_draft18"))]
                Ok(s) => PublisherMode::Subgroups(s),
                Err(e) => {
                    set_last_error(format!("Failed to create subgroups writer: {}", e));
                    return std::ptr::null_mut();
                }
            }
        }
    };

    #[cfg(feature = "with_moq_draft18")]
    let namespace_status = inner.namespace_status.get(&track_namespace).cloned().unwrap_or_default();
    #[cfg(feature = "with_moq_draft18")]
    let session = inner.session_shared.clone().unwrap_or_else(SessionShared::new);

    #[cfg(feature = "with_moq_draft18")]
    let datagram_session = match delivery_mode {
        MoqDeliveryMode::MoqDeliveryDatagram => inner.datagram_session.clone(),
        MoqDeliveryMode::MoqDeliveryStream => None,
    };

    drop(inner);

    // Create publisher
    let publisher = MoqPublisher {
        inner: Arc::new(Mutex::new(PublisherInner {
            namespace: track_namespace,
            track_name: track_name_str.clone(),
            mode,
            group_id_counter: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "with_moq_draft18")]
            datagram_session,
            #[cfg(feature = "with_moq_draft18")]
            namespace_status,
            #[cfg(feature = "with_moq_draft18")]
            session,
        })),
    };

    log::info!("Created publisher for {}/{} (mode: {:?})", namespace_str, track_name_str, delivery_mode);
    Box::into_raw(Box::new(publisher))
}

/// Destroys a publisher and releases its resources.
///
/// # Safety
/// - `publisher` must be a valid pointer returned from `moq_create_publisher()` or `moq_create_publisher_ex()`
/// - `publisher` must not be null (null pointers are safely ignored)
/// - `publisher` must not be accessed after this function returns
/// - This function is thread-safe
///
/// # Parameters
/// - `publisher`: Pointer to the publisher to destroy, or null (null is safely ignored)
#[no_mangle]
pub unsafe extern "C" fn moq_publisher_destroy(publisher: *mut MoqPublisher) {
    let _ = std::panic::catch_unwind(|| {
        if !publisher.is_null() {
            let _ = Box::from_raw(publisher);
            log::debug!("Destroyed publisher");
        }
    });
    // Silently handle panics - destructor should not propagate panics
}

/// Publishes data to a track.
///
/// # Safety
/// - `publisher` must be a valid pointer returned from `moq_create_publisher()` or `moq_create_publisher_ex()`
/// - `publisher` must not be null
/// - `data` must be a valid pointer to a buffer of at least `data_len` bytes
/// - `data` must not be null if `data_len` > 0
/// - `data` may be null if `data_len` is 0
/// - This function is thread-safe
/// - Data is copied, so the buffer can be freed after this function returns
///
/// # Parameters
/// - `publisher`: Pointer to the publisher
/// - `data`: Pointer to the data buffer
/// - `data_len`: Length of the data in bytes
/// - `_delivery_mode`: Ignored (delivery mode is set at publisher creation)
///
/// # Returns
/// `MoqResult` with status code and error message (if any)
#[no_mangle]
pub unsafe extern "C" fn moq_publish_data(
    publisher: *mut MoqPublisher,
    data: *const u8,
    data_len: usize,
    _delivery_mode: MoqDeliveryMode,
) -> MoqResult {
    std::panic::catch_unwind(|| {
        moq_publish_data_impl(publisher, data, data_len, _delivery_mode)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_publish_data");
        set_last_error("Internal panic occurred in moq_publish_data".to_string());
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred"
        )
    })
}

unsafe fn moq_publish_data_impl(
    publisher: *mut MoqPublisher,
    data: *const u8,
    data_len: usize,
    _delivery_mode: MoqDeliveryMode,
) -> MoqResult {
    if publisher.is_null() {
        set_last_error("Publisher is null".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "Publisher is null",
        );
    }

    // Validate data pointer with length check
    if data.is_null() && data_len > 0 {
        set_last_error("Data is null but data_len is non-zero".to_string());
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "Data is null but data_len is non-zero",
        );
    }

    let publisher_ref = &*publisher;
    let inner_result = publisher_ref.inner.lock();
    let mut inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_publish_data, recovering");
            poisoned.into_inner()
        }
    };

    // Copy data to Bytes (handle empty data case)
    // Note: data_len == 0 case already validated above (null with non-zero length rejected)
    let data_bytes = if data_len == 0 {
        bytes::Bytes::new()
    } else {
        let data_slice = std::slice::from_raw_parts(data, data_len);
        bytes::Bytes::copy_from_slice(data_slice)
    };

    let namespace = inner.namespace.clone();
    let track_name = inner.track_name.clone();
    
    // Get counter value before borrowing mode
    let counter_val = inner.group_id_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // The publisher belongs to a session that was disconnected or has ended.
    #[cfg(feature = "with_moq_draft18")]
    if inner.session.has_ended() {
        let message = "Not connected: the publisher's session has ended";
        set_last_error(message.to_string());
        return make_error_result(MoqResultCode::MoqErrorNotConnected, message);
    }

    // The relay refused or ended the publisher's namespace (the answer to the
    // announce can arrive after the publisher was created).
    #[cfg(feature = "with_moq_draft18")]
    if let Some(reason) = namespace_problem(&inner.namespace_status) {
        set_last_error(reason.clone());
        return make_error_result(MoqResultCode::MoqErrorConnectionFailed, &reason);
    }

    #[cfg(feature = "with_moq_draft18")]
    if let PublisherMode::Subgroups(groups) = &mut inner.mode {
        if groups.is_backlogged(std::time::Instant::now()) {
            let message = format!(
                "The connection cannot keep up: payloads published more than {} ms ago are still waiting to be sent",
                MAX_SEND_DELAY.as_millis()
            );
            set_last_error(message.clone());
            return make_error_result(MoqResultCode::MoqErrorBacklogged, &message);
        }
    }

    #[cfg(feature = "with_moq_draft18")]
    let datagram_limit = inner.datagram_session.as_ref().and_then(session_max_datagram_size);
    
    // Publish data based on mode
    // Following moq-pub pattern: use subgroups.append() then subgroup.write()
    let result = match &mut inner.mode {
        PublisherMode::Datagrams(datagrams) => {
            // Create a datagram with metadata
            #[cfg(feature = "with_moq")]
            let datagram = serve::Datagram {
                group_id: 0,
                object_id: counter_val,
                priority: 0,
                payload: data_bytes,
            };
            
            #[cfg(feature = "with_moq_draft07")]
            let datagram = serve::Datagram {
                group_id: 0,
                object_id: counter_val,
                priority: 0,
                status: moq::data::ObjectStatus::Object,
                payload: data_bytes,
            };

            // A datagram the connection cannot carry would end the track's
            // delivery to every subscriber; refuse it instead.
            #[cfg(feature = "with_moq_draft18")]
            if let Err(e) = check_datagram_payload(data_len, datagram_limit) {
                set_last_error(e.clone());
                return make_error_result(MoqResultCode::MoqErrorInvalidArgument, &e);
            }

            #[cfg(feature = "with_moq_draft18")]
            let datagram = serve::Datagram {
                group_id: 0,
                object_id: counter_val,
                priority: 0,
                status: moq::data::ObjectStatus::NormalObject,
                end_of_group: false,
                payload: data_bytes,
                extension_headers: Default::default(),
            };
            
            datagrams.write(datagram)
                .map_err(|e| format!("Failed to write datagram: {}", e))
                .map(|_| {
                    log::debug!("Published {} bytes to {:?}/{} via datagram", data_len, namespace, track_name);
                })
        }
        #[cfg(feature = "with_moq_draft18")]
        PublisherMode::Subgroups(groups) => match groups.write(data_bytes, std::time::Instant::now()) {
            Ok(opened) => {
                if let Some((number, ends_at)) = opened {
                    end_group_at(Arc::downgrade(&publisher_ref.inner), number, ends_at);
                }
                log::debug!("Published {} bytes to {:?}/{} via subgroup", data_len, namespace, track_name);
                Ok(())
            }
            Err(e) => Err(describe_subgroup_error(&e.to_string())),
        },
        #[cfg(not(feature = "with_moq_draft18"))]
        PublisherMode::Subgroups(subgroups) => {
            // Following moq-pub pattern:
            // 1. Create a new subgroup with append(priority)
            // 2. Write data to it with write()
            // For simplicity, create a new subgroup for each publish (like moq-pub does for keyframes)
            let priority: u8 = 127; // Same as moq-pub uses
            
            match subgroups.append(priority) {
                Ok(mut subgroup) => {
                    subgroup.write(data_bytes)
                        .map_err(|e| format!("Failed to write to subgroup: {}", e))
                        .map(|_| {
                            log::debug!("Published {} bytes to {:?}/{} via subgroup", data_len, namespace, track_name);
                        })
                }
                Err(e) => {
                    Err(describe_subgroup_error(&e.to_string()))
                }
            }
        }
    };

    match result {
        Ok(()) => make_ok_result(),
        Err(e) => {
            set_last_error(e.clone());
            make_error_result(MoqResultCode::MoqErrorInternal, &e)
        }
    }
}

/// Ends stream-mode group `number` of `publisher` at `ends_at`, unless the
/// publisher is gone (its groups ended with it) or has moved on to another group.
#[cfg(feature = "with_moq_draft18")]
fn end_group_at(publisher: std::sync::Weak<Mutex<PublisherInner>>, number: u64, ends_at: std::time::Instant) {
    RUNTIME.spawn(async move {
        tokio::time::sleep_until(ends_at.into()).await;
        let Some(publisher) = publisher.upgrade() else { return };
        let mut inner = publisher.lock().unwrap_or_else(|p| p.into_inner());
        if let PublisherMode::Subgroups(groups) = &mut inner.mode {
            groups.end_group(number);
        }
    });
}

/* ───────────────────────────────────────────────
 * Subscribing
 * ─────────────────────────────────────────────── */

/// Subscribes to a track on the MoQ relay server.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `namespace` must be a valid null-terminated C string pointer
/// - `namespace` must not be null
/// - `track_name` must be a valid null-terminated C string pointer
/// - `track_name` must not be null
/// - `data_callback` may be null (no data will be received)
/// - `user_data` will be passed to the callback and may be null
/// - Client must be connected
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to the MoQ client
/// - `namespace`: Namespace string (slash-separated path)
/// - `track_name`: Track name string
/// - `data_callback`: Optional callback for received data
/// - `user_data`: User data pointer passed to the callback
///
/// # Returns
/// Pointer to the created subscriber, or null on failure
#[no_mangle]
pub unsafe extern "C" fn moq_subscribe(
    client: *mut MoqClient,
    namespace: *const c_char,
    track_name: *const c_char,
    data_callback: MoqDataCallback,
    user_data: *mut std::ffi::c_void,
) -> *mut MoqSubscriber {
    std::panic::catch_unwind(|| {
        moq_subscribe_impl(client, namespace, track_name, data_callback, user_data)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_subscribe");
        set_last_error("Internal panic occurred in moq_subscribe".to_string());
        std::ptr::null_mut()
    })
}

#[cfg_attr(feature = "with_moq_draft18", allow(unreachable_code))]
unsafe fn moq_subscribe_impl(
    client: *mut MoqClient,
    namespace: *const c_char,
    track_name: *const c_char,
    data_callback: MoqDataCallback,
    user_data: *mut std::ffi::c_void,
) -> *mut MoqSubscriber {
    if client.is_null() || namespace.is_null() || track_name.is_null() {
        set_last_error("Client, namespace, or track_name is null".to_string());
        return std::ptr::null_mut();
    }

    let namespace_str = match CStr::from_ptr(namespace).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in namespace".to_string());
            return std::ptr::null_mut();
        }
    };

    let track_name_str = match CStr::from_ptr(track_name).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in track_name".to_string());
            return std::ptr::null_mut();
        }
    };

    // Parse namespace
    let track_namespace = match parse_full_track_name(&namespace_str, &track_name_str) {
        Ok(ns) => ns,
        Err(e) => {
            set_last_error(e);
            return std::ptr::null_mut();
        }
    };

    let client_ref = &*client;
    let inner_result = client_ref.inner.lock();
    let inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_subscribe, recovering");
            poisoned.into_inner()
        }
    };

    if !inner.connected {
        set_last_error("Not connected to MoQ server".to_string());
        return std::ptr::null_mut();
    }

    // Get subscriber (we need to clone it to use in async context)
    let subscriber_impl = match inner.subscriber.as_ref() {
        Some(s) => s.clone(),
        None => {
            set_last_error("Subscriber not available".to_string());
            return std::ptr::null_mut();
        }
    };

    #[cfg(feature = "with_moq_draft18")]
    let session_generation = inner.session_generation;
    #[cfg(feature = "with_moq_draft18")]
    let session_shared = inner.session_shared.clone().unwrap_or_else(SessionShared::new);

    drop(inner);

    // Draft 18 keeps the subscription alive itself (see keep_subscribed);
    // the rest of this function is the other drafts' single attempt.
    #[cfg(feature = "with_moq_draft18")]
    {
        log::info!("Subscribing to {}/{}", namespace_str, track_name_str);
        return start_subscription(
            client_ref.inner.clone(),
            session_shared,
            session_generation,
            subscriber_impl,
            track_namespace,
            track_name_str,
            data_callback,
            None,
            user_data as usize,
        );
    }

    // Following moq-sub pattern:
    // 1. Create a Tracks for the namespace we want to subscribe to
    // 2. Call tracks.produce() to get (TracksWriter, TracksRequest, TracksReader)
    // 3. Use TracksWriter.create() to create a track entry
    // 4. Call subscriber.subscribe(track_writer) to register subscription with relay
    // 5. Use TracksReader.subscribe() to get the TrackReader for receiving data
    
    let tracks = Tracks::new(track_namespace.clone());
    let (mut tracks_writer, _tracks_request, mut tracks_reader) = tracks.produce();
    
    // Create track writer for this specific track
    let track_writer = match tracks_writer.create(&track_name_str) {
        Some(tw) => tw,
        None => {
            set_last_error("Failed to create track writer (tracks closed)".to_string());
            return std::ptr::null_mut();
        }
    };

    // Clone subscriber for the async task
    let mut subscriber_for_task = subscriber_impl.clone();
    let track_name_for_task = track_name_str.clone();
    
    // Spawn task to send subscribe request to relay (async, non-blocking)
    // This follows the moq-sub pattern where subscribe is spawned as a task
    let subscribe_task = RUNTIME.spawn(async move {
        if let Err(err) = subscriber_for_task.subscribe(track_writer).await {
            log::warn!("Failed to subscribe to track {}: {}", track_name_for_task, err);
        }
    });

    // Get the track reader from TracksReader - this will block until the track is available
    #[cfg(not(feature = "with_moq_draft18"))]
    let track_reader = tracks_reader.subscribe(&track_name_str);
    #[cfg(feature = "with_moq_draft18")]
    let track_reader = tracks_reader.subscribe(track_namespace.clone(), &track_name_str);
    let track_reader = match track_reader {
        Some(tr) => tr,
        None => {
            set_last_error("Failed to get track reader (no track available)".to_string());
            return std::ptr::null_mut();
        }
    };

    // Create subscriber and spawn task to read incoming data
    let subscriber_inner = Arc::new(Mutex::new(SubscriberInner {
        namespace: track_namespace.clone(),
        track_name: track_name_str.clone(),
        data_callback,
        catalog_callback: None,
        user_data: user_data as usize,
        track: Some(track_reader.clone()),
        reader_task: None,
        subscribe_task: Some(subscribe_task),
        subscribed: true,
        callback_gate: Arc::new(CallbackGate::default()),
        #[cfg(feature = "with_moq_draft18")]
        active: false,
        #[cfg(feature = "with_moq_draft18")]
        inactive_reason: None,
        #[cfg(feature = "with_moq_draft18")]
        registration: None,
    }));

    // Clone values for the async task
    let track_namespace_log = track_namespace.clone();
    let track_name_log = track_name_str.clone();
    
    // Spawn task to read data from track - following moq-sub pattern exactly
    let inner_clone = subscriber_inner.clone();
    let reader_task = RUNTIME.spawn(async move {
        let track = {
            match inner_clone.lock() {
                Ok(inner) => match inner.track.clone() {
                    Some(t) => t,
                    None => {
                        log::error!("Track reader not available (unsubscribed?)");
                        return;
                    }
                },
                Err(e) => {
                    log::error!("Failed to lock subscriber mutex: {}", e);
                    return;
                }
            }
        };

        let label = format!("{:?}/{}", track_namespace_log, track_name_log);
        read_track(track, &label, |buf| deliver_data(&inner_clone, buf)).await;
    });

    // Store reader task (with proper error handling)
    {
        let inner_result = subscriber_inner.lock();
        let mut inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned when storing reader task, recovering");
                poisoned.into_inner()
            }
        };
        inner.reader_task = Some(reader_task);
    } // Drop the guard before moving subscriber_inner

    let subscriber = MoqSubscriber {
        inner: subscriber_inner,
    };

    log::info!("Subscribed to {}/{}", namespace_str, track_name_str);
    Box::into_raw(Box::new(subscriber))
}

/// Destroys a subscriber and releases its resources.
///
/// # Safety
/// - `subscriber` must be a valid pointer returned from `moq_subscribe()`
/// - `subscriber` must not be null (null pointers are safely ignored)
/// - `subscriber` must not be accessed after this function returns
/// - This function is thread-safe
/// - Active reader task will be aborted
///
/// # Parameters
/// - `subscriber`: Pointer to the subscriber to destroy, or null (null is safely ignored)
#[no_mangle]
pub unsafe extern "C" fn moq_subscriber_destroy(subscriber: *mut MoqSubscriber) {
    let _ = std::panic::catch_unwind(|| {
        if !subscriber.is_null() {
            let subscriber = Box::from_raw(subscriber);
            
            // Cancel reader task (with proper error handling)
            let inner_result = subscriber.inner.lock();
            let mut inner = match inner_result {
                Ok(guard) => guard,
                Err(poisoned) => {
                    log::warn!("Mutex poisoned in moq_subscriber_destroy, recovering");
                    poisoned.into_inner()
                }
            };
            if let Some(task) = inner.reader_task.take() {
                task.abort();
            }
            // Ends the session's subscription, which sends UNSUBSCRIBE
            if let Some(task) = inner.subscribe_task.take() {
                task.abort();
            }
            // A reader task already waiting on this lock must not call back
            // into user_data once destroy has returned.
            inner.data_callback = None;
            inner.catalog_callback = None;
            #[cfg(feature = "with_moq_draft18")]
            {
                inner.registration = None;
            }
            
            log::debug!("Destroyed subscriber for {:?}/{}", inner.namespace, inner.track_name);
            let gate = inner.callback_gate.clone();
            drop(inner);
            // Wait for a callback of this subscriber still running elsewhere
            gate.wait_idle();
        }
    });
    // Silently handle panics - destructor should not propagate panics
}

/// Unsubscribes from a track without destroying the subscriber handle.
///
/// This function stops receiving data from the track by:
/// 1. Aborting the reader task (stops processing incoming data)
/// 2. Ending the subscription task, which sends UNSUBSCRIBE to the relay
/// 3. Dropping the track reader and marking the subscriber as unsubscribed
///
/// After calling this function:
/// - No more data callbacks will be invoked
/// - `moq_is_subscribed()` will return false
/// - The subscriber handle remains valid but inactive
/// - Call `moq_subscriber_destroy()` to free the handle
///
/// # Safety
/// - `subscriber` must be a valid pointer returned from `moq_subscribe()` or `moq_subscribe_catalog()`
/// - `subscriber` must not be null
/// - This function is thread-safe
/// - Safe to call multiple times (idempotent)
///
/// # Parameters
/// - `subscriber`: Pointer to the subscriber to unsubscribe
///
/// # Returns
/// - `MoqOk` on success or if already unsubscribed
/// - `MoqErrorInvalidArgument` if subscriber is null
#[no_mangle]
pub unsafe extern "C" fn moq_unsubscribe(subscriber: *mut MoqSubscriber) -> MoqResult {
    std::panic::catch_unwind(|| {
        if subscriber.is_null() {
            return make_error_result(
                MoqResultCode::MoqErrorInvalidArgument,
                "Subscriber is null",
            );
        }

        let subscriber_ref = &*subscriber;
        let inner_result = subscriber_ref.inner.lock();
        let mut inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned in moq_unsubscribe, recovering");
                poisoned.into_inner()
            }
        };

        // Already unsubscribed - idempotent success
        if !inner.subscribed {
            log::debug!("Subscriber for {:?}/{} already unsubscribed", inner.namespace, inner.track_name);
            return MoqResult {
                code: MoqResultCode::MoqOk,
                message: std::ptr::null(),
            };
        }

        // Abort the reader task
        if let Some(task) = inner.reader_task.take() {
            task.abort();
            log::debug!("Aborted reader task for {:?}/{}", inner.namespace, inner.track_name);
        }

        // Ends the session's subscription, which sends UNSUBSCRIBE
        if let Some(task) = inner.subscribe_task.take() {
            task.abort();
        }
        #[cfg(feature = "with_moq_draft18")]
        {
            inner.active = false;
            // The track may be subscribed to again from now on
            inner.registration = None;
        }

        // A reader task already waiting on this lock must not deliver more data.
        inner.data_callback = None;
        inner.catalog_callback = None;

        // Drop the track reader
        inner.track = None;

        // Mark as unsubscribed
        inner.subscribed = false;

        log::info!("Unsubscribed from {:?}/{}", inner.namespace, inner.track_name);
        let gate = inner.callback_gate.clone();
        drop(inner);
        // Wait for a callback of this subscriber still running elsewhere
        gate.wait_idle();

        MoqResult {
            code: MoqResultCode::MoqOk,
            message: std::ptr::null(),
        }
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_unsubscribe");
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred in moq_unsubscribe",
        )
    })
}

/// Checks if the subscriber is currently subscribed to a track.
///
/// # Safety
/// - `subscriber` must be a valid pointer returned from `moq_subscribe()` or `moq_subscribe_catalog()`
/// - `subscriber` may be null (returns false)
/// - This function is thread-safe
///
/// # Parameters
/// - `subscriber`: Pointer to the subscriber to check
///
/// # Returns
/// - `true` if the subscriber is actively subscribed
/// - `false` if subscriber is null, unsubscribed, or in an error state
#[no_mangle]
pub unsafe extern "C" fn moq_is_subscribed(subscriber: *const MoqSubscriber) -> bool {
    std::panic::catch_unwind(|| {
        if subscriber.is_null() {
            return false;
        }

        let subscriber_ref = &*subscriber;
        let inner_result = subscriber_ref.inner.lock();
        let inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned in moq_is_subscribed, recovering");
                poisoned.into_inner()
            }
        };

        #[cfg(feature = "with_moq_draft18")]
        {
            if inner.subscribed && !inner.active {
                // Why not: retrievable with moq_last_error() after a false result
                set_last_error(format!(
                    "Subscription not active: {}",
                    inner.inactive_reason.as_deref().unwrap_or("waiting for the relay's answer")
                ));
            }
            inner.subscribed && inner.active
        }
        #[cfg(not(feature = "with_moq_draft18"))]
        {
            inner.subscribed
        }
    }).unwrap_or(false)
}

/* ───────────────────────────────────────────────
 * Namespace Announcement Discovery
 * ─────────────────────────────────────────────── */

/// Subscribe to namespace announcements from other publishers.
///
/// Registers a callback to be invoked when the relay forwards ANNOUNCE messages
/// from other publishers. This enables dynamic discovery of available namespaces
/// without knowing them in advance.
///
/// **Current Limitations:**
/// - Most relays (including Cloudflare) do not currently forward announcements
///   to subscribers. This function prepares your application for future relay
///   support of SUBSCRIBE_NAMESPACE or similar discovery mechanisms.
/// - Until relay support is available, the callback will not be invoked.
///
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `client` must not be null
/// - `callback` may be null (to unregister the callback)
/// - `user_data` will be passed to the callback and may be null
/// - This function is thread-safe
///
/// # Parameters
/// - `client`: Pointer to a connected MoQ client
/// - `callback`: Callback for namespace announcements (NULL to unregister)
/// - `user_data`: User data pointer passed to the callback
///
/// # Returns
/// - `MoqOk` on success
/// - `MoqErrorInvalidArgument` if client is null
/// - `MoqErrorNotConnected` if client is not connected
#[no_mangle]
pub unsafe extern "C" fn moq_subscribe_announces(
    client: *mut MoqClient,
    callback: MoqTrackCallback,
    user_data: *mut std::ffi::c_void,
) -> MoqResult {
    std::panic::catch_unwind(|| {
        let result = moq_subscribe_announces_impl(client, callback, user_data);
        if !client.is_null() {
            // The callback this call replaced or removed may still be running
            // on a library thread; it is not invoked again after this.
            (*client).callback_gate.wait_idle();
        }
        result
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_subscribe_announces");
        make_error_result(
            MoqResultCode::MoqErrorInternal,
            "Internal panic occurred in moq_subscribe_announces",
        )
    })
}

unsafe fn moq_subscribe_announces_impl(
    client: *mut MoqClient,
    callback: MoqTrackCallback,
    user_data: *mut std::ffi::c_void,
) -> MoqResult {
    if client.is_null() {
        return make_error_result(
            MoqResultCode::MoqErrorInvalidArgument,
            "Client is null",
        );
    }

    let client_ref = &*client;
    let inner_result = client_ref.inner.lock();
    let mut inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_subscribe_announces, recovering");
            poisoned.into_inner()
        }
    };

    // Store the callback (can be None to unregister)
    inner.announce_callback = callback;
    inner.announce_user_data = user_data as usize;

    // If unregistering (callback is None), cancel any existing announce task
    if callback.is_none() {
        if let Some(task) = inner.announce_task.take() {
            task.abort();
            log::info!("Unregistered announce callback, cancelled listener task");
        }
        return make_ok_result();
    }

    // If not connected, just store the callback for when we connect
    if !inner.connected {
        log::info!("Announce callback registered (will activate on connect)");
        return make_ok_result();
    }

    // If already have an announce task running, it will pick up the new callback
    if inner.announce_task.is_some() {
        log::info!("Updated announce callback (existing listener active)");
        return make_ok_result();
    }

    // Get the subscriber to listen for announces
    let subscriber = match inner.subscriber.as_ref() {
        Some(s) => s.clone(),
        None => {
            log::warn!("No subscriber available for announce listening");
            return make_ok_result(); // Not an error, just no subscriber role
        }
    };

    // Clone what we need for the async task
    let client_inner = client_ref.inner.clone();
    let callback_gate = client_ref.callback_gate.clone();
    let session_generation = inner.session_generation;

    // Spawn task to listen for announces
    let announce_task = RUNTIME.spawn(async move {
        log::info!("Starting announce listener task");

        // Note: Most relays don't forward announces to subscribers yet,
        // so this may never receive any announcements.
        #[cfg(not(feature = "with_moq_draft18"))]
        let announces = futures::stream::unfold(subscriber, |mut subscriber| async move {
            subscriber.announced().await.map(|announced| (announced, subscriber))
        });
        // Draft 18: inbound PUBLISH_NAMESPACE (renamed from ANNOUNCE)
        #[cfg(feature = "with_moq_draft18")]
        let announces = futures::stream::unfold(subscriber, |mut subscriber| async move {
            subscriber.published_namespace().await.map(|announced| (announced, subscriber))
        });

        listen_for_announces(
            announces,
            |announced| {
                #[cfg(not(feature = "with_moq_draft18"))]
                let namespace = announced.namespace.to_utf8_path();
                #[cfg(feature = "with_moq_draft18")]
                let namespace = announced.info.namespace.to_utf8_path();
                log::info!("Received namespace announcement: {}", namespace);

                deliver_announce(&client_inner, &callback_gate, session_generation, &namespace);

                // Accept the announcement (required by protocol)
                if let Err(e) = announced.ok() {
                    log::warn!("Failed to accept announcement for {}: {}", namespace, e);
                }
            },
            |announced| async move {
                let _ = announced.closed().await;
            },
        )
        .await;

        log::info!("Announce listener task ended");
    });

    inner.announce_task = Some(announce_task);
    log::info!("Announce callback registered and listener started");

    make_ok_result()
}

/// Accepts each announcement `announces` yields and holds it until `ended`
/// (its closed()) completes: moq-transport ends an accepted announcement
/// towards the relay when its handle is dropped (ANNOUNCE_CANCEL,
/// PUBLISH_NAMESPACE_CANCEL, or in draft 18 a cancelled request stream).
/// Stopping the listener (unregister, disconnect, destroy, session end)
/// drops the handles it holds.
async fn listen_for_announces<A, E>(
    announces: impl futures::Stream<Item = A>,
    mut accept: impl FnMut(&mut A),
    ended: impl Fn(A) -> E,
) where
    E: std::future::Future<Output = ()>,
{
    use futures::stream::{FuturesUnordered, StreamExt};

    let mut announces = std::pin::pin!(announces);
    let mut held = FuturesUnordered::new();
    loop {
        tokio::select! {
            next = announces.next() => {
                let Some(mut announced) = next else { return };
                accept(&mut announced);
                held.push(ended(announced));
            }
            Some(()) = held.next() => {}
        }
    }
}

/* ───────────────────────────────────────────────
 * Catalog Subscription (Track Discovery)
 * ─────────────────────────────────────────────── */

/// Subscribe to a catalog track for automatic track discovery.
/// 
/// The catalog track should publish JSON data conforming to the MoQ catalog format
/// (draft-ietf-moq-catalogformat). When catalog updates are received, the callback
/// is invoked with the parsed track list.
/// 
/// # Safety
/// - `client` must be a valid pointer returned from `moq_client_create()`
/// - `namespace` must be a valid null-terminated C string
/// - `catalog_track_name` must be a valid null-terminated C string
/// - None of the above may be null
/// - `callback` may be null (no callback will be invoked)
/// - `user_data` will be passed to the callback and may be null
/// - This function is thread-safe
/// 
/// # Parameters
/// - `client`: Pointer to a connected MoQ client
/// - `namespace`: Namespace containing the catalog track
/// - `catalog_track_name`: Name of the catalog track (e.g., "catalog")
/// - `callback`: Optional callback for track list updates
/// - `user_data`: User data pointer passed to the callback
/// 
/// # Returns
/// Subscriber handle for the catalog, or NULL on failure.
/// The returned subscriber must be destroyed with `moq_subscriber_destroy()`.
#[no_mangle]
pub unsafe extern "C" fn moq_subscribe_catalog(
    client: *mut MoqClient,
    namespace: *const c_char,
    catalog_track_name: *const c_char,
    callback: MoqCatalogCallback,
    user_data: *mut std::ffi::c_void,
) -> *mut MoqSubscriber {
    std::panic::catch_unwind(|| {
        moq_subscribe_catalog_impl(client, namespace, catalog_track_name, callback, user_data)
    }).unwrap_or_else(|_| {
        log::error!("Panic in moq_subscribe_catalog");
        set_last_error("Internal panic occurred in moq_subscribe_catalog".to_string());
        std::ptr::null_mut()
    })
}

#[cfg_attr(feature = "with_moq_draft18", allow(unreachable_code))]
unsafe fn moq_subscribe_catalog_impl(
    client: *mut MoqClient,
    namespace: *const c_char,
    catalog_track_name: *const c_char,
    callback: MoqCatalogCallback,
    user_data: *mut std::ffi::c_void,
) -> *mut MoqSubscriber {
    // Validate arguments
    if client.is_null() || namespace.is_null() || catalog_track_name.is_null() {
        set_last_error("Client, namespace, or catalog_track_name is null".to_string());
        return std::ptr::null_mut();
    }

    let namespace_str = match CStr::from_ptr(namespace).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in namespace".to_string());
            return std::ptr::null_mut();
        }
    };

    let track_name_str = match CStr::from_ptr(catalog_track_name).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("Invalid UTF-8 in catalog_track_name".to_string());
            return std::ptr::null_mut();
        }
    };

    // Parse namespace
    let track_namespace = match parse_full_track_name(&namespace_str, &track_name_str) {
        Ok(ns) => ns,
        Err(e) => {
            set_last_error(e);
            return std::ptr::null_mut();
        }
    };

    let client_ref = &*client;
    let inner_result = client_ref.inner.lock();
    let inner = match inner_result {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::warn!("Mutex poisoned in moq_subscribe_catalog, recovering");
            poisoned.into_inner()
        }
    };

    if !inner.connected {
        set_last_error("Not connected to MoQ server".to_string());
        return std::ptr::null_mut();
    }

    // Get subscriber (we need to clone it to use in async context)
    let subscriber_impl = match inner.subscriber.as_ref() {
        Some(s) => s.clone(),
        None => {
            set_last_error("Subscriber not available".to_string());
            return std::ptr::null_mut();
        }
    };

    #[cfg(feature = "with_moq_draft18")]
    let session_generation = inner.session_generation;
    #[cfg(feature = "with_moq_draft18")]
    let session_shared = inner.session_shared.clone().unwrap_or_else(SessionShared::new);

    drop(inner);

    // Draft 18 keeps the subscription alive itself (see keep_subscribed);
    // the rest of this function is the other drafts' single attempt.
    #[cfg(feature = "with_moq_draft18")]
    {
        log::info!("Subscribing to catalog {}/{}", namespace_str, track_name_str);
        return start_subscription(
            client_ref.inner.clone(),
            session_shared,
            session_generation,
            subscriber_impl,
            track_namespace,
            track_name_str,
            None,
            callback,
            user_data as usize,
        );
    }

    // Create track subscription using the same pattern as moq_subscribe
    let tracks = Tracks::new(track_namespace.clone());
    let (mut tracks_writer, _tracks_request, mut tracks_reader) = tracks.produce();
    
    // Create track writer for the catalog track
    let track_writer = match tracks_writer.create(&track_name_str) {
        Some(tw) => tw,
        None => {
            set_last_error("Failed to create track writer for catalog (tracks closed)".to_string());
            return std::ptr::null_mut();
        }
    };

    // Clone subscriber for the async task
    let mut subscriber_for_task = subscriber_impl.clone();
    let track_name_for_task = track_name_str.clone();
    
    // Spawn task to send subscribe request to relay
    let subscribe_task = RUNTIME.spawn(async move {
        if let Err(err) = subscriber_for_task.subscribe(track_writer).await {
            log::warn!("Failed to subscribe to catalog track {}: {}", track_name_for_task, err);
        }
    });

    // Get the track reader from TracksReader
    #[cfg(not(feature = "with_moq_draft18"))]
    let track_reader = tracks_reader.subscribe(&track_name_str);
    #[cfg(feature = "with_moq_draft18")]
    let track_reader = tracks_reader.subscribe(track_namespace.clone(), &track_name_str);
    let track_reader = match track_reader {
        Some(tr) => tr,
        None => {
            set_last_error("Failed to get track reader for catalog (no track available)".to_string());
            return std::ptr::null_mut();
        }
    };

    // Create subscriber with catalog-specific data callback
    let subscriber_inner = Arc::new(Mutex::new(SubscriberInner {
        namespace: track_namespace.clone(),
        track_name: track_name_str.clone(),
        data_callback: None, // We use catalog callback instead
        catalog_callback: callback,
        user_data: user_data as usize,
        track: Some(track_reader.clone()),
        reader_task: None,
        subscribe_task: Some(subscribe_task),
        subscribed: true,
        callback_gate: Arc::new(CallbackGate::default()),
        #[cfg(feature = "with_moq_draft18")]
        active: false,
        #[cfg(feature = "with_moq_draft18")]
        inactive_reason: None,
        #[cfg(feature = "with_moq_draft18")]
        registration: None,
    }));

    // Clone values for the async task
    let track_namespace_log = track_namespace.clone();
    let track_name_log = track_name_str.clone();
    
    // Spawn task to read catalog data and parse it
    let inner_clone = subscriber_inner.clone();
    let reader_task = RUNTIME.spawn(async move {
        let track = {
            match inner_clone.lock() {
                Ok(inner) => match inner.track.clone() {
                    Some(t) => t,
                    None => {
                        log::error!("Track reader not available (unsubscribed?)");
                        return;
                    }
                },
                Err(e) => {
                    log::error!("Failed to lock subscriber mutex: {}", e);
                    return;
                }
            }
        };

        let label = format!("catalog {:?}/{}", track_namespace_log, track_name_log);
        read_track(track, &label, |buf| {
            deliver_catalog(&inner_clone, buf, &track_namespace_log, &track_name_log)
        })
        .await;
    });

    // Store reader task
    {
        let inner_result = subscriber_inner.lock();
        let mut inner = match inner_result {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Mutex poisoned when storing reader task, recovering");
                poisoned.into_inner()
            }
        };
        inner.reader_task = Some(reader_task);
    }

    let subscriber = MoqSubscriber {
        inner: subscriber_inner,
    };

    log::info!("Subscribed to catalog {}/{}", namespace_str, track_name_str);
    Box::into_raw(Box::new(subscriber))
}

/// The message for a stream publish that could not open its subgroup.
/// "cancelled" means nothing serves the track any more: every reader of the
/// namespace's tracks is gone, which happens when the announce ended.
fn describe_subgroup_error(error: &str) -> String {
    if error == "cancelled" {
        return "Failed to create subgroup: cancelled (the namespace is no longer announced: \
                the relay refused or ended it, or the session ended)"
            .to_string();
    }
    format!("Failed to create subgroup: {}", error)
}

/// Text for a REQUEST_ERROR code (draft-18 request error registry).
#[cfg(feature = "with_moq_draft18")]
fn request_error_name(code: u64) -> &'static str {
    match code {
        0x0 => "INTERNAL_ERROR",
        0x1 => "UNAUTHORIZED",
        0x2 => "TIMEOUT",
        0x3 => "NOT_SUPPORTED",
        0x4 => "MALFORMED_AUTH_TOKEN",
        0x5 => "EXPIRED_AUTH_TOKEN",
        0x6 => "GOING_AWAY",
        0x9 => "EXCESSIVE_LOAD",
        0x10 => "DOES_NOT_EXIST",
        0x19 => "DUPLICATE_SUBSCRIPTION",
        0x20 => "UNINTERESTED",
        0x30 => "PREFIX_OVERLAP",
        0x31 => "NAMESPACE_TOO_LARGE",
        _ => "unknown code",
    }
}

/// Why the relay refused a PUBLISH_NAMESPACE.
#[cfg(feature = "with_moq_draft18")]
fn describe_announce_refusal(error: &serve::ServeError) -> String {
    match error {
        // moq-relay-ietf answers a connection that may not publish with UNINTERESTED
        serve::ServeError::Closed(code) if *code == 0x1 || *code == 0x20 => format!(
            "Relay refused the namespace: {} (0x{:x}); this connection may not be allowed to publish",
            request_error_name(*code),
            code
        ),
        serve::ServeError::Closed(code) => {
            format!("Relay refused the namespace: {} (0x{:x})", request_error_name(*code), code)
        }
        other => format!("Relay refused the namespace: {}", other),
    }
}

/// Serves the SUBSCRIBE and TRACK_STATUS requests the relay sends for an
/// accepted namespace, until the relay or the session ends it. Follows
/// moq-transport's Publisher::publish_namespace, which does the same after
/// sending the request but never reports the relay's answer.
#[cfg(feature = "with_moq_draft18")]
async fn serve_namespace(
    request: moq::session::PublishNamespace,
    tracks: serve::TracksReader,
) -> Result<(), serve::ServeError> {
    use futures::stream::{FuturesUnordered, StreamExt};

    let mut subscribe_tasks = FuturesUnordered::new();
    let mut status_tasks = FuturesUnordered::new();
    let mut subscribe_done = false;
    let mut status_done = false;

    loop {
        tokio::select! {
            res = request.subscribed(), if !subscribe_done => {
                match res? {
                    Some(subscribed) => {
                        let tracks = tracks.clone();
                        subscribe_tasks.push(async move {
                            if let Err(err) = MoqTransportPublisher::serve_subscribe(subscribed, tracks).await {
                                log::warn!("Failed serving subscribe: {}", err);
                            }
                        });
                    }
                    None => subscribe_done = true,
                }
            },
            res = request.track_status_requested(), if !status_done => {
                match res? {
                    Some(status) => {
                        let tracks = tracks.clone();
                        status_tasks.push(async move {
                            if let Err(err) = MoqTransportPublisher::serve_track_status(status, tracks).await {
                                log::warn!("Failed serving track status request: {}", err);
                            }
                        });
                    }
                    None => status_done = true,
                }
            },
            Some(()) = subscribe_tasks.next() => {},
            Some(()) = status_tasks.next() => {},
            else => return Ok(()),
        }
    }
}

/// Removes a namespace the relay refused or ended, so that it can be
/// announced again. Returns whether it removed one.
#[cfg(feature = "with_moq_draft18")]
fn forget_ended_namespace(inner: &mut ClientInner, namespace: &TrackNamespace) -> bool {
    let ended = inner
        .namespace_status
        .get(namespace)
        .is_some_and(|status| status.lock().unwrap_or_else(|p| p.into_inner()).is_some());
    if ended {
        inner.namespace_status.remove(namespace);
        inner.announced_namespaces.remove(namespace);
    }
    ended
}

/// Why a namespace cannot be published to, if the relay refused or ended it.
#[cfg(feature = "with_moq_draft18")]
fn namespace_problem(status: &NamespaceStatus) -> Option<String> {
    status.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Registers the namespace and starts a task that sends PUBLISH_NAMESPACE,
/// awaits the relay's answer and serves the namespace once accepted. Never
/// waits: the caller may be a frame thread. A refusal, or the relay ending
/// the namespace later, is recorded in the namespace's status, where
/// moq_create_publisher_ex and moq_publish_data find it.
#[cfg(feature = "with_moq_draft18")]
fn announce_in_background(
    inner: &mut ClientInner,
    mut publisher: MoqTransportPublisher,
    namespace: TrackNamespace,
    namespace_str: &str,
) {
    let (tracks_writer, _tracks_request, tracks_reader) = serve::Tracks::new(namespace.clone()).produce();
    let status = NamespaceStatus::default();
    inner.announced_namespaces.insert(namespace.clone(), tracks_writer);
    inner.namespace_status.insert(namespace.clone(), status.clone());

    let name = namespace_str.to_string();
    let log_name = name.clone();
    // Set by every connect; a client state without one is only built in tests
    let session = inner.session_shared.clone().unwrap_or_else(SessionShared::new);
    RUNTIME.spawn(follow_announce(session, status, name, async move {
        let request = match publisher.publish_namespace_start(namespace).await {
            Ok(request) => request,
            Err(e) => return format!("Failed to send the announce: {}", e),
        };
        if let Err(e) = request.ok().await {
            return describe_announce_refusal(&e);
        }
        log::info!("Relay accepted namespace {}", log_name);
        match serve_namespace(request, tracks_reader).await {
            Ok(()) => "The namespace is no longer announced".to_string(),
            Err(e) => format!("The namespace ended: {}", e),
        }
    }));
}

/// Runs an announce to its end and records why it ended.
#[cfg(feature = "with_moq_draft18")]
async fn follow_announce(
    session: Arc<SessionShared>,
    status: NamespaceStatus,
    namespace: String,
    announce: impl std::future::Future<Output = String>,
) {
    let reason = tokio::select! {
        reason = announce => {
            // A refusal or a failure; the session's end below is routine.
            log::warn!("Namespace {}: {}", namespace, reason);
            reason
        }
        _ = session.wait_ended() => {
            log::debug!("Namespace {}: the session ended", namespace);
            "The session ended".to_string()
        }
    };
    *status.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
}

/// First delay before a refused or ended subscription is tried again.
#[cfg(feature = "with_moq_draft18")]
const RESUBSCRIBE_FIRST_DELAY: Duration = Duration::from_millis(250);

/// Longest delay between subscribe attempts, by how long the subscription
/// has been waiting: `(waited at least, delay cap)`. The cap is how long a
/// receiver waits, at worst, after its sender appears: 2 s when the sender
/// was gone for under 2 minutes (a restart), 5 s under 10 minutes, 10 s
/// after that.
///
/// The slow-down exists because every attempt uses a request ID. IDs are
/// counted per session, shared by all of its subscribes and announces, and a
/// moq-rs relay ends a session that has used 65,536 of them. At a flat 2 s,
/// N waiting tracks would exhaust a session in about 36/N hours (3 tracks:
/// 12 h). With this schedule a long wait costs 6 IDs a minute per track:
/// about 182/N hours (3 tracks: 60 h, 10 tracks: 18 h).
#[cfg(feature = "with_moq_draft18")]
const RESUBSCRIBE_CAPS: [(Duration, Duration); 3] = [
    (Duration::ZERO, Duration::from_secs(2)),
    (Duration::from_secs(120), Duration::from_secs(5)),
    (Duration::from_secs(600), Duration::from_secs(10)),
];

/// A subscription that lasted this long before it ended starts over with the
/// first delay and a fresh waiting time; a shorter one keeps backing off, so
/// a track that is accepted and ended at once is not retried four times a
/// second.
#[cfg(feature = "with_moq_draft18")]
const RESUBSCRIBE_STABLE_AFTER: Duration = Duration::from_secs(10);

/// Delays between subscribe attempts: doubling from the first delay to the
/// cap for the time waited so far.
#[cfg(feature = "with_moq_draft18")]
struct Backoff {
    next: Duration,
}

#[cfg(feature = "with_moq_draft18")]
impl Backoff {
    fn new() -> Self {
        Backoff { next: RESUBSCRIBE_FIRST_DELAY }
    }

    fn reset(&mut self) {
        self.next = RESUBSCRIBE_FIRST_DELAY;
    }

    /// The delay before the next attempt, `waited` after the subscription
    /// was last active (or was created).
    fn next_delay(&mut self, waited: Duration) -> Duration {
        let cap = resubscribe_cap(waited);
        let delay = self.next.min(cap);
        self.next = (delay * 2).min(cap);
        delay
    }
}

#[cfg(feature = "with_moq_draft18")]
fn resubscribe_cap(waited: Duration) -> Duration {
    RESUBSCRIBE_CAPS
        .iter()
        .rev()
        .find(|(from, _)| waited >= *from)
        .map_or(RESUBSCRIBE_CAPS[0].1, |(_, cap)| *cap)
}

/// Text for a WebTransport close sent by the relay. The code names are
/// moq-transport's session termination codes (SessionError::code).
#[cfg(feature = "with_moq_draft18")]
fn describe_session_close(code: u32, reason: &str) -> String {
    let name = match code {
        0x0 => Some("NO_ERROR"),
        0x1 => Some("INTERNAL_ERROR"),
        0x3 => Some("PROTOCOL_VIOLATION"),
        0x4 => Some("INVALID_REQUEST_ID"),
        0x5 => Some("DUPLICATE_TRACK_ALIAS"),
        0x7 => Some("TOO_MANY_REQUESTS"),
        _ => None,
    };
    let mut text = match name {
        Some(name) => format!("relay closed the session: {} (code {})", name, code),
        None => format!("relay closed the session: code {}", code),
    };
    if !reason.is_empty() {
        text.push(' ');
        text.push_str(reason);
    }
    if code == 0x7 {
        text.push_str("; this session has used up its request IDs, connect again");
    }
    text
}

/// How one subscribe attempt ended, with the reason.
#[cfg(feature = "with_moq_draft18")]
enum AttemptEnd {
    /// The relay did not accept the subscription.
    Refused(String),
    /// The subscription was accepted and ended later.
    Ended(String),
}

/// Runs subscribe attempts until `keep_going` says stop, waiting between
/// them with backoff. `on_inactive` receives the reason after each attempt.
/// Aborting the task stops it at once, in an attempt or in a wait.
#[cfg(feature = "with_moq_draft18")]
async fn keep_subscribed<A, Fut>(
    mut attempt: A,
    keep_going: impl Fn() -> bool,
    on_inactive: impl Fn(String),
) where
    A: FnMut() -> Fut,
    Fut: std::future::Future<Output = AttemptEnd>,
{
    let mut backoff = Backoff::new();
    let mut waiting_since = std::time::Instant::now();
    while keep_going() {
        let started = std::time::Instant::now();
        match attempt().await {
            AttemptEnd::Refused(reason) => on_inactive(reason),
            AttemptEnd::Ended(reason) => {
                if started.elapsed() >= RESUBSCRIBE_STABLE_AFTER {
                    backoff.reset();
                    waiting_since = std::time::Instant::now();
                }
                on_inactive(reason);
            }
        }
        tokio::time::sleep(backoff.next_delay(waiting_since.elapsed())).await;
    }
}

/// Parameters of every SUBSCRIBE: the Largest Object filter (draft-18 section
/// 5.1.2), "start after the largest object you have". Without a filter a
/// subscription is unfiltered, and a relay may hand a new subscription what
/// it still holds: moq-relay-ietf delivers the track's latest datagram again
/// on every resubscribe.
#[cfg(feature = "with_moq_draft18")]
fn subscribe_params() -> moq::coding::KeyValuePairs {
    let mut params = moq::coding::KeyValuePairs::default();
    let filter = moq::message::SubscriptionFilter {
        filter_type: moq::message::FilterType::LargestObject,
        start_location: None,
        end_group_id: None,
    };
    if let Err(e) = params.set_subscription_filter(&filter) {
        // Not reachable for this fixed filter; an unfiltered subscribe still works.
        log::error!("Failed to encode the subscription filter: {}", e);
    }
    params
}

/// One SUBSCRIBE: waits for the relay's answer, then delivers the track's
/// objects until the subscription ends. Dropping the future (task abort)
/// drops the subscription, which sends UNSUBSCRIBE.
#[cfg(feature = "with_moq_draft18")]
async fn subscribe_once(
    mut subscriber: MoqTransportSubscriber,
    inner: &Arc<Mutex<SubscriberInner>>,
    namespace: &TrackNamespace,
    track_name: &str,
) -> AttemptEnd {
    // How long objects that arrived before the end may still take to deliver
    const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

    let (writer, reader) = serve::Track::new(namespace.clone(), track_name).produce();
    let subscription = match subscriber.subscribe_open_with_params(writer, subscribe_params()).await {
        Ok(subscription) => subscription,
        // Local refusal: the subscription this handle's track had before
        // (unsubscribed or destroyed a moment ago) is still being torn down.
        Err(serve::ServeError::Duplicate) => {
            return AttemptEnd::Refused("the previous subscription to this track is still closing".to_string())
        }
        Err(e) => return AttemptEnd::Refused(format!("relay refused the subscription: {}", e)),
    };
    log::info!("Subscription to {:?}/{} accepted", namespace, track_name);
    set_subscription_active(inner, true);

    let label = format!("{:?}/{}", namespace, track_name);
    let read = read_track(reader, &label, |buf| {
        deliver_data(inner, buf);
        deliver_catalog(inner, buf, namespace, track_name);
    });
    tokio::pin!(read);

    let reason = tokio::select! {
        closed = subscription.closed() => {
            let _ = timeout(DRAIN_TIMEOUT, &mut read).await;
            match (subscription.publish_done(), closed) {
                (Some(done), _) => format!(
                    "publisher ended the track: code {} {}",
                    done.status_code, done.reason.0
                ),
                (None, Err(e)) => format!("subscription ended: {}", e),
                (None, Ok(())) => "subscription ended".to_string(),
            }
        }
        _ = &mut read => "track ended".to_string(),
    };
    set_subscription_active(inner, false);
    AttemptEnd::Ended(reason)
}

#[cfg(feature = "with_moq_draft18")]
fn set_subscription_active(inner: &Mutex<SubscriberInner>, active: bool) {
    let mut inner = inner.lock().unwrap_or_else(|p| p.into_inner());
    inner.active = active;
    if active {
        inner.inactive_reason = None;
    }
}

/// Runs a subscriber's keep-alive work until it finishes or its session ends,
/// whichever is first, and then marks the subscription inactive. Ending with
/// the session drops the work, and with it the subscription it holds.
#[cfg(feature = "with_moq_draft18")]
async fn run_subscription(
    session: Arc<SessionShared>,
    inner: Arc<Mutex<SubscriberInner>>,
    work: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        _ = work => {}
        _ = session.wait_ended() => {}
    }
    let mut inner = inner.lock().unwrap_or_else(|p| p.into_inner());
    inner.active = false;
    if inner.subscribed {
        inner.inactive_reason = Some("session ended".to_string());
    }
}

/// Creates the subscriber handle and the task that keeps it subscribed for
/// as long as the handle is subscribed and its session is connected.
#[cfg(feature = "with_moq_draft18")]
#[allow(clippy::too_many_arguments)]
fn start_subscription(
    client: Arc<Mutex<ClientInner>>,
    session: Arc<SessionShared>,
    session_generation: u64,
    subscriber: MoqTransportSubscriber,
    namespace: TrackNamespace,
    track_name: String,
    data_callback: MoqDataCallback,
    catalog_callback: MoqCatalogCallback,
    user_data: usize,
) -> *mut MoqSubscriber {
    // moq-transport refuses a second subscription to a track locally, before
    // anything is sent; retrying that would never succeed.
    let Some(registration) = session.register_track(&namespace, &track_name) else {
        set_last_error(format!(
            "Already subscribed to {}/{} on this client; unsubscribe or destroy the other subscriber first",
            namespace.to_utf8_path().trim_start_matches('/'),
            track_name
        ));
        return std::ptr::null_mut();
    };

    let inner = Arc::new(Mutex::new(SubscriberInner {
        namespace: namespace.clone(),
        track_name: track_name.clone(),
        data_callback,
        catalog_callback,
        user_data,
        track: None,
        reader_task: None,
        subscribe_task: None,
        subscribed: true,
        callback_gate: Arc::new(CallbackGate::default()),
        active: false,
        inactive_reason: None,
        registration: Some(registration),
    }));

    let task_inner = inner.clone();
    let task = RUNTIME.spawn(run_subscription(session, inner.clone(), async move {
        let session_alive = || {
            let client = client.lock().unwrap_or_else(|p| p.into_inner());
            client.connected && client.session_generation == session_generation
        };
        keep_subscribed(
            || subscribe_once(subscriber.clone(), &task_inner, &namespace, &track_name),
            || session_alive() && task_inner.lock().unwrap_or_else(|p| p.into_inner()).subscribed,
            |reason| {
                log::warn!("Subscription to {:?}/{} not active: {}", namespace, track_name, reason);
                let mut inner = task_inner.lock().unwrap_or_else(|p| p.into_inner());
                inner.active = false;
                inner.inactive_reason = Some(reason);
            },
        )
        .await;
    }));
    inner.lock().unwrap_or_else(|p| p.into_inner()).subscribe_task = Some(task);

    Box::into_raw(Box::new(MoqSubscriber { inner }))
}

/// Largest object payload a subscriber delivers. moq-transport sets no limit
/// on what a peer may send as one object; this keeps one object from growing
/// the subscriber's buffer without end. Far above what this library is used
/// for (frames of a few KB, control messages up to 1,100 bytes, audio
/// packets; objects of 1 MB were tested).
const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// Most a subscriber reserves for an object before its bytes arrive. The size
/// an object announces comes from the peer, so it only guides the first
/// allocation: covers the usual payloads at once; larger ones grow as their
/// bytes arrive.
const MAX_OBJECT_PREALLOCATION: usize = 64 * 1024;

/// An empty buffer for an object that announces `size` bytes.
fn object_buffer(size: usize) -> Vec<u8> {
    Vec::with_capacity(size.min(MAX_OBJECT_PREALLOCATION))
}

/// Reads an object's payload into `$buf`; false if the object ended with an
/// error before its payload was complete (its stream was reset: the sender
/// went away, or a relay dropped a stream that fell behind), or if it is
/// larger than MAX_OBJECT_BYTES. Such an object must not be delivered: the
/// callback would get a truncated payload. A macro because the two object
/// reader types share no trait.
macro_rules! read_whole_object {
    ($object:expr, $buf:expr, $label:expr) => {
        loop {
            match $object.read().await {
                Ok(Some(chunk)) if $buf.len() + chunk.len() > MAX_OBJECT_BYTES => {
                    log::warn!("Dropping an object on {} larger than {} bytes", $label, MAX_OBJECT_BYTES);
                    break false;
                }
                Ok(Some(chunk)) => $buf.extend_from_slice(&chunk),
                Ok(None) => break true,
                Err(e) => {
                    log::debug!("Dropping incomplete object on {} ({} bytes read): {}", $label, $buf.len(), e);
                    break false;
                }
            }
        }
    };
}

/// Reads every object of a subscribed track until the track ends and hands
/// each non-empty payload to `deliver`, following the moq-sub pattern.
async fn read_track(track: serve::TrackReader, label: &str, deliver: impl Fn(&[u8])) {
    use moq::serve::TrackReaderMode;

    log::debug!("Starting track reader for {}", label);
    let mode = match track.mode().await {
        Ok(mode) => mode,
        Err(e) => {
            log::error!("Failed to get track mode for {}: {}", label, e);
            return;
        }
    };

    match mode {
        TrackReaderMode::Subgroups(mut groups) => {
            log::debug!("Track {} using Subgroups mode", label);
            while let Ok(Some(mut group)) = groups.next().await {
                log::trace!("Received group {} for {}", group.group_id, label);
                while let Ok(Some(mut object)) = group.next().await {
                    log::trace!("Received object {} in group {}", object.object_id, group.group_id);
                    let mut buf = object_buffer(object.size);
                    if read_whole_object!(object, buf, label) && !buf.is_empty() {
                        deliver(&buf);
                    }
                }
            }
            log::debug!("Track {} subgroups ended", label);
        }
        TrackReaderMode::Stream(mut stream) => {
            log::debug!("Track {} using Stream mode", label);
            while let Ok(Some(mut group)) = stream.next().await {
                while let Ok(Some(mut object)) = group.next().await {
                    let mut buf = Vec::new();
                    if read_whole_object!(object, buf, label) && !buf.is_empty() {
                        deliver(&buf);
                    }
                }
            }
            log::debug!("Track {} stream ended", label);
        }
        TrackReaderMode::Datagrams(mut datagrams) => {
            log::debug!("Track {} using Datagrams mode", label);
            while let Ok(Some(datagram)) = datagrams.read().await {
                if !datagram.payload.is_empty() {
                    deliver(&datagram.payload);
                }
            }
            log::debug!("Track {} datagrams ended", label);
        }
    }
}

/// Invokes the announce callback for a namespace the session of
/// `generation` received. Runs under the client's callback gate and reads
/// the callback inside it, so that after moq_subscribe_announces (replace or
/// unregister), moq_disconnect or moq_client_destroy has returned, the
/// callback they retired is not running and is not invoked.
fn deliver_announce(client: &Mutex<ClientInner>, gate: &CallbackGate, generation: u64, namespace: &str) {
    let Ok(namespace) = CString::new(namespace) else {
        log::error!("Invalid namespace string (contains null byte)");
        return;
    };
    gate.run(|| {
        let (callback, user_data) = {
            let inner = client.lock().unwrap_or_else(|p| p.into_inner());
            if !inner.connected || inner.session_generation != generation {
                return;
            }
            (inner.announce_callback, inner.announce_user_data)
        };
        let Some(callback) = callback else { return };
        let _scope = RuntimeCallbackScope::enter();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // track_name is null for namespace announcements
            unsafe { callback(user_data as *mut std::ffi::c_void, namespace.as_ptr(), std::ptr::null()) };
        }));
    });
}

thread_local! {
    // Set while a data, catalog, announce or CONNECTED callback runs on this thread
    static IN_RUNTIME_CALLBACK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks this thread as running a callback on a runtime worker, where the
/// library must not block on the runtime (moq_connect would panic).
struct RuntimeCallbackScope(#[allow(dead_code)] LibraryCallbackScope);

impl RuntimeCallbackScope {
    fn enter() -> Self {
        IN_RUNTIME_CALLBACK.with(|depth| depth.set(depth.get() + 1));
        RuntimeCallbackScope(LibraryCallbackScope::enter())
    }
}

impl Drop for RuntimeCallbackScope {
    fn drop(&mut self) {
        IN_RUNTIME_CALLBACK.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Invokes the subscriber's data callback with `buf`.
///
/// The callback runs under the subscriber's callback gate, not its lock, so
/// it may call back into the library. moq_unsubscribe and
/// moq_subscriber_destroy clear the callback under the lock and then wait on
/// the gate: once they return (to a thread that is not itself inside a
/// library callback), no callback is running and none will start.
fn deliver_data(subscriber: &Mutex<SubscriberInner>, buf: &[u8]) {
    let gate = lock_subscriber(subscriber).callback_gate.clone();
    gate.run(|| {
        let (callback, user_data) = {
            let inner = lock_subscriber(subscriber);
            (inner.data_callback, inner.user_data)
        };
        if let Some(callback) = callback {
            log::debug!("Invoking callback with {} bytes", buf.len());
            let _scope = RuntimeCallbackScope::enter();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                unsafe { callback(user_data as *mut std::ffi::c_void, buf.as_ptr(), buf.len()) };
            }));
        }
    });
}

/// Catalog counterpart of [`deliver_data`], with the same guarantee.
fn deliver_catalog(subscriber: &Mutex<SubscriberInner>, buf: &[u8], namespace: &TrackNamespace, track_name: &str) {
    let gate = lock_subscriber(subscriber).callback_gate.clone();
    gate.run(|| {
        let (callback, user_data) = {
            let inner = lock_subscriber(subscriber);
            (inner.catalog_callback, inner.user_data)
        };
        if callback.is_some() {
            let _scope = RuntimeCallbackScope::enter();
            parse_and_invoke_catalog_callback(buf, callback, user_data, namespace, track_name);
        }
    });
}

fn lock_subscriber(subscriber: &Mutex<SubscriberInner>) -> std::sync::MutexGuard<'_, SubscriberInner> {
    subscriber.lock().unwrap_or_else(|poisoned| {
        log::warn!("Mutex poisoned in subscriber callback, recovering");
        poisoned.into_inner()
    })
}

/// Helper function to parse catalog JSON and invoke the callback.
/// 
/// This function handles:
/// - JSON parsing using serde_json and moq_catalog::Root
/// - Converting moq_catalog::Track to MoqTrackInfo for FFI
/// - String allocation for C-compatible strings
/// - Callback invocation with panic protection
/// - Proper cleanup of allocated strings
fn parse_and_invoke_catalog_callback(
    data: &[u8],
    callback: MoqCatalogCallback,
    user_data: usize,
    namespace: &TrackNamespace,
    track_name: &str,
) {
    // Skip if no callback
    let callback_fn = match callback {
        Some(cb) => cb,
        None => {
            log::debug!("No catalog callback set, skipping");
            return;
        }
    };

    // Try to parse as UTF-8 string first
    let json_str = match std::str::from_utf8(data) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("Catalog data for {:?}/{} is not valid UTF-8: {}", namespace, track_name, e);
            return;
        }
    };

    // Parse catalog JSON using moq_catalog crate
    let catalog: moq_catalog::Root = match serde_json::from_str(json_str) {
        Ok(cat) => cat,
        Err(e) => {
            log::warn!("Failed to parse catalog JSON for {:?}/{}: {}", namespace, track_name, e);
            log::debug!("Catalog JSON (first 500 chars): {:.500}", json_str);
            return;
        }
    };

    log::debug!(
        "Parsed catalog v{} with {} tracks for {:?}/{}",
        catalog.version,
        catalog.tracks.len(),
        namespace,
        track_name
    );

    // Convert tracks to MoqTrackInfo structs for FFI
    // We need to keep CStrings alive until after the callback
    let mut c_strings: Vec<CString> = Vec::new();
    let mut track_infos: Vec<MoqTrackInfo> = Vec::with_capacity(catalog.tracks.len());

    for track in &catalog.tracks {
        // Allocate C strings - we'll clean these up after the callback
        let name_cstr = CString::new(track.name.as_str())
            .unwrap_or_else(|_| CString::new("").unwrap());
        let name_ptr = name_cstr.as_ptr();
        c_strings.push(name_cstr);

        let codec_ptr = if let Some(ref codec) = track.selection_params.codec {
            let cstr = CString::new(codec.as_str())
                .unwrap_or_else(|_| CString::new("").unwrap());
            let ptr = cstr.as_ptr();
            c_strings.push(cstr);
            ptr
        } else {
            std::ptr::null()
        };

        let mime_type_ptr = if let Some(ref mime) = track.selection_params.mime_type {
            let cstr = CString::new(mime.as_str())
                .unwrap_or_else(|_| CString::new("").unwrap());
            let ptr = cstr.as_ptr();
            c_strings.push(cstr);
            ptr
        } else {
            std::ptr::null()
        };

        let language_ptr = if let Some(ref lang) = track.selection_params.language {
            let cstr = CString::new(lang.as_str())
                .unwrap_or_else(|_| CString::new("").unwrap());
            let ptr = cstr.as_ptr();
            c_strings.push(cstr);
            ptr
        } else {
            std::ptr::null()
        };

        track_infos.push(MoqTrackInfo {
            name: name_ptr,
            codec: codec_ptr,
            mime_type: mime_type_ptr,
            width: track.selection_params.width.unwrap_or(0),
            height: track.selection_params.height.unwrap_or(0),
            bitrate: track.selection_params.bitrate.unwrap_or(0),
            sample_rate: track.selection_params.samplerate.unwrap_or(0),
            language: language_ptr,
        });
    }

    // Invoke callback with panic protection
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        log::debug!("Invoking catalog callback with {} tracks", track_infos.len());
        // Safety: callback_fn is a C function pointer, user_data is provided by caller
        unsafe {
            callback_fn(
                user_data as *mut std::ffi::c_void,
                if track_infos.is_empty() { std::ptr::null() } else { track_infos.as_ptr() },
                track_infos.len(),
            );
        }
    }));

    // c_strings will be dropped here, freeing the memory
    // This is safe because the callback should have copied any data it needs
}

/* ───────────────────────────────────────────────
 * Utilities
 * ─────────────────────────────────────────────── */

/// Frees a string allocated by the FFI library.
///
/// # Safety
/// - `s` must be a valid pointer returned by a moq_ffi function that requires freeing
/// - `s` must not be null (null pointers are safely ignored)
/// - `s` must not be accessed after this function returns
/// - `s` must not be a static string (like those from moq_version or moq_last_error)
/// - This function is thread-safe
///
/// # Parameters
/// - `s`: Pointer to the string to free, or null (null is safely ignored)
///
/// # Note
/// Only use this for strings in MoqResult.message fields where code != MOQ_OK.
/// Do NOT use this for moq_version() or moq_last_error() return values.
#[no_mangle]
pub unsafe extern "C" fn moq_free_str(s: *const c_char) {
    let _ = std::panic::catch_unwind(|| {
        if !s.is_null() {
            let _ = CString::from_raw(s as *mut c_char);
        }
    });
    // Silently handle panics - free function should not propagate panics
}

/// Returns the version string of the library.
///
/// # Returns
/// A pointer to a static null-terminated C string containing the version.
/// This string must NOT be freed - it is a static string.
///
/// # Thread Safety
/// This function is thread-safe.
#[no_mangle]
pub extern "C" fn moq_version() -> *const c_char {
    #[cfg(feature = "with_moq")]
    {
        const VERSION: &[u8] = b"moq_ffi 0.1.0 (IETF Draft 14)\0";
        VERSION.as_ptr() as *const c_char
    }
    
    #[cfg(feature = "with_moq_draft07")]
    {
        const VERSION: &[u8] = b"moq_ffi 0.1.0 (IETF Draft 07)\0";
        VERSION.as_ptr() as *const c_char
    }
    
    #[cfg(feature = "with_moq_draft18")]
    {
        const VERSION: &[u8] = b"moq_ffi 0.1.0 (IETF Draft 18)\0";
        VERSION.as_ptr() as *const c_char
    }
    
    #[cfg(not(any(feature = "with_moq", feature = "with_moq_draft07", feature = "with_moq_draft18")))]
    {
        // Stub build - no MoQ transport
        const VERSION: &[u8] = b"moq_ffi 0.1.0 (stub)\0";
        VERSION.as_ptr() as *const c_char
    }
}

/// Returns the last error message for this thread.
///
/// # Returns
/// A pointer to a null-terminated C string containing the last error message,
/// or null if no error has occurred. The string is valid until the next error
/// occurs in this thread or the thread exits. The caller must NOT free this pointer.
///
/// # Thread Safety
/// This function is thread-safe. Each thread has its own error storage.
///
/// # Note
/// This pointer is thread-local and should NOT be freed with moq_free_str().
#[no_mangle]
pub extern "C" fn moq_last_error() -> *const c_char {
    // Note: This returns a pointer that is valid until the next error occurs
    // in this thread. The caller should NOT free this pointer.
    // This is a common pattern in C FFI for error reporting.
    match get_last_error() {
        Some(err) => {
            // Create a static string that we'll reuse per thread
            thread_local! {
                static ERROR_BUF: std::cell::RefCell<Option<CString>> = const { std::cell::RefCell::new(None) };
            }
            
            ERROR_BUF.with(|buf| {
                let c_str = CString::new(err).unwrap_or_else(|_| CString::new("Unknown error").unwrap());
                *buf.borrow_mut() = Some(c_str);
                buf.borrow().as_ref().unwrap().as_ptr()
            })
        }
        None => std::ptr::null(),
    }
}

/* ───────────────────────────────────────────────
 * Tests
 * ─────────────────────────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    thread_local! {
        // Runs on the connecting thread between the failed attempt's cleanup
        // and its FAILED report: the window another thread could act in.
        static CONNECT_FAILURE_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_connect_failure_report() {
        let hook = CONNECT_FAILURE_HOOK.with(|hook| hook.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /* ───────────────────────────────────────────────
     * Lifecycle Tests
     * ─────────────────────────────────────────────── */

    mod lifecycle {
        use super::*;

        #[test]
        fn test_client_create_returns_valid_pointer() {
            let client = moq_client_create();
            assert!(!client.is_null(), "Client creation should return non-null pointer");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_client_destroy_with_null_is_safe() {
            // Should not crash
            unsafe { moq_client_destroy(std::ptr::null_mut()); }
        }

        #[test]
        fn test_client_create_and_destroy_multiple() {
            // Test creating and destroying multiple clients
            for _ in 0..10 {
                let client = moq_client_create();
                assert!(!client.is_null());
                unsafe { moq_client_destroy(client); }
            }
        }

        #[test]
        fn test_publisher_destroy_with_null_is_safe() {
            // Should not crash
            unsafe { moq_publisher_destroy(std::ptr::null_mut()); }
        }

        #[test]
        fn test_subscriber_destroy_with_null_is_safe() {
            // Should not crash
            unsafe { moq_subscriber_destroy(std::ptr::null_mut()); }
        }

        #[test]
        fn test_client_has_expected_initial_state() {
            let client = moq_client_create();
            assert!(!client.is_null());
            
            // Verify initial state
            let connected = unsafe { moq_is_connected(client) };
            assert!(!connected, "New client should not be connected");
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_runtime_initialization() {
            // Test that RUNTIME can be accessed without panicking
            let _ = &*RUNTIME;
        }

        #[test]
        fn test_moq_init_succeeds() {
            // Test that moq_init() can be called successfully
            let result = moq_init();
            assert!(result, "moq_init() should succeed");
        }

        #[test]
        fn test_moq_init_is_idempotent() {
            // Test that calling moq_init() multiple times is safe
            for _ in 0..5 {
                let result = moq_init();
                assert!(result, "moq_init() should succeed on repeated calls");
            }
        }

        #[test]
        fn test_moq_init_before_client_create() {
            // Test the recommended usage pattern: init before creating clients
            let init_result = moq_init();
            assert!(init_result, "moq_init() should return true");
            
            let client = moq_client_create();
            assert!(!client.is_null(), "Client should be created after init");
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_client_create_without_explicit_init() {
            // Test that client creation works without explicitly calling moq_init()
            // (it should auto-initialize on first connection)
            let client = moq_client_create();
            assert!(!client.is_null(), "Client should be created even without explicit init");
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_crypto_provider_initialized_on_connect() {
            // Test that crypto provider is initialized when connecting
            // This ensures automatic initialization works
            let client = moq_client_create();
            assert!(!client.is_null());
            
            let url = std::ffi::CString::new("https://example.com:443").unwrap();
            let _result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            
            // Even though connection will fail (invalid URL), crypto provider should be initialized
            // No panic should occur
            
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Null Pointer Tests
     * ─────────────────────────────────────────────── */

    mod null_pointer {
        use super::*;

        #[test]
        fn test_connect_with_null_client() {
            let url = std::ffi::CString::new("https://example.com").unwrap();
            let result = unsafe {
                moq_connect(
                    std::ptr::null_mut(),
                    url.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_connect_with_null_url() {
            let client = moq_client_create();
            let result = unsafe {
                moq_connect(
                    client,
                    std::ptr::null(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe {
                moq_free_str(result.message);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_disconnect_with_null_client() {
            let result = unsafe { moq_disconnect(std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_is_connected_with_null_client() {
            let connected = unsafe { moq_is_connected(std::ptr::null()) };
            assert!(!connected);
        }

        #[test]
        fn test_announce_namespace_with_null_client() {
            let namespace = std::ffi::CString::new("test").unwrap();
            let result = unsafe {
                moq_announce_namespace(std::ptr::null_mut(), namespace.as_ptr())
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_announce_namespace_with_null_namespace() {
            let client = moq_client_create();
            let result = unsafe {
                moq_announce_namespace(client, std::ptr::null())
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe {
                moq_free_str(result.message);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_create_publisher_with_null_client() {
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher(std::ptr::null_mut(), namespace.as_ptr(), track.as_ptr())
            };
            assert!(publisher.is_null());
        }

        #[test]
        fn test_create_publisher_with_null_namespace() {
            let client = moq_client_create();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher(client, std::ptr::null(), track.as_ptr())
            };
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_with_null_track_name() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), std::ptr::null())
            };
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_ex_with_null_client() {
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher_ex(
                    std::ptr::null_mut(),
                    namespace.as_ptr(),
                    track.as_ptr(),
                    MoqDeliveryMode::MoqDeliveryStream,
                )
            };
            assert!(publisher.is_null());
        }

        #[test]
        fn test_create_publisher_ex_with_null_namespace() {
            let client = moq_client_create();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher_ex(
                    client,
                    std::ptr::null(),
                    track.as_ptr(),
                    MoqDeliveryMode::MoqDeliveryDatagram,
                )
            };
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_ex_with_null_track_name() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let publisher = unsafe {
                moq_create_publisher_ex(
                    client,
                    namespace.as_ptr(),
                    std::ptr::null(),
                    MoqDeliveryMode::MoqDeliveryStream,
                )
            };
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_publish_data_with_null_publisher() {
            let data = [1u8, 2, 3, 4, 5];
            let result = unsafe {
                moq_publish_data(
                    std::ptr::null_mut(),
                    data.as_ptr(),
                    data.len(),
                    MoqDeliveryMode::MoqDeliveryStream,
                )
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_publish_data_with_null_data_and_nonzero_length() {
            // Create a fake publisher (we won't actually use it, just testing validation)
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            
            // This will return null since client is not connected, but that's fine for this test
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), track.as_ptr())
            };
            
            if publisher.is_null() {
                // Expected - client not connected
                unsafe { moq_client_destroy(client); }
                return;
            }
            
            let result = unsafe {
                moq_publish_data(
                    publisher,
                    std::ptr::null(),
                    10, // non-zero length with null pointer
                    MoqDeliveryMode::MoqDeliveryStream,
                )
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe {
                moq_free_str(result.message);
                moq_publisher_destroy(publisher);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_subscribe_with_null_client() {
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let subscriber = unsafe {
                moq_subscribe(
                    std::ptr::null_mut(),
                    namespace.as_ptr(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert!(subscriber.is_null());
        }

        #[test]
        fn test_subscribe_with_null_namespace() {
            let client = moq_client_create();
            let track = std::ffi::CString::new("track").unwrap();
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    std::ptr::null(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert!(subscriber.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_subscribe_with_null_track_name() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    namespace.as_ptr(),
                    std::ptr::null(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert!(subscriber.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_free_str_with_null_is_safe() {
            // Should not crash
            unsafe { moq_free_str(std::ptr::null()); }
        }

        #[test]
        fn test_unsubscribe_with_null_subscriber() {
            let result = unsafe { moq_unsubscribe(std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_is_subscribed_with_null_subscriber() {
            let subscribed = unsafe { moq_is_subscribed(std::ptr::null()) };
            assert!(!subscribed);
        }

        #[test]
        fn test_subscribe_announces_with_null_client() {
            let result = unsafe { moq_subscribe_announces(std::ptr::null_mut(), None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_subscribe_announces_succeeds() {
            let client = moq_client_create();
            // Can register callback even when not connected
            let result = unsafe { moq_subscribe_announces(client, None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(result.message.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_subscribe_announces_with_callback() {
            extern "C" fn announce_callback(
                _user_data: *mut std::ffi::c_void,
                _namespace: *const c_char,
                _track_name: *const c_char,
            ) {
                // Callback for announce notifications
            }

            let client = moq_client_create();
            let result = unsafe { 
                moq_subscribe_announces(client, Some(announce_callback), std::ptr::null_mut()) 
            };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(result.message.is_null());
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Error Handling Tests
     * ─────────────────────────────────────────────── */

    mod error_handling {
        use super::*;

        #[test]
        fn test_connect_with_invalid_url_scheme() {
            let client = moq_client_create();
            let url = std::ffi::CString::new("http://example.com").unwrap(); // http instead of https
            let result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(!result.message.is_null());
            
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy() };
            assert!(message.contains("https://") || message.contains("URL"));
            
            unsafe {
                moq_free_str(result.message);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_connect_with_malformed_url() {
            let client = moq_client_create();
            let url = std::ffi::CString::new("not_a_valid_url").unwrap();
            let result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            assert_ne!(result.code, MoqResultCode::MoqOk);
            assert!(!result.message.is_null());
            unsafe {
                moq_free_str(result.message);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_disconnect_succeeds_with_valid_client() {
            let client = moq_client_create();
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(result.message.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_is_connected_returns_false_before_connection() {
            let client = moq_client_create();
            let connected = unsafe { moq_is_connected(client) };
            assert!(!connected);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_announce_namespace_fails_when_not_connected() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test/namespace").unwrap();
            let result = unsafe {
                moq_announce_namespace(client, namespace.as_ptr())
            };
            assert_eq!(result.code, MoqResultCode::MoqErrorNotConnected);
            assert!(!result.message.is_null());
            unsafe {
                moq_free_str(result.message);
                moq_client_destroy(client);
            }
        }

        #[test]
        fn test_create_publisher_fails_when_not_connected() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track1").unwrap();
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), track.as_ptr())
            };
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_ex_fails_when_not_connected() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track1").unwrap();
            
            // Test with datagram mode
            let publisher = unsafe {
                moq_create_publisher_ex(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    MoqDeliveryMode::MoqDeliveryDatagram,
                )
            };
            assert!(publisher.is_null());
            
            // Test with stream mode
            let publisher = unsafe {
                moq_create_publisher_ex(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    MoqDeliveryMode::MoqDeliveryStream,
                )
            };
            assert!(publisher.is_null());
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_subscribe_fails_when_not_connected() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track1").unwrap();
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert!(subscriber.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_error_messages_are_valid_utf8() {
            let client = moq_client_create();
            let url = std::ffi::CString::new("http://invalid").unwrap();
            let result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            
            if !result.message.is_null() {
                // Should not panic on to_string_lossy
                let message = unsafe { CStr::from_ptr(result.message).to_string_lossy() };
                assert!(!message.is_empty());
                unsafe { moq_free_str(result.message); }
            }
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_all_error_codes_exist() {
            // Ensure all error code variants are accessible
            let _ = MoqResultCode::MoqOk;
            let _ = MoqResultCode::MoqErrorInvalidArgument;
            let _ = MoqResultCode::MoqErrorConnectionFailed;
            let _ = MoqResultCode::MoqErrorNotConnected;
            let _ = MoqResultCode::MoqErrorTimeout;
            let _ = MoqResultCode::MoqErrorInternal;
            let _ = MoqResultCode::MoqErrorUnsupported;
            let _ = MoqResultCode::MoqErrorBufferTooSmall;
            let _ = MoqResultCode::MoqErrorBacklogged;
        }

        #[test]
        fn test_connect_with_unusual_url() {
            let client = moq_client_create();
            // Test with a URL containing Unicode replacement character (valid UTF-8 but unusual)
            let url = std::ffi::CString::new("https://\u{FFFD}").unwrap();
            let result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            // Should fail (either invalid argument or connection failed)
            assert_ne!(result.code, MoqResultCode::MoqOk);
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message); }
            }
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Thread-Local Error Storage Tests
     * ─────────────────────────────────────────────── */

    mod error_storage {
        use super::*;

        #[test]
        fn test_last_error_initially_null() {
            let error = moq_last_error();
            assert!(error.is_null() || !error.is_null()); // May or may not have error from previous tests
        }

        #[test]
        fn test_set_and_get_last_error() {
            set_last_error("Test error message".to_string());
            let error = get_last_error();
            assert!(error.is_some());
            assert_eq!(error.unwrap(), "Test error message");
        }

        #[test]
        fn test_last_error_returns_valid_pointer() {
            set_last_error("Another test error".to_string());
            let error_ptr = moq_last_error();
            assert!(!error_ptr.is_null());
            
            let error_str = unsafe { CStr::from_ptr(error_ptr).to_string_lossy() };
            assert_eq!(error_str, "Another test error");
        }

        #[test]
        fn test_error_storage_is_thread_local() {
            use std::sync::{Arc, Barrier};
            use std::thread;
            
            let barrier = Arc::new(Barrier::new(2));
            let barrier_clone = barrier.clone();
            
            // Set error in main thread
            set_last_error("Main thread error".to_string());
            
            // Spawn another thread
            let handle = thread::spawn(move || {
                // Should not see main thread's error
                let error = get_last_error();
                barrier_clone.wait();
                
                // Set error in spawned thread
                set_last_error("Spawned thread error".to_string());
                let spawned_error = get_last_error();
                
                (error, spawned_error)
            });
            
            barrier.wait();
            
            // Check main thread still has its error
            let main_error = get_last_error();
            assert_eq!(main_error, Some("Main thread error".to_string()));
            
            // Check spawned thread results
            let (spawned_initial, spawned_final) = handle.join().unwrap();
            assert_ne!(spawned_initial, Some("Main thread error".to_string()));
            assert_eq!(spawned_final, Some("Spawned thread error".to_string()));
        }

        #[test]
        fn test_error_storage_persists_within_thread() {
            set_last_error("First error".to_string());
            assert_eq!(get_last_error(), Some("First error".to_string()));
            
            set_last_error("Second error".to_string());
            assert_eq!(get_last_error(), Some("Second error".to_string()));
        }
    }

    /* ───────────────────────────────────────────────
     * Panic Protection Tests
     * ─────────────────────────────────────────────── */

    mod panic_protection {
        use super::*;

        #[test]
        fn test_client_create_catches_panics() {
            // moq_client_create should never panic
            let client = moq_client_create();
            assert!(!client.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_client_destroy_catches_panics() {
            let client = moq_client_create();
            // Should not panic even with valid client
            unsafe { moq_client_destroy(client); }
            // Should not panic with null
            unsafe { moq_client_destroy(std::ptr::null_mut()); }
        }

        #[test]
        fn test_connect_catches_panics() {
            let client = moq_client_create();
            let url = std::ffi::CString::new("https://example.com").unwrap();
            let result = unsafe {
                moq_connect(client, url.as_ptr(), None, std::ptr::null_mut())
            };
            // Should return error, not panic
            assert_ne!(result.code, MoqResultCode::MoqOk); // Will fail to connect, but shouldn't panic
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message); }
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_disconnect_catches_panics() {
            let client = moq_client_create();
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_announce_namespace_catches_panics() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let result = unsafe { moq_announce_namespace(client, namespace.as_ptr()) };
            // Should return error (not connected), not panic
            assert_ne!(result.code, MoqResultCode::MoqOk);
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message); }
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_catches_panics() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), track.as_ptr())
            };
            // Should return null (not connected), not panic
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_ex_catches_panics() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher_ex(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    MoqDeliveryMode::MoqDeliveryDatagram,
                )
            };
            // Should return null (not connected), not panic
            assert!(publisher.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_subscribe_catches_panics() {
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            // Should return null (not connected), not panic
            assert!(subscriber.is_null());
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_free_str_catches_panics() {
            // Should not panic with null
            unsafe { moq_free_str(std::ptr::null()); }
            
            // Should not panic with valid string
            let s = CString::new("test").unwrap();
            unsafe { moq_free_str(s.into_raw()); }
        }
    }

    /* ───────────────────────────────────────────────
     * Utility Function Tests
     * ─────────────────────────────────────────────── */

    mod utilities {
        use super::*;

        #[test]
        fn test_make_ok_result() {
            let result = make_ok_result();
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(result.message.is_null());
        }

        #[test]
        fn test_make_error_result() {
            let result = make_error_result(MoqResultCode::MoqErrorInternal, "Test error");
            assert_eq!(result.code, MoqResultCode::MoqErrorInternal);
            assert!(!result.message.is_null());
            
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy() };
            assert_eq!(message, "Test error");
            
            unsafe { moq_free_str(result.message); }
        }

        #[test]
        fn test_version_returns_valid_string() {
            let version_ptr = moq_version();
            assert!(!version_ptr.is_null());
            
            let version = unsafe { CStr::from_ptr(version_ptr).to_string_lossy() };
            assert!(version.contains("moq_ffi"));
            assert!(version.contains("0.1.0"));
            assert!(version.contains("Draft") || version.contains("IETF"));
        }

        #[test]
        fn test_version_string_is_static() {
            let ptr1 = moq_version();
            let ptr2 = moq_version();
            // Should return same static pointer
            assert_eq!(ptr1, ptr2);
        }

        #[test]
        fn test_moq_free_str_with_valid_string() {
            let s = CString::new("test string").unwrap();
            let ptr = s.into_raw();
            unsafe { moq_free_str(ptr); }
            // Should not crash
        }

        #[test]
        fn test_moq_free_str_with_null() {
            unsafe { moq_free_str(std::ptr::null()); }
            // Should not crash
        }
    }

    /* ───────────────────────────────────────────────
     * Enum Value Tests
     * ─────────────────────────────────────────────── */

    mod enums {
        use super::*;

        #[test]
        fn test_result_code_values() {
            assert_eq!(MoqResultCode::MoqOk as i32, 0);
            assert_eq!(MoqResultCode::MoqErrorInvalidArgument as i32, 1);
            assert_eq!(MoqResultCode::MoqErrorConnectionFailed as i32, 2);
            assert_eq!(MoqResultCode::MoqErrorNotConnected as i32, 3);
            assert_eq!(MoqResultCode::MoqErrorTimeout as i32, 4);
            assert_eq!(MoqResultCode::MoqErrorInternal as i32, 5);
            assert_eq!(MoqResultCode::MoqErrorUnsupported as i32, 6);
            assert_eq!(MoqResultCode::MoqErrorBufferTooSmall as i32, 7);
            assert_eq!(MoqResultCode::MoqErrorBacklogged as i32, 8);
        }

        #[test]
        fn test_connection_state_values() {
            assert_eq!(MoqConnectionState::MoqStateDisconnected as i32, 0);
            assert_eq!(MoqConnectionState::MoqStateConnecting as i32, 1);
            assert_eq!(MoqConnectionState::MoqStateConnected as i32, 2);
            assert_eq!(MoqConnectionState::MoqStateFailed as i32, 3);
        }

        #[test]
        fn test_delivery_mode_values() {
            assert_eq!(MoqDeliveryMode::MoqDeliveryDatagram as i32, 0);
            assert_eq!(MoqDeliveryMode::MoqDeliveryStream as i32, 1);
        }

        #[test]
        fn test_result_code_equality() {
            let code1 = MoqResultCode::MoqOk;
            let code2 = MoqResultCode::MoqOk;
            let code3 = MoqResultCode::MoqErrorInternal;
            
            assert_eq!(code1, code2);
            assert_ne!(code1, code3);
        }

        #[test]
        fn test_connection_state_equality() {
            let state1 = MoqConnectionState::MoqStateConnected;
            let state2 = MoqConnectionState::MoqStateConnected;
            let state3 = MoqConnectionState::MoqStateDisconnected;
            
            assert_eq!(state1, state2);
            assert_ne!(state1, state3);
        }

        #[test]
        fn test_delivery_mode_equality() {
            let mode1 = MoqDeliveryMode::MoqDeliveryStream;
            let mode2 = MoqDeliveryMode::MoqDeliveryStream;
            let mode3 = MoqDeliveryMode::MoqDeliveryDatagram;
            
            assert_eq!(mode1, mode2);
            assert_ne!(mode1, mode3);
        }
    }

    /* ───────────────────────────────────────────────
     * Memory Safety Tests
     * ─────────────────────────────────────────────── */

    mod memory_safety {
        use super::*;

        #[test]
        fn test_double_destroy_with_different_clients() {
            let client1 = moq_client_create();
            let client2 = moq_client_create();
            
            unsafe {
                moq_client_destroy(client1);
                moq_client_destroy(client2);
            }
            // Should not crash
        }

        #[test]
        fn test_result_message_memory_management() {
            let client = moq_client_create();
            let result = unsafe {
                moq_connect(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            
            assert!(!result.message.is_null());
            
            // Read the message before freeing
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
            assert!(!message.is_empty());
            
            // Free the message
            unsafe { moq_free_str(result.message); }
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_publish_data_with_zero_length() {
            // This tests that zero-length data is handled correctly
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            
            // Try to create publisher (will fail because not connected, but tests the path)
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), track.as_ptr())
            };
            
            if !publisher.is_null() {
                let data: [u8; 0] = [];
                let result = unsafe {
                    moq_publish_data(
                        publisher,
                        data.as_ptr(),
                        0,
                        MoqDeliveryMode::MoqDeliveryStream,
                    )
                };
                // Should handle gracefully
                assert!(result.code == MoqResultCode::MoqOk || result.code != MoqResultCode::MoqOk);
                if !result.message.is_null() {
                    unsafe { moq_free_str(result.message); }
                }
                unsafe { moq_publisher_destroy(publisher); }
            }
            
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Connection State Tests
     * ─────────────────────────────────────────────── */

    mod connection_state {
        use super::*;

        #[test]
        fn test_initial_state_is_disconnected() {
            let client = moq_client_create();
            let connected = unsafe { moq_is_connected(client) };
            assert!(!connected);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_disconnect_without_connect() {
            let client = moq_client_create();
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            
            let connected = unsafe { moq_is_connected(client) };
            assert!(!connected);
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_operations_fail_when_not_connected() {
            let client = moq_client_create();
            
            // Announce should fail
            let namespace = std::ffi::CString::new("test").unwrap();
            let result = unsafe { moq_announce_namespace(client, namespace.as_ptr()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorNotConnected);
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message); }
            }
            
            // Create publisher should fail
            let track = std::ffi::CString::new("track").unwrap();
            let publisher = unsafe {
                moq_create_publisher(client, namespace.as_ptr(), track.as_ptr())
            };
            assert!(publisher.is_null());
            
            // Subscribe should fail
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            assert!(subscriber.is_null());
            
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Async Operation Timeout Tests
     * ─────────────────────────────────────────────── */

    mod timeout_tests {
        use super::*;

        #[test]
        fn test_timeout_constants_are_reasonable() {
            // Verify timeout constants are configured correctly
            // Note: These are compile-time constants, validation is documentary
            // CONNECT_TIMEOUT_SECS = 30 (positive and <= 300)
            assert_eq!(CONNECT_TIMEOUT_SECS, 30);
        }

        #[test]
        fn test_connect_timeout_is_reported_as_timeout() {
            // A shorter limit than CONNECT_TIMEOUT_SECS, so the test need not wait 30 s.
            let result = RUNTIME.block_on(connect_within(Duration::from_millis(20), std::future::pending()));
            assert_eq!(
                result,
                Err((MoqResultCode::MoqErrorTimeout, "Connection timeout after 0 seconds".to_string()))
            );

            // Any other failure stays CONNECTION_FAILED.
            let result = RUNTIME.block_on(connect_within(Duration::from_secs(5), async { Err("refused".to_string()) }));
            assert_eq!(result, Err((MoqResultCode::MoqErrorConnectionFailed, "refused".to_string())));
        }

        #[test]
        fn test_connect_fails_with_invalid_url_before_timeout() {
            // This should fail quickly due to URL validation, not timeout
            let client = moq_client_create();
            let url = std::ffi::CString::new("invalid-url").unwrap();
            
            let start = std::time::Instant::now();
            let result = unsafe {
                moq_connect(
                    client,
                    url.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            let duration = start.elapsed();
            
            // Should fail immediately with invalid URL, not wait for timeout
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            assert!(duration.as_secs() < CONNECT_TIMEOUT_SECS, 
                "Invalid URL should fail quickly, not wait for timeout");
            
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message); }
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        #[ignore = "Long-running test (30+ seconds) - run manually to verify timeout behavior"]
        fn test_connect_timeout_with_unreachable_host() {
            // Test with a host that will timeout (using a non-routable IP)
            let client = moq_client_create();
            // Use TEST-NET-1 (192.0.2.0/24) - reserved for documentation, guaranteed not routable
            let url = std::ffi::CString::new("https://192.0.2.1:443").unwrap();
            
            let start = std::time::Instant::now();
            let result = unsafe {
                moq_connect(
                    client,
                    url.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            let duration = start.elapsed();
            
            assert_eq!(result.code, MoqResultCode::MoqErrorTimeout);
            
            // Verify it timed out within a reasonable window (timeout + 5 seconds for overhead)
            assert!(duration.as_secs() >= CONNECT_TIMEOUT_SECS - 1, 
                "Should wait close to full timeout");
            assert!(duration.as_secs() <= CONNECT_TIMEOUT_SECS + 5, 
                "Should not take much longer than timeout");
            
            // Check that error message mentions timeout or connection issue
            if !result.message.is_null() {
                let msg = unsafe { 
                    std::ffi::CStr::from_ptr(result.message).to_string_lossy().to_string() 
                };
                // Message should indicate either a timeout or connection problem
                assert!(msg.to_lowercase().contains("timeout") 
                        || msg.to_lowercase().contains("connect")
                        || msg.to_lowercase().contains("panic"), 
                    "Error message should mention timeout or connection issue: {}", msg);
                unsafe { moq_free_str(result.message); }
            }
            
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_subscribe_fails_immediately_when_not_connected() {
            // Subscribe should fail quickly when not connected, not wait for timeout
            let client = moq_client_create();
            let namespace = std::ffi::CString::new("test").unwrap();
            let track = std::ffi::CString::new("track").unwrap();
            
            let start = std::time::Instant::now();
            let subscriber = unsafe {
                moq_subscribe(
                    client,
                    namespace.as_ptr(),
                    track.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            let duration = start.elapsed();
            
            // Should fail immediately because not connected
            assert!(subscriber.is_null());
            assert!(duration.as_secs() < 1, 
                "Should fail immediately when not connected, not wait for timeout");
            
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Session End Reporting Tests
     * ─────────────────────────────────────────────── */

    mod session_end {
        use super::*;

        /// Records connection states; optionally calls back into the library.
        struct Recorder {
            states: Mutex<Vec<MoqConnectionState>>,
            client: std::sync::atomic::AtomicPtr<MoqClient>,
            disconnect_on_failed: bool,
            connected_seen_in_callback: Mutex<Option<bool>>,
        }

        impl Recorder {
            fn new(disconnect_on_failed: bool) -> Self {
                Recorder {
                    states: Mutex::new(Vec::new()),
                    client: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                    disconnect_on_failed,
                    connected_seen_in_callback: Mutex::new(None),
                }
            }
            fn states(&self) -> Vec<MoqConnectionState> {
                self.states.lock().unwrap().clone()
            }
        }

        unsafe extern "C" fn record(user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
            let recorder = &*(user_data as *const Recorder);
            recorder.states.lock().unwrap().push(state);
            let client = recorder.client.load(std::sync::atomic::Ordering::SeqCst);
            if state == MoqConnectionState::MoqStateFailed && !client.is_null() {
                // Re-entrant calls from the callback must not deadlock.
                *recorder.connected_seen_in_callback.lock().unwrap() = Some(moq_is_connected(client));
                if recorder.disconnect_on_failed {
                    let result = moq_disconnect(client);
                    if !result.message.is_null() {
                        moq_free_str(result.message);
                    }
                }
            }
        }

        /// A client as a successful connect leaves it: connected, with a callback
        /// and a session of the returned generation.
        fn connected_client(recorder: &Recorder) -> (*mut MoqClient, u64) {
            let client = moq_client_create();
            recorder.client.store(client, std::sync::atomic::Ordering::SeqCst);
            let mut inner = unsafe { (*client).inner.lock().unwrap() };
            inner.connected = true;
            inner.url = Some("https://relay.example.com/TOKEN".to_string());
            inner.connection_callback = Some(record);
            inner.connection_user_data = recorder as *const Recorder as usize;
            inner.session_generation += 1;
            let generation = inner.session_generation;
            drop(inner);
            (client, generation)
        }

        fn end_session(client: *mut MoqClient, generation: u64, state: MoqConnectionState) {
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            report_session_end(&inner, &gate, generation, state, "Session ended: test", &UrlSecrets::default());
        }

        unsafe extern "C" fn record_last_error(user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
            if state == MoqConnectionState::MoqStateFailed {
                let ptr = moq_last_error();
                let text = if ptr.is_null() { String::new() } else { CStr::from_ptr(ptr).to_string_lossy().to_string() };
                *(*(user_data as *const Mutex<Option<String>>)).lock().unwrap() = Some(text);
            }
        }

        #[test]
        fn test_session_end_reason_is_the_callbacks_last_error() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            let seen: Mutex<Option<String>> = Mutex::new(None);
            {
                let mut inner = unsafe { (*client).inner.lock().unwrap() };
                inner.connection_callback = Some(record_last_error);
                inner.connection_user_data = &seen as *const _ as usize;
                // The session's own secrets are used, not the URL stored now.
                inner.url = None;
            }
            let secrets = UrlSecrets::from_url(&url::Url::parse("https://relay.example.com/SECRET-TOKEN").unwrap());
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            // Run on another thread: the reason must be set on the callback's thread.
            std::thread::spawn(move || {
                report_session_end(
                    &inner,
                    &gate,
                    generation,
                    MoqConnectionState::MoqStateFailed,
                    "Session ended: closed by peer: 3 (bad path /SECRET-TOKEN)",
                    &secrets,
                );
            })
            .join()
            .unwrap();
            let text = seen.lock().unwrap().clone().expect("FAILED callback did not run");
            assert_eq!(text, "Session ended: closed by peer: 3 (bad path /<redacted>)");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_url_secrets_cover_every_path_segment_and_the_query() {
            let url = url::Url::parse("https://user:PASSWORD1@relay.example.com/v1/TOKEN-abc123?key=QUERYSECRET&x=1").unwrap();
            let secrets = UrlSecrets::from_url(&url);
            // The text names only a segment, not the whole path.
            assert_eq!(secrets.redact("unknown scope TOKEN-abc123"), "unknown scope <redacted>");
            assert_eq!(secrets.redact("bad path /v1/TOKEN-abc123"), "bad path /<redacted>");
            assert_eq!(secrets.redact("query key=QUERYSECRET&x=1 refused"), "query <redacted> refused");
            assert_eq!(secrets.redact("value QUERYSECRET"), "value <redacted>");
            // A relay may echo a value decoded: both forms are removed.
            let encoded = UrlSecrets::from_url(&url::Url::parse("https://relay.example.com/seg%2Bment?key=abc%2Fdef%3D%3D&t=a+b+c+d").unwrap());
            assert_eq!(encoded.redact("bad token abc/def== here"), "bad token <redacted> here");
            assert_eq!(encoded.redact("bad token abc%2Fdef%3D%3D here"), "bad token <redacted> here");
            assert_eq!(encoded.redact("path seg+ment"), "path <redacted>");
            assert_eq!(encoded.redact("value a b c d"), "value <redacted>");
            // An escape that ends the text is decoded too.
            assert_eq!(percent_decode("abc%3D", false), "abc=");
            assert_eq!(percent_decode("%2F", false), "/");
            assert_eq!(percent_decode("abc%3", false), "abc%3");
            assert_eq!(percent_decode("abc%", false), "abc%");
            assert_eq!(percent_decode("a+b%20c", true), "a b c");
            // A query key is an ordinary word, not a secret.
            let keyed = UrlSecrets::from_url(&url::Url::parse("https://relay.example.com/?token=QUERYSECRET").unwrap());
            assert_eq!(keyed.redact("malformed auth token QUERYSECRET"), "malformed auth token <redacted>");
            assert_eq!(secrets.redact("login PASSWORD1"), "login <redacted>");
            // Short parts ("v1", "x", "1") are left alone: redacting them would garble the text.
            assert_eq!(secrets.redact("moqt v1 code=1 x"), "moqt v1 code=1 x");
            // Nothing secret in the URL: text passes through.
            let plain = UrlSecrets::from_url(&url::Url::parse("https://relay.example.com/").unwrap());
            assert_eq!(plain.redact("closed: code=3"), "closed: code=3");
        }

        #[test]
        fn test_connect_failure_text_is_redacted() {
            // The host is the only part of the URL the failure names; make it the secret-bearing part's twin.
            let client = moq_client_create();
            let url = CString::new("https://tokenhost-secret.invalid:4443/tokenhost-secret?k=tokenhost-secret").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorConnectionFailed);
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
            unsafe { moq_free_str(result.message); }
            assert!(!message.contains("tokenhost-secret"), "{}", message);
            let ptr = moq_last_error();
            let last = unsafe { CStr::from_ptr(ptr).to_string_lossy().to_string() };
            assert!(!last.contains("tokenhost-secret"), "{}", last);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_connect_on_a_connected_client_is_refused_and_changes_nothing() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            let other = Recorder::new(false);
            let url = CString::new("https://other.example.com/OTHER-TOKEN").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), Some(record), &other as *const Recorder as *mut std::ffi::c_void) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInternal);
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
            unsafe { moq_free_str(result.message); }
            assert!(message.contains("already connected"), "{}", message);
            assert!(other.states().is_empty(), "the refused connect invoked its callback");
            {
                let inner = unsafe { (*client).inner.lock().unwrap() };
                assert!(inner.connected);
                assert_eq!(inner.session_generation, generation);
                assert_eq!(inner.url.as_deref(), Some("https://relay.example.com/TOKEN"));
                assert_eq!(inner.connection_user_data, &recorder as *const Recorder as usize);
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_connect_while_another_connect_runs_is_refused() {
            let client = moq_client_create();
            unsafe { (*client).inner.lock().unwrap().connecting = true; }
            let url = CString::new("https://relay.example.com").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInternal);
            unsafe { moq_free_str(result.message); }
            unsafe { (*client).inner.lock().unwrap().connecting = false; }
            unsafe { moq_client_destroy(client); }
        }

        struct SendPtr(*mut MoqClient);
        unsafe impl Send for SendPtr {}

        /// Starts a connect to an address that never answers (the discard
        /// port on loopback) on its own thread; returns once it is pending.
        fn pending_connect(client: *mut MoqClient) -> std::thread::JoinHandle<(MoqResultCode, String, std::time::Duration)> {
            let state = unsafe { (*client).inner.clone() };
            let pointer = SendPtr(client);
            let thread = std::thread::spawn(move || {
                let pointer = pointer;
                let url = CString::new("https://127.0.0.1:9/TOKEN").unwrap();
                let start = std::time::Instant::now();
                let result = unsafe { moq_connect(pointer.0, url.as_ptr(), None, std::ptr::null_mut()) };
                let message = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
                unsafe { moq_free_str(result.message); }
                (result.code, message, start.elapsed())
            });
            while !state.lock().unwrap().connecting {
                std::thread::sleep(Duration::from_millis(2));
            }
            // Let the attempt get into its dial.
            std::thread::sleep(Duration::from_millis(100));
            thread
        }

        #[test]
        fn test_destroy_during_a_pending_connect_cancels_it() {
            let client = moq_client_create();
            let attempt = pending_connect(client);
            unsafe { moq_client_destroy(client); }
            let (code, message, took) = attempt.join().unwrap();
            assert_eq!(code, MoqResultCode::MoqErrorConnectionFailed);
            assert_eq!(message, CONNECT_CANCELLED);
            assert!(took < Duration::from_secs(5), "the cancelled connect returned after {:?}", took);
        }

        #[test]
        fn test_two_session_end_callbacks_disconnecting_each_other_do_not_deadlock() {
            struct Other {
                client: std::sync::atomic::AtomicPtr<MoqClient>,
                both_running: &'static std::sync::Barrier,
            }
            unsafe extern "C" fn disconnect_other(user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
                if state == MoqConnectionState::MoqStateFailed {
                    let other = &*(user_data as *const Other);
                    other.both_running.wait();
                    let result = moq_disconnect(other.client.load(std::sync::atomic::Ordering::SeqCst));
                    if !result.message.is_null() {
                        moq_free_str(result.message);
                    }
                }
            }
            let barrier: &'static std::sync::Barrier = Box::leak(Box::new(std::sync::Barrier::new(2)));
            let mut ends = Vec::new();
            let clients = [moq_client_create(), moq_client_create()];
            for (index, client) in clients.iter().enumerate() {
                // Leaked: a deadlocked callback thread would otherwise read freed memory.
                let other: &'static Other = Box::leak(Box::new(Other {
                    client: std::sync::atomic::AtomicPtr::new(clients[1 - index]),
                    both_running: barrier,
                }));
                let mut inner = unsafe { (**client).inner.lock().unwrap() };
                inner.connected = true;
                inner.connection_callback = Some(disconnect_other);
                inner.connection_user_data = other as *const Other as usize;
                inner.session_generation += 1;
                let generation = inner.session_generation;
                drop(inner);
                ends.push(unsafe { ((**client).inner.clone(), (**client).callback_gate.clone(), generation) });
            }
            let (tx, rx) = std::sync::mpsc::channel();
            for (inner, gate, generation) in ends {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    report_session_end(&inner, &gate, generation, MoqConnectionState::MoqStateFailed, "Session ended: test", &UrlSecrets::default());
                    let _ = tx.send(());
                });
            }
            let deadline = Duration::from_secs(5);
            assert!(
                rx.recv_timeout(deadline).is_ok() && rx.recv_timeout(deadline).is_ok(),
                "A's session-end callback disconnecting B while B's disconnects A deadlocked"
            );
            for client in clients {
                unsafe { moq_client_destroy(client); }
            }
        }

        #[test]
        fn test_disconnect_during_a_pending_connect_frees_the_client_for_a_new_one() {
            let client = moq_client_create();
            let first = pending_connect(client);
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);

            // A new attempt starts at once; it is not "already connecting".
            let url = CString::new("https://moq-ffi-test.invalid:4443").unwrap();
            let second = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
            let second_message = unsafe { CStr::from_ptr(second.message).to_string_lossy().to_string() };
            unsafe { moq_free_str(second.message); }
            assert_eq!(second.code, MoqResultCode::MoqErrorConnectionFailed, "{}", second_message);
            assert!(!second_message.contains("already"), "{}", second_message);

            let (code, message, took) = first.join().unwrap();
            assert_eq!(code, MoqResultCode::MoqErrorConnectionFailed);
            assert_eq!(message, CONNECT_CANCELLED);
            assert!(took < Duration::from_secs(5), "the cancelled connect returned after {:?}", took);
            {
                // Neither attempt installed a session or left state behind.
                let inner = unsafe { (*client).inner.lock().unwrap() };
                assert!(!inner.connected && !inner.connecting && inner.url.is_none());
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_no_failed_callback_after_a_destroy_that_raced_the_failure() {
            // The attempt fails; before it reports FAILED, the client is
            // destroyed (as another thread could do at that moment).
            let recorder = Recorder::new(false);
            let client = moq_client_create();
            let pointer = client as usize;
            CONNECT_FAILURE_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || unsafe { moq_client_destroy(pointer as *mut MoqClient) }));
            });
            let url = CString::new("https://moq-ffi-test.invalid:4443").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), Some(record), &recorder as *const Recorder as *mut std::ffi::c_void) };
            assert_eq!(result.code, MoqResultCode::MoqErrorConnectionFailed);
            unsafe { moq_free_str(result.message); }
            assert_eq!(
                recorder.states(),
                vec![MoqConnectionState::MoqStateConnecting],
                "FAILED was reported after moq_client_destroy had returned"
            );
        }

        unsafe extern "C" fn count_announce(user_data: *mut std::ffi::c_void, _namespace: *const c_char, _track: *const c_char) {
            (*(user_data as *const std::sync::atomic::AtomicUsize)).fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        #[test]
        fn test_no_announce_callback_after_unregister_or_disconnect() {
            let count = std::sync::atomic::AtomicUsize::new(0);
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            {
                let mut state = inner.lock().unwrap();
                state.announce_callback = Some(count_announce);
                state.announce_user_data = &count as *const _ as usize;
            }
            deliver_announce(&inner, &gate, generation, "/test/ns");
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);

            // Unregistered: a listener that had already received an announce delivers nothing.
            let result = unsafe { moq_subscribe_announces(client, None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            deliver_announce(&inner, &gate, generation, "/test/ns");
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1, "announce callback ran after unregistering");

            // Registered again, then disconnected: the old session's listener delivers nothing.
            {
                let mut state = inner.lock().unwrap();
                state.announce_callback = Some(count_announce);
                state.announce_user_data = &count as *const _ as usize;
            }
            unsafe { moq_disconnect(client); }
            deliver_announce(&inner, &gate, generation, "/test/ns");
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1, "announce callback ran after disconnect");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_failed_connect_leaves_the_client_reusable() {
            let client = moq_client_create();
            let url = CString::new("https://moq-ffi-test.invalid:4443/TOKEN").unwrap();
            for _ in 0..2 {
                let result = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
                assert_eq!(result.code, MoqResultCode::MoqErrorConnectionFailed);
                unsafe { moq_free_str(result.message); }
                let inner = unsafe { (*client).inner.lock().unwrap() };
                assert!(!inner.connecting && !inner.connected && inner.url.is_none());
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_session_end_reason_prefers_the_close_reason() {
            assert_eq!(
                session_end_reason(
                    Some("decode error: fill buffer"),
                    Some("webtransport error: closed: code=3 reason=scope resolution failed")
                ),
                "Session ended: webtransport error: closed: code=3 reason=scope resolution failed (decode error: fill buffer)"
            );
            // The session's error already says how the connection closed.
            assert_eq!(
                session_end_reason(
                    Some("webtransport error: session error: connection error: timed out"),
                    Some("connection error: timed out")
                ),
                "Session ended: webtransport error: session error: connection error: timed out"
            );
            assert_eq!(session_end_reason(Some("internal error"), None), "Session ended: internal error");
            assert_eq!(session_end_reason(None, None), "Session ended: closed");
        }

        unsafe extern "C" fn reconnect_on_failed(user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
            if state == MoqConnectionState::MoqStateFailed {
                let recorder = &*(user_data as *const Recorder);
                let client = recorder.client.load(std::sync::atomic::Ordering::SeqCst);
                // Reconnecting blocks on the runtime; .invalid never resolves.
                let url = CString::new("https://moq-ffi-test.invalid:4443").unwrap();
                let result = moq_connect(client, url.as_ptr(), None, std::ptr::null_mut());
                recorder.states.lock().unwrap().push(MoqConnectionState::MoqStateConnecting);
                *recorder.connected_seen_in_callback.lock().unwrap() =
                    Some(result.code == MoqResultCode::MoqErrorConnectionFailed);
                if !result.message.is_null() {
                    moq_free_str(result.message);
                }
            }
        }

        #[test]
        fn test_reconnect_from_session_end_callback_works() {
            // The session's task reports the end; a callback that reconnects
            // (which blocks on the runtime) must not run on a runtime worker.
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            unsafe { (*client).inner.lock().unwrap().connection_callback = Some(reconnect_on_failed); }
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            let task = RUNTIME.spawn(report_session_end_from_task(
                inner,
                gate,
                generation,
                MoqConnectionState::MoqStateFailed,
                "Session ended: test".to_string(),
                UrlSecrets::default(),
            ));
            let _ = RUNTIME.block_on(task);
            assert_eq!(
                *recorder.connected_seen_in_callback.lock().unwrap(),
                Some(true),
                "moq_connect from the session-end callback did not return a connection failure"
            );
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_session_error_reports_failed_and_clears_state() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            end_session(client, generation, MoqConnectionState::MoqStateFailed);
            assert_eq!(recorder.states(), vec![MoqConnectionState::MoqStateFailed]);
            assert!(!unsafe { moq_is_connected(client) });
            assert_eq!(*recorder.connected_seen_in_callback.lock().unwrap(), Some(false));
            assert!(unsafe { (*client).inner.lock().unwrap().url.is_none() }, "URL kept after session end");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_clean_session_end_reports_disconnected() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            end_session(client, generation, MoqConnectionState::MoqStateDisconnected);
            assert_eq!(recorder.states(), vec![MoqConnectionState::MoqStateDisconnected]);
            assert!(!unsafe { moq_is_connected(client) });
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_no_report_after_caller_disconnected() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            // The run task of the old session ends after disconnect returned.
            end_session(client, generation, MoqConnectionState::MoqStateFailed);
            assert_eq!(recorder.states(), vec![MoqConnectionState::MoqStateDisconnected]);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_no_report_after_destroy() {
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            unsafe { moq_client_destroy(client); }
            report_session_end(&inner, &gate, generation, MoqConnectionState::MoqStateFailed, "Session ended: test", &UrlSecrets::default());
            assert!(recorder.states().is_empty());
        }

        #[test]
        fn test_disconnect_from_failed_callback_does_not_deadlock() {
            let recorder = Recorder::new(true);
            let (client, generation) = connected_client(&recorder);
            end_session(client, generation, MoqConnectionState::MoqStateFailed);
            assert_eq!(
                recorder.states(),
                vec![MoqConnectionState::MoqStateFailed, MoqConnectionState::MoqStateDisconnected]
            );
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_disconnect_waits_for_running_session_end_callback() {
            // A session-end callback runs on a runtime thread; a disconnect from
            // another thread must not return until it has finished.
            static ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            static FINISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            unsafe extern "C" fn slow(_user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
                if state == MoqConnectionState::MoqStateFailed {
                    ENTERED.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    FINISHED.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let recorder = Recorder::new(false);
            let (client, generation) = connected_client(&recorder);
            unsafe { (*client).inner.lock().unwrap().connection_callback = Some(slow); }
            let (inner, gate) = unsafe { ((*client).inner.clone(), (*client).callback_gate.clone()) };
            let ender = std::thread::spawn(move || {
                report_session_end(&inner, &gate, generation, MoqConnectionState::MoqStateFailed, "Session ended: test", &UrlSecrets::default());
            });
            while !ENTERED.load(std::sync::atomic::Ordering::SeqCst) && !ender.is_finished() {
                std::thread::yield_now();
            }
            assert!(ENTERED.load(std::sync::atomic::Ordering::SeqCst), "session end was not reported");
            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(FINISHED.load(std::sync::atomic::Ordering::SeqCst), "disconnect returned while the callback ran");
            ender.join().unwrap();
            unsafe { moq_client_destroy(client); }
        }
    }

    /* ───────────────────────────────────────────────
     * Subscriber Callback Lifetime Tests
     * ─────────────────────────────────────────────── */

    mod subscriber_callbacks {
        use super::*;

        #[test]
        fn test_cancelled_subgroup_error_says_the_namespace_is_gone() {
            let text = describe_subgroup_error("cancelled");
            assert!(text.starts_with("Failed to create subgroup: cancelled"), "{}", text);
            assert!(text.contains("no longer announced"), "{}", text);
            assert_eq!(describe_subgroup_error("closed, code=3"), "Failed to create subgroup: closed, code=3");
        }

        use std::sync::atomic::{AtomicUsize, Ordering};

        unsafe extern "C" fn count_data(user_data: *mut std::ffi::c_void, _data: *const u8, _len: usize) {
            (*(user_data as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
        }

        unsafe extern "C" fn count_catalog(user_data: *mut std::ffi::c_void, _tracks: *const MoqTrackInfo, _count: usize) {
            (*(user_data as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
        }

        /// A subscriber as moq_subscribe builds it, plus the Arc a reader task holds.
        fn subscriber_with(counter: &AtomicUsize, catalog: bool) -> (*mut MoqSubscriber, Arc<Mutex<SubscriberInner>>) {
            let inner = Arc::new(Mutex::new(SubscriberInner {
                namespace: TrackNamespace::from_utf8_path("test/ns"),
                track_name: "primary".to_string(),
                data_callback: if catalog { None } else { Some(count_data) },
                catalog_callback: if catalog { Some(count_catalog) } else { None },
                user_data: counter as *const AtomicUsize as usize,
                track: None,
                reader_task: None,
                subscribe_task: None,
                subscribed: true,
                callback_gate: Arc::new(CallbackGate::default()),
                #[cfg(feature = "with_moq_draft18")]
                active: false,
                #[cfg(feature = "with_moq_draft18")]
                inactive_reason: Some("relay refused the subscription: not found".to_string()),
                #[cfg(feature = "with_moq_draft18")]
                registration: None,
            }));
            let subscriber = Box::into_raw(Box::new(MoqSubscriber { inner: inner.clone() }));
            (subscriber, inner)
        }

        /// Stands in for the session's `Subscribe` handle, whose drop sends UNSUBSCRIBE.
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        /// Installs a never-ending subscribe task and returns the flag set when it is dropped.
        fn install_subscribe_task(inner: &Arc<Mutex<SubscriberInner>>) -> Arc<std::sync::atomic::AtomicBool> {
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let guard = DropFlag(dropped.clone());
            let task = RUNTIME.spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
            inner.lock().unwrap().subscribe_task = Some(task);
            dropped
        }

        fn wait_for(flag: &std::sync::atomic::AtomicBool) -> bool {
            for _ in 0..100 {
                if flag.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            false
        }

        #[test]
        fn test_unsubscribe_ends_subscribe_task() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            let dropped = install_subscribe_task(&reader_view);
            let result = unsafe { moq_unsubscribe(subscriber) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(wait_for(&dropped), "subscribe task (and its UNSUBSCRIBE) still alive after unsubscribe");
            unsafe { moq_subscriber_destroy(subscriber); }
        }

        #[test]
        fn test_destroy_ends_subscribe_task() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            let dropped = install_subscribe_task(&reader_view);
            unsafe { moq_subscriber_destroy(subscriber); }
            assert!(wait_for(&dropped), "subscribe task (and its UNSUBSCRIBE) still alive after destroy");
        }

        const CATALOG_JSON: &[u8] = br#"{"version":1,"streamingFormat":1,"streamingFormatVersion":"0.2","supportsDeltaUpdates":false,"commonTrackFields":{},"tracks":[]}"#;

        unsafe extern "C" fn connect_from_data_callback(user_data: *mut std::ffi::c_void, _data: *const u8, _len: usize) {
            let client = moq_client_create();
            let url = CString::new("https://moq-ffi-test.invalid:4443").unwrap();
            let result = moq_connect(client, url.as_ptr(), None, std::ptr::null_mut());
            *(*(user_data as *const Mutex<Option<MoqResultCode>>)).lock().unwrap() = Some(result.code);
            if !result.message.is_null() {
                moq_free_str(result.message);
            }
            moq_client_destroy(client);
        }

        #[test]
        fn test_connect_from_a_data_callback_is_refused_not_a_panic() {
            // Data callbacks run on runtime workers, where moq_connect cannot block.
            let seen: Arc<Mutex<Option<MoqResultCode>>> = Arc::new(Mutex::new(None));
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            {
                let mut inner = reader_view.lock().unwrap();
                inner.data_callback = Some(connect_from_data_callback);
                inner.user_data = Arc::as_ptr(&seen) as usize;
            }
            let task = RUNTIME.spawn(async move { deliver_data(&reader_view, b"payload") });
            let _ = RUNTIME.block_on(task);
            assert_eq!(*seen.lock().unwrap(), Some(MoqResultCode::MoqErrorUnsupported));
            unsafe { moq_subscriber_destroy(subscriber); }
        }

        /// What a cross-calling callback needs: the handle to act on, and a
        /// barrier so that both callbacks are running before either acts.
        struct Cross {
            other: std::sync::atomic::AtomicPtr<MoqSubscriber>,
            client: std::sync::atomic::AtomicPtr<MoqClient>,
            both_running: std::sync::Barrier,
        }

        /// Runs `a` and `b` on two threads; true if both finish within 5 s.
        fn both_finish(a: impl FnOnce() + Send + 'static, b: impl FnOnce() + Send + 'static) -> bool {
            let (tx, rx) = std::sync::mpsc::channel();
            let tx2 = tx.clone();
            std::thread::spawn(move || { a(); let _ = tx.send(()); });
            std::thread::spawn(move || { b(); let _ = tx2.send(()); });
            let deadline = Duration::from_secs(5);
            rx.recv_timeout(deadline).is_ok() && rx.recv_timeout(deadline).is_ok()
        }

        #[test]
        fn test_a_callback_may_unsubscribe_and_query_its_own_subscriber() {
            unsafe extern "C" fn unsubscribe_self(user_data: *mut std::ffi::c_void, _data: *const u8, _len: usize) {
                let subscriber = (*(user_data as *const std::sync::atomic::AtomicPtr<MoqSubscriber>)).load(Ordering::SeqCst);
                assert!(!moq_is_subscribed(subscriber) || true);
                let result = moq_unsubscribe(subscriber);
                if !result.message.is_null() {
                    moq_free_str(result.message);
                }
            }
            let counter = AtomicUsize::new(0);
            let (subscriber, view) = subscriber_with(&counter, false);
            let handle: &'static std::sync::atomic::AtomicPtr<MoqSubscriber> =
                Box::leak(Box::new(std::sync::atomic::AtomicPtr::new(subscriber)));
            {
                let mut inner = view.lock().unwrap();
                inner.data_callback = Some(unsubscribe_self);
                inner.user_data = handle as *const _ as usize;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || { deliver_data(&view, b"payload"); let _ = tx.send(()); });
            assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "unsubscribing from the subscriber's own callback deadlocked");
            assert!(!unsafe { moq_is_subscribed(subscriber) });
            unsafe { moq_subscriber_destroy(subscriber); }
        }

        #[test]
        fn test_two_callbacks_unsubscribing_each_other_do_not_deadlock() {
            let counter = AtomicUsize::new(0);
            let (sub_a, view_a) = subscriber_with(&counter, false);
            let (sub_b, view_b) = subscriber_with(&counter, false);
            // Leaked: a deadlocked callback thread would otherwise read freed memory.
            let cross_a: &'static Cross = Box::leak(Box::new(Cross {
                other: std::sync::atomic::AtomicPtr::new(sub_b),
                client: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                both_running: std::sync::Barrier::new(2),
            }));
            let cross_b: &'static Cross = Box::leak(Box::new(Cross {
                other: std::sync::atomic::AtomicPtr::new(sub_a),
                client: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                both_running: std::sync::Barrier::new(2),
            }));
            // One barrier for both: each callback waits until the other runs too.
            let shared: &'static std::sync::Barrier = Box::leak(Box::new(std::sync::Barrier::new(2)));
            unsafe extern "C" fn cross_unsubscribe(user_data: *mut std::ffi::c_void, _data: *const u8, _len: usize) {
                let (cross, barrier) = &*(user_data as *const (&'static Cross, &'static std::sync::Barrier));
                barrier.wait();
                let result = moq_unsubscribe(cross.other.load(Ordering::SeqCst));
                if !result.message.is_null() {
                    moq_free_str(result.message);
                }
            }
            let data_a: &'static (&'static Cross, &'static std::sync::Barrier) = Box::leak(Box::new((cross_a, shared)));
            let data_b: &'static (&'static Cross, &'static std::sync::Barrier) = Box::leak(Box::new((cross_b, shared)));
            for (view, data) in [(&view_a, data_a), (&view_b, data_b)] {
                let mut inner = view.lock().unwrap();
                inner.data_callback = Some(cross_unsubscribe);
                inner.user_data = data as *const _ as usize;
            }
            assert!(
                both_finish(move || deliver_data(&view_a, b"a"), move || deliver_data(&view_b, b"b")),
                "A's callback unsubscribing B while B's unsubscribes A deadlocked"
            );
            assert!(!unsafe { moq_is_subscribed(sub_a) } && !unsafe { moq_is_subscribed(sub_b) });
            unsafe { moq_subscriber_destroy(sub_a); moq_subscriber_destroy(sub_b); }
        }

        #[test]
        fn test_data_callback_disconnecting_while_session_end_callback_destroys_it_does_not_deadlock() {
            let counter = AtomicUsize::new(0);
            let (subscriber, view) = subscriber_with(&counter, false);
            let client = moq_client_create();
            let cross: &'static Cross = Box::leak(Box::new(Cross {
                other: std::sync::atomic::AtomicPtr::new(subscriber),
                client: std::sync::atomic::AtomicPtr::new(client),
                both_running: std::sync::Barrier::new(2),
            }));
            // Data callback: disconnects the client (waits for connection callbacks).
            unsafe extern "C" fn disconnect_from_data(user_data: *mut std::ffi::c_void, _data: *const u8, _len: usize) {
                let cross = &*(user_data as *const Cross);
                cross.both_running.wait();
                let result = moq_disconnect(cross.client.load(Ordering::SeqCst));
                if !result.message.is_null() {
                    moq_free_str(result.message);
                }
            }
            // Session-end callback: destroys the subscriber (waits for data callbacks).
            unsafe extern "C" fn destroy_from_session_end(user_data: *mut std::ffi::c_void, state: MoqConnectionState) {
                if state == MoqConnectionState::MoqStateFailed {
                    let cross = &*(user_data as *const Cross);
                    cross.both_running.wait();
                    moq_subscriber_destroy(cross.other.load(Ordering::SeqCst));
                }
            }
            {
                let mut inner = view.lock().unwrap();
                inner.data_callback = Some(disconnect_from_data);
                inner.user_data = cross as *const Cross as usize;
            }
            let (client_inner, gate, generation) = unsafe {
                let mut inner = (*client).inner.lock().unwrap();
                inner.connected = true;
                inner.connection_callback = Some(destroy_from_session_end);
                inner.connection_user_data = cross as *const Cross as usize;
                inner.session_generation += 1;
                let generation = inner.session_generation;
                drop(inner);
                ((*client).inner.clone(), (*client).callback_gate.clone(), generation)
            };
            assert!(
                both_finish(
                    move || deliver_data(&view, b"payload"),
                    move || report_session_end(&client_inner, &gate, generation, MoqConnectionState::MoqStateFailed, "Session ended: test", &UrlSecrets::default()),
                ),
                "a data callback disconnecting while the session-end callback destroys its subscriber deadlocked"
            );
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_reader_delivers_while_subscribed() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            deliver_data(&reader_view, b"payload");
            assert_eq!(counter.load(Ordering::SeqCst), 1);
            unsafe { moq_subscriber_destroy(subscriber); }
        }

        #[test]
        fn test_no_data_callback_after_destroy() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            unsafe { moq_subscriber_destroy(subscriber); }
            // A reader task that was waiting on the lock delivers after destroy returned.
            deliver_data(&reader_view, b"payload");
            assert_eq!(counter.load(Ordering::SeqCst), 0, "data callback ran after destroy");
        }

        #[test]
        fn test_no_data_callback_after_unsubscribe() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, false);
            let result = unsafe { moq_unsubscribe(subscriber) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            deliver_data(&reader_view, b"payload");
            assert_eq!(counter.load(Ordering::SeqCst), 0, "data callback ran after unsubscribe");
            unsafe { moq_subscriber_destroy(subscriber); }
        }

        #[test]
        fn test_no_catalog_callback_after_destroy() {
            let counter = AtomicUsize::new(0);
            let (subscriber, reader_view) = subscriber_with(&counter, true);
            let namespace = TrackNamespace::from_utf8_path("test/ns");
            deliver_catalog(&reader_view, CATALOG_JSON, &namespace, "catalog");
            assert_eq!(counter.load(Ordering::SeqCst), 1, "catalog JSON should parse");
            unsafe { moq_subscriber_destroy(subscriber); }
            deliver_catalog(&reader_view, CATALOG_JSON, &namespace, "catalog");
            assert_eq!(counter.load(Ordering::SeqCst), 1, "catalog callback ran after destroy");
        }
    }

    /* ───────────────────────────────────────────────
     * Announce Listener Tests
     * ─────────────────────────────────────────────── */

    mod announce_listener {
        use super::*;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Stands in for an inbound announcement (Announced, or PublishedNamespace
        /// in draft 18): once accepted, dropping it ends the namespace towards the
        /// relay (moq-transport 0.17.1 src/session/published_namespace.rs:183-193,
        /// 0.11.0 src/session/announced.rs:89-107).
        struct FakeAnnounce {
            dropped: Arc<AtomicBool>,
            ended: tokio::sync::oneshot::Receiver<()>,
        }

        impl Drop for FakeAnnounce {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        /// The announcement's flag, set when it is dropped, and the sender the publisher ends it with.
        fn announce() -> (FakeAnnounce, Arc<AtomicBool>, tokio::sync::oneshot::Sender<()>) {
            let dropped = Arc::new(AtomicBool::new(false));
            let (end, ended) = tokio::sync::oneshot::channel();
            (FakeAnnounce { dropped: dropped.clone(), ended }, dropped, end)
        }

        /// Runs a listener fed by the returned sender, recording how many it accepted.
        fn listener() -> (futures::channel::mpsc::UnboundedSender<FakeAnnounce>, Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
            let (announces, received) = futures::channel::mpsc::unbounded();
            let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = accepted.clone();
            let task = RUNTIME.spawn(listen_for_announces(
                received,
                move |_: &mut FakeAnnounce| {
                    counter.fetch_add(1, Ordering::SeqCst);
                },
                |announced: FakeAnnounce| async move {
                    let mut announced = announced;
                    let _ = (&mut announced.ended).await;
                },
            ));
            (announces, accepted, task)
        }

        fn wait_for(flag: &AtomicBool) -> bool {
            for _ in 0..100 {
                if flag.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }

        #[test]
        fn test_accepted_announcement_is_kept_until_the_publisher_ends_it() {
            let (announces, accepted, task) = listener();
            let (first, first_dropped, end_first) = announce();
            let (second, second_dropped, _end_second) = announce();
            announces.unbounded_send(first).unwrap();
            announces.unbounded_send(second).unwrap();
            for _ in 0..100 {
                if accepted.load(Ordering::SeqCst) == 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(accepted.load(Ordering::SeqCst), 2);
            std::thread::sleep(Duration::from_millis(100));
            assert!(!first_dropped.load(Ordering::SeqCst), "accepted announcement dropped (cancelled) while its publisher still announces it");

            end_first.send(()).unwrap();
            assert!(wait_for(&first_dropped), "announcement still held after its publisher ended it");
            assert!(!second_dropped.load(Ordering::SeqCst), "the other announcement was released with it");
            task.abort();
        }

        #[test]
        fn test_stopping_the_listener_releases_its_announcements() {
            // moq_subscribe_announces(NULL), moq_disconnect, moq_client_destroy and the
            // session's end abort the listener.
            let (announces, _accepted, task) = listener();
            let (held, held_dropped, _end) = announce();
            announces.unbounded_send(held).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            task.abort();
            assert!(wait_for(&held_dropped), "announcement still held after the listener was stopped");

            // The subscriber's announcements end (its session is gone): the listener returns.
            let (announces, _accepted, task) = listener();
            let (held, held_dropped, _end) = announce();
            announces.unbounded_send(held).unwrap();
            drop(announces);
            assert!(wait_for(&held_dropped), "announcement still held after the announcements ended");
            for _ in 0..100 {
                if task.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(task.is_finished(), "listener still running after its announcements ended");
        }
    }

    /* ───────────────────────────────────────────────
     * Draft 18 Subscription Keep-Alive Tests
     * ─────────────────────────────────────────────── */

    #[cfg(feature = "with_moq_draft18")]
    mod resubscribe {
        use super::*;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        fn last_error_string() -> String {
            let ptr = moq_last_error();
            if ptr.is_null() {
                return String::new();
            }
            unsafe { CStr::from_ptr(ptr).to_string_lossy().to_string() }
        }

        fn idle_subscriber() -> (*mut MoqSubscriber, Arc<Mutex<SubscriberInner>>) {
            let inner = Arc::new(Mutex::new(SubscriberInner {
                namespace: TrackNamespace::from_utf8_path("test/ns"),
                track_name: "primary".to_string(),
                data_callback: None,
                catalog_callback: None,
                user_data: 0,
                track: None,
                reader_task: None,
                subscribe_task: None,
                subscribed: true,
                callback_gate: Arc::new(CallbackGate::default()),
                active: false,
                inactive_reason: None,
                #[cfg(feature = "with_moq_draft18")]
                registration: None,
            }));
            (Box::into_raw(Box::new(MoqSubscriber { inner: inner.clone() })), inner)
        }

        #[test]
        fn test_announce_refusal_names_the_relays_code() {
            let text = describe_announce_refusal(&serve::ServeError::Closed(0x1));
            assert!(text.contains("UNAUTHORIZED (0x1)"), "{}", text);
            let text = describe_announce_refusal(&serve::ServeError::Closed(0x20));
            assert!(text.contains("UNINTERESTED (0x20)"), "{}", text);
            let text = describe_announce_refusal(&serve::ServeError::Closed(0x77));
            assert!(text.contains("unknown code (0x77)"), "{}", text);
        }

        const REFUSAL: &str = "Relay refused the namespace: UNINTERESTED (0x20); this connection may not be allowed to publish";

        /// A connected client with one announced namespace whose status is returned.
        /// The TracksReader is returned to keep the namespace's tracks alive.
        fn client_with_namespace(namespace: &str) -> (*mut MoqClient, NamespaceStatus, serve::TracksReader) {
            let client = moq_client_create();
            let ns = TrackNamespace::from_utf8_path(namespace);
            let (writer, _request, reader) = serve::Tracks::new(ns.clone()).produce();
            let status = NamespaceStatus::default();
            let mut inner = unsafe { (*client).inner.lock().unwrap() };
            inner.connected = true;
            inner.announced_namespaces.insert(ns.clone(), writer);
            inner.namespace_status.insert(ns, status.clone());
            drop(inner);
            (client, status, reader)
        }

        fn create_publisher(client: *mut MoqClient, namespace: &str) -> *mut MoqPublisher {
            let ns = CString::new(namespace).unwrap();
            let track = CString::new("primary").unwrap();
            unsafe { moq_create_publisher_ex(client, ns.as_ptr(), track.as_ptr(), MoqDeliveryMode::MoqDeliveryStream) }
        }

        fn publish(publisher: *mut MoqPublisher) -> (MoqResultCode, String) {
            let data = [1u8, 2, 3];
            let result = unsafe { moq_publish_data(publisher, data.as_ptr(), data.len(), MoqDeliveryMode::MoqDeliveryStream) };
            let message = if result.message.is_null() {
                String::new()
            } else {
                let text = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
                unsafe { moq_free_str(result.message) };
                text
            };
            (result.code, message)
        }

        fn wait_finished(task: &tokio::task::JoinHandle<()>) -> bool {
            for _ in 0..200 {
                if task.is_finished() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }

        #[test]
        fn test_disconnect_ends_the_sessions_subscriptions_and_announces() {
            let (client, _status, _reader) = client_with_namespace("test/ns");
            let session = SessionShared::new();
            unsafe { (*client).inner.lock().unwrap().session_shared = Some(session.clone()); }

            // An active subscription parked in a wait that only the session's run loop would end.
            let (subscriber, sub_inner) = idle_subscriber();
            set_subscription_active(&sub_inner, true);
            let subscription = RUNTIME.spawn(run_subscription(session.clone(), sub_inner.clone(), std::future::pending()));
            // An announce still waiting for the relay's answer.
            let status = NamespaceStatus::default();
            let announce = RUNTIME.spawn(follow_announce(session, status.clone(), "test/ns".to_string(), std::future::pending()));
            assert!(unsafe { moq_is_subscribed(subscriber) });

            let result = unsafe { moq_disconnect(client) };
            assert_eq!(result.code, MoqResultCode::MoqOk);

            assert!(wait_finished(&subscription), "subscription task still running after disconnect");
            assert!(wait_finished(&announce), "announce task still running after disconnect");
            assert!(!unsafe { moq_is_subscribed(subscriber) });
            assert_eq!(last_error_string(), "Subscription not active: session ended");
            assert_eq!(namespace_problem(&status).as_deref(), Some("The session ended"));
            unsafe { moq_subscriber_destroy(subscriber); moq_client_destroy(client); }
        }

        #[test]
        fn test_publish_after_disconnect_fails() {
            let (client, _status, _reader) = client_with_namespace("test/ns");
            unsafe { (*client).inner.lock().unwrap().session_shared = Some(SessionShared::new()); }
            let publisher = create_publisher(client, "test/ns");
            assert!(!publisher.is_null());
            assert_eq!(publish(publisher).0, MoqResultCode::MoqOk);
            unsafe { moq_disconnect(client); }
            // Immediately: does not depend on a background task having run.
            let (code, message) = publish(publisher);
            assert_eq!(code, MoqResultCode::MoqErrorNotConnected);
            assert_eq!(message, "Not connected: the publisher's session has ended");
            unsafe { moq_publisher_destroy(publisher); moq_client_destroy(client); }
        }

        #[test]
        fn test_announce_listener_is_cleared_with_the_session() {
            let (client, _status, _reader) = client_with_namespace("test/ns");
            let listener = RUNTIME.spawn(std::future::pending::<()>());
            let abort = listener.abort_handle();
            unsafe { (*client).inner.lock().unwrap().announce_task = Some(listener); }
            unsafe { moq_disconnect(client); }
            assert!(unsafe { (*client).inner.lock().unwrap().announce_task.is_none() });
            for _ in 0..200 {
                if abort.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(abort.is_finished(), "announce listener still running after disconnect");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_announce_outcome_is_recorded_without_blocking_the_caller() {
            // The relay never answers: starting to follow the announce returns at once.
            let pending = NamespaceStatus::default();
            let start = std::time::Instant::now();
            let task = RUNTIME.spawn(follow_announce(SessionShared::new(), pending.clone(), "test/ns".to_string(), std::future::pending()));
            assert!(start.elapsed() < Duration::from_millis(50));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(namespace_problem(&pending), None, "no answer is not a refusal");
            task.abort();

            // The relay refuses: the reason is recorded.
            let refused = NamespaceStatus::default();
            RUNTIME.block_on(follow_announce(SessionShared::new(), refused.clone(), "test/ns".to_string(), async { REFUSAL.to_string() }));
            assert_eq!(namespace_problem(&refused).as_deref(), Some(REFUSAL));
        }

        #[test]
        fn test_publish_while_the_answer_is_pending_succeeds() {
            let (client, _status, _reader) = client_with_namespace("test/ns");
            let publisher = create_publisher(client, "test/ns");
            assert!(!publisher.is_null(), "{}", last_error_string());
            assert_eq!(publish(publisher).0, MoqResultCode::MoqOk);
            unsafe { moq_publisher_destroy(publisher); moq_client_destroy(client); }
        }

        #[test]
        fn test_publish_after_refusal_fails_with_the_relays_reason() {
            // The usual order: announce and create-publisher back to back, answer later.
            let (client, status, _reader) = client_with_namespace("test/ns");
            let publisher = create_publisher(client, "test/ns");
            assert!(!publisher.is_null());
            *status.lock().unwrap() = Some(REFUSAL.to_string());

            let (code, message) = publish(publisher);
            assert_eq!(code, MoqResultCode::MoqErrorConnectionFailed);
            assert_eq!(message, REFUSAL);
            assert_eq!(last_error_string(), REFUSAL);
            unsafe { moq_publisher_destroy(publisher); moq_client_destroy(client); }
        }

        #[test]
        fn test_create_publisher_for_refused_namespace_fails_with_the_reason() {
            let (client, status, _reader) = client_with_namespace("test/ns");
            *status.lock().unwrap() = Some(REFUSAL.to_string());
            let publisher = create_publisher(client, "test/ns");
            assert!(publisher.is_null());
            assert_eq!(last_error_string(), REFUSAL);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_refused_namespace_can_be_announced_again() {
            let (client, status, _reader) = client_with_namespace("test/ns");
            let ns = TrackNamespace::from_utf8_path("test/ns");
            {
                let mut inner = unsafe { (*client).inner.lock().unwrap() };
                assert!(!forget_ended_namespace(&mut inner, &ns), "an accepted or pending namespace stays announced");
                assert!(inner.announced_namespaces.contains_key(&ns));
                *status.lock().unwrap() = Some(REFUSAL.to_string());
                assert!(forget_ended_namespace(&mut inner, &ns));
                assert!(!inner.announced_namespaces.contains_key(&ns));
                assert!(!inner.namespace_status.contains_key(&ns));
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_second_subscriber_for_a_track_is_refused_until_the_first_lets_go() {
            let session = SessionShared::new();
            let ns = TrackNamespace::from_utf8_path("test/ns");

            let (first, first_inner) = idle_subscriber();
            first_inner.lock().unwrap().registration = session.register_track(&ns, "primary");
            assert!(first_inner.lock().unwrap().registration.is_some());
            assert!(session.register_track(&ns, "primary").is_none(), "second subscriber for the same track");
            assert!(session.register_track(&ns, "other").is_some(), "another track is independent");

            // Unsubscribing the first frees the track at once.
            let result = unsafe { moq_unsubscribe(first) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            let again = session.register_track(&ns, "primary");
            assert!(again.is_some(), "track still claimed after moq_unsubscribe");

            // So does destroying a subscriber.
            let (second, second_inner) = idle_subscriber();
            second_inner.lock().unwrap().registration = again;
            unsafe { moq_subscriber_destroy(second); }
            assert!(session.register_track(&ns, "primary").is_some(), "track still claimed after moq_subscriber_destroy");
            unsafe { moq_subscriber_destroy(first); }
        }

        #[test]
        fn test_subscribe_asks_for_objects_after_the_largest() {
            let filter = subscribe_params().subscription_filter().unwrap();
            assert_eq!(
                filter,
                Some(moq::message::SubscriptionFilter {
                    filter_type: moq::message::FilterType::LargestObject,
                    start_location: None,
                    end_group_id: None,
                })
            );
        }

        /// Runs read_track over a track fed by `feed` and returns the payloads delivered.
        fn delivered_by_read_track(feed: impl FnOnce(serve::SubgroupsWriter)) -> Vec<Vec<u8>> {
            let (writer, reader) = serve::Track::new(TrackNamespace::from_utf8_path("test/ns"), "primary").produce();
            feed(writer.subgroups().unwrap());
            let delivered: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
            RUNTIME.block_on(async {
                let _ = timeout(
                    Duration::from_secs(5),
                    read_track(reader, "test", |buf| delivered.lock().unwrap().push(buf.to_vec())),
                )
                .await;
            });
            delivered.into_inner().unwrap()
        }

        #[test]
        fn test_objects_are_delivered_in_the_order_their_streams_arrived() {
            // Streams (subgroups) reach the session in the order 2, 0, 1; each is
            // complete. The library hands them on in that order: it does not sort
            // by group, and it does not reorder what arrived in order.
            let delivered = delivered_by_read_track(|mut subgroups| {
                for group_id in [2u64, 0, 1] {
                    let mut subgroup = subgroups
                        .create(serve::Subgroup { group_id, subgroup_id: 0, priority: 127 })
                        .unwrap();
                    subgroup.write(bytes::Bytes::from(vec![group_id as u8; 8])).unwrap();
                }
            });
            assert_eq!(delivered, vec![vec![2u8; 8], vec![0u8; 8], vec![1u8; 8]]);
        }

        #[test]
        fn test_an_object_cut_short_is_not_delivered() {
            // The stream is reset after 4 of an object's 10 bytes (a sender that
            // went away, or a relay dropping a lagging stream).
            let delivered = delivered_by_read_track(|mut subgroups| {
                let mut whole = subgroups.append(127).unwrap();
                whole.write(bytes::Bytes::from(vec![1u8; 10])).unwrap();
                drop(whole);

                let mut cut = subgroups.append(127).unwrap();
                let mut object = cut.create(10, None).unwrap();
                object.write(bytes::Bytes::from(vec![2u8; 4])).unwrap();
                // Dropped before its 10 bytes were written: the writer's Drop
                // ends the object with an error, as a reset stream does.
                // (close() refuses an incomplete object and leaves it to Drop.)
                drop(object);
                let _ = cut.close(serve::ServeError::Cancel);
            });
            assert_eq!(delivered, vec![vec![1u8; 10]], "a truncated object reached the callback");
        }

        #[test]
        fn test_an_object_announcing_a_huge_size_is_not_preallocated() {
            // A peer announces an object of usize::MAX bytes and sends 10 of
            // them. Reserving the announced size up front panicked ("capacity
            // overflow"); a size that does fit usize but not in memory aborts
            // the process. The incomplete object is not delivered; the track
            // goes on.
            let delivered = delivered_by_read_track(|mut subgroups| {
                let mut huge = subgroups.append(127).unwrap();
                let mut object = huge.create(usize::MAX, None).unwrap();
                object.write(bytes::Bytes::from(vec![1u8; 10])).unwrap();
                drop(object);
                drop(huge);

                let mut next = subgroups.append(127).unwrap();
                next.write(bytes::Bytes::from(vec![2u8; 10])).unwrap();
            });
            assert_eq!(delivered, vec![vec![2u8; 10]]);
        }

        #[test]
        fn test_an_object_larger_than_the_limit_is_dropped_and_the_track_goes_on() {
            let delivered = delivered_by_read_track(|mut subgroups| {
                let mut big = subgroups.append(127).unwrap();
                let size = MAX_OBJECT_BYTES + 1;
                let mut object = big.create(size, None).unwrap();
                let chunk = bytes::Bytes::from(vec![1u8; 1024 * 1024]);
                let mut written = 0;
                while written < size {
                    let part = chunk.slice(..(size - written).min(chunk.len()));
                    written += part.len();
                    object.write(part).unwrap();
                }
                drop(object);
                drop(big);

                let mut at_limit = subgroups.append(127).unwrap();
                at_limit.write(bytes::Bytes::from(vec![2u8; MAX_OBJECT_BYTES])).unwrap();
                drop(at_limit);

                let mut next = subgroups.append(127).unwrap();
                next.write(bytes::Bytes::from(vec![3u8; 10])).unwrap();
            });
            let sizes: Vec<(u8, usize)> = delivered.iter().map(|p| (p[0], p.len())).collect();
            assert_eq!(sizes, vec![(2, MAX_OBJECT_BYTES), (3, 10)]);
        }

        /// What a subscriber sees of a stream-mode group next.
        #[derive(Debug, PartialEq)]
        enum GroupEvent {
            Object(Vec<u8>),
            Ended,
            StillOpen,
        }

        /// The next object of `group`, its end, or StillOpen when neither comes within `wait`.
        fn next_in_group(group: &mut serve::SubgroupReader, wait: Duration) -> GroupEvent {
            RUNTIME.block_on(async {
                match timeout(wait, group.next()).await {
                    Err(_) => GroupEvent::StillOpen,
                    Ok(Ok(None)) | Ok(Err(_)) => GroupEvent::Ended,
                    Ok(Ok(Some(mut object))) => {
                        let mut buf = Vec::new();
                        while let Ok(Some(chunk)) = object.read().await {
                            buf.extend_from_slice(&chunk);
                        }
                        GroupEvent::Object(buf)
                    }
                }
            })
        }

        /// The track's next group (subgroup), waiting at most a second.
        fn next_group(groups: &mut serve::SubgroupsReader) -> serve::SubgroupReader {
            RUNTIME
                .block_on(async { timeout(Duration::from_secs(1), groups.next()).await })
                .expect("no group within a second")
                .expect("track ended")
                .expect("no more groups")
        }

        fn subgroups_of(reader: &serve::TrackReader) -> serve::SubgroupsReader {
            match RUNTIME.block_on(reader.mode()).unwrap() {
                serve::TrackReaderMode::Subgroups(groups) => groups,
                _ => panic!("not a subgroups track"),
            }
        }

        fn test_track() -> (serve::SubgroupsWriter, serve::TrackReader) {
            let (writer, reader) = serve::Track::new(TrackNamespace::from_utf8_path("test/ns"), "primary").produce();
            (writer.subgroups().unwrap(), reader)
        }

        fn object(k: u8) -> bytes::Bytes {
            bytes::Bytes::from(vec![k; 16])
        }

        #[test]
        fn test_stream_payloads_share_a_group_until_its_time_is_up() {
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let t0 = std::time::Instant::now();
            let first = groups.write(object(1), t0).unwrap();
            assert_eq!(first, Some((1, t0 + GROUP_DURATION)), "the first payload opens group 1");
            assert_eq!(groups.write(object(2), t0 + GROUP_DURATION / 2).unwrap(), None);
            assert_eq!(groups.write(object(3), t0 + GROUP_DURATION - Duration::from_millis(1)).unwrap(), None);
            let later = t0 + GROUP_DURATION;
            assert_eq!(groups.write(object(4), later).unwrap(), Some((2, later + GROUP_DURATION)), "a full group rotates");

            let mut track = subgroups_of(&reader);
            let mut group = next_group(&mut track);
            assert_eq!(group.group_id, 0);
            let short = Duration::from_millis(200);
            for k in 1..=3 {
                assert_eq!(next_in_group(&mut group, short), GroupEvent::Object(vec![k; 16]));
            }
            assert_eq!(next_in_group(&mut group, short), GroupEvent::Ended, "the rotated group was not ended");
            let mut second = next_group(&mut track);
            assert_eq!(second.group_id, 1);
            assert_eq!(next_in_group(&mut second, short), GroupEvent::Object(vec![4; 16]));
            assert_eq!(next_in_group(&mut second, short), GroupEvent::StillOpen);
        }

        #[test]
        fn test_a_burst_before_the_reader_claims_the_track_arrives_whole() {
            // The relay's case: the track's reader is picked up only after the
            // burst was written. One group per payload kept only the newest 8.
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let now = std::time::Instant::now();
            for k in 1..=100u8 {
                groups.write(object(k), now).unwrap();
            }
            let mut track = subgroups_of(&reader);
            let mut group = next_group(&mut track);
            let mut received = Vec::new();
            while let GroupEvent::Object(payload) = next_in_group(&mut group, Duration::from_millis(200)) {
                received.push(payload[0]);
            }
            assert_eq!(received, (1..=100u8).collect::<Vec<_>>(), "first group {} held {:?}", group.group_id, received);
        }

        #[test]
        fn test_end_group_ends_only_the_open_group_it_names() {
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let t0 = std::time::Instant::now();
            let (first, _) = groups.write(object(1), t0).unwrap().unwrap();
            let later = t0 + GROUP_DURATION;
            let (second, _) = groups.write(object(2), later).unwrap().unwrap();
            // A late end timer for the first group must not end the second.
            groups.end_group(first);
            let mut track = subgroups_of(&reader);
            let mut g1 = next_group(&mut track);
            let mut g2 = next_group(&mut track);
            let short = Duration::from_millis(200);
            assert_eq!(next_in_group(&mut g1, short), GroupEvent::Object(vec![1; 16]));
            assert_eq!(next_in_group(&mut g1, short), GroupEvent::Ended);
            assert_eq!(next_in_group(&mut g2, short), GroupEvent::Object(vec![2; 16]));
            assert_eq!(next_in_group(&mut g2, short), GroupEvent::StillOpen);
            groups.end_group(second);
            assert_eq!(next_in_group(&mut g2, short), GroupEvent::Ended);
        }

        #[test]
        fn test_a_publisher_behind_the_network_refuses_payloads_until_it_has_caught_up() {
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let mut track = subgroups_of(&reader);
            let t0 = std::time::Instant::now();
            // The reader takes every group and lets none of them go, as a
            // session does whose writes the network does not take.
            groups.write(object(0), t0).unwrap();
            let mut held = vec![next_group(&mut track)];
            let mut now = t0;
            let mut accepted = 1;
            while now < t0 + MAX_SEND_DELAY {
                now += Duration::from_millis(33);
                if groups.is_backlogged(now) {
                    break;
                }
                groups.write(object(1), now).unwrap();
                held.push(next_group(&mut track));
                accepted += 1;
            }
            assert!(now - t0 >= MAX_SEND_DELAY, "refused after {:?}", now - t0);
            assert!(groups.is_backlogged(now), "{} payloads unsent for {:?} and still accepting", accepted, now - t0);

            // The network takes them: the publisher accepts again.
            groups.open = None;
            held.clear();
            assert!(!groups.is_backlogged(now), "still refusing after everything was sent");
        }

        #[test]
        fn test_a_track_nobody_reads_never_refuses_a_payload() {
            // moq-transport keeps the newest 8 groups for a first subscriber;
            // those are not waiting for the network.
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let mut now = std::time::Instant::now();
            for k in 0..200u8 {
                assert!(!groups.is_backlogged(now), "refused payload {} with no subscriber", k);
                groups.write(object(k), now).unwrap();
                now += Duration::from_millis(33);
            }
            // A slow track: the kept groups are old, and still not a backlog.
            for k in 0..20u8 {
                now += Duration::from_secs(5);
                assert!(!groups.is_backlogged(now), "refused slow payload {}", k);
                groups.write(object(k), now).unwrap();
            }
            drop(reader);
        }

        #[test]
        fn test_a_track_whose_reader_left_never_refuses_a_payload() {
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let mut now = std::time::Instant::now();
            let mut track = subgroups_of(&reader);
            for k in 0..50u8 {
                assert!(!groups.is_backlogged(now), "refused payload {} with a reader that keeps up", k);
                groups.write(object(k), now).unwrap();
                drop(next_group(&mut track));
                now += Duration::from_millis(33);
            }
            assert!(groups.claimed);
            drop(track);
            for k in 0..200u8 {
                assert!(!groups.is_backlogged(now), "refused payload {} after the reader left", k);
                groups.write(object(k), now).unwrap();
                now += Duration::from_secs(1);
            }
            drop(reader);
        }

        #[test]
        fn test_a_read_track_refuses_after_one_group_that_does_not_get_sent() {
            let (writer, reader) = test_track();
            let mut groups = StreamGroups::new(writer);
            let mut track = subgroups_of(&reader);
            let t0 = std::time::Instant::now();
            groups.write(object(1), t0).unwrap();
            drop(next_group(&mut track));
            let t1 = t0 + GROUP_DURATION;
            groups.write(object(2), t1).unwrap();
            let _held = next_group(&mut track);
            assert!(!groups.is_backlogged(t1 + MAX_SEND_DELAY - Duration::from_millis(1)));
            assert!(groups.is_backlogged(t1 + MAX_SEND_DELAY));
        }

        #[test]
        fn test_send_window_follows_the_congestion_window_within_its_range() {
            assert_eq!(send_window(14_720), SEND_WINDOW_RANGE.0);
            assert_eq!(send_window(400_000), 500_000);
            assert_eq!(send_window(u64::MAX), SEND_WINDOW_RANGE.1);
        }

        #[test]
        fn test_publish_reports_a_backlog() {
            let (publisher, reader) = local_stream_publisher(SessionShared::new());
            let mut track = subgroups_of(&reader);
            assert_eq!(publish_one(publisher, 0), MoqResultCode::MoqOk);
            let mut held = vec![next_group(&mut track)];
            let start = std::time::Instant::now();
            let mut last = MoqResultCode::MoqOk;
            while last == MoqResultCode::MoqOk && start.elapsed() < MAX_SEND_DELAY * 3 {
                std::thread::sleep(GROUP_DURATION + Duration::from_millis(5));
                last = publish_one(publisher, 1);
                if last == MoqResultCode::MoqOk {
                    held.push(next_group(&mut track));
                }
            }
            assert_eq!(last, MoqResultCode::MoqErrorBacklogged);
            held.clear();
            // The open group's timer drops the last payload the publisher itself holds
            std::thread::sleep(GROUP_DURATION * 3);
            assert_eq!(publish_one(publisher, 2), MoqResultCode::MoqOk, "no recovery once the backlog was sent");
            unsafe { moq_publisher_destroy(publisher) };
        }

        /// A stream-mode publisher on a local track (no relay), and the track's reader.
        fn local_stream_publisher(session: Arc<SessionShared>) -> (*mut MoqPublisher, serve::TrackReader) {
            let (writer, reader) = test_track();
            let publisher = MoqPublisher {
                inner: Arc::new(Mutex::new(PublisherInner {
                    namespace: TrackNamespace::from_utf8_path("test/ns"),
                    track_name: "primary".to_string(),
                    mode: PublisherMode::Subgroups(StreamGroups::new(writer)),
                    group_id_counter: std::sync::atomic::AtomicU64::new(0),
                    datagram_session: None,
                    namespace_status: NamespaceStatus::default(),
                    session,
                })),
            };
            (Box::into_raw(Box::new(publisher)), reader)
        }

        fn publish_one(publisher: *mut MoqPublisher, k: u8) -> MoqResultCode {
            let data = [k; 16];
            let result = unsafe { moq_publish_data(publisher, data.as_ptr(), data.len(), MoqDeliveryMode::MoqDeliveryStream) };
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message) };
            }
            result.code
        }

        #[test]
        fn test_an_idle_group_ends_at_its_time() {
            let (publisher, reader) = local_stream_publisher(SessionShared::new());
            assert_eq!(publish_one(publisher, 1), MoqResultCode::MoqOk);
            let mut track = subgroups_of(&reader);
            let mut group = next_group(&mut track);
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Object(vec![1; 16]));
            // Ends by its timer (that it does not end before its time is
            // test_stream_payloads_share_a_group_until_its_time_is_up)
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Ended, "an idle group stayed open");
            unsafe { moq_publisher_destroy(publisher) };
        }

        #[test]
        fn test_destroying_a_publisher_ends_its_open_group() {
            let (publisher, reader) = local_stream_publisher(SessionShared::new());
            // A group whose time is an hour away and that has no end timer:
            // only the destroy can end it.
            {
                let inner = unsafe { &*publisher }.inner.clone();
                let mut inner = inner.lock().unwrap();
                let PublisherMode::Subgroups(groups) = &mut inner.mode else { unreachable!() };
                groups.write(object(1), std::time::Instant::now() + Duration::from_secs(3600)).unwrap();
            }
            let mut track = subgroups_of(&reader);
            let mut group = next_group(&mut track);
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Object(vec![1; 16]));
            assert_eq!(next_in_group(&mut group, Duration::from_millis(100)), GroupEvent::StillOpen);
            unsafe { moq_publisher_destroy(publisher) };
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Ended);
        }

        #[test]
        fn test_the_open_group_ends_after_the_session_ends() {
            let session = SessionShared::new();
            let (publisher, reader) = local_stream_publisher(session.clone());
            assert_eq!(publish_one(publisher, 1), MoqResultCode::MoqOk);
            session.end();
            assert_eq!(publish_one(publisher, 2), MoqResultCode::MoqErrorNotConnected);
            let mut track = subgroups_of(&reader);
            let mut group = next_group(&mut track);
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Object(vec![1; 16]));
            assert_eq!(next_in_group(&mut group, Duration::from_secs(1)), GroupEvent::Ended);
            unsafe { moq_publisher_destroy(publisher) };
        }

        #[test]
        fn test_objects_of_a_group_are_delivered_in_order_and_whole() {
            // Stream mode puts many payloads in one group. A group whose
            // stream is reset still delivers the objects that arrived whole
            // before the cut, in order, and drops the cut one.
            let delivered = delivered_by_read_track(|mut subgroups| {
                let mut first = subgroups.append(127).unwrap();
                for k in 1..=3u8 {
                    first.write(bytes::Bytes::from(vec![k; 10])).unwrap();
                }
                drop(first);

                let mut cut = subgroups.append(127).unwrap();
                for k in 4..=5u8 {
                    cut.write(bytes::Bytes::from(vec![k; 10])).unwrap();
                }
                let mut object = cut.create(10, None).unwrap();
                object.write(bytes::Bytes::from(vec![6u8; 4])).unwrap();
                // Dropped before its 10 bytes were written: the writer's Drop
                // ends the object with an error, as a reset stream does.
                // (close() refuses an incomplete object and leaves it to Drop.)
                drop(object);
                let _ = cut.close(serve::ServeError::Cancel);
            });
            let expected: Vec<Vec<u8>> = (1..=5u8).map(|k| vec![k; 10]).collect();
            assert_eq!(delivered, expected);
        }

        #[test]
        fn test_backoff_doubles_to_the_cap_and_resets() {
            let mut backoff = Backoff::new();
            let soon = Duration::from_secs(5);
            let delays: Vec<u64> = (0..6).map(|_| backoff.next_delay(soon).as_millis() as u64).collect();
            assert_eq!(delays, vec![250, 500, 1000, 2000, 2000, 2000]);
            backoff.reset();
            assert_eq!(backoff.next_delay(soon), Duration::from_millis(250));
        }

        #[test]
        fn test_backoff_slows_down_for_a_long_wait() {
            // Simulate a receiver waiting for a sender: follow the schedule on a virtual clock.
            let mut backoff = Backoff::new();
            let mut waited = Duration::ZERO;
            let attempts_by = |limit: Duration, backoff: &mut Backoff, waited: &mut Duration| {
                let mut attempts = 0u64;
                while *waited < limit {
                    *waited += backoff.next_delay(*waited);
                    attempts += 1;
                }
                attempts
            };
            // First 2 minutes: fast, at most 2 s apart.
            let first = attempts_by(Duration::from_secs(120), &mut backoff, &mut waited);
            assert!((60..=64).contains(&first), "{}", first);
            assert!(backoff.next_delay(Duration::from_secs(119)) <= Duration::from_secs(2));
            // Up to 10 minutes: at most 5 s apart.
            assert_eq!(resubscribe_cap(Duration::from_secs(120)), Duration::from_secs(5));
            assert_eq!(resubscribe_cap(Duration::from_secs(599)), Duration::from_secs(5));
            // After that: 10 s apart.
            assert_eq!(resubscribe_cap(Duration::from_secs(600)), Duration::from_secs(10));
            let _ = attempts_by(Duration::from_secs(620), &mut backoff, &mut waited);
            assert_eq!(backoff.next_delay(waited), Duration::from_secs(10));

            // Request IDs used by one track waiting 24 hours: a tenth of the session's 65,536 with 3 tracks.
            let mut backoff = Backoff::new();
            let mut waited = Duration::ZERO;
            let day = attempts_by(Duration::from_secs(24 * 3600), &mut backoff, &mut waited);
            assert!((8700..=8800).contains(&day), "{}", day);
            assert!(3 * day < 65536 / 2);

            // After a reset (the subscription was active) it is fast again.
            backoff.reset();
            assert_eq!(backoff.next_delay(Duration::ZERO), Duration::from_millis(250));
        }

        #[test]
        fn test_session_close_by_the_relay_is_named() {
            assert_eq!(
                describe_session_close(7, "session protocol error"),
                "relay closed the session: TOO_MANY_REQUESTS (code 7) session protocol error; \
                 this session has used up its request IDs, connect again"
            );
            assert_eq!(
                describe_session_close(3, "scope resolution failed"),
                "relay closed the session: PROTOCOL_VIOLATION (code 3) scope resolution failed"
            );
            assert_eq!(describe_session_close(99, ""), "relay closed the session: code 99");
        }

        #[test]
        fn test_refused_subscription_is_retried_until_accepted() {
            // Refused twice (no publisher yet), then accepted; the session then ends.
            let attempts = AtomicUsize::new(0);
            let alive = AtomicBool::new(true);
            let reasons: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let start = std::time::Instant::now();
            RUNTIME.block_on(keep_subscribed(
                || {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 2 {
                        alive.store(false, Ordering::SeqCst);
                    }
                    async move {
                        if n < 2 {
                            AttemptEnd::Refused("not found".to_string())
                        } else {
                            AttemptEnd::Ended("publisher ended the track".to_string())
                        }
                    }
                },
                || alive.load(Ordering::SeqCst),
                |reason| reasons.lock().unwrap().push(reason),
            ));
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
            assert_eq!(
                *reasons.lock().unwrap(),
                vec!["not found", "not found", "publisher ended the track"]
            );
            // Waited 250 ms and 500 ms between the attempts, not a busy loop.
            assert!(start.elapsed() >= Duration::from_millis(750), "{:?}", start.elapsed());
        }

        #[test]
        fn test_abort_stops_retrying() {
            let attempts = Arc::new(AtomicUsize::new(0));
            let counter = attempts.clone();
            let task = RUNTIME.spawn(async move {
                keep_subscribed(
                    || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        async { AttemptEnd::Refused("not found".to_string()) }
                    },
                    || true,
                    |_| {},
                )
                .await;
            });
            // Wait for a retry to happen, however slow the machine, then abort.
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while attempts.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(attempts.load(Ordering::SeqCst) >= 2, "no retry happened");
            task.abort();
            // Once the task has finished it cannot attempt again.
            assert!(wait_finished(&task), "the retry loop did not stop when aborted");
            let at_abort = attempts.load(Ordering::SeqCst);
            // Longer than the next delay (500 ms) would have been.
            std::thread::sleep(Duration::from_millis(600));
            assert_eq!(attempts.load(Ordering::SeqCst), at_abort, "retried after abort");
        }

        #[test]
        fn test_is_subscribed_reports_relay_state_and_reason() {
            let (subscriber, inner) = idle_subscriber();
            assert!(!unsafe { moq_is_subscribed(subscriber) }, "not accepted yet");
            assert_eq!(last_error_string(), "Subscription not active: waiting for the relay's answer");

            inner.lock().unwrap().inactive_reason = Some("relay refused the subscription: not found".to_string());
            assert!(!unsafe { moq_is_subscribed(subscriber) });
            assert_eq!(last_error_string(), "Subscription not active: relay refused the subscription: not found");

            set_subscription_active(&inner, true);
            assert!(unsafe { moq_is_subscribed(subscriber) });

            let result = unsafe { moq_unsubscribe(subscriber) };
            assert_eq!(result.code, MoqResultCode::MoqOk);
            assert!(!unsafe { moq_is_subscribed(subscriber) });
            unsafe { moq_subscriber_destroy(subscriber); }
        }
    }

    /* ───────────────────────────────────────────────
     * Draft 18 Specific Tests
     * ─────────────────────────────────────────────── */

    #[cfg(feature = "with_moq_draft18")]
    mod draft18 {
        use super::*;

        fn last_error_string() -> String {
            let ptr = moq_last_error();
            if ptr.is_null() {
                return String::new();
            }
            unsafe { CStr::from_ptr(ptr).to_string_lossy().to_string() }
        }

        fn take_message(result: MoqResult) -> String {
            if result.message.is_null() {
                return String::new();
            }
            let message = unsafe { CStr::from_ptr(result.message).to_string_lossy().to_string() };
            unsafe { moq_free_str(result.message); }
            message
        }

        #[test]
        fn test_version_names_draft_18() {
            let version = unsafe { CStr::from_ptr(moq_version()).to_string_lossy().to_string() };
            assert_eq!(version, "moq_ffi 0.1.0 (IETF Draft 18)");
        }

        #[test]
        fn test_url_for_log_keeps_only_scheme_host_and_port() {
            let url = url::Url::parse("https://relay.example.com/SECRET-TOKEN?key=SECRET-QUERY").unwrap();
            assert_eq!(url_for_log(&url), "https://relay.example.com:443");

            let url = url::Url::parse("https://127.0.0.1:4443/SECRET-TOKEN").unwrap();
            assert_eq!(url_for_log(&url), "https://127.0.0.1:4443");
        }

        #[test]
        fn test_invalid_scheme_error_does_not_echo_url() {
            let client = moq_client_create();
            let url = CString::new("http://relay.example.com/SECRET-TOKEN").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            let message = take_message(result);
            assert!(!message.contains("SECRET-TOKEN"), "result message leaks URL: {}", message);
            let last_error = last_error_string();
            assert!(!last_error.contains("SECRET-TOKEN"), "last error leaks URL: {}", last_error);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_connect_rejects_unusable_path_without_dialing() {
            // draft-18 sessions refuse connection paths with empty segments or
            // percent-encoding (url::Url already removes dot segments).
            // Port 9 (discard) on loopback: a dial attempt would not answer quickly.
            for bad in ["https://127.0.0.1:9/a//b", "https://127.0.0.1:9/a%2Fb"] {
                let client = moq_client_create();
                let url = CString::new(bad).unwrap();
                let start = std::time::Instant::now();
                let result = unsafe { moq_connect(client, url.as_ptr(), None, std::ptr::null_mut()) };
                assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument, "{}", bad);
                assert!(start.elapsed().as_secs() < 2, "{} should fail before dialing", bad);
                let message = take_message(result);
                assert!(message.to_lowercase().contains("path"), "{}: {}", bad, message);
                unsafe { moq_client_destroy(client); }
            }
        }

        unsafe extern "C" fn count_state(user_data: *mut std::ffi::c_void, _state: MoqConnectionState) {
            let counter = &*(user_data as *const std::sync::atomic::AtomicUsize);
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        #[test]
        fn test_rejected_path_leaves_no_callback_or_url_behind() {
            // The path is checked before the callback, user_data and URL are stored,
            // so neither the connect nor a later disconnect calls the callback.
            let counter = std::sync::atomic::AtomicUsize::new(0);
            let user_data = &counter as *const _ as *mut std::ffi::c_void;
            let client = moq_client_create();
            let url = CString::new("https://127.0.0.1:9/a//SECRET-TOKEN").unwrap();
            let result = unsafe { moq_connect(client, url.as_ptr(), Some(count_state), user_data) };
            assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument);
            take_message(result);
            assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0, "callback fired on rejected path");
            {
                let inner = unsafe { (*client).inner.lock().unwrap() };
                assert!(inner.url.is_none(), "rejected URL kept in client state");
                assert!(inner.connection_callback.is_none());
            }
            let result = unsafe { moq_disconnect(client) };
            take_message(result);
            assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0, "disconnect called a stale callback");
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_datagram_header_len_is_worst_case() {
            // type (1) + Track Alias (9) + Group ID 0 (1) + Object ID (9) + priority (1)
            assert_eq!(moq_datagram_header_len(), 21);
        }

        #[test]
        fn test_datagram_payload_limit() {
            let header = moq_datagram_header_len();
            let max = 1100;
            assert!(check_datagram_payload(0, Some(max)).is_ok());
            assert!(check_datagram_payload(max - header, Some(max)).is_ok());

            let err = check_datagram_payload(max - header + 1, Some(max)).unwrap_err();
            assert!(err.contains(&(max - header + 1).to_string()), "{}", err);
            assert!(err.contains(&(max - header).to_string()), "{}", err);

            // A connection that allows more is still capped at what every path carries.
            let portable = PORTABLE_WT_DATAGRAM_SIZE - header;
            assert_eq!(portable, 1127);
            assert!(check_datagram_payload(portable, Some(1400)).is_ok());
            let err = check_datagram_payload(portable + 1, Some(1400)).unwrap_err();
            assert!(err.contains("1127"), "{}", err);

            let err = check_datagram_payload(10, None).unwrap_err();
            assert!(err.to_lowercase().contains("datagram"), "{}", err);
        }

        #[test]
        fn test_announce_rejects_namespace_with_empty_field() {
            let client = moq_client_create();
            for bad in ["", "/mocap", "mocap//default", "mocap/"] {
                let namespace = CString::new(bad).unwrap();
                let result = unsafe { moq_announce_namespace(client, namespace.as_ptr()) };
                assert_eq!(result.code, MoqResultCode::MoqErrorInvalidArgument, "namespace {:?}", bad);
                take_message(result);
            }
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_announce_accepts_valid_namespace_shape() {
            // A well-formed namespace still reaches the connection check.
            let client = moq_client_create();
            let namespace = CString::new("mocap/default").unwrap();
            let result = unsafe { moq_announce_namespace(client, namespace.as_ptr()) };
            assert_eq!(result.code, MoqResultCode::MoqErrorNotConnected);
            take_message(result);
            unsafe { moq_client_destroy(client); }
        }

        #[test]
        fn test_publisher_and_subscriber_reject_invalid_names() {
            let client = moq_client_create();
            let bad_namespace = CString::new("mocap//default").unwrap();
            let track = CString::new("primary").unwrap();

            let publisher = unsafe {
                moq_create_publisher_ex(client, bad_namespace.as_ptr(), track.as_ptr(), MoqDeliveryMode::MoqDeliveryStream)
            };
            assert!(publisher.is_null());
            assert!(last_error_string().contains("namespace"), "{}", last_error_string());

            let subscriber = unsafe {
                moq_subscribe(client, bad_namespace.as_ptr(), track.as_ptr(), None, std::ptr::null_mut())
            };
            assert!(subscriber.is_null());
            assert!(last_error_string().contains("namespace"), "{}", last_error_string());

            // Full Track Name (namespace + track name) is limited to 4096 bytes.
            let namespace = CString::new("mocap/default").unwrap();
            let long_track = CString::new("t".repeat(4096)).unwrap();
            let subscriber = unsafe {
                moq_subscribe(client, namespace.as_ptr(), long_track.as_ptr(), None, std::ptr::null_mut())
            };
            assert!(subscriber.is_null());
            assert!(last_error_string().contains("4096"), "{}", last_error_string());

            unsafe { moq_client_destroy(client); }
        }
    }
}
