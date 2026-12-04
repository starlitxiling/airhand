//! 本机解锁凭据存储（macOS 系统登录钥匙串、Windows 账户级加密存储、Linux 0600 本地目录）。
//! 凭据仅在本机 CLI 交互配置与本机 MCP 后台解锁时读写，绝不写入 `config.toml` 或返回给大模型。

use anyhow::{Context, Result, bail};

const SERVICE_NAME: &str = "app.airhand.mcp.unlock";

/// 判断指定 6 位控制码是否已在本机配置了解锁凭据。
pub fn has_unlock_secret(code: &str) -> bool {
    load_unlock_secret(code).ok().flatten().is_some()
}

/// 保存指定 6 位控制码的远端解锁凭据。
pub fn save_unlock_secret(code: &str, secret: &str) -> Result<()> {
    let trimmed = secret.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("unlock secret cannot be empty");
    }
    #[cfg(target_os = "macos")]
    {
        macos_keychain::save(code, trimmed)
    }
    #[cfg(not(target_os = "macos"))]
    {
        file_store::save(code, trimmed)
    }
}

/// 读取指定 6 位控制码的远端解锁凭据（未配置时返回 `Ok(None)`）。
pub fn load_unlock_secret(code: &str) -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        macos_keychain::load(code)
    }
    #[cfg(not(target_os = "macos"))]
    {
        file_store::load(code)
    }
}

/// 删除指定 6 位控制码的远端解锁凭据。
pub fn delete_unlock_secret(code: &str) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        macos_keychain::delete(code)
    }
    #[cfg(not(target_os = "macos"))]
    {
        file_store::delete(code)
    }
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

