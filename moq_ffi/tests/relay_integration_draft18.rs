// Live integration tests for the with_moq_draft18 build against a real relay.
//
// The relay comes from the environment:
// - MOQ_FFI_TEST_RELAY_URL: relay address only, e.g.
//   https://draft-18.cloudflare.mediaoverquic.com
// - MOQ_FFI_TEST_RELAY_TOKEN: optional relay connection token; when set it is
//   appended as the URL path (https://<relay>/<token>)
//
// Run:
//   cargo test --locked --features with_moq_draft18 --test relay_integration_draft18 -- --ignored --nocapture --test-threads=1
//
// With MOQ_FFI_TEST_RELAY_URL unset every test prints a "skipped" line and
// passes. The token and the full URL are never printed: output names the
// relay by scheme, host and port only, and any library error text is checked
// for the token before it is shown.

#![cfg(feature = "with_moq_draft18")]

use std::ffi::{c_void, CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use moq_ffi::*;

const URL_VAR: &str = "MOQ_FFI_TEST_RELAY_URL";
const TOKEN_VAR: &str = "MOQ_FFI_TEST_RELAY_TOKEN";
/// Optional: a subscribe-only token, for the test that publishing is refused.
const SUBSCRIBE_TOKEN_VAR: &str = "MOQ_FFI_TEST_RELAY_SUBSCRIBE_TOKEN";

/// Upper bound for one test; moq_connect alone may take its 30 s timeout.
const TEST_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone)]
struct Relay {
    url: String,
    token: Option<String>,
    display: String,
}

impl Relay {
    /// The relay from the environment, or None (with a "skipped" line).
    fn from_env(test: &str) -> Option<Relay> {
        let base = match std::env::var(URL_VAR) {
            Ok(v) if !v.trim().is_empty() => v.trim().trim_end_matches('/').to_string(),
            _ => {
                println!("{}: skipped: {} not set", test, URL_VAR);
                return None;
            }
        };
        let token = std::env::var(TOKEN_VAR).ok().filter(|t| !t.trim().is_empty()).map(|t| t.trim().to_string());
        let url = match &token {
            Some(t) => format!("{}/{}", base, t),
            None => base.clone(),
        };
        let display = display_address(&base);
        println!(
            "{}: relay {} ({})",
            test,
            display,
            if token.is_some() { "token set" } else { "no token" }
        );
        Some(Relay { url, token, display })
    }

    /// Library text made safe to print: the token, if present, is replaced.
    fn sanitize(&self, text: &str) -> String {
        match &self.token {
            Some(t) if text.contains(t.as_str()) => {
                println!("WARNING: library text contained the relay token (redacted below)");
                text.replace(t.as_str(), "<token>")
            }
            _ => text.to_string(),
        }
    }
}

/// scheme://host:port of a relay address; drops any path, query or userinfo.
fn display_address(base: &str) -> String {
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let has_port = host_port.rsplit_once(':').is_some_and(|(_, p)| p.chars().all(|c| c.is_ascii_digit())) && !host_port.ends_with(']');
    if has_port {
        format!("{}://{}", scheme, host_port)
    } else {
        format!("{}://{}:443", scheme, host_port)
    }
}

/// Runs `body` on its own thread. A panic message from the body is passed
/// on; a body that takes longer than TEST_TIMEOUT ends the whole test
/// process with a failure.
fn bounded(test: &'static str, body: impl FnOnce(Relay) + Send + 'static) {
    let Some(relay) = Relay::from_env(test) else { return };
    let _ = moq_init();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(relay)));
        let _ = tx.send(result);
    });
    match rx.recv_timeout(TEST_TIMEOUT) {
        Ok(Ok(())) => println!("{}: passed", test),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => {
            // The body is still running and cannot be stopped; letting the
            // next test start beside it would mix their output and sessions.
            eprintln!("{}: did not finish within {:?}; ending the test process", test, TEST_TIMEOUT);
            std::process::exit(1);
        }
    }
}

fn last_error(relay: &Relay) -> String {
    let ptr = moq_last_error();
    if ptr.is_null() {
        return "(none)".to_string();
    }
    relay.sanitize(&unsafe { CStr::from_ptr(ptr) }.to_string_lossy())
}

/// Code and sanitized message of a result; frees the message.
fn describe(relay: &Relay, result: MoqResult) -> (MoqResultCode, String) {
    let message = if result.message.is_null() {
        String::new()
    } else {
        let text = unsafe { CStr::from_ptr(result.message) }.to_string_lossy().to_string();
        unsafe { moq_free_str(result.message) };
        relay.sanitize(&text)
    };
    (result.code, message)
}

/// Connection states recorded by the connection callback, and the library's
/// last error as seen inside the FAILED callback (the session-end reason).
#[derive(Default)]
struct States(Mutex<Vec<MoqConnectionState>>, Mutex<Option<String>>);

impl States {
    fn list(&self) -> Vec<MoqConnectionState> {
        self.0.lock().unwrap().clone()
    }
    /// Unsanitized: pass through a sanitizer before printing.
    fn failure_reason(&self) -> Option<String> {
        self.1.lock().unwrap().clone()
    }
}

unsafe extern "C" fn on_state(user_data: *mut c_void, state: MoqConnectionState) {
    let states = &*(user_data as *const States);
    states.0.lock().unwrap().push(state);
    if state == MoqConnectionState::MoqStateFailed {
        let ptr = moq_last_error();
        if !ptr.is_null() {
            *states.1.lock().unwrap() = Some(CStr::from_ptr(ptr).to_string_lossy().to_string());
        }
    }
}

/// A connected client; disconnects and destroys on drop. The states live in a
/// Box so their address stays valid for the callback.
struct Client {
    ptr: *mut MoqClient,
    name: String,
    relay: Relay,
    states: Box<States>,
}

