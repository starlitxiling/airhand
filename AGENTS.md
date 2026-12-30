# Fork Maintenance Notes

## 提交约定

- 本仓库按功能独立提交，相关回归测试跟随功能，版本号单独提交。
- 使用已有的人类 Git 身份，提交信息不附加自动化助手署名或共同作者尾注。此约定优先于全局默认署名规则。

## macOS Local Build & Stable Code Signing

Always build and deploy macOS `Airhand.app` with `./scripts/build-macos-signed.sh` instead of raw ad-hoc `tauri build` alone, so the bundle is signed with the persistent local `Airhand Local Dev` certificate (`designated => identifier "app.airhand.client" and certificate leaf = H"..."`) and macOS TCC permissions (Screen Recording & Accessibility) remain valid across rebuilds.

```bash
# Build + sign with stable local certificate + deploy to local /Applications/Airhand.app
./scripts/build-macos-signed.sh --deploy

# Also deploy to a second Mac over SSH (e.g. mac-xiling)
./scripts/build-macos-signed.sh --deploy --deploy-ssh mac-xiling

# Re-sign and deploy an already-built bundle without recompiling
./scripts/build-macos-signed.sh --sign-only --deploy
```

- Local signing keychain default: `~/Library/Keychains/airhand-codesign.keychain-db` (override via `AIRHAND_CODESIGN_KEYCHAIN`).
- Local keychain password file default: `~/.config/airhand-codesign/pass` (`chmod 600`, never commit to Git; override via `AIRHAND_CODESIGN_PASS_FILE`).
- Signing identity default: `Airhand Local Dev` (override via `AIRHAND_SIGNING_IDENTITY`). If unavailable on another machine, the script falls back to ad-hoc `-`.
- Local personal helper mirror: `~/.config/airhand-codesign/build-and-deploy.sh`.

## Remotes

- `origin`: personal fork (`https://github.com/starlitxiling/airhand.git`)
- `upstream`: upstream repository (`https://github.com/sqlpxc/airhand.git`)

## GitHub Actions CI & Releases

`.github/workflows/build.yml` builds packages for Windows x86_64 (`Airhand_*_x64-setup.exe`), macOS arm64 (`.dmg` and `.app.tar.gz`), and Android arm64-v8a (`Airhand_*_arm64-v8a.apk`) in parallel:

- **Tag push (`v*`)**: runs desktop frontend tests (`npm test`), builds all three platforms (`build-windows-x64`, `build-macos-arm64`, `build-android-arm64`), uploads artifacts (`airhand-windows-x64`, `airhand-macos-arm64`, `airhand-android-arm64`), and publishes a GitHub Release attaching `.exe`, `.dmg`, `.app.tar.gz`, and `.apk`.
- **Manual run (`workflow_dispatch`)**: builds and uploads all three artifacts; set `create_release: true` (with optional `release_tag`) to also publish a GitHub Release.
- **Android CI details (`build-android-arm64`)**: runs on `ubuntu-latest` with JDK 17, Gradle cache, Android SDK Platform 35, `build-tools;35.0.0`, `ndk;27.2.12479018`, Rust `aarch64-linux-android`, and `cargo-ndk`, invoking `./gradlew assembleRelease -Pairhand.abis=arm64-v8a` in `android/`.

### Repository Secrets (Optional — Never Commit to Git)

Because `origin` is a public fork, configure relay and signing values only via GitHub Repository Secrets (`Settings → Secrets and variables → Actions`):

| Secret | Purpose | When omitted |
|---|---|---|
| `AIRHAND_SERVER` | Built-in default relay `host:port` (UDP) for desktop & Android | Unset during build; keeps default `127.0.0.1:4433` |
| `AIRHAND_SERVER_FP` | Relay TLS SHA-256 certificate fingerprint (64 hex chars) for desktop & Android | Unset during build; uses TOFU (`[server_trust]`) on first connection |
| `MACOS_CERT_P12_BASE64` | Base64-encoded `.p12` of the persistent macOS signing identity | Keeps ad-hoc (`-`) signature |
| `MACOS_CERT_P12_PASSWORD` | Password protecting `MACOS_CERT_P12_BASE64` (required if cert is set) | Keeps ad-hoc (`-`) signature |
| `MACOS_SIGNING_IDENTITY` | Code signing identity name in the `.p12` | Defaults to `Airhand Local Dev` |
| `ANDROID_KEYSTORE_BASE64` | Base64-encoded `.jks` / `.keystore` for persistent Android APK release signing (decoded to `$RUNNER_TEMP/airhand.jks` and cleaned up with `if: always()`) | Builds with Gradle's default debug keystore (installable, but use a persistent keystore for in-place upgrades) |
| `ANDROID_KEYSTORE_PASSWORD` | Keystore password for `ANDROID_KEYSTORE_BASE64` (required when keystore is set) | Uses default debug signing |
| `ANDROID_KEY_ALIAS` | Key alias inside `ANDROID_KEYSTORE_BASE64` (required when keystore is set) | Uses default debug signing |
| `ANDROID_KEY_PASSWORD` | Key password for `ANDROID_KEY_ALIAS` (optional when keystore is set) | Falls back to `ANDROID_KEYSTORE_PASSWORD` in `android/app/build.gradle.kts` |

