//! New Unix writes require the persisted controller identity.
//! Legacy machine-only v2 credentials are transparently migrated to v1 on successful load
//! when a persisted controller identity is available (preserving read compatibility on failure).
//! Windows uses account-scoped DPAPI.

use anyhow::{bail, Context, Result};
use zeroize::Zeroizing;

const SERVICE_NAME: &str = "app.airhand.mcp.unlock";

/// 查询指定 6 位控制码是否已在本机配置了解锁凭据。
/// 仅在凭据文件不存在时返回 `Ok(false)`；读取/解密/身份异常均向上返回错误。
pub fn try_has_unlock_secret(code: &str) -> Result<bool> {
    load_unlock_secret(code).map(|value| value.is_some())
}

/// 判断指定 6 位控制码是否已在本机配置了解锁凭据（兼容既有 `bool` 调用方）。
/// 当底层凭据库损坏或不可读时，显式记录警告日志而不再静默吞掉错误。
pub fn has_unlock_secret(code: &str) -> bool {
    match try_has_unlock_secret(code) {
        Ok(exists) => exists,
        Err(e) => {
            tracing::warn!(
                code = %crate::unlock::mask_code(code),
                error = %format!("{e:#}"),
                "unlock credential vault check failed"
            );
            false
        }
    }
}

/// 保存指定 6 位控制码的远端解锁凭据。
pub fn save_unlock_secret(code: &str, secret: &str) -> Result<()> {
    let trimmed = secret.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("unlock secret cannot be empty");
    }
    vault_store::save(code, trimmed)
}

/// 读取指定 6 位控制码的远端解锁凭据（未配置时返回 `Ok(None)`，内存释放时自动清零）。
pub fn load_unlock_secret(code: &str) -> Result<Option<Zeroizing<String>>> {
    vault_store::load(code)
}

/// 删除指定 6 位控制码的远端解锁凭据。
pub fn delete_unlock_secret(code: &str) -> Result<bool> {
    vault_store::delete(code)
}