impl Client {
    fn connect(relay: &Relay, name: &str) -> Client {
        let ptr = moq_client_create();
        assert!(!ptr.is_null(), "moq_client_create failed");
        let states = Box::<States>::default();
        let url = CString::new(relay.url.as_str()).expect("relay URL contains a NUL byte");
        let start = Instant::now();
        let result = unsafe {
            moq_connect(ptr, url.as_ptr(), Some(on_state), &*states as *const States as *mut c_void)
        };
        let (code, message) = describe(relay, result);
        println!("[{}] moq_connect -> {:?} after {:.2?}, states {:?}", name, code, start.elapsed(), states.list());
        if code != MoqResultCode::MoqOk {
            let error = last_error(relay);
            unsafe { moq_client_destroy(ptr) };
            panic!("[{}] connect to {} failed: {:?}: {} (last error: {})", name, relay.display, code, message, error);
        }
        assert!(unsafe { moq_is_connected(ptr) }, "[{}] connected but moq_is_connected is false", name);
        Client { ptr, name: name.to_string(), relay: relay.clone(), states }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // A session that was lost during the test is usually why the test failed.
        if let Some(reason) = self.states.failure_reason() {
            println!("[{}] states {:?}; {}", self.name, self.states.list(), self.relay.sanitize(&reason));
        }
        unsafe {
            let result = moq_disconnect(self.ptr);
            if !result.message.is_null() {
                moq_free_str(result.message);
            }
            moq_client_destroy(self.ptr);
        }
    }
}

/// Payloads received by a data callback.
#[derive(Default)]
struct Sink(Mutex<Vec<Vec<u8>>>);

impl Sink {
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn take(&self) -> Vec<Vec<u8>> {
        self.0.lock().unwrap().clone()
    }
}

unsafe extern "C" fn on_data(user_data: *mut c_void, data: *const u8, len: usize) {
    let payload = std::slice::from_raw_parts(data, len).to_vec();
    (*(user_data as *const Sink)).0.lock().unwrap().push(payload);
}

/// A subscriber with its sink; destroyed before the sink on drop.
struct Subscription {
    ptr: *mut MoqSubscriber,
    relay: Relay,
    sink: Box<Sink>,
}

impl Subscription {
    fn new(client: &Client, namespace: &str, track: &str) -> Subscription {
        let sink = Box::<Sink>::default();
        let ns = CString::new(namespace).unwrap();
        let tr = CString::new(track).unwrap();
        let ptr = unsafe {
            moq_subscribe(client.ptr, ns.as_ptr(), tr.as_ptr(), Some(on_data), &*sink as *const Sink as *mut c_void)
        };
        assert!(!ptr.is_null(), "moq_subscribe failed for {}/{}", namespace, track);
        Subscription { ptr, relay: client.relay.clone(), sink }
    }

