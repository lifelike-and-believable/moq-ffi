# Integration Tests

This directory contains integration tests for moq-ffi that test against real network infrastructure.

## Overview

The integration tests validate end-to-end functionality of the moq-ffi library by connecting to actual MoQ relay servers and performing real publish/subscribe operations.

## Test Suites

### Live Draft-18 Relay Tests

**File**: `relay_integration_draft18.rs` (feature `with_moq_draft18`)

Runs the library against a real draft-18 relay, such as Cloudflare's hosted
relay or a local `moq-relay-ietf`. The relay comes from two environment
variables:

- `MOQ_FFI_TEST_RELAY_URL`: the relay address only, e.g.
  `https://draft-18.cloudflare.mediaoverquic.com`
- `MOQ_FFI_TEST_RELAY_TOKEN` (optional): a relay connection token. It is
  appended as the URL path (`https://<relay>/<token>`). Publishing needs a
  publish+subscribe token.

- `MOQ_FFI_TEST_RELAY_SUBSCRIBE_TOKEN` (optional): a subscribe-only token
  for the same relay, used by `live_subscribe_only_token_cannot_announce`;
  without it that test prints a skipped line and passes.

The tests are `#[ignore]`d and run only with `--ignored`. With
`MOQ_FFI_TEST_RELAY_URL` unset each test prints
`skipped: MOQ_FFI_TEST_RELAY_URL not set` and passes. Each test is bounded
(90 s). Output names the relay by scheme, host and port only; the token and
the full URL are never printed.