/// 从交互终端（关闭回显）或标准输入读取一行凭据。
pub fn read_secret_interactive(prompt: &str, from_stdin: bool) -> Result<String> {
    use std::io::{BufRead, Write};

    if from_stdin {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("reading secret from stdin")?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;

        let mut tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .context("opening /dev/tty (pass --stdin if not running in an interactive terminal)")?;
        tty.write_all(prompt.as_bytes())?;
        tty.flush()?;

        let fd = tty.as_raw_fd();
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        let has_termios = unsafe { libc::tcgetattr(fd, &mut orig) == 0 };
        struct EchoGuard {
            fd: i32,
            orig: libc::termios,
            active: bool,
        }
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if self.active {
                    unsafe {
                        let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
                    }
                }
            }
        }
        let _guard = if has_termios {
            let mut no_echo = orig;
            no_echo.c_lflag &= !libc::ECHO;
            unsafe {
                let _ = libc::tcsetattr(fd, libc::TCSANOW, &no_echo);
            }
            EchoGuard {
                fd,
                orig,
                active: true,
            }
        } else {
            EchoGuard {
                fd,
                orig,
                active: false,
            }
        };

        let mut reader = std::io::BufReader::new(tty.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let _ = tty.write_all(b"\n");
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    #[cfg(not(unix))]
    {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

mod vault_store {
    use anyhow::{anyhow, bail, Context, Result};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::SERVICE_NAME;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    pub(super) fn unique_tmp_path(path: &Path) -> PathBuf {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unlock.sec");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        path.with_file_name(format!("{name}.{pid}.{nanos}.{seq}.tmp"))
    }

    struct TmpGuard {
        path: PathBuf,
        active: bool,
    }

    impl TmpGuard {
        fn new(path: PathBuf) -> Self {
            Self { path, active: true }
        }

        fn defuse(&mut self) {
            self.active = false;
        }
    }

    impl Drop for TmpGuard {
        fn drop(&mut self) {
            if self.active {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub(super) fn write_atomic(path: &Path, sealed: &str) -> Result<()> {
        use std::io::Write;

        let tmp = unique_tmp_path(path);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).context("creating temporary secret file")?;
        let mut guard = TmpGuard::new(tmp.clone());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(sealed.as_bytes())
            .context("writing temporary secret file")?;
        f.sync_all().context("syncing temporary secret file")?;
        drop(f);
        std::fs::rename(&tmp, path).context("committing unlock secret file")?;
        guard.defuse();
        Ok(())
    }

    fn dir() -> Result<PathBuf> {
        #[cfg(windows)]
        {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("APPDATA is not set"))?;
            Ok(base.join("airhand").join(SERVICE_NAME))
        }
        #[cfg(target_os = "macos")]
        {
            let base = dirs::config_dir().ok_or_else(|| anyhow!("config_dir unavailable"))?;
            Ok(base.join("app.airhand.client").join(SERVICE_NAME))
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let base = dirs::config_dir().ok_or_else(|| anyhow!("config_dir unavailable"))?;
            Ok(base.join("airhand").join(SERVICE_NAME))
        }
    }

    fn clean_code(code: &str) -> Result<String> {
        let safe: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
        if safe.is_empty() {
            bail!("invalid device code");
        }
        Ok(safe)
    }

    fn file_for(code: &str) -> Result<(String, PathBuf)> {
        let safe = clean_code(code)?;
        Ok((safe.clone(), dir()?.join(format!("{safe}.sec"))))
    }

    #[cfg(not(windows))]
    fn machine_binding() -> Vec<u8> {
        #[cfg(target_os = "macos")]
        {
            let mut uuid = [0u8; 16];
            let ts = libc::timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            let rc = unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &ts) };
            let uid = unsafe { libc::getuid() };
            let mut out = Vec::with_capacity(20);
            if rc == 0 {
                out.extend_from_slice(&uuid);
            }
            out.extend_from_slice(&uid.to_le_bytes());
            out
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut out = std::fs::read("/etc/machine-id").unwrap_or_default();
            let uid = unsafe { libc::getuid() };
            out.extend_from_slice(&uid.to_le_bytes());
            out
        }
    }

    #[cfg(not(windows))]
    pub(super) fn derive_aead_key(
        controller_priv: &[u8; 32],
        machine: &[u8],
        code: &str,
    ) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"airhand.mcp.unlock.aead.v1:");
        h.update(controller_priv);
        h.update(b":");
        h.update(machine);
        h.update(b":");
        h.update(code.as_bytes());
        h.finalize().into()
    }

    #[cfg(not(windows))]
    pub(super) fn derive_machine_key(machine: &[u8], code: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"airhand.mcp.unlock.aead.v2:");
        h.update(machine);
        h.update(b":");
        h.update(code.as_bytes());
        h.finalize().into()
    }

    #[cfg(not(windows))]
    pub(super) fn seal_aead(key_bytes: &[u8; 32], code: &str, plaintext: &[u8]) -> Result<String> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        use aes_gcm::{Aes256Gcm, Nonce};
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let cipher = Aes256Gcm::new_from_slice(key_bytes).map_err(|e| anyhow!("{e}"))?;
        let nonce_bytes: [u8; 12] = rand::random();
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: code.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("AES-256-GCM seal failed"))?;
        let mut blob = Vec::with_capacity(12 + ct.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ct);
        Ok(format!("v1:{}", STANDARD.encode(blob)))
    }

    #[cfg(not(windows))]
    pub(super) fn seal_new(
        private: &[u8; 32], machine: &[u8], code: &str, plaintext: &[u8],
    ) -> Result<String> {
        let key = super::Zeroizing::new(derive_aead_key(private, machine, code));
        seal_aead(&key, code, plaintext)
    }

    #[cfg(all(test, not(windows)))]
    pub(super) fn seal_machine_bound(
        key_bytes: &[u8; 32],
        code: &str,
        plaintext: &[u8],
    ) -> Result<String> {
        Ok(seal_aead(key_bytes, code, plaintext)?.replacen("v1:", "v2:", 1))
    }

    #[cfg(not(windows))]
    pub(super) fn open_aead(key_bytes: &[u8; 32], code: &str, encoded: &str) -> Result<Vec<u8>> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        use aes_gcm::{Aes256Gcm, Nonce};
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;

        let b64 = encoded
            .trim()
            .strip_prefix("v1:")
            .or_else(|| encoded.trim().strip_prefix("v2:"))
            .ok_or_else(|| anyhow!("unrecognized unlock credential format"))?;
        let blob = STANDARD.decode(b64).context("decoding unlock credential")?;
        if blob.len() < 12 + 16 {
            bail!("truncated unlock credential");
        }
        let (nonce_bytes, ct) = blob.split_at(12);
        let cipher = Aes256Gcm::new_from_slice(key_bytes).map_err(|e| anyhow!("{e}"))?;
        cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                Payload {
                    msg: ct,
                    aad: code.as_bytes(),
                },
            )
            .map_err(|_| {
                anyhow!(
                    "cannot decrypt unlock credential (controller identity or machine changed); re-run `airhand mcp set-unlock {code}`"
                )
            })
    }

    pub fn save(code: &str, secret: &str) -> Result<()> {
        let (clean, path) = file_for(code)?;
        if let Some(parent) = path.parent() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .context("creating unlock secret directory")?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent).context("creating unlock secret directory")?;
        }

        #[cfg(windows)]
        let sealed = crate::config::secret::seal_bytes(
            secret.as_bytes(),
            crate::config::secret::Kind::ControllerKey,
        )?;

        #[cfg(not(windows))]
        let sealed = {
            let id = crate::config::persisted_controller_identity()
                .ok_or_else(|| anyhow!("controller identity unavailable; refusing credential write"))?;
            seal_new(id.private(), &machine_binding(), &clean, secret.as_bytes())?
        };

        write_atomic(&path, &sealed)
    }

    #[cfg(not(windows))]
    pub(super) fn load_and_migrate_at(
        path: &Path,
        clean: &str,
        controller_priv: Option<&[u8; 32]>,
        machine: &[u8],
    ) -> Result<Option<super::Zeroizing<String>>> {
        use zeroize::Zeroize;
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let is_v2 = text.trim_start().starts_with("v2:");
        let mut bytes = if is_v2 {
            let key = super::Zeroizing::new(derive_machine_key(machine, clean));
            open_aead(&key, clean, &text)?
        } else {
            let priv_key =
                controller_priv.ok_or_else(|| anyhow!("controller identity unavailable"))?;
            let key = super::Zeroizing::new(derive_aead_key(priv_key, machine, clean));
            open_aead(&key, clean, &text)?
        };
        let s = String::from_utf8(std::mem::take(&mut bytes)).map_err(|e| {
            let mut bad = e.into_bytes();
            bad.zeroize();
            anyhow!("invalid UTF-8 in unlock credential")
        })?;
        bytes.zeroize();
        let secret = super::Zeroizing::new(s);

        if is_v2 {
            match controller_priv {
                Some(priv_key) => {
                    match migrate_v2_file(path, &text, clean, &secret, priv_key, machine) {
                        Ok(true) => {
                            tracing::info!(
                                code = %crate::unlock::mask_code(clean),
                                "migrated legacy v2 unlock credential to v1"
                            );
                        }
                        Ok(false) => {
                            tracing::info!(
                                code = %crate::unlock::mask_code(clean),
                                "skipped legacy v2 unlock credential migration (file changed concurrently)"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                code = %crate::unlock::mask_code(clean),
                                error = %format!("{e:#}"),
                                "failed to migrate legacy v2 unlock credential to v1; preserving read compatibility"
                            );
                        }
                    }
                }
                None => {
                    tracing::warn!(
                        code = %crate::unlock::mask_code(clean),
                        "persisted controller identity unavailable; keeping legacy v2 unlock credential read-only"
                    );
                }
            }
        }

        Ok(Some(secret))
    }

    #[cfg(not(windows))]
    pub(super) fn migrate_v2_file(
        path: &Path,
        raw_text: &str,
        clean: &str,
        secret: &str,
        controller_priv: &[u8; 32],
        machine: &[u8],
    ) -> Result<bool> {
        let resealed = seal_new(controller_priv, machine, clean, secret.as_bytes())?;
        // Skip overwriting if another writer updated or deleted the credential concurrently.
        match std::fs::read_to_string(path) {
            Ok(current) if current == raw_text => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        write_atomic(path, &resealed)?;
        Ok(true)
    }

    pub fn load(code: &str) -> Result<Option<super::Zeroizing<String>>> {
        let (clean, path) = file_for(code)?;

        #[cfg(windows)]
        {
            use zeroize::Zeroize;
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let mut bytes = crate::config::secret::open_bytes(
                &text,
                crate::config::secret::Kind::ControllerKey,
            )?;
            let s = String::from_utf8(std::mem::take(&mut bytes)).map_err(|e| {
                let mut bad = e.into_bytes();
                bad.zeroize();
                anyhow!("invalid UTF-8 in unlock credential")
            })?;
            bytes.zeroize();
            Ok(Some(super::Zeroizing::new(s)))
        }

        #[cfg(not(windows))]
        {
            let id = crate::config::persisted_controller_identity();
            let machine = machine_binding();
            load_and_migrate_at(&path, &clean, id.as_ref().map(|i| i.private()), &machine)
        }
    }

    pub fn delete(code: &str) -> Result<bool> {
        let (_, path) = file_for(code)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::vault_store::{
        derive_aead_key, derive_machine_key, load_and_migrate_at, migrate_v2_file, open_aead,
        seal_aead, seal_machine_bound, unique_tmp_path, write_atomic,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "airhand-store-test-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unique_tmp_paths_stay_in_same_dir_and_never_collide() {
        let target = PathBuf::from("/tmp/vault/620796.sec");
        let a = unique_tmp_path(&target);
        let b = unique_tmp_path(&target);
        assert_ne!(a, b);
        assert_eq!(a.parent(), target.parent());
        assert_eq!(b.parent(), target.parent());
        assert_eq!(a.extension().and_then(|e| e.to_str()), Some("tmp"));
        assert_eq!(b.extension().and_then(|e| e.to_str()), Some("tmp"));
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_tmp_files() {
        let dir = TestDir::new("atomic");
        let path = dir.0.join("620796.sec");
        write_atomic(&path, "v1:first").unwrap();
        write_atomic(&path, "v1:second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v1:second");
        let entries: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["620796.sec"]);
    }

    #[test]
    fn new_writes_require_a_persisted_identity() {
        let key = rand::random::<[u8; 32]>();
        let encoded = super::vault_store::seal_new(&key, b"machine", "620796", b"sample").unwrap();
        assert!(encoded.starts_with("v1:"));
        assert_eq!(
            open_aead(&derive_aead_key(&key, b"machine", "620796"), "620796", &encoded).unwrap(),
            b"sample"
        );
        assert!(open_aead(&derive_machine_key(b"machine", "620796"), "620796", &encoded).is_err());
    }

    #[test]
    fn aead_vault_roundtrip_and_rejects_wrong_device_or_machine() {
        let priv_key = [0x42u8; 32];
        let machine = b"mac-uuid-1234";
        let key = derive_aead_key(&priv_key, machine, "620796");
        let ct = seal_aead(&key, "620796", b"MyPin1234!").expect("seal");
        assert!(!ct.contains("MyPin"));

        let pt = open_aead(&key, "620796", &ct).expect("open");
        assert_eq!(pt, b"MyPin1234!");

        // Wrong code AAD or wrong machine binding must fail AEAD authentication
        assert!(open_aead(&key, "931258", &ct).is_err());
        let wrong_machine_key = derive_aead_key(&priv_key, b"other-mac", "620796");
        assert!(open_aead(&wrong_machine_key, "620796", &ct).is_err());
    }

    #[test]
    fn machine_bound_v2_roundtrip_does_not_depend_on_controller_identity() {
        let key = derive_machine_key(b"mac-uuid-1234", "620796");
        let ct = seal_machine_bound(&key, "620796", b"MyPin1234!").expect("seal");
        assert!(ct.starts_with("v2:"));
        assert_eq!(open_aead(&key, "620796", &ct).expect("open"), b"MyPin1234!");

        let other_controller = derive_aead_key(&[0x99u8; 32], b"mac-uuid-1234", "620796");
        assert!(open_aead(&other_controller, "620796", &ct).is_err());
    }

    #[test]
    fn v2_auto_migrates_to_v1_and_handles_missing_identity_or_corrupt_file() {
        let dir = TestDir::new("migrate");
        let path = dir.0.join("620796.sec");
        let machine = b"mac-uuid-1234";
        let priv_key = [0x77u8; 32];
        let v2_key = derive_machine_key(machine, "620796");
        let v2_ct = seal_machine_bound(&v2_key, "620796", b"MyPin1234!").unwrap();
        write_atomic(&path, &v2_ct).unwrap();

        // Missing file returns Ok(None)
        let missing = dir.0.join("999999.sec");
        assert!(load_and_migrate_at(&missing, "999999", Some(&priv_key), machine)
            .unwrap()
            .is_none());

        // Without persisted identity, v2 remains readable and unchanged on disk
        let loaded = load_and_migrate_at(&path, "620796", None, machine)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.as_str(), "MyPin1234!");
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("v2:"));

        // Concurrent modification check skips overwriting newer content
        let v2_new = seal_machine_bound(&v2_key, "620796", b"NewerPin!").unwrap();
        write_atomic(&path, &v2_new).unwrap();
        assert!(!migrate_v2_file(&path, &v2_ct, "620796", "MyPin1234!", &priv_key, machine).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v2_new);

        // With persisted identity, v2 transparently migrates to v1
        let loaded = load_and_migrate_at(&path, "620796", Some(&priv_key), machine)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.as_str(), "NewerPin!");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.starts_with("v1:"));
        assert!(open_aead(&v2_key, "620796", &on_disk).is_err());
        let v1_key = derive_aead_key(&priv_key, machine, "620796");
        assert_eq!(open_aead(&v1_key, "620796", &on_disk).unwrap(), b"NewerPin!");

        // Corrupt vault content returns Err and is never overwritten
        let bad_path = dir.0.join("111222.sec");
        write_atomic(&bad_path, "v2:not-valid-base64!!!").unwrap();
        assert!(load_and_migrate_at(&bad_path, "111222", Some(&priv_key), machine).is_err());
        assert_eq!(
            std::fs::read_to_string(&bad_path).unwrap(),
            "v2:not-valid-base64!!!"
        );
    }

    #[cfg(unix)]
    #[test]
    fn v2_load_preserves_read_compatibility_when_directory_is_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("ro-migrate");
        let path = dir.0.join("620796.sec");
        let machine = b"mac-uuid-1234";
        let priv_key = [0x55u8; 32];
        let v2_key = derive_machine_key(machine, "620796");
        let v2_ct = seal_machine_bound(&v2_key, "620796", b"KeepMe!").unwrap();
        write_atomic(&path, &v2_ct).unwrap();

        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o500)).unwrap();
        let res = load_and_migrate_at(&path, "620796", Some(&priv_key), machine);
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).unwrap();

        let loaded = res.expect("read compatibility must succeed even if re-seal fails").unwrap();
        assert_eq!(loaded.as_str(), "KeepMe!");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v2_ct);
    }
}