    /// Waits until the relay has accepted the subscription, and prints each
    /// answer it gave until then. After `within` the result is false, but it
    /// keeps watching for LATE to print how late the acceptance was.
    fn wait_active(&self, within: Duration) -> bool {
        const LATE: Duration = Duration::from_secs(20);
        let start = Instant::now();
        let mut last_reason = String::new();
        while start.elapsed() < within + LATE {
            if unsafe { moq_is_subscribed(self.ptr) } {
                let in_time = start.elapsed() < within;
                if !in_time {
                    println!("  accepted only after {:.2?}", start.elapsed());
                }
                return in_time;
            }
            let reason = last_error(&self.relay);
            if reason != last_reason {
                println!("  +{:.2?}: {}", start.elapsed(), reason);
                last_reason = reason;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn wait_for(&self, count: usize, within: Duration) -> usize {
        let start = Instant::now();
        while self.sink.count() < count && start.elapsed() < within {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.sink.count()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        unsafe { moq_subscriber_destroy(self.ptr) };
    }
}

struct Publisher(*mut MoqPublisher);

impl Publisher {
    fn new(client: &Client, namespace: &str, track: &str, mode: MoqDeliveryMode) -> Publisher {
        let ns = CString::new(namespace).unwrap();
        let tr = CString::new(track).unwrap();
        let ptr = unsafe { moq_create_publisher_ex(client.ptr, ns.as_ptr(), tr.as_ptr(), mode) };
        assert!(!ptr.is_null(), "moq_create_publisher_ex failed for {}/{}", namespace, track);
        Publisher(ptr)
    }

    fn publish(&self, payload: &[u8], mode: MoqDeliveryMode) -> MoqResult {
        unsafe { moq_publish_data(self.0, payload.as_ptr(), payload.len(), mode) }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        unsafe { moq_publisher_destroy(self.0) };
    }
}

fn announce(relay: &Relay, client: &Client, namespace: &str) {
    let ns = CString::new(namespace).unwrap();
    let (code, message) = describe(relay, unsafe { moq_announce_namespace(client.ptr, ns.as_ptr()) });
    assert_eq!(code, MoqResultCode::MoqOk, "announce {} failed: {}", namespace, message);
}

/// A namespace no other run uses.
fn unique_namespace() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!(
        "moq-ffi-test/{:x}{:x}{:x}",
        nanos,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

/// Payload `k` of a run: binary bytes (0x00 and 0xff included), first byte `k`.
fn payload(seed: u8, k: u8, len: usize) -> Vec<u8> {
    let mut p: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed).wrapping_add(k)).collect();
    p[0] = k;
    p
}

/// The sequence byte of each payload, for readable failure messages.
fn first_bytes(payloads: &[Vec<u8>]) -> Vec<u8> {
    payloads.iter().map(|p| p.first().copied().unwrap_or(0)).collect()
}

/// What delivery guarantees, and what these tests may assert: each object
/// at most once, and whole. Not order across all objects: stream mode orders
/// the objects of one 20 ms group (one QUIC stream), but separate groups'
/// streams can arrive in either order; datagrams have no order either.
///
/// Checks that `received` holds exactly the objects of `expected`, each once
/// and byte-exact, in any order, and returns how many of them arrived after
/// an object published later (0 when in publish order). `label` names the
/// case in the output, which always reports the count.
fn assert_same_objects(label: &str, received: &[Vec<u8>], expected: &[Vec<u8>]) -> usize {
    let position = |object: &Vec<u8>| expected.iter().position(|e| e == object);
    let mut sorted_received = received.to_vec();
    sorted_received.sort();
    let mut sorted_expected = expected.to_vec();
    sorted_expected.sort();
    assert!(
        sorted_received == sorted_expected,
        "{}: received objects differ from those published: got {:?}, want {:?} (sequence bytes)",
        label,
        first_bytes(received),
        first_bytes(expected)
    );
    let out_of_order = out_of_order_count(received.iter().filter_map(position));
    println!("{}: {} objects, each once and intact; {} out of publish order", label, received.len(), out_of_order);
    out_of_order
}

/// How many items arrived after an item that comes later in publish order.
fn out_of_order_count<T: PartialOrd + Copy>(arrival: impl IntoIterator<Item = T>) -> usize {
    let mut highest: Option<T> = None;
    let mut count = 0;
    for item in arrival {
        match highest {
            Some(h) if item < h => count += 1,
            _ => highest = Some(item),
        }
    }
    count
}

#[test]
fn out_of_order_count_counts_late_arrivals() {
    assert_eq!(out_of_order_count([1, 2, 3, 4]), 0);
    assert_eq!(out_of_order_count([1, 3, 2, 4]), 1);
    assert_eq!(out_of_order_count([44, 85, 87, 86, 88]), 1);
    assert_eq!(out_of_order_count([3, 1, 2]), 2);
}

#[test]
fn assert_same_objects_tolerates_reordering_only() {
    let sent: Vec<Vec<u8>> = (1..=4u8).map(|k| payload(1, k, 8)).collect();
    // The swap seen against Cloudflare (objects 86 and 87): accepted, counted.
    let swapped = vec![sent[0].clone(), sent[2].clone(), sent[1].clone(), sent[3].clone()];
    assert_eq!(assert_same_objects("swapped", &swapped, &sent), 1);
    // A duplicate, a missing object or a changed byte still fails.
    let duplicated = vec![sent[0].clone(), sent[1].clone(), sent[1].clone(), sent[3].clone()];
    assert!(std::panic::catch_unwind(|| assert_same_objects("duplicated", &duplicated, &sent)).is_err());
    let mut corrupted = sent.clone();
    corrupted[2][5] ^= 1;
    assert!(std::panic::catch_unwind(|| assert_same_objects("corrupted", &corrupted, &sent)).is_err());
    assert!(std::panic::catch_unwind(|| assert_same_objects("missing", &sent[..3], &sent)).is_err());
}

/// Time for PUBLISH_NAMESPACE and SUBSCRIBE to settle at the relay.
const SETTLE: Duration = Duration::from_millis(1500);
const DELIVERY: Duration = Duration::from_secs(10);

fn pubsub_byte_exact(relay: Relay, mode: MoqDeliveryMode) {
    let namespace = unique_namespace();
    println!("namespace {}", namespace);
    let pub_client = Client::connect(&relay, "pub");
    let sub_client = Client::connect(&relay, "sub");
    announce(&relay, &pub_client, &namespace);
    let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
    std::thread::sleep(SETTLE);
    let subscription = Subscription::new(&sub_client, &namespace, "primary");
    std::thread::sleep(SETTLE);

    let sent: Vec<Vec<u8>> = (1..=10u8).map(|k| payload(3, k, 16 + 60 * k as usize)).collect();
    for p in &sent {
        let (code, message) = describe(&relay, publisher.publish(p, mode));
        assert_eq!(code, MoqResultCode::MoqOk, "publish failed: {}", message);
        std::thread::sleep(Duration::from_millis(50));
    }
    let got = subscription.wait_for(sent.len(), DELIVERY);
    let received = subscription.sink.take();
    println!("{:?}: published {}, received {}", mode, sent.len(), got);
    assert_same_objects(&format!("{:?}", mode), &received, &sent);
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_connect_reaches_connected() {
    bounded("live_connect_reaches_connected", |relay| {
        let client = Client::connect(&relay, "client");
        let states = client.states.list();
        assert_eq!(
            states,
            vec![MoqConnectionState::MoqStateConnecting, MoqConnectionState::MoqStateConnected],
            "unexpected state sequence"
        );
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_stream_pubsub_byte_exact() {
    bounded("live_stream_pubsub_byte_exact", |relay| pubsub_byte_exact(relay, MoqDeliveryMode::MoqDeliveryStream));
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_datagram_pubsub_byte_exact() {
    bounded("live_datagram_pubsub_byte_exact", |relay| pubsub_byte_exact(relay, MoqDeliveryMode::MoqDeliveryDatagram));
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_namespaces_are_isolated() {
    bounded("live_namespaces_are_isolated", |relay| {
        let (ns_a, ns_b) = (unique_namespace(), unique_namespace());
        println!("namespaces {} and {}", ns_a, ns_b);
        let client_a = Client::connect(&relay, "pubA");
        let client_b = Client::connect(&relay, "pubB");
        let sub_client = Client::connect(&relay, "sub");
        announce(&relay, &client_a, &ns_a);
        announce(&relay, &client_b, &ns_b);
        let pub_a = Publisher::new(&client_a, &ns_a, "primary", MoqDeliveryMode::MoqDeliveryStream);
        let pub_b = Publisher::new(&client_b, &ns_b, "primary", MoqDeliveryMode::MoqDeliveryStream);
        std::thread::sleep(SETTLE);
        let sub_a = Subscription::new(&sub_client, &ns_a, "primary");
        let sub_b = Subscription::new(&sub_client, &ns_b, "primary");
        std::thread::sleep(SETTLE);

        let sent_a: Vec<Vec<u8>> = (1..=5u8).map(|k| payload(0xA0, k, 100)).collect();
        let sent_b: Vec<Vec<u8>> = (1..=5u8).map(|k| payload(0xB0, k, 100)).collect();
        for (a, b) in sent_a.iter().zip(&sent_b) {
            describe(&relay, pub_a.publish(a, MoqDeliveryMode::MoqDeliveryStream));
            describe(&relay, pub_b.publish(b, MoqDeliveryMode::MoqDeliveryStream));
            std::thread::sleep(Duration::from_millis(50));
        }
        sub_a.wait_for(5, DELIVERY);
        sub_b.wait_for(5, DELIVERY);
        let (got_a, got_b) = (sub_a.sink.take(), sub_b.sink.take());
        println!("namespace A received {}, namespace B received {}", got_a.len(), got_b.len());
        // Each namespace exactly its own payloads (the two seeds never collide).
        assert_same_objects("namespace A", &got_a, &sent_a);
        assert_same_objects("namespace B", &got_b, &sent_b);
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_oversized_datagram_is_refused() {
    bounded("live_oversized_datagram_is_refused", |relay| {
        let namespace = unique_namespace();
        let pub_client = Client::connect(&relay, "pub");
        let sub_client = Client::connect(&relay, "sub");
        announce(&relay, &pub_client, &namespace);
        let mode = MoqDeliveryMode::MoqDeliveryDatagram;
        let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
        std::thread::sleep(SETTLE);
        let subscription = Subscription::new(&sub_client, &namespace, "primary");
        std::thread::sleep(SETTLE);

        let first = payload(9, 1, 200);
        assert_eq!(describe(&relay, publisher.publish(&first, mode)).0, MoqResultCode::MoqOk);
        std::thread::sleep(Duration::from_millis(100));
        let (code, message) = describe(&relay, publisher.publish(&vec![0x55; 4000], mode));
        println!("4000-byte datagram -> {:?}: {}", code, message);
        assert_eq!(code, MoqResultCode::MoqErrorInvalidArgument, "oversized datagram was not refused");
        let last = payload(9, 2, 200);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(describe(&relay, publisher.publish(&last, mode)).0, MoqResultCode::MoqOk);

        subscription.wait_for(2, DELIVERY);
        let received = subscription.sink.take();
        println!("received {} datagrams after the refused one", received.len());
        assert_same_objects("datagrams around the refused one", &received, &[first, last]);
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_unsubscribe_then_resubscribe() {
    bounded("live_unsubscribe_then_resubscribe", |relay| {
        let namespace = unique_namespace();
        let pub_client = Client::connect(&relay, "pub");
        let sub_client = Client::connect(&relay, "sub");
        announce(&relay, &pub_client, &namespace);
        let mode = MoqDeliveryMode::MoqDeliveryStream;
        let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
        std::thread::sleep(SETTLE);

        let first = Subscription::new(&sub_client, &namespace, "primary");
        std::thread::sleep(SETTLE);
        let batch1: Vec<Vec<u8>> = (1..=3u8).map(|k| payload(1, k, 64)).collect();
        for p in &batch1 {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        first.wait_for(3, DELIVERY);
        let (code, _) = describe(&relay, unsafe { moq_unsubscribe(first.ptr) });
        assert_eq!(code, MoqResultCode::MoqOk);
        assert!(!unsafe { moq_is_subscribed(first.ptr) });

        for k in 4..=6u8 {
            describe(&relay, publisher.publish(&payload(1, k, 64), mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(1));
        // Nothing published after the unsubscribe arrived on the first handle.
        assert_same_objects("first subscription", &first.sink.take(), &batch1);
        assert!(unsafe { moq_is_connected(sub_client.ptr) }, "unsubscribe ended the session");

        let second = Subscription::new(&sub_client, &namespace, "primary");
        std::thread::sleep(SETTLE);
        let batch2: Vec<Vec<u8>> = (7..=9u8).map(|k| payload(1, k, 64)).collect();
        for p in &batch2 {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        second.wait_for(3, DELIVERY);
        println!("first subscription {} payloads, second {}", first.sink.count(), second.sink.count());
        assert_same_objects("second subscription", &second.sink.take(), &batch2);
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_second_subscribe_to_a_track_is_refused() {
    bounded("live_second_subscribe_to_a_track_is_refused", |relay| {
        let namespace = unique_namespace();
        let mode = MoqDeliveryMode::MoqDeliveryStream;
        let pub_client = Client::connect(&relay, "pub");
        let sub_client = Client::connect(&relay, "sub");
        announce(&relay, &pub_client, &namespace);
        let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
        std::thread::sleep(SETTLE);

        let first = Subscription::new(&sub_client, &namespace, "primary");
        assert!(first.wait_active(RESUBSCRIBE), "first subscription was not accepted");

        let ns = CString::new(namespace.as_str()).unwrap();
        let track = CString::new("primary").unwrap();
        let second = unsafe { moq_subscribe(sub_client.ptr, ns.as_ptr(), track.as_ptr(), None, std::ptr::null_mut()) };
        let error = last_error(&relay);
        if !second.is_null() {
            unsafe { moq_subscriber_destroy(second) };
            panic!("a second subscriber for the same track was created");
        }
        println!("second subscribe -> NULL: {}", error);
        assert!(error.contains("Already subscribed"), "{}", error);
        assert!(unsafe { moq_is_subscribed(first.ptr) }, "the refused subscribe disturbed the first");

        // Destroying the first frees the track for a new subscriber at once.
        drop(first);
        let again = Subscription::new(&sub_client, &namespace, "primary");
        assert!(again.wait_active(RESUBSCRIBE), "resubscribe after destroy was not accepted");
        let sent: Vec<Vec<u8>> = (1..=3u8).map(|k| payload(8, k, 64)).collect();
        for p in &sent {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        again.wait_for(3, DELIVERY);
        assert_same_objects("resubscribed handle", &again.sink.take(), &sent);
    });
}

/// A publisher that keeps publishing numbered payloads until stopped.
/// Returns the stop flag, the count published so far and the thread.
fn publish_continuously(
    publisher: Publisher,
    mode: MoqDeliveryMode,
) -> (std::sync::Arc<std::sync::atomic::AtomicBool>, std::sync::Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
    struct SendPublisher(Publisher);
    unsafe impl Send for SendPublisher {}
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let published = std::sync::Arc::new(AtomicUsize::new(0));
    let (stop_flag, counter, publisher) = (stop.clone(), published.clone(), SendPublisher(publisher));
    let thread = std::thread::spawn(move || {
        let publisher = publisher;
        while !stop_flag.load(Ordering::SeqCst) {
            let seq = counter.load(Ordering::SeqCst) as u32 + 1;
            let mut data = vec![7u8; 64];
            data[..4].copy_from_slice(&seq.to_le_bytes());
            let result = publisher.0.publish(&data, mode);
            if !result.message.is_null() {
                unsafe { moq_free_str(result.message) };
            }
            counter.store(seq as usize, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    (stop, published, thread)
}

fn sequence_numbers(payloads: &[Vec<u8>]) -> Vec<u32> {
    payloads.iter().map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]])).collect()
}

/// A sender publishes continuously while the receiver joins late, then
/// leaves and rejoins twice. Nothing may arrive twice or out of order.
fn no_duplicates_across_resubscribe(relay: Relay, mode: MoqDeliveryMode) {
    let namespace = unique_namespace();
    let pub_client = Client::connect(&relay, "pub");
    let sub_client = Client::connect(&relay, "sub");
    announce(&relay, &pub_client, &namespace);
    let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
    let (stop, published, thread) = publish_continuously(publisher, mode);

    let mut all: Vec<u32> = Vec::new();
    for round in 1..=3 {
        std::thread::sleep(Duration::from_secs(1));
        let at_subscribe = published.load(Ordering::SeqCst);
        let subscription = Subscription::new(&sub_client, &namespace, "primary");
        assert!(subscription.wait_active(RESUBSCRIBE), "subscription {} was not accepted", round);
        std::thread::sleep(Duration::from_millis(1500));
        if round == 2 {
            describe(&relay, unsafe { moq_unsubscribe(subscription.ptr) });
        }
        let received = sequence_numbers(&subscription.sink.take());
        drop(subscription);
        println!(
            "{:?} subscription {}: {} published when subscribing; received {} objects, first {:?}, last {:?}",
            mode,
            round,
            at_subscribe,
            received.len(),
            received.first(),
            received.last()
        );
        assert!(!received.is_empty(), "subscription {} received nothing", round);
        // Strict: no object twice. Order is reported, not required (see
        // assert_same_objects): stream-mode objects use separate streams.
        let mut distinct = received.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), received.len(), "subscription {} received an object twice: {:?}", round, received);
        println!(
            "{:?} subscription {}: {} out of publish order",
            mode,
            round,
            out_of_order_count(received.iter().copied())
        );
        all.extend(received);
    }
    stop.store(true, Ordering::SeqCst);
    let _ = thread.join();

    let mut sorted = all.clone();
    sorted.sort_unstable();
    sorted.dedup();
    println!("{:?}: {} objects received in total, {} distinct", mode, all.len(), sorted.len());
    assert_eq!(sorted.len(), all.len(), "an object was delivered twice across resubscribes");
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_stream_no_duplicates_across_resubscribe() {
    bounded("live_stream_no_duplicates_across_resubscribe", |relay| {
        no_duplicates_across_resubscribe(relay, MoqDeliveryMode::MoqDeliveryStream)
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_datagram_no_duplicates_across_resubscribe() {
    bounded("live_datagram_no_duplicates_across_resubscribe", |relay| {
        no_duplicates_across_resubscribe(relay, MoqDeliveryMode::MoqDeliveryDatagram)
    });
}

/// The longest the library waits between subscribe attempts, with margin.
const RESUBSCRIBE: Duration = Duration::from_secs(8);

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_subscribe_before_announce() {
    bounded("live_subscribe_before_announce", |relay| {
        let namespace = unique_namespace();
        let mode = MoqDeliveryMode::MoqDeliveryStream;
        let pub_client = Client::connect(&relay, "pub");
        let sub_client = Client::connect(&relay, "sub");

        // The receiver starts 2 s before its sender.
        let subscription = Subscription::new(&sub_client, &namespace, "primary");
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            !unsafe { moq_is_subscribed(subscription.ptr) },
            "moq_is_subscribed is true although nothing publishes the track"
        );
        let reason = last_error(&relay);
        println!("before announce: is_subscribed=false, reason: {}", reason);

        announce(&relay, &pub_client, &namespace);
        let publisher = Publisher::new(&pub_client, &namespace, "primary", mode);
        let waited = Instant::now();
        assert!(
            subscription.wait_active(RESUBSCRIBE),
            "subscription made before the announce was not accepted within {:?} of it",
            RESUBSCRIBE
        );
        println!("subscription accepted {:.2?} after the announce", waited.elapsed());

        let sent: Vec<Vec<u8>> = (1..=10u8).map(|k| payload(5, k, 64)).collect();
        for p in &sent {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        subscription.wait_for(sent.len(), DELIVERY);
        let received = subscription.sink.take();
        println!("published {} after acceptance, received {}", sent.len(), received.len());
        assert_same_objects("published after acceptance", &received, &sent);
    });
}

/// A sender is replaced by a new client, then recreates its publisher. Each
/// new publisher numbers its objects from the start again (stream: group 0,
/// datagram: object 0 of group 0), below what the first sender reached; the
/// waiting subscriber must still get every new sender's FIRST objects.
fn publisher_restart_resumes(relay: Relay, mode: MoqDeliveryMode) {
    {
        let namespace = unique_namespace();
        let sub_client = Client::connect(&relay, "sub");

        let first_sender = Client::connect(&relay, "pub1");
        announce(&relay, &first_sender, &namespace);
        let publisher = Publisher::new(&first_sender, &namespace, "primary", mode);
        std::thread::sleep(SETTLE);
        let subscription = Subscription::new(&sub_client, &namespace, "primary");
        assert!(subscription.wait_active(RESUBSCRIBE), "first subscription was not accepted");
        // More objects than the later senders publish, so that their object
        // numbers all lie below the largest this sender reached.
        let batch1: Vec<Vec<u8>> = (1..=20u8).map(|k| payload(6, k, 64)).collect();
        for p in &batch1 {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        subscription.wait_for(batch1.len(), DELIVERY);

        // The sender goes away entirely and a new one takes its place.
        drop(publisher);
        drop(first_sender);
        let gone = Instant::now();
        while unsafe { moq_is_subscribed(subscription.ptr) } && gone.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        println!(
            "sender gone: is_subscribed={} after {:.2?}, reason: {}",
            unsafe { moq_is_subscribed(subscription.ptr) },
            gone.elapsed(),
            last_error(&relay)
        );
        std::thread::sleep(Duration::from_secs(1));

        let second_sender = Client::connect(&relay, "pub2");
        announce(&relay, &second_sender, &namespace);
        let publisher = Publisher::new(&second_sender, &namespace, "primary", mode);
        let waited = Instant::now();
        assert!(
            subscription.wait_active(RESUBSCRIBE),
            "subscriber did not pick the new sender up within {:?}",
            RESUBSCRIBE
        );
        println!("subscription accepted again {:.2?} after the new announce", waited.elapsed());
        let batch2: Vec<Vec<u8>> = (31..=35u8).map(|k| payload(6, k, 64)).collect();
        for p in &batch2 {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        subscription.wait_for(batch1.len() + batch2.len(), DELIVERY);

        // The sender keeps its session but destroys and recreates the publisher.
        drop(publisher);
        std::thread::sleep(Duration::from_secs(1));
        let publisher = Publisher::new(&second_sender, &namespace, "primary", mode);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            subscription.wait_active(RESUBSCRIBE),
            "subscriber did not pick the recreated publisher up within {:?}",
            RESUBSCRIBE
        );
        let batch3: Vec<Vec<u8>> = (41..=45u8).map(|k| payload(6, k, 64)).collect();
        for p in &batch3 {
            describe(&relay, publisher.publish(p, mode));
            std::thread::sleep(Duration::from_millis(50));
        }
        subscription.wait_for(30, DELIVERY);

        let received = subscription.sink.take();
        let expected: Vec<Vec<u8>> = batch1.into_iter().chain(batch2).chain(batch3).collect();
        println!("{:?}: received sequence {:?}", mode, first_bytes(&received));
        // Every sender's payloads once, from its first; the senders are
        // seconds apart, so only reordering within a sender's burst can occur.
        assert_same_objects(&format!("{:?} across restarts", mode), &received, &expected);
    }
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_publisher_restart_resumes() {
    bounded("live_publisher_restart_resumes", |relay| {
        publisher_restart_resumes(relay, MoqDeliveryMode::MoqDeliveryStream)
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_datagram_publisher_restart_resumes() {
    bounded("live_datagram_publisher_restart_resumes", |relay| {
        publisher_restart_resumes(relay, MoqDeliveryMode::MoqDeliveryDatagram)
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_clean_disconnect() {
    bounded("live_clean_disconnect", |relay| {
        let client = Client::connect(&relay, "client");
        let (code, _) = describe(&relay, unsafe { moq_disconnect(client.ptr) });
        assert_eq!(code, MoqResultCode::MoqOk);
        assert!(!unsafe { moq_is_connected(client.ptr) });
        // A late session-end report would show up as a second end state.
        std::thread::sleep(Duration::from_secs(2));
        let states = client.states.list();
        println!("states {:?}", states);
        assert_eq!(
            states,
            vec![
                MoqConnectionState::MoqStateConnecting,
                MoqConnectionState::MoqStateConnected,
                MoqConnectionState::MoqStateDisconnected
            ]
        );
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and MOQ_FFI_TEST_RELAY_TOKEN and run with --ignored"]
fn live_wrong_token_fails() {
    bounded("live_wrong_token_fails", |relay| {
        let Some(token) = relay.token.clone() else {
            println!("live_wrong_token_fails: skipped: {} not set", TOKEN_VAR);
            return;
        };
        // Flip one character (last one) so the token is wrong but well-formed.
        let mut chars: Vec<char> = token.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == 'A' { 'B' } else { 'A' };
        let wrong: String = chars.into_iter().collect();
        let base = relay.url.strip_suffix(token.as_str()).unwrap_or(&relay.url).to_string();
        let wrong_relay = Relay {
            url: format!("{}{}", base, wrong),
            token: Some(token.clone()),
            display: relay.display.clone(),
        };
        let sanitize = |text: &str| wrong_relay.sanitize(text).replace(wrong.as_str(), "<wrong-token>");

        let ptr = moq_client_create();
        let states = Box::<States>::default();
        let url = CString::new(wrong_relay.url.as_str()).unwrap();
        let start = Instant::now();
        let result = unsafe {
            moq_connect(ptr, url.as_ptr(), Some(on_state), &*states as *const States as *mut c_void)
        };
        let code = result.code;
        let message = if result.message.is_null() {
            String::new()
        } else {
            let text = unsafe { CStr::from_ptr(result.message) }.to_string_lossy().to_string();
            unsafe { moq_free_str(result.message) };
            text
        };
        println!(
            "wrong token: moq_connect -> {:?} after {:.2?}: {}",
            code,
            start.elapsed(),
            sanitize(&message)
        );

        let mut outcome = None;
        if code != MoqResultCode::MoqOk {
            outcome = Some("connect refused");
        } else {
            // Connected: see whether the relay ends the session or refuses to publish.
            let namespace = unique_namespace();
            let ns = CString::new(namespace.as_str()).unwrap();
            let announce = unsafe { moq_announce_namespace(ptr, ns.as_ptr()) };
            if !announce.message.is_null() {
                unsafe { moq_free_str(announce.message) };
            }
            let wait = Instant::now();
            while wait.elapsed() < Duration::from_secs(10) {
                if !unsafe { moq_is_connected(ptr) } {
                    outcome = Some("session ended after connect");
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        println!("wrong token: states {:?}, outcome {:?}", states.list(), outcome);
        println!(
            "wrong token: reason reported to the FAILED callback: {}",
            states.failure_reason().map(|r| sanitize(&r)).unwrap_or_else(|| "(none)".to_string())
        );
        unsafe {
            let result = moq_disconnect(ptr);
            if !result.message.is_null() {
                moq_free_str(result.message);
            }
            moq_client_destroy(ptr);
        }
        assert!(outcome.is_some(), "relay accepted a modified token and kept the session for 10 s");
    });
}

#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and MOQ_FFI_TEST_RELAY_SUBSCRIBE_TOKEN and run with --ignored"]
fn live_subscribe_only_token_cannot_announce() {
    bounded("live_subscribe_only_token_cannot_announce", |relay| {
        let token = match std::env::var(SUBSCRIBE_TOKEN_VAR) {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                println!("live_subscribe_only_token_cannot_announce: skipped: {} not set", SUBSCRIBE_TOKEN_VAR);
                return;
            }
        };
        let base = match &relay.token {
            Some(t) => relay.url.strip_suffix(t.as_str()).unwrap_or(&relay.url).trim_end_matches('/').to_string(),
            None => relay.url.clone(),
        };
        let read_only = Relay {
            url: format!("{}/{}", base, token),
            token: Some(token),
            display: relay.display.clone(),
        };
        let client = Client::connect(&read_only, "subscribe-only");
        let namespace = unique_namespace();
        let ns = CString::new(namespace.as_str()).unwrap();
        let mode = MoqDeliveryMode::MoqDeliveryStream;

        // The announce does not wait for the relay.
        let start = Instant::now();
        let (code, message) = describe(&read_only, unsafe { moq_announce_namespace(client.ptr, ns.as_ptr()) });
        let took = start.elapsed();
        println!("announce with a subscribe-only token -> {:?} after {:.2?} {}", code, took, message);
        assert_eq!(code, MoqResultCode::MoqOk, "announce must return before the relay answers");
        assert!(took < Duration::from_millis(50), "announce held the caller for {:?}", took);

        // As the plugin does: the publisher is created straight away. The
        // refusal then shows at the first publishes, or at create-publisher.
        let track = CString::new("primary").unwrap();
        let publisher = unsafe { moq_create_publisher_ex(client.ptr, ns.as_ptr(), track.as_ptr(), mode) };
        let mut reason = None;
        let waited = Instant::now();
        if publisher.is_null() {
            reason = Some(format!("create-publisher: {}", last_error(&read_only)));
        } else {
            while waited.elapsed() < Duration::from_secs(10) {
                let data = [1u8, 2, 3];
                let result = unsafe { moq_publish_data(publisher, data.as_ptr(), data.len(), mode) };
                let (code, message) = describe(&read_only, result);
                if code != MoqResultCode::MoqOk {
                    reason = Some(format!("publish -> {:?}: {}", code, message));
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe { moq_publisher_destroy(publisher) };
        }
        println!("refusal surfaced after {:.2?}: {:?}", waited.elapsed(), reason);
        let reason = reason.expect("the relay's refusal never reached the publisher within 10 s");
        assert!(reason.contains("Relay refused the namespace"), "unexpected failure text: {}", reason);
        assert!(unsafe { moq_is_connected(client.ptr) }, "refused announce ended the session");

        // Once known, a new publisher for the namespace is refused with the reason.
        let publisher = unsafe { moq_create_publisher_ex(client.ptr, ns.as_ptr(), track.as_ptr(), mode) };
        if !publisher.is_null() {
            unsafe { moq_publisher_destroy(publisher) };
            panic!("publisher created for a namespace the relay refused");
        }
        let error = last_error(&read_only);
        println!("publisher for the refused namespace: none ({})", error);
        assert!(error.contains("Relay refused the namespace"), "{}", error);

        // And the namespace can be announced again (the relay will refuse again).
        let (code, _) = describe(&read_only, unsafe { moq_announce_namespace(client.ptr, ns.as_ptr()) });
        assert_eq!(code, MoqResultCode::MoqOk, "a refused namespace could not be announced again");
    });
}

#[test]
fn display_address_never_includes_a_path() {
    assert_eq!(display_address("https://relay.example.com"), "https://relay.example.com:443");
    assert_eq!(display_address("https://127.0.0.1:4443"), "https://127.0.0.1:4443");
    assert_eq!(display_address("https://relay.example.com/SECRET"), "https://relay.example.com:443");
    assert_eq!(display_address("https://user:pw@relay.example.com:8443/SECRET?x=1"), "https://relay.example.com:8443");
}

/// Publishes `payloads` with no pause between them and checks the publish
/// results.
fn publish_back_to_back(relay: &Relay, publisher: &Publisher, payloads: &[Vec<u8>]) {
    for p in payloads {
        let (code, message) = describe(relay, publisher.publish(p, MoqDeliveryMode::MoqDeliveryStream));
        assert_eq!(code, MoqResultCode::MoqOk, "publish failed: {}", message);
    }
}

/// Burst payloads: sequence byte `k` first, lengths 16 to about 1,100 bytes.
fn burst_payloads(seed: u8, first: u8, count: usize) -> Vec<Vec<u8>> {
    (0..count).map(|i| first + i as u8).map(|k| payload(seed, k, 16 + (k as usize * 37) % 1100)).collect()
}

/// Prints "received K of N" and the sequence bytes that arrived, sorted.
fn report_burst(label: &str, received: &[Vec<u8>], sent: &[Vec<u8>]) {
    let mut arrived = first_bytes(received);
    arrived.sort_unstable();
    println!("{}: received {} of {}; sequence bytes arrived: {:?}", label, received.len(), sent.len(), arrived);
}

/// Wait for a subscription that has been accepted: the plugin's receivers
/// subscribe long before anything is published.
const ACCEPTED_IDLE: Duration = Duration::from_millis(500);
/// Delivery wait for a burst; returns early once everything has arrived.
const BURST_DELIVERY: Duration = Duration::from_secs(8);

/// One stream-mode case: `tracks` tracks of a fresh namespace, each
/// subscribed and accepted before anything is published; with `warm`, one
/// object first that must arrive before the burst; then `n` payloads per
/// track back to back. Every payload must arrive once and intact. Reports
/// every track before asserting.
fn burst_case(relay: &Relay, label: &str, tracks: &[&str], n: usize, warm: bool) {
    let namespace = unique_namespace();
    println!("{}: namespace {}", label, namespace);
    let pub_client = Client::connect(relay, "pub");
    let sub_client = Client::connect(relay, "sub");
    announce(relay, &pub_client, &namespace);
    let publishers: Vec<Publisher> =
        tracks.iter().map(|t| Publisher::new(&pub_client, &namespace, t, MoqDeliveryMode::MoqDeliveryStream)).collect();
    std::thread::sleep(SETTLE);
    let subscriptions: Vec<Subscription> = tracks.iter().map(|t| Subscription::new(&sub_client, &namespace, t)).collect();
    for (track, subscription) in tracks.iter().zip(&subscriptions) {
        assert!(subscription.wait_active(RESUBSCRIBE), "{}: subscription to {} was not accepted", label, track);
    }
    std::thread::sleep(ACCEPTED_IDLE);

    let mut first = 1u8;
    if warm {
        let warm_payloads = burst_payloads(9, first, 1);
        for publisher in &publishers {
            publish_back_to_back(relay, publisher, &warm_payloads);
        }
        for (track, subscription) in tracks.iter().zip(&subscriptions) {
            subscription.wait_for(1, DELIVERY);
            assert_same_objects(&format!("{} {} warm-up object", label, track), &subscription.sink.take(), &warm_payloads);
        }
        first += 1;
    }

    let sent = burst_payloads(9, first, n);
    for publisher in &publishers {
        publish_back_to_back(relay, publisher, &sent);
    }
    // The warm-up object arrived (checked above) before the burst was published.
    let before = usize::from(warm);
    for subscription in &subscriptions {
        subscription.wait_for(before + n, BURST_DELIVERY);
    }
    let results: Vec<(String, Vec<Vec<u8>>)> = tracks
        .iter()
        .zip(&subscriptions)
        .map(|(track, subscription)| {
            let received: Vec<Vec<u8>> = subscription.sink.take().into_iter().skip(before).collect();
            let label = format!("{} track {} burst of {}", label, track, n);
            report_burst(&label, &received, &sent);
            (label, received)
        })
        .collect();
    for (label, received) in &results {
        assert_same_objects(label, received, &sent);
    }
}

/// The plugin's case: the receiver is subscribed and accepted before the
/// sender publishes, and the first data on the track is a burst published
/// back to back (a hitch, a reconnect's backlog, several control messages in
/// one tick). Required: every payload arrives once and intact.
#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_cold_burst_arrives_whole() {
    bounded("live_cold_burst_arrives_whole", |relay| {
        // Both sizes run before either is asserted, so the output shows both.
        let outcomes: Vec<_> = [20usize, 100]
            .iter()
            .map(|&n| {
                let label = format!("cold burst of {}", n);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| burst_case(&relay, &label, &["primary"], n, false)))
            })
            .collect();
        for outcome in outcomes {
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        }
    });
}

/// One object first, delivered, then a burst of 100 back to back.
#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_warm_burst_arrives_whole() {
    bounded("live_warm_burst_arrives_whole", |relay| {
        burst_case(&relay, "warm burst", &["primary"], 100, true);
    });
}

/// Three tracks on one client (the plugin's mocap, audio and control), a
/// cold burst of 20 on each.
#[test]
#[ignore = "live relay: set MOQ_FFI_TEST_RELAY_URL and run with --ignored"]
fn live_cold_burst_on_three_tracks_arrives_whole() {
    bounded("live_cold_burst_on_three_tracks_arrives_whole", |relay| {
        burst_case(&relay, "three tracks", &["mocap", "audio", "control"], 20, false);
    });
}
