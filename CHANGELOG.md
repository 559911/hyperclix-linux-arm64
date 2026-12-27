# Changelog

All notable changes to this Linux aarch64 adaptation of HyperClix 1.1.0 are documented here.

## [Unreleased] — 2026-12-27

### Fixed — GitHub CI
- **Cross-platform `c_char` build failure on x86_64** (`crates/hyperclix-media/src/call_audio/pw_io.rs`):
  `open_pa_stream()` takes `*const c_char`, but 5 call sites passed `b"...\0".as_ptr()`
  (`*const u8`). On aarch64 `c_char` is `u8` so local builds hid the bug, while CI's
  x86_64 job failed with `E0308: expected *const i8, found *const u8`. Replaced all 5
  with `c"..."` C-string literals, which yield `*const c_char` on every platform.
- **Rust 1.101 Clippy `-D warnings` failures** (`crates/hyperclix-media`):
  - `clippy::manual_c_str_literals` at `pw_io.rs` (same 5 sites — resolved by `c""`).
  - `clippy::manual_let_else` at `v4l2_cam.rs:181` — rewritten as `let Ok(file) = ... else { continue };`.
  - `clippy::field_reassign_with_default` at `v4l2_cam.rs:312,347,392` — replaced
    `Default::default()` + field assignment with struct initializer + `..Default::default()`.
  All changes are behaviour-preserving; Clippy `--workspace --all-targets -- -D warnings`
  passes on the affected crates.

### Added — Diagnostics
- **Actor authentication failure logging** (`crates/hyperclix-core/src/session/actor.rs`):
  the session actor loop previously dropped its `Result` silently on exit, making
  peer rejections (e.g. `peer rejected account authentication`) invisible. It now logs
  `actor loop exited with error: {err}` at `warn` level.

### Fixed — Stability & Experience (previous adaptation releases, r1–r4)
- **Single-instance daemon flock** (`hyperclix-ipc`, `hyperclixd`): prevents systemd and UI
  `ensure_daemon()` from launching two `hyperclixd` processes that fight over the LAN
  inbound port and D-Bus name (root cause of app-relay / camera / casting glitches).
- **V4L2 ABI alignment** (`v4l2_cam.rs`): `V4l2Format` is `#[repr(C, align(8))]` with `fmt`
  at offset 8, matching C `struct v4l2_format` (with alignment/offset assertions).
- **Casting smoothness** (`wfd/handlers.rs`, `wfd/mod.rs`): recovery IDR threshold raised
  to `gap >= 3`, cooldown 600ms -> 2s, IDR RTSP send timeout 5s -> 1s to suppress
  reordering-induced IDR storms.
- **Camera switching** (`camera/rpc.rs`, `hyperclixd/src/media.rs`): action=6/8 resend
  period changed from effectively-disabled to 800ms; JSON-RPC resend 1500ms -> 600ms;
  previous camera streams are closed before opening a new one on the same device.
- **Session lifecycle**: `broadcast::Lagged` Closed-state teardown, `attach_session` TOCTOU
  fix, abandoned `LogicalConnection` cleanup in tick, RAII pending guard in `send_on_relay`.
- **Protocol fuzz regression test** (`crates/hyperclix-proto/tests/fuzz_decode.rs`):
  20 decoders fed 5300+ malformed/random inputs with zero panics.

## [1.1.0-linux-arm64-r4] — 2026-12-27

- Linux aarch64 / glibc 2.31 / UKUI Wayland adaptation and stability fixes (see
  `LINUX-ARM64-NOTES.md` and the deployment report for full details).
- Companion `OTHER_PC(21)` identity for tablet sessions (required for tablet casting
  `status=0`), primary `LINUX_PC(14)` identity for phone and Windows peers.
