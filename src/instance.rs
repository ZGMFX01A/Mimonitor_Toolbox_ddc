//! One resident backend per Windows user/session, with activation of its UI child.
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject};

/// 使用跨版本稳定的 FNV-1a 64-bit 哈希，避免 Rust `DefaultHasher` 随工具链升级变化导致单实例双开
fn fnv1a_64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn hash_os_str(mut hash: u64, value: &std::ffi::OsStr) -> u64 {
    for unit in value.encode_wide() {
        hash = fnv1a_64_update(hash, &unit.to_le_bytes());
    }
    fnv1a_64_update(hash, &[0xff])
}

struct OwnedHandle(isize);
impl OwnedHandle {
    fn raw(&self) -> HANDLE { HANDLE(self.0 as *mut _) }
}
impl Drop for OwnedHandle {
    fn drop(&mut self) { unsafe { let _ = CloseHandle(self.raw()); } }
}

pub struct Instance {
    _mutex: OwnedHandle,
    main: OwnedHandle,
    brightness: OwnedHandle,
}

fn wide(value: &str) -> Vec<u16> { value.encode_utf16().chain(Some(0)).collect() }

impl Instance {
    /// None means the existing process received the requested activation.
    pub fn acquire(tray: bool, brightness: bool) -> windows::core::Result<Option<Self>> {
        let mut hash: u64 = 0xcbf29ce484222325;
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            hash = hash_os_str(hash, &profile);
        }
        // Explicit test/portable profiles must not activate the user's real app.
        if let Some(path) = std::env::var_os("MIMONITOR_SETTINGS_PATH") {
            hash = hash_os_str(hash, &path);
        }
        Self::acquire_named(&format!("Local\\MimonitorToolbox.{hash:016x}"), tray, brightness)
    }

    fn acquire_named(base: &str, tray: bool, brightness: bool) -> windows::core::Result<Option<Self>> {
        unsafe {
            // 先创建两个命名 Event 再创建 Mutex，防止第二实例在 Mutex 已存在但首实例尚未建好 Event 时丢失激活信号
            let main_name = wide(&format!("{base}.activate"));
            let brightness_name = wide(&format!("{base}.brightness"));
            let main = OwnedHandle(CreateEventW(None, false, false, PCWSTR(main_name.as_ptr()))?.0 as isize);
            let brightness_event = OwnedHandle(CreateEventW(None, false, false, PCWSTR(brightness_name.as_ptr()))?.0 as isize);
            let name = wide(base);
            let mutex = CreateMutexW(None, false, PCWSTR(name.as_ptr()))?;
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let instance = Self {
                _mutex: OwnedHandle(mutex.0 as isize),
                main,
                brightness: brightness_event,
            };
            if exists {
                if brightness { SetEvent(instance.brightness.raw())?; }
                else if !tray { SetEvent(instance.main.raw())?; }
                return Ok(None);
            }
            Ok(Some(instance))
        }
    }

    pub fn take_main(&self) -> bool {
        unsafe { WaitForSingleObject(self.main.raw(), 0) == WAIT_OBJECT_0 }
    }
    pub fn take_brightness(&self) -> bool {
        unsafe { WaitForSingleObject(self.brightness.raw(), 0) == WAIT_OBJECT_0 }
    }

    #[cfg(test)]
    fn test_base() -> String { format!("Local\\MimonitorToolbox.Test.{}", uuid::Uuid::new_v4()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn second_launch_activates_the_first_and_releases_on_exit() {
        let base = Instance::test_base();
        let first = Instance::acquire_named(&base, true, false).unwrap().unwrap();
        assert!(Instance::acquire_named(&base, false, false).unwrap().is_none());
        assert!(first.take_main());
        assert!(!first.take_main());
        assert!(Instance::acquire_named(&base, false, true).unwrap().is_none());
        assert!(first.take_brightness());
        assert!(Instance::acquire_named(&base, true, false).unwrap().is_none());
        assert!(!first.take_main());
        drop(first);
        assert!(Instance::acquire_named(&base, true, false).unwrap().is_some());
    }
}