#[cfg(target_os = "macos")]
mod macos_keychain {
    use std::ffi::c_void;
    use anyhow::{Result, bail};
    use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};

    use super::SERVICE_NAME;

    const ERR_SEC_SUCCESS: i32 = 0;
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: *const CFString;
        static kSecClassGenericPassword: *const CFString;
        static kSecAttrService: *const CFString;
        static kSecAttrAccount: *const CFString;
        static kSecValueData: *const CFString;
        static kSecReturnData: *const CFString;
        static kSecMatchLimit: *const CFString;
        static kSecMatchLimitOne: *const CFString;
        static kSecUseAuthenticationUI: *const CFString;
        static kSecUseAuthenticationUIFail: *const CFString;

        fn SecItemAdd(attributes: *const CFDictionary, result: *mut *const c_void) -> i32;
        fn SecItemCopyMatching(query: *const CFDictionary, result: *mut *const c_void) -> i32;
        fn SecItemDelete(query: *const CFDictionary) -> i32;
    }

    fn as_type<T: ?Sized + objc2_core_foundation::Type>(r: &CFRetained<T>) -> &CFType {
        unsafe { &*(CFRetained::as_ptr(r).as_ptr() as *const CFType) }
    }

    pub fn save(account: &str, secret: &str) -> Result<()> {
        let _ = delete(account);
        unsafe {
            let service = CFString::from_str(SERVICE_NAME);
            let acct = CFString::from_str(account);
            let data = CFData::from_bytes(secret.as_bytes());
            let keys: [&CFString; 4] = [
                &*kSecClass,
                &*kSecAttrService,
                &*kSecAttrAccount,
                &*kSecValueData,
            ];
            let cls: &CFType = &*(kSecClassGenericPassword as *const CFType);
            let vals: [&CFType; 4] = [cls, as_type(&service), as_type(&acct), as_type(&data)];
            let dict = CFDictionary::from_slices(&keys, &vals);
            let status = SecItemAdd(
                CFRetained::as_ptr(&dict).as_ptr().cast(),
                std::ptr::null_mut(),
            );
            if status != ERR_SEC_SUCCESS {
                bail!("macOS Keychain SecItemAdd failed (OSStatus {status})");
            }
            Ok(())
        }
    }

    pub fn load(account: &str) -> Result<Option<String>> {
        unsafe {
            let service = CFString::from_str(SERVICE_NAME);
            let acct = CFString::from_str(account);
            let yes = CFBoolean::new(true);
            let keys: [&CFString; 6] = [
                &*kSecClass,
                &*kSecAttrService,
                &*kSecAttrAccount,
                &*kSecReturnData,
                &*kSecMatchLimit,
                &*kSecUseAuthenticationUI,
            ];
            let cls: &CFType = &*(kSecClassGenericPassword as *const CFType);
            let limit: &CFType = &*(kSecMatchLimitOne as *const CFType);
            let ui_fail: &CFType = &*(kSecUseAuthenticationUIFail as *const CFType);
            let yes_cf: &CFType = &*(yes as *const CFBoolean as *const CFType);
            let vals: [&CFType; 6] = [
                cls,
                as_type(&service),
                as_type(&acct),
                yes_cf,
                limit,
                ui_fail,
            ];
            let dict = CFDictionary::from_slices(&keys, &vals);
            let mut out: *const c_void = std::ptr::null();
            let status =
                SecItemCopyMatching(CFRetained::as_ptr(&dict).as_ptr().cast(), &mut out);
            match status {
                ERR_SEC_SUCCESS if !out.is_null() => {
                    let cf_data: CFRetained<CFData> = CFRetained::from_raw(
                        std::ptr::NonNull::new_unchecked(out.cast_mut().cast()),
                    );
                    let text = String::from_utf8(cf_data.to_vec())?;
                    Ok(Some(text))
                }
                ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                ERR_SEC_INTERACTION_NOT_ALLOWED => bail!(
                    "Keychain item requires interactive authorization (OSStatus -25308); please re-run `airhand mcp set-unlock {account}` in your terminal"
                ),
                other => bail!("macOS Keychain SecItemCopyMatching failed (OSStatus {other})"),
            }
        }
    }

    pub fn delete(account: &str) -> Result<bool> {
        unsafe {
            let service = CFString::from_str(SERVICE_NAME);
            let acct = CFString::from_str(account);
            let keys: [&CFString; 3] = [&*kSecClass, &*kSecAttrService, &*kSecAttrAccount];
            let cls: &CFType = &*(kSecClassGenericPassword as *const CFType);
            let vals: [&CFType; 3] = [cls, as_type(&service), as_type(&acct)];
            let dict = CFDictionary::from_slices(&keys, &vals);
            let status = SecItemDelete(CFRetained::as_ptr(&dict).as_ptr().cast());
            match status {
                ERR_SEC_SUCCESS => Ok(true),
                ERR_SEC_ITEM_NOT_FOUND => Ok(false),
                other => bail!("macOS Keychain SecItemDelete failed (OSStatus {other})"),
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod file_store {
    use std::path::PathBuf;
    use anyhow::{Context, Result};

    use super::SERVICE_NAME;

    fn dir() -> Result<PathBuf> {
        #[cfg(windows)]
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("APPDATA is not set"))?;
        #[cfg(not(windows))]
        let base = dirs::config_dir().ok_or_else(|| anyhow::anyhow!("config_dir unavailable"))?;
        Ok(base.join("airhand").join(SERVICE_NAME))
    }

    fn file_for(code: &str) -> Result<PathBuf> {
        let safe: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
        Ok(dir()?.join(format!("{safe}.sec")))
    }

    pub fn save(code: &str, secret: &str) -> Result<()> {
        let path = file_for(code)?;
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
        let sealed =
            crate::config::secret::seal_bytes(secret.as_bytes(), crate::config::secret::Kind::ControllerKey)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            f.write_all(sealed.as_bytes())?;
        }
        #[cfg(not(unix))]
        std::fs::write(&path, sealed)?;
        Ok(())
    }

    pub fn load(code: &str) -> Result<Option<String>> {
        let path = file_for(code)?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let bytes = crate::config::secret::open_bytes(
            &text,
            crate::config::secret::Kind::ControllerKey,
        )?;
        Ok(Some(String::from_utf8(bytes)?))
    }

    pub fn delete(code: &str) -> Result<bool> {
        let path = file_for(code)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}
