use windows::core::{Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_CREATE_KEY_DISPOSITION, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_VALUE_TYPE,
};

const KEY: &str = r"Software\ExplorerTabMerger";
pub const AUTO_MERGE: &str = "AutoMerge";
pub const REUSE_DIRECTORY: &str = "ReuseDirectory";

pub fn get(name: &str, default: bool) -> bool {
    let subkey = HSTRING::from(KEY);
    let value = HSTRING::from(name);
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        ) != WIN32_ERROR(0)
        {
            return default;
        }
        let mut ty = REG_VALUE_TYPE::default();
        let mut bytes = [0u8; 4];
        let mut len = 4u32;
        let status = RegQueryValueExW(
            key,
            PCWSTR(value.as_ptr()),
            None,
            Some(&mut ty),
            Some(bytes.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(key);
        if status != WIN32_ERROR(0) || ty != REG_DWORD || len < 4 {
            return default;
        }
        u32::from_ne_bytes(bytes) != 0
    }
}

pub fn set(name: &str, enabled: bool) -> Result<(), Error> {
    let subkey = HSTRING::from(KEY);
    let value = HSTRING::from(name);
    let data = if enabled { 1u32 } else { 0u32 }.to_ne_bytes();
    unsafe {
        let mut key = HKEY::default();
        let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            REG_SAM_FLAGS(KEY_SET_VALUE.0),
            None,
            &mut key,
            Some(&mut disposition),
        );
        if status != WIN32_ERROR(0) {
            return Err(Error::from_win32());
        }
        let status = RegSetValueExW(key, PCWSTR(value.as_ptr()), 0, REG_DWORD, Some(&data));
        let _ = RegCloseKey(key);
        if status != WIN32_ERROR(0) {
            return Err(Error::from_win32());
        }
    }
    Ok(())
}
