// Integration tests for the with_moq_draft18 build against a local relay.
//
// These tests:
// - Build moq-relay-ietf from the External/moq-rs submodule (draft-18)
// - Create a test CA and a localhost certificate signed by it (openssl)
// - Start the relay on localhost:4443 with that certificate
// - Connect with the library, which trusts the CA through SSL_CERT_FILE
//   (rustls-native-certs honours it); there is no option to skip certificate
//   verification
// - Stop the relay afterwards
//
// Run:
//   cargo test --locked --features with_moq_draft18 --test local_relay_integration -- --ignored --nocapture
//
// The tests are #[ignore]d: they need the submodule, a Rust toolchain that
// builds moq-rs, openssl and a free UDP port 4443.

#![cfg(feature = "with_moq_draft18")]

use std::ffi::{c_void, CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use moq_ffi::*;

const RELAY_PORT: u16 = 4443;

/// The tests share one port and one process-wide SSL_CERT_FILE, so they run
/// one at a time whatever --test-threads says.
static SERIAL: Mutex<()> = Mutex::new(());

/// The test CA and leaf certificate, created once per run.
static CERTS: OnceLock<Result<TestCerts, String>> = OnceLock::new();

struct TestCerts {
    ca_cert: PathBuf,
    leaf_cert: PathBuf,
    leaf_key: PathBuf,
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn cert_dir() -> PathBuf {
    repo_root().join("moq_ffi/target/test-certs")
}

fn run_openssl(args: &[&str], dir: &Path) -> Result<(), String> {
    let output = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("failed to run openssl: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("openssl {:?} failed: {}", args, String::from_utf8_lossy(&output.stderr)))
    }
}

/// Creates a CA and a leaf certificate for localhost / 127.0.0.1 signed by it.
fn generate_test_certs(dir: &Path) -> Result<TestCerts, String> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("leaf.ext"),
        "basicConstraints=CA:FALSE\n\
         keyUsage=digitalSignature,keyEncipherment\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\n",
    )
    .map_err(|e| e.to_string())?;

    run_openssl(&["genrsa", "-out", "ca-key.pem", "2048"], dir)?;
    run_openssl(
        &[
            "req", "-x509", "-new", "-key", "ca-key.pem", "-out", "ca.pem", "-days", "1",
            "-subj", "/CN=moq-ffi test CA",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        ],
        dir,
    )?;
    run_openssl(&["genrsa", "-out", "leaf-key.pem", "2048"], dir)?;
    run_openssl(
        &["req", "-new", "-key", "leaf-key.pem", "-out", "leaf.csr", "-subj", "/CN=localhost"],
        dir,
    )?;
    run_openssl(
        &[
            "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca-key.pem",
            "-CAcreateserial", "-out", "leaf.pem", "-days", "1", "-extfile", "leaf.ext",
        ],
        dir,
    )?;
    Ok(TestCerts {
        ca_cert: dir.join("ca.pem"),
        leaf_cert: dir.join("leaf.pem"),
        leaf_key: dir.join("leaf-key.pem"),
    })
}

/// Creates the certificates once and points SSL_CERT_FILE at the CA. The
/// variable is set before any connection and never changed afterwards.
fn test_certs() -> anyhow::Result<&'static TestCerts> {
    let certs = CERTS.get_or_init(|| {
        let certs = generate_test_certs(&cert_dir())?;
        std::env::set_var("SSL_CERT_FILE", &certs.ca_cert);
        Ok(certs)
    });
    certs.as_ref().map_err(|e| anyhow::anyhow!("{}", e))
}

struct LocalRelay {
    process: Option<Child>,
    url: String,
}

impl LocalRelay {
    /// Builds moq-relay-ietf from the submodule (a no-op when up to date).
    fn build_relay() -> anyhow::Result<PathBuf> {
        let moq_rs_path = repo_root().join("External/moq-rs");
        if !moq_rs_path.join("Cargo.toml").exists() {
            return Err(anyhow::anyhow!(
                "Submodule not found at {:?}. Run 'git submodule update --init'",
                moq_rs_path
            ));
        }
        println!("Building moq-relay-ietf from the submodule...");
        let output = Command::new("cargo")
            .args(["build", "--release", "--bin", "moq-relay-ietf"])
            .current_dir(&moq_rs_path)
            .output()?;
        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "Failed to build moq-relay-ietf: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let binary = moq_rs_path.join("target/release/moq-relay-ietf");
        if !binary.exists() {
            return Err(anyhow::anyhow!("Binary not found at {:?} after build", binary));
        }
        Ok(binary)
    }

