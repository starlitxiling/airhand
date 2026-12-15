//! Cross-platform state machine and seed-driven DST for automatic default-input switching,
//! manual-override preservation, and crash recovery during remote microphone forwarding.
//!
//! Global invariants:
//! 1. **Never self-capture a virtual device**: no saved original role ever equals `virtual_id`.
//! 2. **Write-ahead durability (WAL)**: persist and fsync per-owner restore state before mutating
//!    OS defaults; if persistence fails, skip switching (leaving manual selection usable).
//! 3. **Never clobber manual user choice**: snapshot all roles before mutating any role so linked
//!    OS roles (Windows `eConsole` <-> `eMultimedia`) are distinguished from prior user switches;
//!    re-check live state before writing each role so mid-restore user switches or readback errors
//!    never overwrite a user choice; once a user manually moves a claimed role away from
//!    `virtual_id`, yield for the rest of the lease even across internal device reopens.
//! 4. **Async visibility & persistent virtual device safety**: track requested-but-unconfirmed
//!    roles so a rapid stop before CoreAudio async propagation lands retains a pending restore
//!    record rather than misclassifying the stale readback as a manual override; also retain
//!    pending restore records when the OS stays on a persistent virtual endpoint (Windows Steam
//!    mic) while the original USB mic is temporarily unplugged.
//! 5. **Per-owner isolation**: persist restore records per user identity (macOS UID / Windows
//!    console user SID) so one user's pending restore never blocks or affects another user.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioRole {
    Console,
    Multimedia,
    Communications,
}

impl AudioRole {
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(super) const MACOS: &'static [AudioRole] = &[AudioRole::Console];
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub(super) const WINDOWS: &'static [AudioRole] = &[
        AudioRole::Console,
        AudioRole::Multimedia,
        AudioRole::Communications,
    ];

    #[inline]
    pub(super) const fn idx(self) -> usize {
        match self {
            AudioRole::Console => 0,
            AudioRole::Multimedia => 1,
            AudioRole::Communications => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SavedInputDefaults {
    pub(super) owner_id: String,
    pub(super) virtual_id: String,
    pub(super) console: Option<String>,
    pub(super) multimedia: Option<String>,
    pub(super) communications: Option<String>,
}

impl SavedInputDefaults {
    fn empty(owner_id: String, virtual_id: String) -> Self {
        Self {
            owner_id,
            virtual_id,
            console: None,
            multimedia: None,
            communications: None,
        }
    }

    fn role(&self, role: AudioRole) -> Option<&str> {
        match role {
            AudioRole::Console => self.console.as_deref(),
            AudioRole::Multimedia => self.multimedia.as_deref(),
            AudioRole::Communications => self.communications.as_deref(),
        }
    }

    fn set_role(&mut self, role: AudioRole, val: Option<String>) {
        match role {
            AudioRole::Console => self.console = val,
            AudioRole::Multimedia => self.multimedia = val,
            AudioRole::Communications => self.communications = val,
        }
    }

    fn is_empty(&self) -> bool {
        self.console.is_none() && self.multimedia.is_none() && self.communications.is_none()
    }
}

/// Tri-state OS audio default-input backend distinguishing "no default" (`Ok(None)`) from query
/// failure (`Err(...)`).
pub(super) trait InputDeviceBackend {
    fn roles(&self) -> &'static [AudioRole];
    fn owner_id(&self) -> Result<String, String>;
    fn get_default(&self, role: AudioRole) -> Result<Option<String>, String>;
    fn set_default(&mut self, role: AudioRole, device_id: &str) -> Result<(), String>;
    fn device_exists(&self, device_id: &str) -> Result<bool, String>;
}

/// Per-owner durable restore storage (atomic temp + fsync + rename in production; fault-injected
/// in-memory map in DST).
pub(super) trait RestoreStore {
    fn load(&self, owner_id: &str) -> Result<Option<SavedInputDefaults>, String>;
    fn save(&mut self, saved: &SavedInputDefaults) -> Result<(), String>;
    fn clear(&mut self, owner_id: &str) -> Result<(), String>;
}

const RESTORE_PREFIX: &str = "mic-default-restore-";
const RESTORE_SUFFIX: &str = ".json";

fn sanitize_owner_component(owner_id: &str) -> String {
    let mut out = String::with_capacity(owner_id.len());
    for ch in owner_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// Per-owner atomic JSON file storage under the Airhand configuration directory.
pub(super) struct FileRestoreStore {
    dir: Option<PathBuf>,
}

impl FileRestoreStore {
    pub(super) fn production() -> Self {
        let dir = crate::config::path().and_then(|p| p.parent().map(Path::to_path_buf));
        Self { dir }
    }

    #[cfg(test)]
    fn in_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn path_for(&self, owner_id: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let safe = sanitize_owner_component(owner_id);
        Some(dir.join(format!("{RESTORE_PREFIX}{safe}{RESTORE_SUFFIX}")))
    }

    /// Returns true if any per-owner pending restore file currently exists in the config dir.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub(super) fn has_any_pending(&self) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(RESTORE_PREFIX) && n.ends_with(RESTORE_SUFFIX))
        })
    }

    fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create restore parent dir: {e}"))?;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let write_res = (|| -> Result<(), String> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("create temp restore file: {e}"))?;
            f.write_all(bytes)
                .map_err(|e| format!("write temp restore file: {e}"))?;
            f.sync_all()
                .map_err(|e| format!("sync temp restore file: {e}"))?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("rename temp restore file: {e}")
        })?;
        #[cfg(unix)]
        if let Some(parent) = path.parent()
            && let Ok(dir_f) = std::fs::File::open(parent)
        {
            let _ = dir_f.sync_all();
        }
        Ok(())
    }
}

impl RestoreStore for FileRestoreStore {
    fn load(&self, owner_id: &str) -> Result<Option<SavedInputDefaults>, String> {
        let Some(path) = self.path_for(owner_id) else {
            return Ok(None);
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read restore file: {e}")),
        };
        let parsed: SavedInputDefaults = serde_json::from_str(&raw)
            .map_err(|e| format!("parse restore file {}: {e}", path.display()))?;
        Ok(Some(parsed))
    }

    fn save(&mut self, saved: &SavedInputDefaults) -> Result<(), String> {
        let Some(path) = self.path_for(&saved.owner_id) else {
            return Err("no config directory available for restore file".into());
        };
        let bytes =
            serde_json::to_vec_pretty(saved).map_err(|e| format!("serialize restore file: {e}"))?;
        Self::write_atomic(&path, &bytes)
    }

    fn clear(&mut self, owner_id: &str) -> Result<(), String> {
        let Some(path) = self.path_for(owner_id) else {
            return Ok(());
        };
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove restore file: {e}")),
        }
    }
}