To export the local macOS `Airhand Local Dev` identity and upload the macOS signing secrets safely (temp `.p12` files are overwritten and deleted on exit):

```bash
# Recommended: upload directly via GitHub CLI without printing secrets
./scripts/export-macos-cert-for-ci.sh --upload

# Or run interactively / print for manual entry
./scripts/export-macos-cert-for-ci.sh
```

### Android Persistent Release Keystore

Maintain a single persistent 25-year RSA-2048 PKCS12 keystore at `~/.config/airhand-codesign/android-release.p12` (password at `~/.config/airhand-codesign/android-pass`, alias `airhand`, both `chmod 600`, never commit to Git) so Android APKs can upgrade in place across releases:

```bash
# Initialize keystore if missing and print only public certificate info (no secrets)
./scripts/export-android-keystore-for-ci.sh --init-only

# Upload ANDROID_KEYSTORE_BASE64 / ANDROID_KEYSTORE_PASSWORD / ANDROID_KEY_ALIAS via gh
./scripts/export-android-keystore-for-ci.sh --upload

# Or print secrets for manual entry in GitHub Settings (clear terminal scrollback afterwards)
./scripts/export-android-keystore-for-ci.sh --print
```

The script refuses to overwrite an existing keystore so signing continuity cannot be accidentally lost.

### Release Versioning Policy

Always bump the official SemVer across all manifests with `./scripts/bump-version.sh <X.Y.Z>` and release from a matching `v<X.Y.Z>` tag (for example `./scripts/bump-version.sh 0.3.2` → tag `v0.3.2`):

```bash
# Bumps Cargo, Tauri, npm, and Android manifests, increments appVersionCode, and refreshes Cargo.lock
./scripts/bump-version.sh 0.3.2
```

- **Never reuse an existing product version with `-custom.x` tag suffixes** (such as tagging `v0.3.1-custom.N` while `tauri.conf.json` remains `0.3.1`): Windows NSIS `client/src-tauri/windows/hooks.nsh` treats running an installer whose `ProductVersion` equals the installed `${VERSION}` as an intentional uninstall and deletes `config.toml` (losing host code, relay settings, and saved devices).
- Android in-place upgrades also require a strictly increasing `appVersionCode` (auto-incremented by `bump-version.sh`; override with `--android-code <N>` if needed).

## Deterministic Simulation Testing (DST) Policy

- **Mandatory DST Whitelist** (changes to these stateful/fault-tolerant cores must maintain or add `Seed`-driven DST coverage and step-by-step global invariant assertions):
  1. `crates/airhand-link` dual-path transport & congestion state machines: `flow.rs` (`FlowState` inflight windowing, congestion bitrate control, `Direct ⇄ Relay` `path_changed` baseline reset, `ACK_TIMEOUT` stall detection), `refs.rs` (`Refs` LTR recovery planning & unreliable-encoder fallback), and `merge.rs` (`Core` dual-path ordered AEAD decryption, `VideoCore` frame-stream dependency resolution, `Skipped`/`Lost`/`Keyframe` escalation, and `u32` sequence wrap-around);
  2. `client/src-tauri/src/host` safety & session coordinators: `input/thread.rs` (epoch-latched double-`Esc` emergency human takeover), `unlock` (`1-strike` auto-unlock circuit breaker), and `privacy` (blackout curtain state coordinator).
- **No-DST Blacklist (Anti-Over-Engineering)**: `client/src/` React/TypeScript UI, platform-native window/accessibility tree field mappers (`automation/`), OS capture/encode syscalls, and static CBOR wire codecs (`airhand-proto/tests/`).
- **Clock/Fault-Bus Decoupling & Global Invariants**:
  - Keep pure state machines IO-free and decoupled from wall-clock `Instant::now()` / `.elapsed()` via `pub(crate)` `*_at(..., now: Instant)` hooks (never widen `pub` API visibility or add heavy third-party fuzz/proptest crates solely for DST; gate client-dependent link harnesses under `#[cfg(all(test, feature = "client"))]`). For OS-coupled host modules, isolate the pure state coordinator from OS syscalls and drive the real coordinator;
  - Assert global invariants on every step: **(I1) Control/Bulk lossless total order** (exact contiguous counter order & plaintext match despite Direct drops/duplicates/early bursts `<= MAX_HELD_BYTES`, deterministic error on true Relay counter gap even when Direct pre-cached that counter); **(I2) Video reference closure & causal virtual time** (every emitted `Video::Frame` has all dependencies previously decoded—never `Skipped`—with monotonic `arrived` timestamps and causally scheduled feedback/RTT events); **(I3) Inflight conservation & liveness** (`pending_bytes == sum(pending.bytes)` against an independent shadow ledger, clean `u32::MAX -> 0` wrap-around, production-order `sent_frame_at -> discard` pipeline cancellation, zero ghost frames after `path_changed`/`lost`, and post-fault liveness recovery of newly sent frames); **(I4) Single-token reproducibility** (encode profile/scenario + seed so failure dumps reproduce the exact scenario from a single printed token + recent trace ring).
- **Fast Verification Gate**: DST suites must complete in `<5s` under `cargo test -p airhand-link` while keeping `cargo test -p airhand-link --no-default-features` and `cargo clippy -p airhand-link --all-targets` warning-free.