    fn start(port: u16) -> anyhow::Result<Self> {
        let binary = Self::build_relay()?;
        let certs = test_certs()?;
        let bind_addr = format!("127.0.0.1:{}", port);
        // A private coordinator file keeps the run apart from any other relay
        // that uses the default /tmp/moq-coordinator.json.
        let coordinator = cert_dir().join("coordinator.json");

        println!("Starting moq-relay-ietf on {}...", bind_addr);
        let mut child = Command::new(binary)
            .args([
                "--bind", &bind_addr,
                "--tls-cert", certs.leaf_cert.to_str().unwrap(),
                "--tls-key", certs.leaf_key.to_str().unwrap(),
                "--coordinator-file", coordinator.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        // QUIC is UDP, so there is no port to poll; give the relay time to bind.
        thread::sleep(Duration::from_secs(2));
        if let Some(status) = child.try_wait()? {
            return Err(anyhow::anyhow!("Relay process exited early with status: {}", status));
        }
        Ok(LocalRelay { process: Some(child), url: format!("https://localhost:{}", port) })
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

impl Drop for LocalRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serializes the tests and starts a relay for the duration of one.
fn with_relay() -> (MutexGuard<'static, ()>, LocalRelay) {
    let guard = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let relay = LocalRelay::start(RELAY_PORT).expect("relay startup failed");
    assert!(moq_init(), "moq_init failed");
    (guard, relay)
}

fn last_error() -> String {
    let ptr = moq_last_error();
    if ptr.is_null() {
        "(none)".to_string()
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().to_string()
    }
}

/// Code and message of a result; frees the message.
fn describe(result: MoqResult) -> (MoqResultCode, String) {
    let message = if result.message.is_null() {
        String::new()
    } else {
        let text = unsafe { CStr::from_ptr(result.message) }.to_string_lossy().to_string();
        unsafe { moq_free_str(result.message) };
        text
    };
    (result.code, message)
}

/// Connection states recorded by the connection callback.
#[derive(Default)]
struct States(Mutex<Vec<MoqConnectionState>>);

unsafe extern "C" fn on_state(user_data: *mut c_void, state: MoqConnectionState) {
    (*(user_data as *const States)).0.lock().unwrap().push(state);
}

/// A client; disconnects and destroys on drop. The states live in a Box so
/// their address stays valid for the callback.
struct Client {
    ptr: *mut MoqClient,
    states: Box<States>,
}

impl Client {
    fn new() -> Client {
        let ptr = moq_client_create();
        assert!(!ptr.is_null(), "moq_client_create failed");
        Client { ptr, states: Box::default() }
    }

    fn connect_ok(&self, url: &str) {
        let c_url = CString::new(url).unwrap();
        let start = Instant::now();
        let (code, message) = describe(unsafe {
            moq_connect(self.ptr, c_url.as_ptr(), Some(on_state), &*self.states as *const States as *mut c_void)
        });
        println!("moq_connect -> {:?} after {:.2?}, states {:?}", code, start.elapsed(), self.states());
        assert_eq!(
            code,
            MoqResultCode::MoqOk,
            "connect to {} failed: {} (last error: {})",
            url,
            message,
            last_error()
        );
        assert!(unsafe { moq_is_connected(self.ptr) }, "connected but moq_is_connected is false");
        assert_eq!(self.states().last(), Some(&MoqConnectionState::MoqStateConnected));
    }

    fn states(&self) -> Vec<MoqConnectionState> {
        self.states.0.lock().unwrap().clone()
    }

    fn disconnect(&self) {
        let (code, message) = describe(unsafe { moq_disconnect(self.ptr) });
        assert_eq!(code, MoqResultCode::MoqOk, "disconnect failed: {}", message);
        assert!(!unsafe { moq_is_connected(self.ptr) }, "still connected after disconnect");
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let result = moq_disconnect(self.ptr);
            if !result.message.is_null() {
                moq_free_str(result.message);
            }
            moq_client_destroy(self.ptr);
        }
    }
}

#[test]
#[ignore] // Requires the submodule, a Rust toolchain, openssl and UDP port 4443
fn test_local_relay_startup() {
    let (_guard, mut relay) = with_relay();
    println!("Relay started at {}", relay.url());
    relay.stop();
}

#[test]
#[ignore] // Requires the submodule, a Rust toolchain, openssl and UDP port 4443
fn test_connect_to_local_relay() {
    let (_guard, relay) = with_relay();
    let client = Client::new();
    client.connect_ok(relay.url());
}

#[test]
#[ignore] // Requires the submodule, a Rust toolchain, openssl and UDP port 4443
fn test_local_relay_connection_lifecycle() {
    let (_guard, relay) = with_relay();
    let client = Client::new();
    client.connect_ok(relay.url());
    client.disconnect();
    // The same client connects again after a disconnect.
    client.connect_ok(relay.url());
    client.disconnect();
}

#[test]
#[ignore] // Requires the submodule, a Rust toolchain, openssl and UDP port 4443
fn test_local_relay_multiple_clients() {
    let (_guard, relay) = with_relay();
    let clients: Vec<Client> = (0..3).map(|_| Client::new()).collect();
    for client in &clients {
        client.connect_ok(relay.url());
    }
    for client in &clients {
        assert!(unsafe { moq_is_connected(client.ptr) }, "a client lost its connection");
    }
}
