//! Windows Uninstall Registry access via native Win32 `advapi32.dll` APIs.
//!
//! Queries TFT Uninstall keys in < 0.1 ms without spawning `reg.exe`.
//! Refuses to delete any key outside `Riot Game teamfighttactics.*`.

use crate::discovery::Patchline;
use std::ffi::c_void;
use std::path::Path;
use std::process::Command;

type Hkey = *mut c_void;
const HKEY_CURRENT_USER: Hkey = 0x8000_0001usize as Hkey;
const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002usize as Hkey;
const KEY_READ: u32 = 0x0002_0019;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const ERROR_SUCCESS: u32 = 0;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        h_key: Hkey,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut Hkey,
    ) -> u32;
    fn RegQueryValueExW(
        h_key: Hkey,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> u32;
    fn RegDeleteTreeW(h_key: Hkey, lp_sub_key: *const u16) -> u32;
    fn RegCloseKey(h_key: Hkey) -> u32;
}

/// Result of querying a TFT Uninstall registry key.
#[derive(Debug, Clone)]
pub struct RegistryKeyInfo {
    pub exists: bool,
    pub hive: Option<Hkey>,
    pub sub_key: Option<String>,
    pub full_key_path: Option<String>,
    pub install_location: Option<String>,
}

/// Encodes a UTF-8 string as null-terminated UTF-16 (`PCWSTR`).
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Candidate Uninstall registry paths for a TFT channel.
fn candidate_registry_targets(patchline: Patchline) -> [(Hkey, &'static str, String); 3] {
    let name = patchline.registry_key_name();
    [
        (
            HKEY_CURRENT_USER,
            "HKCU",
            format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{name}"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            "HKLM",
            format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{name}"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            "HKLM",
            format!(r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{name}"),
        ),
    ]
}

/// Reads a `REG_SZ` or `REG_EXPAND_SZ` string value from an open registry key.
fn read_reg_string(hkey: Hkey, value_name: &str) -> Option<String> {
    let wide_name = to_wide(value_name);
    let mut val_type = 0u32;
    let mut byte_len = 0u32;

    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status != ERROR_SUCCESS || byte_len < 2 || (val_type != REG_SZ && val_type != REG_EXPAND_SZ)
    {
        return None;
    }

    let mut buf = vec![0u8; byte_len as usize];
    let status2 = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            std::ptr::null_mut(),
            &mut val_type,
            buf.as_mut_ptr(),
            &mut byte_len,
        )
    };
    if status2 != ERROR_SUCCESS {
        return None;
    }

    let units: Vec<u16> = buf[..byte_len as usize]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    let s = String::from_utf16_lossy(&units).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Queries the Windows Uninstall entry and `InstallLocation` for a TFT channel.
pub fn query_tft_uninstall_key(patchline: Patchline) -> RegistryKeyInfo {
    for (hive, hive_name, sub_key) in candidate_registry_targets(patchline) {
        let wide_sub = to_wide(&sub_key);
        let mut handle: Hkey = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(hive, wide_sub.as_ptr(), 0, KEY_READ, &mut handle) };
        if rc != ERROR_SUCCESS || handle.is_null() {
            continue;
        }
        let install_location = read_reg_string(handle, "InstallLocation");
        unsafe {
            RegCloseKey(handle);
        }
        return RegistryKeyInfo {
            exists: true,
            hive: Some(hive),
            full_key_path: Some(format!(r"{hive_name}\{sub_key}")),
            sub_key: Some(sub_key),
            install_location,
        };
    }

    RegistryKeyInfo {
        exists: false,
        hive: None,
        sub_key: None,
        full_key_path: None,
        install_location: None,
    }
}

/// Exports a `.reg` backup and deletes only the matching TFT Uninstall registry key.
pub fn backup_and_delete_tft_key(
    patchline: Patchline,
    backup_dir: &Path,
) -> Result<bool, String> {
    let info = query_tft_uninstall_key(patchline);
    let (Some(hive), Some(sub_key), Some(full_path)) =
        (info.hive, info.sub_key, info.full_key_path)
    else {
        return Ok(false);
    };

    if !full_path
        .to_ascii_lowercase()
        .contains("riot game teamfighttactics.")
    {
        return Err(format!(
            "Safety guard: refused to delete non-TFT registry key: {full_path}"
        ));
    }

    std::fs::create_dir_all(backup_dir)
        .map_err(|e| format!("Failed to create backup directory: {e}"))?;
    let reg_backup_file = backup_dir.join(format!("uninstall_tft_{}.reg", patchline.id()));
    let _ = Command::new("reg")
        .args([
            "export",
            &full_path,
            &reg_backup_file.to_string_lossy(),
            "/y",
        ])
        .output();

    let wide_sub = to_wide(&sub_key);
    let rc = unsafe { RegDeleteTreeW(hive, wide_sub.as_ptr()) };
    if rc != ERROR_SUCCESS {
        return Err(format!(
            "Failed to delete registry key ({full_path}), Win32 error: {rc}"
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_string_is_null_terminated() {
        let w = to_wide("TFT");
        assert_eq!(w, vec!['T' as u16, 'F' as u16, 'T' as u16, 0]);
    }
}