/// Default-input switch coordinator scoped to a single logical `MicLease`.
/// Survives internal device reopens so manually overridden roles remain yielded.
#[derive(Debug, Default)]
pub(super) struct LeaseSwitchState {
    yielded_roles: [bool; 3],
    claimed_roles: [bool; 3],
    /// Roles where `set_default(virtual_id)` returned `Ok(())` but readback has not yet confirmed
    /// `virtual_id` (e.g. CoreAudio async propagation). Rapid stop keeps WAL pending instead of
    /// misclassifying the stale pre-switch value as a manual override.
    unconfirmed_roles: [bool; 3],
    active_saved: Option<SavedInputDefaults>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivateOutcome {
    Switched { roles_switched: usize },
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestoreOutcome {
    NothingPending,
    Resolved,
    PartialPending,
    OwnerMismatch,
}

#[inline]
fn mark_yielded(yielded: &mut [bool; 3], role: AudioRole) {
    yielded[role.idx()] = true;
    // Windows Sound Settings binds eConsole and eMultimedia as one "Default Device",
    // while eCommunications remains independent.
    match role {
        AudioRole::Console => yielded[AudioRole::Multimedia.idx()] = true,
        AudioRole::Multimedia => yielded[AudioRole::Console.idx()] = true,
        AudioRole::Communications => {}
    }
}

impl LeaseSwitchState {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Temporarily switches eligible roles to `virtual_id` with write-ahead persistence.
    pub(super) fn activate(
        &mut self,
        backend: &mut dyn InputDeviceBackend,
        store: &mut dyn RestoreStore,
        virtual_id: &str,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<ActivateOutcome, String> {
        if virtual_id.is_empty() || is_stopped() {
            return Ok(ActivateOutcome::Skipped);
        }
        let owner_id = backend.owner_id()?;
        if !backend.device_exists(virtual_id)? {
            return Ok(ActivateOutcome::Skipped);
        }

        let existing = store.load(&owner_id)?;
        if let Some(ref ex) = existing
            && ex.owner_id != owner_id
        {
            debug!(
                saved_owner = %ex.owner_id,
                cur_owner = %owner_id,
                "skipping auto default input switch: restore record owner mismatch"
            );
            return Ok(ActivateOutcome::Skipped);
        }

        let mut next = SavedInputDefaults::empty(owner_id.clone(), virtual_id.to_string());
        let mut to_switch: Vec<(AudioRole, Option<String>)> = Vec::new();
        let mut had_preexisting_for_virtual = false;

        for &role in backend.roles() {
            if self.yielded_roles[role.idx()] {
                if let Some(ref ex) = existing
                    && ex.virtual_id == virtual_id
                    && let Some(orig) = ex.role(role)
                    && orig != virtual_id
                {
                    next.set_role(role, Some(orig.to_string()));
                    had_preexisting_for_virtual = true;
                }
                continue;
            }

            let cur = match backend.get_default(role) {
                Ok(c) => c,
                Err(e) => {
                    debug!(?role, "get_default failed during activate, skipping role: {e}");
                    if let Some(ref ex) = existing
                        && ex.virtual_id == virtual_id
                        && let Some(orig) = ex.role(role)
                        && orig != virtual_id
                    {
                        next.set_role(role, Some(orig.to_string()));
                        had_preexisting_for_virtual = true;
                    }
                    continue;
                }
            };

            match cur {
                Some(ref cur_id) if cur_id == virtual_id => {
                    self.claimed_roles[role.idx()] = true;
                    self.unconfirmed_roles[role.idx()] = false;
                    let inherited = existing
                        .as_ref()
                        .filter(|ex| ex.virtual_id == virtual_id)
                        .and_then(|ex| ex.role(role))
                        .or_else(|| {
                            self.active_saved
                                .as_ref()
                                .filter(|s| s.owner_id == owner_id && s.virtual_id == virtual_id)
                                .and_then(|s| s.role(role))
                        })
                        .filter(|orig| *orig != virtual_id)
                        .map(str::to_string);
                    if let Some(orig) = inherited {
                        next.set_role(role, Some(orig));
                        had_preexisting_for_virtual = true;
                    }
                }
                Some(phys_id) => {
                    if self.claimed_roles[role.idx()] {
                        // Preserve any existing WAL entry for an unconfirmed async switch so a
                        // late OS flip to `virtual_id` is still restored on close/recovery.
                        if self.unconfirmed_roles[role.idx()]
                            && let Some(ref ex) = existing
                            && ex.virtual_id == virtual_id
                            && let Some(orig) = ex.role(role)
                            && orig != virtual_id
                        {
                            next.set_role(role, Some(orig.to_string()));
                            had_preexisting_for_virtual = true;
                        }
                        info!(
                            ?role,
                            current = %phys_id,
                            "detected manual microphone switch on previously claimed role; yielding for this lease"
                        );
                        mark_yielded(&mut self.yielded_roles, role);
                        self.claimed_roles[role.idx()] = false;
                        continue;
                    }
                    next.set_role(role, Some(phys_id.clone()));
                    to_switch.push((role, Some(phys_id)));
                }
                None => {
                    if let Some(ref ex) = existing
                        && ex.virtual_id == virtual_id
                        && let Some(orig) = ex.role(role)
                        && orig != virtual_id
                    {
                        next.set_role(role, Some(orig.to_string()));
                        had_preexisting_for_virtual = true;
                        to_switch.push((role, None));
                    }
                }
            }
        }

        if to_switch.is_empty() {
            if had_preexisting_for_virtual {
                self.active_saved = Some(next);
            }
            return Ok(ActivateOutcome::Skipped);
        }

        for &role in backend.roles() {
            if next.role(role) == Some(virtual_id) {
                next.set_role(role, None);
            }
        }
        if next.is_empty() {
            return Ok(ActivateOutcome::Skipped);
        }

        // WAL: persist and fsync BEFORE mutating any OS default input.
        if existing.as_ref() != Some(&next) {
            store.save(&next)?;
        }
        let persisted_before = next.clone();
        self.active_saved = Some(next.clone());

        let mut requested = 0usize;
        let mut confirmed = 0usize;
        for (role, expected_before) in to_switch {
            if is_stopped() || self.yielded_roles[role.idx()] {
                break;
            }
            if let Some(ref exp) = expected_before {
                match backend.get_default(role) {
                    Ok(Some(ref now)) if now == exp => {}
                    Ok(Some(other)) if other != virtual_id => {
                        mark_yielded(&mut self.yielded_roles, role);
                        next.set_role(role, None);
                        continue;
                    }
                    Ok(Some(_)) => {
                        self.claimed_roles[role.idx()] = true;
                        self.unconfirmed_roles[role.idx()] = false;
                        requested += 1;
                        confirmed += 1;
                        continue;
                    }
                    _ => continue,
                }
            }
            if is_stopped() {
                break;
            }
            match backend.set_default(role, virtual_id) {
                Ok(()) => {
                    self.claimed_roles[role.idx()] = true;
                    requested += 1;
                    if let Ok(Some(ref now)) = backend.get_default(role)
                        && now == virtual_id
                    {
                        self.unconfirmed_roles[role.idx()] = false;
                        confirmed += 1;
                    } else {
                        // Readback has not yet confirmed virtual_id (async CoreAudio propagation
                        // or transient read error): mark unconfirmed so rapid stop preserves WAL.
                        self.unconfirmed_roles[role.idx()] = true;
                    }
                }
                Err(e) => {
                    debug!(?role, "set_default({virtual_id}) failed: {e}");
                }
            }
        }

        let any_now_virtual = backend.roles().iter().any(|&r| {
            matches!(backend.get_default(r), Ok(Some(ref cur)) if cur == virtual_id)
        });
        if requested == 0 && !had_preexisting_for_virtual && !any_now_virtual {
            if let Err(e) = store.clear(&owner_id) {
                warn!("clearing unused mic restore record failed: {e}");
            }
            self.active_saved = None;
            return Ok(ActivateOutcome::Skipped);
        }

        if next.is_empty() {
            if let Err(e) = store.clear(&owner_id) {
                warn!("clearing empty mic restore record failed: {e}");
            }
            self.active_saved = None;
        } else {
            if next != persisted_before
                && let Err(e) = store.save(&next)
            {
                warn!("updating narrowed mic restore record failed (retaining prior WAL): {e}");
            }
            self.active_saved = Some(next);
        }

        let roles_switched = confirmed.max(requested);
        if roles_switched > 0 {
            info!(
                virtual_id,
                requested,
                confirmed,
                "auto-switched system default input to virtual microphone"
            );
            Ok(ActivateOutcome::Switched { roles_switched })
        } else {
            Ok(ActivateOutcome::Skipped)
        }
    }

    /// Restores default input roles owned by this lease before destroying the virtual device.
    pub(super) fn restore(
        &mut self,
        backend: &mut dyn InputDeviceBackend,
        store: &mut dyn RestoreStore,
    ) -> Result<RestoreOutcome, String> {
        let outcome = reconcile_restore(
            backend,
            store,
            self.active_saved.as_ref(),
            Some(&mut self.yielded_roles),
            Some(&mut self.claimed_roles),
            Some(&mut self.unconfirmed_roles),
        )?;
        match outcome {
            RestoreOutcome::NothingPending | RestoreOutcome::Resolved => {
                self.active_saved = None;
            }
            RestoreOutcome::PartialPending => {
                if let Ok(owner) = backend.owner_id()
                    && let Ok(rem) = store.load(&owner)
                {
                    self.active_saved = rem;
                }
            }
            RestoreOutcome::OwnerMismatch => {}
        }
        Ok(outcome)
    }

    #[cfg(test)]
    fn yielded(&self, role: AudioRole) -> bool {
        self.yielded_roles[role.idx()]
    }
}

/// Startup / crash / background recovery for stale default-input records (must run before removing
/// a stale macOS virtual aggregate device).
pub(super) fn recover_stale(
    backend: &mut dyn InputDeviceBackend,
    store: &mut dyn RestoreStore,
) -> Result<RestoreOutcome, String> {
    reconcile_restore(backend, store, None, None, None, None)
}

fn reconcile_restore(
    backend: &mut dyn InputDeviceBackend,
    store: &mut dyn RestoreStore,
    in_memory: Option<&SavedInputDefaults>,
    mut yielded_out: Option<&mut [bool; 3]>,
    mut claimed_out: Option<&mut [bool; 3]>,
    mut unconfirmed_out: Option<&mut [bool; 3]>,
) -> Result<RestoreOutcome, String> {
    let cur_owner = match backend.owner_id() {
        Ok(id) => id,
        Err(e) => {
            debug!("deferring mic default input restore until active user identity is known: {e}");
            return Ok(RestoreOutcome::OwnerMismatch);
        }
    };

    let record = match store.load(&cur_owner)? {
        Some(disk) => disk,
        None => match in_memory {
            Some(mem) if !mem.is_empty() && mem.owner_id == cur_owner => mem.clone(),
            _ => return Ok(RestoreOutcome::NothingPending),
        },
    };
    if record.is_empty() {
        store.clear(&cur_owner)?;
        return Ok(RestoreOutcome::NothingPending);
    }
    if cur_owner != record.owner_id {
        debug!(
            saved_owner = %record.owner_id,
            cur_owner = %cur_owner,
            "deferring mic default input restore: record belongs to a different user"
        );
        return Ok(RestoreOutcome::OwnerMismatch);
    }

    // Snapshot all roles BEFORE mutating any role so linked OS transitions (Windows restoring
    // eConsole also moving eMultimedia) are distinguished from prior manual switches.
    let mut initial: [Option<Result<Option<String>, String>>; 3] = [None, None, None];
    for &role in backend.roles() {
        if record.role(role).is_some() {
            initial[role.idx()] = Some(backend.get_default(role));
        }
    }

    let mut remaining = SavedInputDefaults::empty(record.owner_id.clone(), record.virtual_id.clone());
    // Track exact target written per role in this restore pass so only genuine linked
    // Console <-> Multimedia OS transitions are treated as linked restores, while manual user
    // switches back to `orig` on independent roles (e.g. Communications) still yield cleanly.
    let mut restored_target: [Option<&str>; 3] = [None, None, None];

    for &role in backend.roles() {
        let Some(orig) = record.role(role) else {
            continue;
        };
        if orig == record.virtual_id {
            continue;
        }
        let init_cur = match initial[role.idx()].take() {
            Some(Ok(c)) => c,
            Some(Err(e)) => {
                debug!(?role, "get_default failed during restore, keeping role pending: {e}");
                remaining.set_role(role, Some(orig.to_string()));
                continue;
            }
            None => continue,
        };

        let was_unconfirmed = unconfirmed_out
            .as_deref()
            .is_some_and(|u| u[role.idx()]);

        match init_cur {
            Some(ref cur_id) if cur_id != &record.virtual_id => {
                if was_unconfirmed && cur_id == orig {
                    // `set_default(virtual_id)` succeeded but visibility had not landed yet when
                    // rapid stop ran. Keep the WAL record pending so any late async flip to
                    // `virtual_id` is still recovered, rather than misclassifying stale `orig`
                    // as a manual switch and deleting the record.
                    info!(
                        ?role,
                        orig = %orig,
                        "default microphone still reads pre-switch value on unconfirmed async switch; keeping pending for late visibility check"
                    );
                    remaining.set_role(role, Some(orig.to_string()));
                    continue;
                }
                info!(
                    ?role,
                    current = %cur_id,
                    saved = %orig,
                    "respecting user's manual microphone selection; skipping restore for role"
                );
                if let Some(y) = yielded_out.as_deref_mut() {
                    mark_yielded(y, role);
                }
                if let Some(c) = claimed_out.as_deref_mut() {
                    c[role.idx()] = false;
                }
                if let Some(u) = unconfirmed_out.as_deref_mut() {
                    u[role.idx()] = false;
                }
            }
            init_state @ (Some(_) | None) => {
                let linked_peer_restored_same = match role {
                    AudioRole::Console => {
                        restored_target[AudioRole::Multimedia.idx()] == Some(orig)
                    }
                    AudioRole::Multimedia => {
                        restored_target[AudioRole::Console.idx()] == Some(orig)
                    }
                    AudioRole::Communications => false,
                };
                // Re-check live state right before writing:
                // - if an earlier linked Console/Multimedia restore in this pass already moved us
                //   to `orig`, done without yielding;
                // - if the user manually moved this role away from `virtual_id` mid-restore (even
                //   back to `orig` on an unlinked role like Communications), yield immediately and
                //   NEVER overwrite or re-hijack on reopen;
                // - if the secondary readback errors, keep pending and do NOT write blindly.
                match backend.get_default(role) {
                    Ok(Some(ref now)) if now == orig && linked_peer_restored_same => {
                        info!(
                            ?role,
                            restored = %orig,
                            "default microphone already restored via linked role"
                        );
                        if let Some(c) = claimed_out.as_deref_mut() {
                            c[role.idx()] = false;
                        }
                        if let Some(u) = unconfirmed_out.as_deref_mut() {
                            u[role.idx()] = false;
                        }
                        continue;
                    }
                    Ok(Some(ref now)) if now != &record.virtual_id => {
                        info!(
                            ?role,
                            current = %now,
                            saved = %orig,
                            "detected manual microphone switch during restore; yielding without overwriting"
                        );
                        if let Some(y) = yielded_out.as_deref_mut() {
                            mark_yielded(y, role);
                        }
                        if let Some(c) = claimed_out.as_deref_mut() {
                            c[role.idx()] = false;
                        }
                        if let Some(u) = unconfirmed_out.as_deref_mut() {
                            u[role.idx()] = false;
                        }
                        continue;
                    }
                    Err(e) => {
                        debug!(
                            ?role,
                            "secondary get_default failed before restore write, keeping pending: {e}"
                        );
                        remaining.set_role(role, Some(orig.to_string()));
                        continue;
                    }
                    Ok(Some(_)) | Ok(None) => {}
                }

                match backend.device_exists(orig) {
                    Ok(true) => match backend.set_default(role, orig) {
                        Ok(()) => {
                            restored_target[role.idx()] = Some(orig);
                            match backend.get_default(role) {
                                Ok(Some(ref now)) if now == orig => {
                                    info!(?role, restored = %orig, "restored previous default microphone");
                                    if let Some(c) = claimed_out.as_deref_mut() {
                                        c[role.idx()] = false;
                                    }
                                    if let Some(u) = unconfirmed_out.as_deref_mut() {
                                        u[role.idx()] = false;
                                    }
                                }
                                Ok(Some(ref now)) if now != &record.virtual_id => {
                                    // Readback saw a third physical device (neither `orig` nor
                                    // `virtual_id`), meaning the user selected another mic right
                                    // after `set_default(orig)`. Yield so same-lease reopen never
                                    // hijacks their choice back to `virtual_id`.
                                    info!(?role, now = %now, "default microphone moved to another physical device during restore; yielding");
                                    if let Some(y) = yielded_out.as_deref_mut() {
                                        mark_yielded(y, role);
                                    }
                                    if let Some(c) = claimed_out.as_deref_mut() {
                                        c[role.idx()] = false;
                                    }
                                    if let Some(u) = unconfirmed_out.as_deref_mut() {
                                        u[role.idx()] = false;
                                    }
                                }
                                _ => {
                                    warn!(
                                        ?role,
                                        orig = %orig,
                                        "default microphone readback did not confirm restore; keeping pending"
                                    );
                                    remaining.set_role(role, Some(orig.to_string()));
                                }
                            }
                        }
                        Err(e) => {
                            warn!(
                                ?role,
                                orig = %orig,
                                "restoring default microphone failed, keeping pending: {e}"
                            );
                            remaining.set_role(role, Some(orig.to_string()));
                        }
                    },
                    Ok(false) => {
                        let still_on_virtual = init_state.as_deref()
                            == Some(record.virtual_id.as_str())
                            || matches!(
                                backend.get_default(role),
                                Ok(Some(ref now)) if now == &record.virtual_id
                            );
                        if still_on_virtual {
                            info!(
                                ?role,
                                orig = %orig,
                                "previous default microphone is temporarily absent while OS remains on virtual device; keeping pending"
                            );
                            remaining.set_role(role, Some(orig.to_string()));
                        } else {
                            info!(
                                ?role,
                                orig = %orig,
                                "previous default microphone is no longer present and virtual device is gone; clearing restore entry"
                            );
                            if let Some(c) = claimed_out.as_deref_mut() {
                                c[role.idx()] = false;
                            }
                            if let Some(u) = unconfirmed_out.as_deref_mut() {
                                u[role.idx()] = false;
                            }
                        }
                    }
                    Err(e) => {
                        debug!(
                            ?role,
                            orig = %orig,
                            "device_exists uncertain during restore, keeping pending: {e}"
                        );
                        remaining.set_role(role, Some(orig.to_string()));
                    }
                }
            }
        }
    }

    if remaining.is_empty() {
        store.clear(&cur_owner)?;
        Ok(RestoreOutcome::Resolved)
    } else {
        if remaining != record {
            store.save(&remaining)?;
        }
        Ok(RestoreOutcome::PartialPending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    // ───────────────────────────── Deterministic PRNG (SplitMix64) ─────────────────────────────

    struct Rng64(u64);

    impl Rng64 {
        fn new(seed: u64) -> Self {
            Self(seed ^ 0x9E37_79B9_7F4A_7C15)
        }
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
        fn chance(&mut self, pct: u64) -> bool {
            (self.next_u64() % 100) < pct
        }
    }

    // ───────────────────────────── Fault-Injected Simulation Bus ─────────────────────────────

    #[derive(Clone)]
    struct OwnerState {
        defaults: [Option<String>; 3],
        /// Stale readback while async CoreAudio propagation has not landed yet:
        /// `(remaining_steps, stale_val)`. TTL=1 spans right into an immediate next-step rapid
        /// stop/restore and lands on the following step (matching bounded ~20ms CoreAudio lag).
        delayed: [Option<(u8, Option<String>)>; 3],
    }

    type MidRestoreHook = Box<dyn FnMut(&mut BTreeMap<String, OwnerState>, &str)>;

    struct SimBackend {
        roles: &'static [AudioRole],
        owner: String,
        owner_err: bool,
        devices: BTreeSet<String>,
        per_owner: BTreeMap<String, OwnerState>,
        link_console_multimedia: bool,
        fail_get_role: [bool; 3],
        fail_set_role: [bool; 3],
        fail_exists: bool,
        silent_noop_set_role: [bool; 3],
        delayed_visible_set_role: [bool; 3],
        fail_readback_after_set: [bool; 3],
        post_set_read_err_armed: RefCell<[bool; 3]>,
        /// Optional hook firing right after a specific role's `set_default` (models concurrent
        /// user switch or secondary read failure between snapshot and subsequent role writes).
        after_set_hook: Option<(AudioRole, MidRestoreHook)>,
        /// Optional one-shot secondary readback failure on a specific role (triggers on 2nd read).
        fail_nth_get_role: RefCell<[(usize, usize); 3]>,
        abort_after_sets: Option<usize>,
        /// Hard process-kill injection after N `set_default` mutations (unwinds immediately).
        crash_after_sets: Option<usize>,
        sets_count: usize,
        stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    /// Sentinel unwind payload simulating a literal process crash mid-operation in DST.
    struct SimHardCrash;

    fn run_catching_hard_crash<F: FnOnce()>(f: F) -> bool {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(()) => false,
            Err(payload) => {
                if payload.is::<SimHardCrash>() {
                    true
                } else {
                    std::panic::resume_unwind(payload);
                }
            }
        }
    }

    impl SimBackend {
        fn new(roles: &'static [AudioRole], owners: &[&str], phys: &[&str]) -> Self {
            let mut devices = BTreeSet::new();
            for &d in phys {
                devices.insert(d.to_string());
            }
            let first = phys.first().map(|s| s.to_string());
            let mut per_owner = BTreeMap::new();
            for &o in owners {
                per_owner.insert(
                    o.to_string(),
                    OwnerState {
                        defaults: [first.clone(), first.clone(), first.clone()],
                        delayed: [None, None, None],
                    },
                );
            }
            Self {
                roles,
                owner: owners[0].to_string(),
                owner_err: false,
                devices,
                per_owner,
                link_console_multimedia: false,
                fail_get_role: [false; 3],
                fail_set_role: [false; 3],
                fail_exists: false,
                silent_noop_set_role: [false; 3],
                delayed_visible_set_role: [false; 3],
                fail_readback_after_set: [false; 3],
                post_set_read_err_armed: RefCell::new([false; 3]),
                after_set_hook: None,
                fail_nth_get_role: RefCell::new([(0, 0); 3]),
                abort_after_sets: None,
                crash_after_sets: None,
                sets_count: 0,
                stop_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }

        fn cur_defaults(&self) -> &[Option<String>; 3] {
            &self.per_owner[&self.owner].defaults
        }

        fn cur_defaults_mut(&mut self) -> &mut [Option<String>; 3] {
            &mut self.per_owner.get_mut(&self.owner).unwrap().defaults
        }

        fn tick_delayed(&mut self) {
            for st in self.per_owner.values_mut() {
                for slot in &mut st.delayed {
                    if let Some((ttl, _)) = slot {
                        if *ttl == 0 {
                            *slot = None;
                        } else {
                            *ttl -= 1;
                        }
                    }
                }
            }
        }

        fn flush_delayed(&mut self) {
            for st in self.per_owner.values_mut() {
                st.delayed = [None, None, None];
            }
        }

        fn clear_step_faults(&mut self, flush_async: bool) {
            if flush_async {
                self.flush_delayed();
            }
            self.owner_err = false;
            self.fail_get_role = [false; 3];
            self.fail_set_role = [false; 3];
            self.fail_exists = false;
            self.silent_noop_set_role = [false; 3];
            self.delayed_visible_set_role = [false; 3];
            self.fail_readback_after_set = [false; 3];
            *self.post_set_read_err_armed.borrow_mut() = [false; 3];
            *self.fail_nth_get_role.borrow_mut() = [(0, 0); 3];
            self.after_set_hook = None;
            self.abort_after_sets = None;
            self.crash_after_sets = None;
            self.sets_count = 0;
            self.stop_flag
                .store(false, std::sync::atomic::Ordering::Release);
        }

        fn unplug(&mut self, dev: &str) {
            self.flush_delayed();
            self.devices.remove(dev);
            let fallback = self.devices.iter().next().cloned();
            for st in self.per_owner.values_mut() {
                for r in self.roles {
                    if st.defaults[r.idx()].as_deref() == Some(dev) {
                        st.defaults[r.idx()] = fallback.clone();
                    }
                }
            }
        }
    }

    impl InputDeviceBackend for SimBackend {
        fn roles(&self) -> &'static [AudioRole] {
            self.roles
        }
        fn owner_id(&self) -> Result<String, String> {
            if self.owner_err {
                return Err("injected owner_id error".into());
            }
            Ok(self.owner.clone())
        }
        fn get_default(&self, role: AudioRole) -> Result<Option<String>, String> {
            if self.fail_get_role[role.idx()] {
                return Err("injected get_default error".into());
            }
            {
                let mut nth = self.fail_nth_get_role.borrow_mut();
                let (seen, target) = &mut nth[role.idx()];
                if *target > 0 {
                    *seen += 1;
                    if *seen == *target {
                        *target = 0;
                        return Err("injected nth get_default error".into());
                    }
                }
            }
            if self.post_set_read_err_armed.borrow()[role.idx()] {
                self.post_set_read_err_armed.borrow_mut()[role.idx()] = false;
                return Err("injected post-set readback error".into());
            }
            let st = &self.per_owner[&self.owner];
            if let Some((_, ref stale)) = st.delayed[role.idx()] {
                return Ok(stale.clone());
            }
            Ok(st.defaults[role.idx()].clone())
        }
        fn set_default(&mut self, role: AudioRole, device_id: &str) -> Result<(), String> {
            self.sets_count += 1;
            if let Some(lim) = self.abort_after_sets
                && self.sets_count >= lim
            {
                self.stop_flag
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            if self.fail_set_role[role.idx()] {
                return Err("injected set_default error".into());
            }
            if !self.devices.contains(device_id) {
                return Err("device does not exist".into());
            }
            if self.silent_noop_set_role[role.idx()] {
                return Ok(());
            }
            let st = self.per_owner.get_mut(&self.owner).unwrap();
            let prev = st.defaults[role.idx()].clone();
            st.defaults[role.idx()] = Some(device_id.to_string());
            if self.delayed_visible_set_role[role.idx()] {
                st.delayed[role.idx()] = Some((1, prev));
            } else {
                st.delayed[role.idx()] = None;
            }
            if self.fail_readback_after_set[role.idx()] {
                self.post_set_read_err_armed.borrow_mut()[role.idx()] = true;
            }
            if self.link_console_multimedia {
                match role {
                    AudioRole::Console => {
                        st.defaults[AudioRole::Multimedia.idx()] = Some(device_id.to_string());
                        st.delayed[AudioRole::Multimedia.idx()] = None;
                    }
                    AudioRole::Multimedia => {
                        st.defaults[AudioRole::Console.idx()] = Some(device_id.to_string());
                        st.delayed[AudioRole::Console.idx()] = None;
                    }
                    AudioRole::Communications => {}
                }
            }
            if let Some((hook_role, mut hook)) = self.after_set_hook.take() {
                if hook_role == role {
                    hook(&mut self.per_owner, &self.owner);
                } else {
                    self.after_set_hook = Some((hook_role, hook));
                }
            }
            if let Some(lim) = self.crash_after_sets
                && self.sets_count >= lim
            {
                std::panic::panic_any(SimHardCrash);
            }
            Ok(())
        }
        fn device_exists(&self, device_id: &str) -> Result<bool, String> {
            if self.fail_exists {
                return Err("injected device_exists error".into());
            }
            Ok(self.devices.contains(device_id))
        }
    }

    #[derive(Default)]
    struct SimStore {
        records: BTreeMap<String, SavedInputDefaults>,
        fail_load: bool,
        fail_save: bool,
        fail_clear: bool,
        crash_after_save: bool,
        crash_before_clear: bool,
    }

    impl SimStore {
        fn clear_faults(&mut self) {
            self.fail_load = false;
            self.fail_save = false;
            self.fail_clear = false;
            self.crash_after_save = false;
            self.crash_before_clear = false;
        }
    }

    impl RestoreStore for SimStore {
        fn load(&self, owner_id: &str) -> Result<Option<SavedInputDefaults>, String> {
            if self.fail_load {
                return Err("injected store load error".into());
            }
            Ok(self.records.get(owner_id).cloned())
        }
        fn save(&mut self, saved: &SavedInputDefaults) -> Result<(), String> {
            if self.fail_save {
                return Err("injected store save error".into());
            }
            self.records.insert(saved.owner_id.clone(), saved.clone());
            if self.crash_after_save {
                std::panic::panic_any(SimHardCrash);
            }
            Ok(())
        }
        fn clear(&mut self, owner_id: &str) -> Result<(), String> {
            if self.crash_before_clear {
                std::panic::panic_any(SimHardCrash);
            }
            if self.fail_clear {
                return Err("injected store clear error".into());
            }
            self.records.remove(owner_id);
            Ok(())
        }
    }

    fn assert_global_invariants(
        ctx: &str,
        backend: &SimBackend,
        store: &SimStore,
        manual_choices: &BTreeMap<String, BTreeMap<usize, String>>,
        virtual_ids: &BTreeSet<String>,
    ) {
        // INV-1: No persisted record for any owner may ever store any virtual device as original.
        for (owner, rec) in &store.records {
            assert_eq!(owner, &rec.owner_id, "[{ctx}] INV-1 owner key mismatch");
            for &r in backend.roles {
                if let Some(orig) = rec.role(r) {
                    assert_ne!(
                        orig, rec.virtual_id,
                        "[{ctx}] INV-1 violated: virtual_id saved as original for {r:?}: {rec:?}"
                    );
                    assert!(
                        !virtual_ids.contains(orig),
                        "[{ctx}] INV-1 violated: known virtual id {orig} saved as original for {r:?}: {rec:?}"
                    );
                }
            }
        }
        // INV-2: Any online manual override selected during an active lease must never be clobbered.
        for (owner, choices) in manual_choices {
            let defaults = &backend.per_owner[owner].defaults;
            for (&r_idx, chosen) in choices {
                if backend.devices.contains(chosen) {
                    assert_eq!(
                        defaults[r_idx].as_deref(),
                        Some(chosen.as_str()),
                        "[{ctx}] INV-2 violated for {owner}: manual override {chosen} on role {r_idx} clobbered -> {:?}",
                        defaults[r_idx]
                    );
                }
            }
        }
    }

    fn run_dst_seed(seed: u64, is_windows: bool) {
        let mut rng = Rng64::new(seed);
        let roles = if is_windows {
            AudioRole::WINDOWS
        } else {
            AudioRole::MACOS
        };
        let phys_pool = ["phys-builtin", "phys-usb-mic", "phys-airpods", "phys-dock"];
        let owners = ["user-A", "user-B"];
        let mut backend = SimBackend::new(roles, &owners, &["phys-builtin", "phys-usb-mic"]);
        backend.link_console_multimedia = is_windows && rng.chance(40);
        let mut store = SimStore::default();

        let mut lease: Option<(String, LeaseSwitchState)> = None;
        let mut cur_virtual_id = "virt-mic-v1".to_string();
        let mut all_virtual_ids: BTreeSet<String> = BTreeSet::new();
        all_virtual_ids.insert(cur_virtual_id.clone());

        // Independent shadow oracle: tracks per-owner pre-switch physical defaults and mid-lease
        // manual overrides completely independently of `store.records`.
        let mut oracle_expected_phys: BTreeMap<String, [Option<String>; 3]> = BTreeMap::new();
        for &o in &owners {
            oracle_expected_phys.insert(
                o.to_string(),
                [
                    Some("phys-builtin".into()),
                    Some("phys-builtin".into()),
                    Some("phys-builtin".into()),
                ],
            );
        }
        let mut manual_choices: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
        let mut oracle_claimed: BTreeMap<String, [bool; 3]> = BTreeMap::new();
        let mut trace: Vec<String> = Vec::new();

        // Synchronizes oracle_expected_phys ONLY for roles that actually fell back from a
        // destroyed virtual device (never overwriting roles that were already physical before unplug).
        let sync_oracle_after_virtual_unplug =
            |pre_defaults: &BTreeMap<String, [Option<String>; 3]>,
             destroyed_virtual: &str,
             backend: &SimBackend,
             all_virtual: &BTreeSet<String>,
             expected: &mut BTreeMap<String, [Option<String>; 3]>| {
                for (owner, st) in &backend.per_owner {
                    let prev = &pre_defaults[owner];
                    let exp = expected.get_mut(owner).unwrap();
                    for &r in roles {
                        if prev[r.idx()].as_deref() == Some(destroyed_virtual) {
                            match &st.defaults[r.idx()] {
                                Some(cur) if !all_virtual.contains(cur) => {
                                    exp[r.idx()] = Some(cur.clone());
                                }
                                _ => {
                                    exp[r.idx()] = None;
                                }
                            }
                        }
                    }
                }
            };

        for step in 0..240usize {
            let op = rng.range(13);
            let ctx = format!(
                "plat={} seed={} step={} owner={} op={} trace={:?}",
                if is_windows { "win" } else { "mac" },
                seed,
                step,
                backend.owner,
                op,
                &trace[trace.len().saturating_sub(12)..]
            );

            // Advance bounded async visibility TTL by 1 step (still stale on immediate next step
            // so rapid activate -> close_lease hits stale readback, lands on the step after).
            backend.tick_delayed();
            backend.clear_step_faults(false);
            store.clear_faults();
            if rng.chance(10) {
                backend.fail_get_role[rng.range(roles.len())] = true;
            }
            if rng.chance(10) {
                backend.fail_set_role[rng.range(roles.len())] = true;
            }
            if rng.chance(8) {
                backend.silent_noop_set_role[rng.range(roles.len())] = true;
            }
            if rng.chance(12) {
                backend.delayed_visible_set_role[rng.range(roles.len())] = true;
            }
            if rng.chance(10) {
                backend.fail_readback_after_set[rng.range(roles.len())] = true;
            }
            if rng.chance(6) {
                backend.fail_exists = true;
            }
            if rng.chance(8) {
                store.fail_save = true;
            }
            if rng.chance(6) {
                store.fail_clear = true;
            }
            if rng.chance(6) {
                store.fail_load = true;
            }
            if rng.chance(6) {
                backend.owner_err = true;
            }

            let cur_owner = backend.owner.clone();
            let other_owner = if cur_owner == "user-A" {
                "user-B"
            } else {
                "user-A"
            };
            let other_store_before = store.records.get(other_owner).cloned();
            let other_defaults_before = backend.per_owner[other_owner].defaults.clone();

            match op {
                // 0..=1: start or retry activate on current owner
                0 | 1 => {
                    backend.devices.insert(cur_virtual_id.clone());
                    let (_, l) = lease.get_or_insert_with(|| {
                        manual_choices.remove(&cur_owner);
                        oracle_claimed.insert(cur_owner.clone(), [false; 3]);
                        (cur_owner.clone(), LeaseSwitchState::new())
                    });
                    if rng.chance(15) {
                        backend.abort_after_sets = Some(1);
                    }
                    let stop_ref = backend.stop_flag.clone();
                    let pre_defaults = backend.cur_defaults().clone();
                    let had_store = store.records.contains_key(&cur_owner);
                    // Record true pre-switch physical defaults in independent oracle.
                    for &r in roles {
                        if let Some(ref d) = pre_defaults[r.idx()]
                            && !all_virtual_ids.contains(d)
                        {
                            oracle_expected_phys.get_mut(&cur_owner).unwrap()[r.idx()] =
                                Some(d.clone());
                        }
                    }
                    let res = l.activate(&mut backend, &mut store, &cur_virtual_id, &|| {
                        stop_ref.load(std::sync::atomic::Ordering::Acquire)
                    });
                    if res.is_ok() {
                        let oc = oracle_claimed.entry(cur_owner.clone()).or_insert([false; 3]);
                        for &r in roles {
                            let delayed_still_stale =
                                backend.per_owner[&cur_owner].delayed[r.idx()].is_some();
                            if !delayed_still_stale
                                && !backend.fail_get_role[r.idx()]
                                && !backend.owner_err
                                && !backend.fail_exists
                                && !store.fail_load
                                && backend.cur_defaults()[r.idx()].as_deref()
                                    == Some(cur_virtual_id.as_str())
                            {
                                oc[r.idx()] = true;
                            }
                        }
                    }
                    trace.push(format!(
                        "activate({cur_owner},{cur_virtual_id})->{:?}",
                        res.as_ref().map(|x| *x)
                    ));
                    if store.fail_save && !had_store {
                        assert_eq!(
                            backend.cur_defaults(),
                            &pre_defaults,
                            "[{ctx}] WAL violated: OS defaults mutated despite store.save failure!"
                        );
                    }
                }
                // 2: internal device reopen within same lease
                2 => {
                    if let Some((ref owner, ref mut l)) = lease
                        && owner == &cur_owner
                    {
                        let r_res = l.restore(&mut backend, &mut store);
                        if matches!(
                            r_res,
                            Ok(RestoreOutcome::Resolved | RestoreOutcome::NothingPending)
                        ) {
                            oracle_claimed.insert(cur_owner.clone(), [false; 3]);
                        }
                        let stop_ref = backend.stop_flag.clone();
                        let res = l.activate(&mut backend, &mut store, &cur_virtual_id, &|| {
                            stop_ref.load(std::sync::atomic::Ordering::Acquire)
                        });
                        if res.is_ok() {
                            let oc = oracle_claimed.entry(cur_owner.clone()).or_insert([false; 3]);
                            for &r in roles {
                                let delayed_still_stale =
                                    backend.per_owner[&cur_owner].delayed[r.idx()].is_some();
                                if !delayed_still_stale
                                    && !backend.fail_get_role[r.idx()]
                                    && !backend.owner_err
                                    && !backend.fail_exists
                                    && !store.fail_load
                                    && backend.cur_defaults()[r.idx()].as_deref()
                                        == Some(cur_virtual_id.as_str())
                                {
                                    oc[r.idx()] = true;
                                }
                            }
                        }
                        trace.push(format!("internal_reopen->{:?}", res.as_ref().map(|x| *x)));
                    }
                }
                // 3: graceful lease close (may run while delayed async visibility is still in flight!)
                3 => {
                    if let Some((owner, mut l)) = lease.take() {
                        if owner == cur_owner {
                            let had_delayed_before =
                                backend.per_owner[&cur_owner].delayed.iter().any(|d| d.is_some());
                            let res = l.restore(&mut backend, &mut store);
                            assert_global_invariants(
                                &format!("{ctx} post_close_restore"),
                                &backend,
                                &store,
                                &manual_choices,
                                &all_virtual_ids,
                            );
                            if !is_windows {
                                // Before destroying the ephemeral macOS virtual device, verify
                                // that any cleanly resolved restore actually landed on the
                                // expected online physical device instead of relying on OS fallback.
                                if matches!(res, Ok(RestoreOutcome::Resolved))
                                    && !had_delayed_before
                                    && backend.per_owner[&cur_owner]
                                        .delayed
                                        .iter()
                                        .all(|d| d.is_none())
                                {
                                    let exp = &oracle_expected_phys[&cur_owner];
                                    for &r in roles {
                                        if let Some(ref phys) = exp[r.idx()]
                                            && backend.devices.contains(phys)
                                        {
                                            assert_eq!(
                                                backend.cur_defaults()[r.idx()].as_deref(),
                                                Some(phys.as_str()),
                                                "[{ctx}] macOS close_lease claimed Resolved before unplug but {r:?} is {:?} instead of {phys}",
                                                backend.cur_defaults()[r.idx()]
                                            );
                                        }
                                    }
                                }
                                let pre_unplug: BTreeMap<String, [Option<String>; 3]> = backend
                                    .per_owner
                                    .iter()
                                    .map(|(k, v)| (k.clone(), v.defaults.clone()))
                                    .collect();
                                backend.unplug(&cur_virtual_id);
                                sync_oracle_after_virtual_unplug(
                                    &pre_unplug,
                                    &cur_virtual_id,
                                    &backend,
                                    &all_virtual_ids,
                                    &mut oracle_expected_phys,
                                );
                            }
                            trace.push(format!("close_lease->{:?}", res.as_ref().map(|x| *x)));
                        } else {
                            lease = Some((owner, l));
                        }
                        if lease.is_none() {
                            manual_choices.remove(&cur_owner);
                            oracle_claimed.remove(&cur_owner);
                        }
                    }
                }
                // 4: hard process crash (including mid-operation kills after WAL save, after
                // partial set_default writes, and right before WAL clear) + restart recovery
                4 => {
                    let crash_mode = rng.range(4);
                    match crash_mode {
                        // Mid-activate hard crash right after WAL save (before set_default)
                        0 => {
                            backend.devices.insert(cur_virtual_id.clone());
                            let pre_defaults = backend.cur_defaults().clone();
                            for &r in roles {
                                if let Some(ref d) = pre_defaults[r.idx()]
                                    && !all_virtual_ids.contains(d)
                                {
                                    oracle_expected_phys.get_mut(&cur_owner).unwrap()[r.idx()] =
                                        Some(d.clone());
                                }
                            }
                            store.crash_after_save = true;
                            let mut tmp = LeaseSwitchState::new();
                            let _ = run_catching_hard_crash(|| {
                                let _ = tmp.activate(&mut backend, &mut store, &cur_virtual_id, &|| false);
                            });
                            store.crash_after_save = false;
                        }
                        // Mid-activate hard crash after partial set_default writes
                        1 => {
                            backend.devices.insert(cur_virtual_id.clone());
                            let pre_defaults = backend.cur_defaults().clone();
                            for &r in roles {
                                if let Some(ref d) = pre_defaults[r.idx()]
                                    && !all_virtual_ids.contains(d)
                                {
                                    oracle_expected_phys.get_mut(&cur_owner).unwrap()[r.idx()] =
                                        Some(d.clone());
                                }
                            }
                            backend.crash_after_sets = Some(1);
                            let mut tmp = LeaseSwitchState::new();
                            let _ = run_catching_hard_crash(|| {
                                let _ = tmp.activate(&mut backend, &mut store, &cur_virtual_id, &|| false);
                            });
                            backend.crash_after_sets = None;
                        }
                        // Mid-restore hard crash right before WAL clear
                        2 => {
                            if let Some((owner, mut l)) = lease.take()
                                && owner == cur_owner
                            {
                                store.crash_before_clear = true;
                                let _ = run_catching_hard_crash(|| {
                                    let _ = l.restore(&mut backend, &mut store);
                                });
                                store.crash_before_clear = false;
                            }
                        }
                        _ => {}
                    }
                    backend.flush_delayed();
                    lease = None;
                    manual_choices.clear();
                    oracle_claimed.clear();
                    if !is_windows && rng.chance(60) {
                        let pre_unplug: BTreeMap<String, [Option<String>; 3]> = backend
                            .per_owner
                            .iter()
                            .map(|(k, v)| (k.clone(), v.defaults.clone()))
                            .collect();
                        backend.unplug(&cur_virtual_id);
                        sync_oracle_after_virtual_unplug(
                            &pre_unplug,
                            &cur_virtual_id,
                            &backend,
                            &all_virtual_ids,
                            &mut oracle_expected_phys,
                        );
                    }
                    let res1 = recover_stale(&mut backend, &mut store);
                    trace.push(format!(
                        "crash(mode={crash_mode})+recover1->{:?}",
                        res1.as_ref().map(|x| *x)
                    ));
                }
                // 5: user manually switches a role to a physical mic
                5 => {
                    backend.flush_delayed();
                    let phys = phys_pool[rng.range(phys_pool.len())];
                    backend.devices.insert(phys.to_string());
                    let r = roles[rng.range(roles.len())];
                    let has_owner_lease = lease.as_ref().is_some_and(|(o, _)| o == &cur_owner);
                    let oc = oracle_claimed.get(&cur_owner).copied().unwrap_or([false; 3]);
                    let was_virtual_r =
                        backend.cur_defaults()[r.idx()].as_deref() == Some(cur_virtual_id.as_str());
                    let was_virtual_c = backend.cur_defaults()[AudioRole::Console.idx()].as_deref()
                        == Some(cur_virtual_id.as_str());
                    let was_virtual_mm = backend.cur_defaults()[AudioRole::Multimedia.idx()]
                        .as_deref()
                        == Some(cur_virtual_id.as_str());

                    backend.cur_defaults_mut()[r.idx()] = Some(phys.to_string());
                    oracle_expected_phys.get_mut(&cur_owner).unwrap()[r.idx()] =
                        Some(phys.to_string());
                    let mc = manual_choices.entry(cur_owner.clone()).or_default();
                    if backend.link_console_multimedia {
                        if r == AudioRole::Console {
                            backend.cur_defaults_mut()[AudioRole::Multimedia.idx()] =
                                Some(phys.to_string());
                            oracle_expected_phys.get_mut(&cur_owner).unwrap()
                                [AudioRole::Multimedia.idx()] = Some(phys.to_string());
                            if has_owner_lease
                                && ((was_virtual_mm && oc[AudioRole::Multimedia.idx()])
                                    || mc.contains_key(&AudioRole::Multimedia.idx()))
                            {
                                mc.insert(AudioRole::Multimedia.idx(), phys.to_string());
                            }
                        } else if r == AudioRole::Multimedia {
                            backend.cur_defaults_mut()[AudioRole::Console.idx()] =
                                Some(phys.to_string());
                            oracle_expected_phys.get_mut(&cur_owner).unwrap()
                                [AudioRole::Console.idx()] = Some(phys.to_string());
                            if has_owner_lease
                                && ((was_virtual_c && oc[AudioRole::Console.idx()])
                                    || mc.contains_key(&AudioRole::Console.idx()))
                            {
                                mc.insert(AudioRole::Console.idx(), phys.to_string());
                            }
                        }
                    }
                    if has_owner_lease
                        && ((was_virtual_r && oc[r.idx()]) || mc.contains_key(&r.idx()))
                    {
                        mc.insert(r.idx(), phys.to_string());
                    }
                    trace.push(format!("user_switch({cur_owner},{r:?}->{phys})"));
                }
                // 6: hot-plug physical mic
                6 => {
                    let phys = phys_pool[rng.range(phys_pool.len())];
                    backend.devices.insert(phys.to_string());
                    trace.push(format!("plug({phys})"));
                }
                // 7: hot-unplug physical mic — separate device online status from original restore
                // target: only clear/update oracle_expected_phys when OS actually fell back because
                // the unplugged mic was currently active; keep the target intact when the role is
                // currently on a virtual mic (e.g. Steam Streaming Microphone) so re-plugging must
                // still restore that exact physical mic!
                7 => {
                    let phys = phys_pool[rng.range(phys_pool.len())];
                    let pre_unplug: BTreeMap<String, [Option<String>; 3]> = backend
                        .per_owner
                        .iter()
                        .map(|(k, v)| (k.clone(), v.defaults.clone()))
                        .collect();
                    backend.unplug(phys);
                    for mc in manual_choices.values_mut() {
                        mc.retain(|_, v| v != phys);
                    }
                    for (owner, st) in &backend.per_owner {
                        let prev = &pre_unplug[owner];
                        let exp = oracle_expected_phys.get_mut(owner).unwrap();
                        for &r in roles {
                            if prev[r.idx()].as_deref() == Some(phys) {
                                // OS fell back because `phys` was the live default (not virtual).
                                match &st.defaults[r.idx()] {
                                    Some(cur) if !all_virtual_ids.contains(cur) => {
                                        exp[r.idx()] = Some(cur.clone());
                                    }
                                    _ => {
                                        exp[r.idx()] = None;
                                    }
                                }
                            }
                        }
                    }
                    trace.push(format!("unplug({phys})"));
                }
                // 8: switch active console user (OS session switch settles prior async audio calls)
                8 => {
                    backend.flush_delayed();
                    backend.owner = other_owner.to_string();
                    let lease_active_for_next =
                        lease.as_ref().is_some_and(|(o, _)| o == other_owner);
                    let res = if lease_active_for_next {
                        Ok(RestoreOutcome::NothingPending)
                    } else {
                        recover_stale(&mut backend, &mut store)
                    };
                    trace.push(format!(
                        "switch_owner({other_owner})->{:?}",
                        res.as_ref().map(|x| *x)
                    ));
                }
                // 9: virtual device ID changes (driver reinstall)
                9 => {
                    if lease.is_none() {
                        let pre_unplug: BTreeMap<String, [Option<String>; 3]> = backend
                            .per_owner
                            .iter()
                            .map(|(k, v)| (k.clone(), v.defaults.clone()))
                            .collect();
                        backend.unplug(&cur_virtual_id);
                        sync_oracle_after_virtual_unplug(
                            &pre_unplug,
                            &cur_virtual_id,
                            &backend,
                            &all_virtual_ids,
                            &mut oracle_expected_phys,
                        );
                        cur_virtual_id = format!("virt-mic-v{}", step + 2);
                        all_virtual_ids.insert(cur_virtual_id.clone());
                        trace.push(format!("virtual_id_changed({cur_virtual_id})"));
                    }
                }
                // 10: clean recovery convergence check against INDEPENDENT shadow oracle
                10 => {
                    if lease.is_none() {
                        backend.clear_step_faults(true);
                        store.clear_faults();
                        for &p in &phys_pool {
                            backend.devices.insert(p.to_string());
                        }
                        let res = recover_stale(&mut backend, &mut store).unwrap();
                        assert!(
                            !store.records.contains_key(&cur_owner),
                            "[{ctx}] clean recover_stale left store non-empty: {:?}",
                            store.records.get(&cur_owner)
                        );
                        // Check against independent shadow oracle (catches wrong store deletion!).
                        let exp = &oracle_expected_phys[&cur_owner];
                        for &r in roles {
                            if let Some(ref phys) = exp[r.idx()]
                                && backend.devices.contains(phys)
                            {
                                assert_eq!(
                                    backend.cur_defaults()[r.idx()].as_deref(),
                                    Some(phys.as_str()),
                                    "[{ctx}] clean recover_stale failed to converge {cur_owner} {r:?} to expected physical {phys} (got {:?})",
                                    backend.cur_defaults()[r.idx()]
                                );
                            }
                        }
                        assert_eq!(
                            recover_stale(&mut backend, &mut store).unwrap(),
                            RestoreOutcome::NothingPending
                        );
                        trace.push(format!("clean_recover->{res:?}"));
                    }
                }
                // 11: pre-selected virtual device before lease (explicitly clears expected physical)
                11 => {
                    backend.flush_delayed();
                    backend.devices.insert(cur_virtual_id.clone());
                    let r = roles[rng.range(roles.len())];
                    backend.cur_defaults_mut()[r.idx()] = Some(cur_virtual_id.clone());
                    oracle_expected_phys.get_mut(&cur_owner).unwrap()[r.idx()] = None;
                    if backend.link_console_multimedia {
                        match r {
                            AudioRole::Console => {
                                backend.cur_defaults_mut()[AudioRole::Multimedia.idx()] =
                                    Some(cur_virtual_id.clone());
                                oracle_expected_phys.get_mut(&cur_owner).unwrap()
                                    [AudioRole::Multimedia.idx()] = None;
                                if let Some(mc) = manual_choices.get_mut(&cur_owner) {
                                    mc.remove(&AudioRole::Multimedia.idx());
                                }
                            }
                            AudioRole::Multimedia => {
                                backend.cur_defaults_mut()[AudioRole::Console.idx()] =
                                    Some(cur_virtual_id.clone());
                                oracle_expected_phys.get_mut(&cur_owner).unwrap()
                                    [AudioRole::Console.idx()] = None;
                                if let Some(mc) = manual_choices.get_mut(&cur_owner) {
                                    mc.remove(&AudioRole::Console.idx());
                                }
                            }
                            AudioRole::Communications => {}
                        }
                    }
                    if let Some(mc) = manual_choices.get_mut(&cur_owner) {
                        mc.remove(&r.idx());
                    }
                    trace.push(format!("pre_on_virtual({cur_owner},{r:?})"));
                }
                // 12: delayed CoreAudio async visibility lands now
                _ => {
                    backend.flush_delayed();
                    trace.push("flush_delayed".to_string());
                }
            }

            if !matches!(op, 3 | 4 | 6 | 7 | 8 | 9 | 10 | 12) {
                assert_eq!(
                    store.records.get(other_owner),
                    other_store_before.as_ref(),
                    "[{ctx}] Cross-user isolation violated: {cur_owner} altered {other_owner}'s restore store!"
                );
                assert_eq!(
                    backend.per_owner[other_owner].defaults,
                    other_defaults_before,
                    "[{ctx}] Cross-user isolation violated: {cur_owner} altered {other_owner}'s OS defaults!"
                );
            } else if op == 3 {
                assert_eq!(
                    store.records.get(other_owner),
                    other_store_before.as_ref(),
                    "[{ctx}] Cross-user isolation violated on close_lease: {cur_owner} altered {other_owner}'s restore store!"
                );
            }

            assert_global_invariants(&ctx, &backend, &store, &manual_choices, &all_virtual_ids);
        }

        // Final convergence across ALL owners verified against independent `oracle_expected_phys`.
        backend.clear_step_faults(true);
        store.clear_faults();
        for &p in &phys_pool {
            backend.devices.insert(p.to_string());
        }
        if let Some((owner, mut l)) = lease.take() {
            backend.owner = owner;
            l.restore(&mut backend, &mut store).unwrap();
        }
        for owner in owners {
            backend.owner = owner.to_string();
            recover_stale(&mut backend, &mut store).unwrap();
            assert!(
                !store.records.contains_key(owner),
                "seed={seed} final store for {owner} not cleared: {:?}",
                store.records.get(owner)
            );
            let exp = &oracle_expected_phys[owner];
            for &r in roles {
                if let Some(ref phys) = exp[r.idx()] {
                    assert_eq!(
                        backend.cur_defaults()[r.idx()].as_deref(),
                        Some(phys.as_str()),
                        "seed={seed} final {owner} {r:?} did not converge to expected physical {phys} (got {:?})",
                        backend.cur_defaults()[r.idx()]
                    );
                }
            }
        }
    }

    #[test]
    fn dst_default_input_state_machine_invariants() {
        if let Ok(raw) = std::env::var("AIRHAND_DST_SEED")
            && let Ok(seed) = raw.parse::<u64>()
        {
            run_dst_seed(seed, false);
            run_dst_seed(seed, true);
            return;
        }
        for seed in 1u64..=128 {
            run_dst_seed(seed, false);
            run_dst_seed(seed, true);
        }
    }

    #[test]
    fn deterministic_manual_override_survives_internal_reopen_in_same_lease() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-builtin", "phys-usb"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        let out = lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(out, ActivateOutcome::Switched { roles_switched: 3 });

        backend.cur_defaults_mut()[AudioRole::Communications.idx()] = Some("phys-usb".into());

        lease.restore(&mut backend, &mut store).unwrap();
        assert!(lease.yielded(AudioRole::Communications));
        assert!(!lease.yielded(AudioRole::Console));
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-builtin")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-usb")
        );

        let out2 = lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(out2, ActivateOutcome::Switched { roles_switched: 2 });
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-usb")
        );

        lease.restore(&mut backend, &mut store).unwrap();
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-builtin")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-usb")
        );
        assert!(store.records.is_empty());
    }

