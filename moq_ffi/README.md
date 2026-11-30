# MoQ FFI Crate

This crate provides a C ABI wrapper around the [moq-transport](https://crates.io/crates/moq-transport) library from [moq-rs](https://github.com/cloudflare/moq-rs).

## Building

**Stub Backend (no dependencies, for testing):**
```bash
cargo build --release
```

**Full Backend, IETF Draft 18 (released build; Cloudflare's hosted relay):**
```bash
cargo build --release --locked --features with_moq_draft18
```

Other drafts: `--features with_moq_draft07` or `--features with_moq` (Draft 14).

## Outputs

- **Linux**: `target/release/libmoq_ffi.so` (shared), `target/release/libmoq_ffi.a` (static)
- **macOS**: `target/release/libmoq_ffi.dylib` (dynamic), `target/release/libmoq_ffi.a` (static)
- **Windows**: `target/release/moq_ffi.dll`, `target/release/moq_ffi.dll.lib` (import), `target/release/moq_ffi.pdb` (debug)

## C API

The C API is defined in `include/moq_ffi.h`. See the main repository README for usage examples.

## Testing

The crate includes comprehensive unit tests covering all FFI functions:

**Run tests (stub backend):**
```bash
cargo test
```

**Run tests (full backend - Draft 18):**
```bash
cargo test --features with_moq_draft18
```

**Run tests (full backend - Draft 14):**
```bash
cargo test --features with_moq
```

**Run tests (full backend - Draft 07):**
```bash
cargo test --features with_moq_draft07
```

**Code Coverage:**
```bash
# Install cargo-llvm-cov
cargo install cargo-llvm-cov

# Run coverage (stub backend)
cargo llvm-cov --lib

# Run coverage (full backend)
cargo llvm-cov --lib --features with_moq
```

**Coverage Results:**
- Stub backend: 93%+ line coverage (63 tests)
- Full backend: 69%+ line coverage (68 tests)
- Total: 131 unit tests

The test suite covers:
- Lifecycle management (create/destroy operations)
- Null pointer validation
- Error handling and error codes
- Panic protection at FFI boundaries
- Memory safety and resource cleanup
- Thread-local error storage
- Enum values and helper functions

## Features

Exactly one of these may be enabled; with none, the stub backend is built.

- `with_moq_draft18` - IETF Draft 18 (moq-transport 0.17.1). Speaks to Cloudflare's hosted relay at `https://draft-18.cloudflare.mediaoverquic.com`; a relay connection token may be put in the URL path. This is the feature the released binaries use.
- `with_moq` - IETF Draft 14 (moq-transport 0.11)
- `with_moq_draft07` - IETF Draft 07 (cloudflare/moq-rs `draft-ietf-moq-transport-07` branch), for self-hosted draft-07 relays

The relay's TLS certificate is checked against the system roots. To trust a test CA (for example a local relay with a self-signed certificate), set `SSL_CERT_FILE` to a PEM file of trusted roots; it then replaces the system roots for the process.

Rust 1.87.0 builds all features with the committed `Cargo.lock`; build with `--locked` so cargo does not move to newer dependency versions that need a later Rust.

## License

MIT
