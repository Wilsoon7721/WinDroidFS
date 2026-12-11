use std::path::PathBuf;

use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

fn known_folder(id: &GUID, variable: &str) -> Option<PathBuf> {
    if let Some(set) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(set));
    }
    let mut raw: *mut u16 = std::ptr::null_mut();
    let status =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as _, std::ptr::null_mut(), &mut raw) };
    let found = (status == 0 && !raw.is_null()).then(|| unsafe {
        let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
        PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(
            raw, len,
        )))
    });
    unsafe { CoTaskMemFree(raw as _) };
    found
}

pub fn roaming_app_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_RoamingAppData, "APPDATA")
}

pub fn local_app_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_LocalAppData, "LOCALAPPDATA")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_both_app_data_folders() {
        assert!(roaming_app_data().is_some_and(|p| p.is_dir()));
        assert!(local_app_data().is_some_and(|p| p.is_dir()));
    }
}
