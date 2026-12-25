use std::path::Path;

pub const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "CERBERONI_LibraryOrganizerTray";
pub const TOAST_AUMID: &str = "CERBERONI.LibraryOrganizer";
pub const TOAST_DISPLAY_NAME: &str = "CERBERONI Library Organizer";

/// Persistence abstraction for user-level autostart entries (mockable for isolated unit tests).
pub trait AutostartStore {
    fn read_value(&self, name: &str) -> Result<Option<String>, String>;
    fn write_value(&self, name: &str, value: &str) -> Result<(), String>;
    fn delete_value(&self, name: &str) -> Result<(), String>;
}

/// Safely quotes the executable path (and optional `--config <path>`) for the Windows Run registry value.
pub fn format_autostart_command(
    exe_path: &Path,
    config_override: Option<&Path>,
) -> Result<String, String> {
    let exe_str = validate_registry_path(exe_path, "executable path")?;
    if let Some(cfg) = config_override {
        let cfg_str = validate_registry_path(cfg, "config path")?;
        Ok(format!("\"{exe_str}\" --config \"{cfg_str}\""))
    } else {
        Ok(format!("\"{exe_str}\""))
    }
}

fn validate_registry_path(path: &Path, label: &str) -> Result<String, String> {
    let s = path
        .to_str()
        .ok_or_else(|| format!("{label} is not valid UTF-8"))?
        .trim();
    if s.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if s.contains('"') || s.chars().any(|c| c.is_control()) {
        return Err(format!(
            "{label} contains forbidden quote or control characters"
        ));
    }
    Ok(s.to_string())
}

pub struct AutostartManager<S: AutostartStore> {
    store: S,
    value_name: String,
}

impl<S: AutostartStore> AutostartManager<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            value_name: AUTOSTART_VALUE_NAME.to_string(),
        }
    }

    pub fn with_value_name(store: S, value_name: impl Into<String>) -> Self {
        Self {
            store,
            value_name: value_name.into(),
        }
    }

    pub fn is_enabled(&self) -> Result<bool, String> {
        Ok(self
            .store
            .read_value(&self.value_name)?
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false))
    }

    pub fn current_command(&self) -> Result<Option<String>, String> {
        self.store.read_value(&self.value_name)
    }

    pub fn set_enabled(
        &self,
        enabled: bool,
        exe_path: &Path,
        config_override: Option<&Path>,
    ) -> Result<(), String> {
        if enabled {
            let cmd = format_autostart_command(exe_path, config_override)?;
            self.store.write_value(&self.value_name, &cmd)
        } else {
            self.store.delete_value(&self.value_name)
        }
    }
}

