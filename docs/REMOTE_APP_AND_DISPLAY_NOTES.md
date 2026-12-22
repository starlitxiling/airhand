# Remote App & Display Notes

Consolidated architectural contracts, invariants, known limitations, and pending real-device acceptance checklists merged from the retired `docs/1..7` iteration folders (`v0.5.9`–`v0.5.14`, branch `feat/macos-wake-display`).

---

## 1. Windows Extended Display (`host/vdisplay.rs`)

### Contracts & Invariants
- Before mounting a virtual display, query active targets separately from available targets; abort if the query fails.
- Restrict ownership strictly to the newly mounted virtual target; preserve existing active display paths and previously disabled internal panels.
- Reject cloned/shared desktop sources, unexpected extra screens (e.g. accidental internal laptop panel wake), and missing original displays — do not fall back to cached monitor names.
- Initial mount and mode reuse require capture index and dimensions to remain continuously stable for 400 ms (covering old-index reuse, cloning, and hotplug bounce sequences).

### Status & Pending Real-Device Acceptance
- Cross-checked for Windows x64; **not yet verified on a real Windows host + iPad**.
- Pending checks (require explicit Windows wake/test authorization):
  - External-only mode: attach iPad, verify internal panel stays off (no backlight wake), drag windows across screens, rotate, disconnect/reconnect, verify primary monitor unchanged.
  - Dual-screen and headless baseline modes; recovery when mount fails or driver latency exceeds the frontend 7 s window (late ack / repeated mode toggle).
  - If an adapter switch changes target identifiers after disconnect, capture the actual display path before adjusting recovery logic.

---

## 2. macOS Remote Single-Application Capture, IME & Dedicated Display

### Contracts & Invariants
- **Same-origin popout route**: macOS loads `popout-app-*` windows via `tauri://localhost/app-window.html?<label>` (or `http://localhost:1420/app-window.html?<label>` in debug) rather than `about:blank#...`, distinguishing creation failure from load timeout.
- **Scoped window composition (no whole-desktop fallback)**: Capture only the authorized target window and tightly scoped same-process popups/menus (e.g. right-click menus near the cursor and verified input components). Block stale clicks briefly after a menu disappears.
- **Remote IME only**: Keystrokes go to the remote app and candidate strips are rendered remotely. Same-process candidate strips are accepted only when newly appeared, overlapping the target window, untitled, layer 20, and narrow (with foreground focus and snapshot ordering checks). Ambiguous focus or transient AX query errors exclude candidate windows rather than leaking unrelated apps.
- **Dedicated virtual display mode (macOS 14.2+)**: Negotiated via protocol capability; single-window compatibility mode remains default. Reserve exclusively (`BUSY`, max 1 dedicated display per host Mac) before moving the target window via Accessibility, record original geometry, check control channel and local kick state, restore window position and release the display on exit/disconnect. Do not force physical display sleep; keep only system idle-sleep assertions.

### Known Limitations
- Not an independent login session (still shares macOS foreground focus with the host).
- Popups extending outside target window bounds, separate helper-process menus, and OS-restricted panels are not guaranteed visible.
- **Non-blocking dedicated-display mount**: `host/application.rs` spawns activation, settle polling, and `AppDisplay::mount` via `spawn_blocking` (`PendingMount`) driven in `Platform::next_event` so `Platform::request` never blocks `EOF` / `kick` / `stop` / newer `SelectApplication` requests; cancellation runs cleanly on `EOF`, `stop()`, `Drop`, window switch, or `State::Locked` (dropping any returned `AppDisplay` on a blocking thread to restore window geometry and release `BUSY`).

### Pending Real-Device Acceptance (Dual Macs)
- Remote Chinese IME composition (2+ consecutive sessions), candidate paging/selection/cancel, focus loss, reconnect, and app switching.
- Right-click context menus, submenus, edge-positioned popups, and clicking after resize (authorized test window only).
- Dedicated display mount, window move/restore, sleep/wake behavior, permission denial, and disconnect recovery.

---

## 3. Popout Window Styling, Aspect Fit, Fullscreen & Shortcut Routing