**Test Cases**: connect reaches CONNECTED (prints the state sequence);
STREAM and DATAGRAM publish/subscribe deliver byte-exact payloads on a fresh
namespace per run; two namespaces stay isolated; an oversized datagram is
refused while the track keeps delivering; unsubscribe then resubscribe;
a second subscriber for the same track is refused; with a sender publishing
continuously, a receiver that joins late and resubscribes twice gets every
object once (stream and datagram). Payloads are compared as sets: each
published payload must arrive once and byte-exact, in any order, because
neither mode orders all payloads (stream mode orders them only within a
20 ms group); every check prints how many arrived out of publish order;
a burst published back to back as the first data of a subscription arrives
whole (20 and 100 payloads on one track, 20 on each of three tracks), and so
does a burst of 100 after one object;
a subscriber started 2 s before the announce is accepted once the track is
published and then receives everything; a sender that is replaced, or that
recreates its publisher, is picked up again from its first object and without
repeats, in stream and in datagram mode (the new publisher's object numbers
start again below the old one's); an announce
with a subscribe-only token returns at once and its refusal, with the
relay's error code, reaches the publisher;
a clean disconnect reports DISCONNECTED once; a token with one character
changed fails (only when a token is set; it fails if the relay accepts the
wrong token).

Set the token yourself in the shell, without echoing it: do not `echo` it,
do not put it in a script or file under version control, and do not paste
it into issues or logs. Clear it when you are done.

**Windows (PowerShell)**:
```powershell
cd moq_ffi
$env:MOQ_FFI_TEST_RELAY_URL = "https://draft-18.cloudflare.mediaoverquic.com"
# PowerShell 7.1+; on Windows PowerShell 5.1 use -AsSecureString and convert
$env:MOQ_FFI_TEST_RELAY_TOKEN = Read-Host -MaskInput "Relay token"
cargo test --locked --features with_moq_draft18 --test relay_integration_draft18 -- --ignored --nocapture --test-threads=1
Remove-Item Env:MOQ_FFI_TEST_RELAY_TOKEN
```

**Linux / macOS (bash)**:
```bash
cd moq_ffi
export MOQ_FFI_TEST_RELAY_URL=https://draft-18.cloudflare.mediaoverquic.com
read -rs -p "Relay token: " MOQ_FFI_TEST_RELAY_TOKEN && export MOQ_FFI_TEST_RELAY_TOKEN; echo
cargo test --locked --features with_moq_draft18 --test relay_integration_draft18 -- --ignored --nocapture --test-threads=1
unset MOQ_FFI_TEST_RELAY_TOKEN
```

**Local relay**: point `MOQ_FFI_TEST_RELAY_URL` at it (e.g.
`https://localhost:4443`) and, if its certificate is not signed by a
system-trusted CA, set `SSL_CERT_FILE` to a PEM file with the CA that
signed it. A relay that does not check tokens makes
`live_wrong_token_fails` fail by design.

**CI**: the `cloudflare-integration-tests` job runs this suite on Linux and
Windows against `https://draft-18.cloudflare.mediaoverquic.com` when the
repository secret `MOQ_FFI_TEST_RELAY_TOKEN` is set; without it the job
passes and its summary says the live tests were skipped.

### Local Relay Integration Tests

**File**: `local_relay_integration.rs`

Tests the library against a locally-built moq-relay-ietf server from the External/moq-rs submodule:
- **Relay**: Built from `External/moq-rs/moq-relay-ietf` (moq-rs `main` at `f9d1880`, the same source as the crates.io `moq-transport = "=0.17.1"` the library uses)
- **Protocol**: IETF Draft 18
- **URL**: `https://localhost:4443`
- **Relay flags**: `--bind 127.0.0.1:4443 --tls-cert <leaf.pem> --tls-key <leaf-key.pem> --coordinator-file <path>` (no `--tls-disable-verify`)

**Test Cases**:
1. `test_local_relay_startup` - Validates relay can be built and started
2. `test_connect_to_local_relay` - Connects and expects the CONNECTED state
3. `test_local_relay_connection_lifecycle` - Connect, disconnect, reconnect, disconnect
4. `test_local_relay_multiple_clients` - Three concurrent clients stay connected

**Requirements**:
- **Git submodule initialized**: Run `git submodule update --init --recursive`
- **Rust toolchain**: To build moq-relay-ietf from submodule
- **OpenSSL**: For generating test certificates (`openssl` command)
- **UDP port 4443 available**: Tests bind to localhost:4443

**Certificate Handling**:
The tests create a test CA and a localhost certificate (SAN `localhost`, `127.0.0.1`, `::1`) signed by it in `moq_ffi/target/test-certs/`, start the relay with the certificate, and set `SSL_CERT_FILE` to the CA so the client trusts it. The library loads native roots with rustls-native-certs, which honours `SSL_CERT_FILE`. The client verifies the certificate chain as it does against any relay; there is no option to skip verification. The tests run one at a time because they share the port and the variable.

**Running Local Relay Tests**:
```bash
# Ensure submodule is initialized
cd /path/to/moq-ffi
git submodule update --init --recursive

# Run local relay integration tests
cd moq_ffi
cargo test --locked --features with_moq_draft18 --test local_relay_integration -- --ignored --nocapture
```

### Cloudflare Relay Integration Tests

**File**: `cloudflare_relay_integration.rs`

Tests the library against Cloudflare's production MoQ relay network at:
- **URL**: `https://relay.cloudflare.mediaoverquic.com`
- **Protocol**: IETF Draft 07 (Cloudflare production version)

**Test Cases**:
1. `test_connect_to_cloudflare_relay` - Basic connection establishment
2. `test_connection_lifecycle` - Connect and disconnect flow
3. `test_announce_namespace_requires_connection` - Validation that operations require connection
4. `test_full_publish_workflow` - Complete publish workflow (connect, announce, create publisher, publish data)
5. `test_multiple_clients` - Multiple concurrent client instances
6. `test_error_handling_invalid_url` - Error handling for invalid URLs
7. `test_version_and_utilities` - Utility function validation

## Requirements

### Network Access
- **Internet connectivity** to reach `relay.cloudflare.mediaoverquic.com`
- **Outbound HTTPS** access (port 443)
- **WebTransport over QUIC** support (UDP-based protocol)

### Build Features
Integration tests require the `with_moq_draft07` feature flag since Cloudflare uses IETF Draft 07:

```bash
cargo test --features with_moq_draft07 --test cloudflare_relay_integration
```

## Running the Tests

### Important: Tests are Ignored by Default

All integration tests are marked with `#[ignore]` to prevent them from running automatically during regular CI builds. This is because:
- They require network connectivity
- They depend on external infrastructure availability
- They may be slower than unit tests
- Network issues should not block development builds

### Running Integration Tests

To run the integration tests, use the `--ignored` flag:

```bash
# Run all integration tests
cargo test --features with_moq_draft07 --test cloudflare_relay_integration -- --ignored --nocapture

# Run a specific integration test
cargo test --features with_moq_draft07 --test cloudflare_relay_integration test_connect_to_cloudflare_relay -- --ignored --nocapture

# Run without capturing output (see println! statements)
cargo test --features with_moq_draft07 --test cloudflare_relay_integration -- --ignored --nocapture
```

### Command Breakdown

- `--features with_moq_draft07` - Enables Draft 07 support (required for Cloudflare relay)
- `--test cloudflare_relay_integration` - Specifies which integration test file to run
- `--` - Separates cargo arguments from test arguments
- `--ignored` - Runs tests marked with `#[ignore]`
- `--nocapture` - Shows output from tests (optional, useful for debugging)

## Expected Behavior

### Successful Connection

When tests succeed, you should see output like:

```
=== Test: Connect to Cloudflare Relay ===
Connect result: code=MoqOk
[Callback] Connection state changed to: MoqStateConnecting
[Callback] Connection state changed to: MoqStateConnected
Final connection state: MoqStateConnected
=== Test Complete ===
```

### Connection Timeout or Failure

If the relay is unreachable or network issues occur, tests will handle failures gracefully:

```
=== Test: Connect to Cloudflare Relay ===
Connect result: code=MoqErrorTimeout
Error message: Connection timeout after 30 seconds
Connection did not complete within timeout
=== Test Complete ===
```

This is **not a test failure** - it's expected behavior when network conditions prevent connection.

## Test Design Philosophy

### Network Resilience
- Tests are designed to handle network failures gracefully
- Timeouts are configured (30 seconds for most operations)
- Tests verify correct error handling, not just success paths
- Connection failures are expected and tested

### Real-World Validation
- Tests use actual production infrastructure (Cloudflare relay)
- No mocking - validates real protocol compatibility
- Tests actual WebTransport/QUIC stack
- Confirms TLS certificate validation works

### Production Readiness
These tests fulfill the Production-Readiness recommendations by:
- Testing against real relay infrastructure
- Validating end-to-end workflows
- Confirming error handling
- Verifying multi-client scenarios
- Testing connection lifecycle management

## Debugging Failed Tests

If a test fails:

1. **Check network connectivity**:
   ```bash
   curl -v https://relay.cloudflare.mediaoverquic.com
   ```

2. **Verify DNS resolution**:
   ```bash
   nslookup relay.cloudflare.mediaoverquic.com
   ```

3. **Check firewall rules**:
   - Ensure UDP traffic is allowed (QUIC uses UDP)
   - Verify no proxy blocking WebTransport

4. **Run with verbose output**:
   ```bash
   RUST_LOG=debug cargo test --features with_moq_draft07 --test cloudflare_relay_integration -- --ignored --nocapture
   ```

5. **Test individual cases**:
   ```bash
   cargo test --features with_moq_draft07 test_connection_lifecycle -- --ignored --nocapture
   ```

## CI/CD Integration

### GitHub Actions

To run integration tests in CI/CD, add an optional job:

```yaml
integration-tests:
  name: Integration Tests
  runs-on: ubuntu-latest
  # Only run on manual trigger or specific branches
  if: github.event_name == 'workflow_dispatch' || github.ref == 'refs/heads/integration-test'
  
  steps:
    - uses: actions/checkout@v4
    
    - name: Install Rust
      uses: actions-rs/toolchain@v1
      with:
        toolchain: stable
    
    - name: Run Integration Tests
      working-directory: moq_ffi
      run: |
        cargo test --features with_moq_draft07 --test cloudflare_relay_integration -- --ignored --nocapture
      continue-on-error: true  # Don't fail CI on network issues
```

### Best Practices

1. **Don't run on every commit** - Network tests are slow and depend on external services
2. **Use manual triggers** - Run integration tests on-demand or before releases
3. **Allow failures** - External service availability shouldn't block development
4. **Monitor separately** - Track integration test results independently from unit tests

## Contributing

When adding new integration tests:

1. Mark tests with `#[ignore]` if they require network access
2. Add descriptive test names that explain what's being tested
3. Include helpful output with `println!` statements
4. Handle timeouts and network errors gracefully
5. Update this README with new test descriptions

## Future Enhancements

Potential additions to the integration test suite:

- [ ] Subscribe workflow tests (requires coordination with publisher)
- [ ] Large data transfer tests (performance validation)
- [ ] Connection recovery tests (simulate network interruptions)
- [ ] Concurrent operation stress tests
- [ ] Protocol version compatibility tests (Draft 07 vs Draft 14)
- [ ] Mock relay server for offline testing

## References

- [MoQ Transport Draft 07](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/07/)
- [Cloudflare MoQ Relay Documentation](https://developers.cloudflare.com/)
- [Production Readiness Action Plan](../PRODUCTION_READINESS_ACTION_PLAN.md)