#[cfg(windows)]
mod win_registry {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ,
    };

    use super::{AutostartStore, RUN_KEY_PATH, TOAST_AUMID, TOAST_DISPLAY_NAME};

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct OwnedHkey(HKEY);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    /// Reads and writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
    /// without requiring administrator privileges.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct WindowsHkcuRunStore;

    impl AutostartStore for WindowsHkcuRunStore {
        fn read_value(&self, name: &str) -> Result<Option<String>, String> {
            let subkey = to_wide_null(RUN_KEY_PATH);
            let value_name = to_wide_null(name);
            let mut hkey: HKEY = ptr::null_mut();

            let open_status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_READ,
                    &mut hkey,
                )
            };
            if open_status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if open_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegOpenKeyExW failed for HKCU\\{RUN_KEY_PATH} (code {open_status})"
                ));
            }
            let _guard = OwnedHkey(hkey);

            let mut data_type: u32 = 0;
            let mut byte_len: u32 = 0;
            let query_size = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_name.as_ptr(),
                    ptr::null_mut(),
                    &mut data_type,
                    ptr::null_mut(),
                    &mut byte_len,
                )
            };
            if query_size == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if query_size != ERROR_SUCCESS {
                return Err(format!(
                    "RegQueryValueExW size query failed for '{name}' (code {query_size})"
                ));
            }
            if byte_len == 0 {
                return Ok(Some(String::new()));
            }

            let u16_len = (byte_len as usize).div_ceil(2);
            let mut buf = vec![0u16; u16_len];
            let mut actual_bytes = (buf.len() * 2) as u32;
            let query_data = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_name.as_ptr(),
                    ptr::null_mut(),
                    &mut data_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut actual_bytes,
                )
            };
            if query_data != ERROR_SUCCESS {
                return Err(format!(
                    "RegQueryValueExW read failed for '{name}' (code {query_data})"
                ));
            }

            let valid_u16 = (actual_bytes as usize) / 2;
            let slice = &buf[..valid_u16.min(buf.len())];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Ok(Some(String::from_utf16_lossy(&slice[..end])))
        }

        fn write_value(&self, name: &str, value: &str) -> Result<(), String> {
            let subkey = to_wide_null(RUN_KEY_PATH);
            let value_name = to_wide_null(name);
            let wide_val = to_wide_null(value);
            let mut hkey: HKEY = ptr::null_mut();

            let create_status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut hkey,
                    ptr::null_mut(),
                )
            };
            if create_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegCreateKeyExW failed for HKCU\\{RUN_KEY_PATH} (code {create_status})"
                ));
            }
            let _guard = OwnedHkey(hkey);

            let byte_len = u32::try_from(wide_val.len() * 2)
                .map_err(|_| "registry value too large".to_string())?;
            let set_status = unsafe {
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_val.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegSetValueExW failed for '{name}' (code {set_status})"
                ));
            }
            Ok(())
        }

        fn delete_value(&self, name: &str) -> Result<(), String> {
            let subkey = to_wide_null(RUN_KEY_PATH);
            let value_name = to_wide_null(name);
            let mut hkey: HKEY = ptr::null_mut();

            let open_status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            };
            if open_status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if open_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegOpenKeyExW failed for HKCU\\{RUN_KEY_PATH} (code {open_status})"
                ));
            }
            let _guard = OwnedHkey(hkey);

            let del_status = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
            if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!(
                    "RegDeleteValueW failed for '{name}' (code {del_status})"
                ))
            }
        }
    }

    /// Registers a per-user AppUserModelId under HKCU so Windows Toast notifications display
    /// "CERBERONI Library Organizer" cleanly without needing MSIX packaging or admin privileges.
    pub fn ensure_toast_aumid_registered() -> Result<(), String> {
        let subkey_str = format!(r"Software\Classes\AppUserModelId\{TOAST_AUMID}");
        let subkey = to_wide_null(&subkey_str);
        let value_name = to_wide_null("DisplayName");
        let wide_val = to_wide_null(TOAST_DISPLAY_NAME);
        let mut hkey: HKEY = ptr::null_mut();

        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("failed to register AUMID key (code {status})"));
        }
        let _guard = OwnedHkey(hkey);

        let byte_len = (wide_val.len() * 2) as u32;
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide_val.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if set_status != ERROR_SUCCESS {
            return Err(format!("failed to set AUMID DisplayName (code {set_status})"));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win_registry::{ensure_toast_aumid_registered, WindowsHkcuRunStore};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct InMemoryAutostartStore {
        entries: Mutex<HashMap<String, String>>,
    }

    impl AutostartStore for InMemoryAutostartStore {
        fn read_value(&self, name: &str) -> Result<Option<String>, String> {
            Ok(self.entries.lock().unwrap().get(name).cloned())
        }

        fn write_value(&self, name: &str, value: &str) -> Result<(), String> {
            self.entries
                .lock()
                .unwrap()
                .insert(name.to_string(), value.to_string());
            Ok(())
        }

        fn delete_value(&self, name: &str) -> Result<(), String> {
            self.entries.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn enables_reads_and_disables_autostart_safely() {
        let mgr = AutostartManager::new(InMemoryAutostartStore::default());
        let exe = PathBuf::from(r"C:\Program Files\CERBERONI\library-organizer-tray.exe");

        assert!(!mgr.is_enabled().unwrap());
        assert_eq!(mgr.current_command().unwrap(), None);

        // Enable without explicit config
        mgr.set_enabled(true, &exe, None).unwrap();
        assert!(mgr.is_enabled().unwrap());
        assert_eq!(
            mgr.current_command().unwrap().as_deref(),
            Some(r#""C:\Program Files\CERBERONI\library-organizer-tray.exe""#)
        );

        // Enable with explicit config override
        let cfg = PathBuf::from(r"C:\Users\Test\AppData\Roaming\CERBERONI\config.toml");
        mgr.set_enabled(true, &exe, Some(&cfg)).unwrap();
        assert_eq!(
            mgr.current_command().unwrap().as_deref(),
            Some(
                r#""C:\Program Files\CERBERONI\library-organizer-tray.exe" --config "C:\Users\Test\AppData\Roaming\CERBERONI\config.toml""#
            )
        );

        // Disable removes entry
        mgr.set_enabled(false, &exe, None).unwrap();
        assert!(!mgr.is_enabled().unwrap());
        assert_eq!(mgr.current_command().unwrap(), None);

        // Disabling again is idempotent
        mgr.set_enabled(false, &exe, None).unwrap();
        assert!(!mgr.is_enabled().unwrap());
    }

    #[test]
    fn rejects_paths_with_quotes_or_control_chars() {
        let bad_quote = PathBuf::from(r#"C:\bad"path\app.exe"#);
        assert!(format_autostart_command(&bad_quote, None).is_err());

        let bad_ctrl = PathBuf::from("C:\\bad\npath\\app.exe");
        assert!(format_autostart_command(&bad_ctrl, None).is_err());

        let empty = PathBuf::from("");
        assert!(format_autostart_command(&empty, None).is_err());
    }
}