    #[test]
    fn linked_console_multimedia_reopen_restores_and_reactivates_both() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.link_console_multimedia = true;
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert!(!lease.yielded(AudioRole::Console));
        assert!(!lease.yielded(AudioRole::Multimedia));
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-a")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Multimedia.idx()].as_deref(),
            Some("phys-a")
        );

        let out2 = lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(out2, ActivateOutcome::Switched { roles_switched: 3 });
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Multimedia.idx()].as_deref(),
            Some("steam-mic")
        );
    }

    #[test]
    fn manual_switch_back_to_original_before_reopen_is_respected() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.link_console_multimedia = true;
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        backend.cur_defaults_mut()[AudioRole::Console.idx()] = Some("phys-a".into());
        backend.cur_defaults_mut()[AudioRole::Multimedia.idx()] = Some("phys-a".into());

        lease.restore(&mut backend, &mut store).unwrap();
        assert!(lease.yielded(AudioRole::Console));
        assert!(lease.yielded(AudioRole::Multimedia));

        let out2 = lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(out2, ActivateOutcome::Switched { roles_switched: 1 });
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-a")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Multimedia.idx()].as_deref(),
            Some("phys-a")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("steam-mic")
        );
    }

    /// Regression test (Codex R2 P1 #4): rapid stop BEFORE CoreAudio delayed visibility lands
    /// must keep WAL pending so once the late flip to `airhand-mic` becomes visible, recovery
    /// restores `phys-builtin`.
    #[test]
    fn rapid_stop_before_delayed_visibility_keeps_pending_and_restores_late_flip() {
        let mut backend =
            SimBackend::new(AudioRole::MACOS, &["uid:501"], &["phys-builtin", "phys-usb"]);
        backend.devices.insert("airhand-mic".into());
        backend.delayed_visible_set_role[0] = true;
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        let out = lease
            .activate(&mut backend, &mut store, "airhand-mic", &|| false)
            .unwrap();
        assert_eq!(out, ActivateOutcome::Switched { roles_switched: 1 });
        assert!(store.records.contains_key("uid:501"));

        // Rapid stop BEFORE flush_delayed(): readback still reports stale `phys-builtin`.
        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::PartialPending
        );
        assert!(
            store.records.contains_key("uid:501"),
            "rapid stop before async visibility must NOT delete WAL"
        );

        // Now the late async CoreAudio change becomes visible (`airhand-mic`), and recovery runs.
        backend.delayed_visible_set_role[0] = false;
        backend.flush_delayed();
        assert_eq!(backend.cur_defaults()[0].as_deref(), Some("airhand-mic"));
        assert_eq!(
            recover_stale(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(backend.cur_defaults()[0].as_deref(), Some("phys-builtin"));
        assert!(store.records.is_empty());
    }

    /// Regression test (Codex R2 P1 #5a): user switches Communications -> phys-b AFTER initial
    /// restore snapshot but BEFORE Communications write runs -> must yield, NEVER overwrite phys-b.
    #[test]
    fn mid_restore_user_switch_is_respected_and_not_overwritten() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();

        // Right after Console is restored, simulate user manually moving Communications -> phys-b.
        backend.after_set_hook = Some((
            AudioRole::Console,
            Box::new(|per_owner, owner| {
                per_owner.get_mut(owner).unwrap().defaults[AudioRole::Communications.idx()] =
                    Some("phys-b".into());
            }),
        ));

        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-a")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-b")
        );
        assert!(lease.yielded(AudioRole::Communications));
    }

    /// Regression test (Codex R3 P1 #3): user manually switches independent `Communications` back
    /// to `phys-a` (which equals `orig`) mid-restore after `Console` is restored -> MUST yield so
    /// a subsequent same-lease reopen does NOT hijack `Communications` back to `steam-mic`.
    #[test]
    fn mid_restore_manual_switch_back_to_orig_on_communications_yields_and_survives_reopen() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.link_console_multimedia = true;
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();

        // After Console is restored (which only links with Multimedia), simulate user manually
        // moving independent Communications back to `phys-a`.
        backend.after_set_hook = Some((
            AudioRole::Console,
            Box::new(|per_owner, owner| {
                per_owner.get_mut(owner).unwrap().defaults[AudioRole::Communications.idx()] =
                    Some("phys-a".into());
            }),
        ));

        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert!(
            lease.yielded(AudioRole::Communications),
            "manual switch back to orig on independent Communications must yield"
        );
        assert!(
            !lease.yielded(AudioRole::Multimedia),
            "linked Multimedia restore caused by Console must NOT yield"
        );

        // Same-lease reopen: Console & Multimedia re-activate, but Communications stays on phys-a.
        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Multimedia.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-a")
        );
    }

    /// Regression test (Codex R4 P1 #2): user selects a third physical device `phys-b` AFTER
    /// `set_default(Communications, phys-a)` succeeds and BEFORE its post-write readback ->
    /// `reconcile_restore` must mark `Communications` yielded so same-lease reopen keeps `phys-b`.
    #[test]
    fn post_restore_write_user_switch_yields_and_survives_reopen() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();

        // Hook right after Communications' own set_default(phys-a), before post-write get_default.
        backend.after_set_hook = Some((
            AudioRole::Communications,
            Box::new(|per_owner, owner| {
                per_owner.get_mut(owner).unwrap().defaults[AudioRole::Communications.idx()] =
                    Some("phys-b".into());
            }),
        ));

        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-b")
        );
        assert!(
            lease.yielded(AudioRole::Communications),
            "post-write readback seeing third device phys-b must mark Communications yielded"
        );

        // Same-lease reopen: Console & Multimedia reactivate, Communications stays on phys-b.
        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Multimedia.idx()].as_deref(),
            Some("steam-mic")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-b")
        );
    }

    /// Regression test (Codex R3 P2 #5): literal hard crashes right after WAL save, after partial
    /// `set_default` writes, and right before WAL clear all converge cleanly on restart recovery.
    #[test]
    fn hard_crash_points_after_save_partial_set_and_before_clear_all_converge() {
        // 1. Crash right after store.save() before any set_default runs.
        {
            let mut backend = SimBackend::new(
                AudioRole::WINDOWS,
                &["S-1-5-21-1001"],
                &["phys-usb"],
            );
            backend.devices.insert("steam-mic".into());
            let mut store = SimStore::default();
            store.crash_after_save = true;
            let mut lease = LeaseSwitchState::new();
            assert!(run_catching_hard_crash(|| {
                let _ = lease.activate(&mut backend, &mut store, "steam-mic", &|| false);
            }));
            store.crash_after_save = false;
            assert!(store.records.contains_key("S-1-5-21-1001"));
            assert_eq!(
                recover_stale(&mut backend, &mut store).unwrap(),
                RestoreOutcome::Resolved
            );
            assert!(store.records.is_empty());
            for &r in AudioRole::WINDOWS {
                assert_eq!(backend.cur_defaults()[r.idx()].as_deref(), Some("phys-usb"));
            }
        }

        // 2. Crash after 1st set_default write (Console switched, Communications untouched).
        {
            let mut backend = SimBackend::new(
                AudioRole::WINDOWS,
                &["S-1-5-21-1001"],
                &["phys-usb"],
            );
            backend.devices.insert("steam-mic".into());
            backend.crash_after_sets = Some(1);
            let mut store = SimStore::default();
            let mut lease = LeaseSwitchState::new();
            assert!(run_catching_hard_crash(|| {
                let _ = lease.activate(&mut backend, &mut store, "steam-mic", &|| false);
            }));
            backend.crash_after_sets = None;
            assert_eq!(
                backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
                Some("steam-mic")
            );
            assert_eq!(
                backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
                Some("phys-usb")
            );
            assert_eq!(
                recover_stale(&mut backend, &mut store).unwrap(),
                RestoreOutcome::Resolved
            );
            assert!(store.records.is_empty());
            for &r in AudioRole::WINDOWS {
                assert_eq!(backend.cur_defaults()[r.idx()].as_deref(), Some("phys-usb"));
            }
        }

        // 3. Crash right before store.clear() after all OS roles are already restored.
        {
            let mut backend = SimBackend::new(
                AudioRole::WINDOWS,
                &["S-1-5-21-1001"],
                &["phys-usb"],
            );
            backend.devices.insert("steam-mic".into());
            let mut store = SimStore::default();
            let mut lease = LeaseSwitchState::new();
            lease
                .activate(&mut backend, &mut store, "steam-mic", &|| false)
                .unwrap();
            store.crash_before_clear = true;
            assert!(run_catching_hard_crash(|| {
                let _ = lease.restore(&mut backend, &mut store);
            }));
            store.crash_before_clear = false;
            assert!(store.records.contains_key("S-1-5-21-1001"));
            assert_eq!(
                recover_stale(&mut backend, &mut store).unwrap(),
                RestoreOutcome::Resolved
            );
            assert!(store.records.is_empty());
            for &r in AudioRole::WINDOWS {
                assert_eq!(backend.cur_defaults()[r.idx()].as_deref(), Some("phys-usb"));
            }
        }
    }

    /// Regression test (Codex R2 P1 #5b): secondary readback failure right before writing a role
    /// during restore must keep that role pending instead of blindly writing.
    #[test]
    fn mid_restore_secondary_read_error_keeps_role_pending() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-a", "phys-b"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        // Fail the 2nd get_default(Communications) (i.e. after initial snapshot, before write).
        backend.fail_nth_get_role.borrow_mut()[AudioRole::Communications.idx()] = (0, 2);

        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::PartialPending
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-a")
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("steam-mic")
        );
        assert!(store.records.contains_key("S-1-5-21-1001"));

        // Retry once read succeeds -> resolves cleanly.
        assert_eq!(
            recover_stale(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(
            backend.cur_defaults()[AudioRole::Communications.idx()].as_deref(),
            Some("phys-a")
        );
        assert!(store.records.is_empty());
    }

    #[test]
    fn windows_persistent_virtual_keeps_pending_until_usb_replugged() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-1001"],
            &["phys-usb"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        lease
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        backend.unplug("phys-usb");
        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::PartialPending
        );
        assert!(store.records.contains_key("S-1-5-21-1001"));

        backend.devices.insert("phys-usb".into());
        assert_eq!(
            recover_stale(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(backend.cur_defaults()[0].as_deref(), Some("phys-usb"));
        assert!(store.records.is_empty());
    }

    #[test]
    fn cross_user_per_owner_stores_do_not_block_or_clobber_each_other() {
        let mut backend = SimBackend::new(
            AudioRole::WINDOWS,
            &["S-1-5-21-A", "S-1-5-21-B"],
            &["phys-builtin", "phys-usb"],
        );
        backend.devices.insert("steam-mic".into());
        let mut store = SimStore::default();

        let mut lease_a = LeaseSwitchState::new();
        lease_a
            .activate(&mut backend, &mut store, "steam-mic", &|| false)
            .unwrap();
        drop(lease_a);
        assert!(store.records.contains_key("S-1-5-21-A"));

        backend.owner = "S-1-5-21-B".into();
        let mut lease_b = LeaseSwitchState::new();
        assert_eq!(
            lease_b
                .activate(&mut backend, &mut store, "steam-mic", &|| false)
                .unwrap(),
            ActivateOutcome::Switched { roles_switched: 3 }
        );
        assert_eq!(
            lease_b.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert!(store.records.contains_key("S-1-5-21-A"));
        assert!(!store.records.contains_key("S-1-5-21-B"));

        backend.owner = "S-1-5-21-A".into();
        assert_eq!(
            recover_stale(&mut backend, &mut store).unwrap(),
            RestoreOutcome::Resolved
        );
        assert_eq!(backend.cur_defaults()[0].as_deref(), Some("phys-builtin"));
        assert!(store.records.is_empty());
    }

    #[test]
    fn manual_override_survives_transient_restore_error_before_reopen() {
        let mut backend = SimBackend::new(
            AudioRole::MACOS,
            &["uid:501"],
            &["phys-builtin", "phys-dock"],
        );
        backend.devices.insert("virt-mic".into());
        let mut store = SimStore::default();
        let mut lease = LeaseSwitchState::new();

        assert_eq!(
            lease
                .activate(&mut backend, &mut store, "virt-mic", &|| false)
                .unwrap(),
            ActivateOutcome::Switched { roles_switched: 1 }
        );
        backend.cur_defaults_mut()[AudioRole::Console.idx()] = Some("phys-dock".into());
        backend.owner_err = true;
        assert_eq!(
            lease.restore(&mut backend, &mut store).unwrap(),
            RestoreOutcome::OwnerMismatch
        );
        backend.owner_err = false;
        assert_eq!(
            lease
                .activate(&mut backend, &mut store, "virt-mic", &|| false)
                .unwrap(),
            ActivateOutcome::Skipped
        );
        assert!(lease.yielded(AudioRole::Console));
        assert_eq!(
            backend.cur_defaults()[AudioRole::Console.idx()].as_deref(),
            Some("phys-dock")
        );
    }

    #[test]
    fn file_restore_store_atomic_roundtrip_and_clear() {
        let dir = std::env::temp_dir().join(format!(
            "airhand-mic-restore-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = FileRestoreStore::in_dir(dir.clone());
        assert!(!store.has_any_pending());
        assert_eq!(store.load("uid:501").unwrap(), None);

        let rec = SavedInputDefaults {
            owner_id: "uid:501".into(),
            virtual_id: "app.airhand.client.microphone.501".into(),
            console: Some("BuiltInMicrophoneDevice".into()),
            multimedia: None,
            communications: None,
        };
        store.save(&rec).unwrap();
        assert!(store.has_any_pending());
        assert_eq!(store.load("uid:501").unwrap(), Some(rec));
        assert_eq!(store.load("uid:502").unwrap(), None);

        store.clear("uid:501").unwrap();
        assert!(!store.has_any_pending());
        assert_eq!(store.load("uid:501").unwrap(), None);
        store.clear("uid:501").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