### Contracts & Invariants (Current Policy)
- **Borderless overlay styling (user preference)**: macOS `popout-app-*` windows intentionally keep `TitleBarStyle::Overlay` + `hidden_title(true)` with hidden traffic-light buttons (no extra outer titlebar above streamed apps such as WeChat). Management/status strips (`ApplicationStatus`) and placeholder cards live only in the main console, never inside the remote app popout.
- **Note**: Earlier `docs/6` draft notes proposed restoring visible native decorations; that approach was superseded in `v0.5.14` (`docs/7`) per explicit user feedback against double titlebars.
- **Aspect-preserving sizing**: Popout window minimum inner dimensions scale proportionally from the remote content aspect ratio with a `120 pt` short-edge floor (`popout.rs`), capped to `(w, h)` when the work area is smaller, and applied via `set_min_size` before `setContentAspectRatio` / `set_size` to avoid letterbox/pillarbox black bars on narrow/tall (`1:3`) or ultra-wide (`8:1`) windows.
- **Console auto-collapse on ready frame**: Once a macOS app popout is mounted and receives its first frame, if it is the active tab, switch to another session tab or collapse the console; reopening the tab provides focus/manage/disconnect controls. Preserve recovery UI on failure or disconnect.
- **Display placement & fullscreen**: Application popouts open on the console's display at Retina source size when it fits the work area; desktop popouts prefer unused displays. Fullscreen syncs native fullscreen state, hides auto-hide toolbars initially, and disables small-upscale snapping while fullscreen (kept in windowed mode).
- **Shortcut routing (`keygrab.rs`)**: `popout-app-*` keeps local shortcuts except `Ctrl+Space` (remote IME switch). `tap_callback` atomically snapshots the focused window label and the emitter verifies focus before dispatching `KeyDown` (while matching `KeyUp` only for `KeyDown` events that were actually emitted), preventing misrouted `Cmd+W` across rapid focus switches.

### Pending Real-Device Acceptance
- Dual Macs: WeChat popout first frame, zero black bars/double titlebar, drag, resize (including extreme aspect ratios), cross-monitor DPI moves, minimize/restore, close, disconnect recovery, and multi-tab auto-collapse/reopen.
- Dual-monitor Mac fullscreen: native green button vs toolbar fullscreen, top-edge reveal, and exit restoration.
- Rapid focus switching between `console` and `popout-app-*` with `Cmd+W` / `Ctrl+Space`.

---

## 4. Unlock Coordinator & Credential Vault

### Contracts & Invariants
- Unlock coordination is serialized per device and session.
- Manual one-time unlock submits the user-entered value directly for that request: it never reads, writes, or modifies saved credentials, never logs passwords/keystrokes/digests, and never auto-retries.
- Decouple `saved_failed` and `manual_failed` single-failure latches per device/session: a stale saved-secret failure does not block explicit manual one-time unlock and vice versa. Verified remote status (logged-in, unlocked, no UAC/SAS prompts) clears both. Passive refreshes, failed save/delete, and unreadable secret checks never clear latches; successful credential save/delete clears only `saved_failed` (leaving `manual_failed` untouched and never auto-triggering unlock).
- Distinguish unsubmitted, unconfirmed/timed-out, latched, credential-missing, and credential-unreadable states — never report timeouts or latch blocks as a wrong password.
- **Credential format**: New writes on macOS/Linux require persisted controller identity (`v1`). Windows uses DPAPI.

### Known Debt & Unresolved Root Cause
- **First manual unlock failure root cause unconfirmed (live capture pending)**: A redacted persistent JSONL diagnostic timeline is now written to `<config_dir>/logs/unlock.log` (rotated to `unlock.log.1` at `128 KiB`, `0o700` dir / `0o600` file on Unix, recording only status/event/masked device code/sanitized reason — never passwords, lengths, hashes, or raw store errors), ready to capture the next live dual-Mac attempt.
- **Legacy `v2` credentials auto-migration**: On non-Windows load of legacy machine-only `v2` credentials, `mcp/store.rs` transparently re-seals to `v1` using unique atomic temp files (`{name}.{pid}.{nanos}.{seq}.tmp`) when `persisted_controller_identity()` is available and skips replacement if on-disk ciphertext changed concurrently. If identity is missing or the directory is read-only, it logs a warning and keeps read compatibility.

### Pending Real-Device Acceptance
- Dual Macs: Execute a single manual unlock while recording redacted timeline events (controller submit, host lock-screen input receipt, remote status confirmation). If unconfirmed, use recheck rather than re-saving credentials.
- Verify credential upgrade/migration from legacy `v2` to `v1` without breaking saved unlock.
- Verify Windows PIN auto-submit when Windows testing is authorized.

---

## 5. Deferred `v0.5.10` Roadmap Scope

Items discussed in the `v0.5.10` planning doc (`docs/2`) that were **not** part of the `v0.5.10`–`v0.5.14` releases remain backlog/deferred:
- **Blocked**: Camera sharing (macOS `CMIOExtension` requires System Extension + App Groups; no Apple Developer TeamID), USB wired iPad display (no iPad attached / Wi-Fi chosen).
- **Unstarted features**: Cross-device workspace restore, Dock app shortcuts, cross-device Finder/Explorer file drag, iPad multi-host switching, clipboard history, device active/locked/idle status detection, multi-device audio routing, gamepad mapping audit.
- **Unstarted stability/perf audits**: Privacy screen crash/multi-session recovery, network handoff/sleep-wake, Flow edge-stick/sticky modifiers, general multi-DPI/hotplug matrix, clipboard conflict/large-file, iPad Safari background resume, wake-on-LAN false-awake, and the 9 performance benchmarks (LAN latency <30 ms, frame pacing, first frame <1 s, 4K clarity, static idle power, weak network, multi-session cost, iPad power, memory leak checks).
