//! Secure Event Input detection using public macOS Carbon and `IOKit` APIs.
//!
//! While any process in the session holds `EnableSecureEventInput()` (password
//! fields, password managers, terminal Secure Keyboard Entry, `sudo`), macOS
//! stops delivering key presses to `CGEventTap` even though the tap still
//! reports itself enabled. [`enabled`] checks session state in a few
//! nanoseconds; [`holder`] queries `IOConsoleUsers` only on transition to
//! identify the likely holding application.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegistryGetRootEntry(main_port: u32) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: &CFString,
        allocator: *const c_void,
        options: u32,
    ) -> *const CFType;
    fn IOObjectRelease(object: u32) -> i32;
}

/// `kIOMainPortDefault`: the default `IOKit` main port.
const IO_MAIN_PORT_DEFAULT: u32 = 0;

/// Process reported by macOS as holding Secure Event Input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Holder {
    pub pid: i32,
    /// App name from its outermost `.app` bundle, or the executable filename.
    pub name: Option<String>,
}

/// Returns `true` while any process in this login session holds Secure Event Input.
#[must_use]
pub fn enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Returns the process macOS reports holding Secure Event Input, if any.
#[must_use]
pub fn holder() -> Option<Holder> {
    let pid = holder_pid()?;
    Some(Holder {
        pid,
        name: executable_path(pid).as_deref().and_then(app_name),
    })
}

/// Reads `kCGSSessionSecureInputPID` from this user's entry in the `IORegistry`
/// root's `IOConsoleUsers` array.
fn holder_pid() -> Option<i32> {
    let root = unsafe { IORegistryGetRootEntry(IO_MAIN_PORT_DEFAULT) };
    if root == 0 {
        return None;
    }
    let key = CFString::from_static_str("IOConsoleUsers");
    let raw = unsafe { IORegistryEntryCreateCFProperty(root, &key, ptr::null(), 0) };
    unsafe { IOObjectRelease(root) };

    let users_type = unsafe { CFRetained::from_raw(NonNull::new(raw.cast_mut())?) };
    let users = users_type.downcast_ref::<CFArray>()?;
    let uid = i64::from(unsafe { libc::getuid() });
    let pid_key = CFString::from_static_str("kCGSSessionSecureInputPID");
    let uid_key = CFString::from_static_str("kCGSSessionUserIDKey");

    let count = users.count();
    for idx in 0..count {
        let ptr = unsafe { users.value_at_index(idx) };
        let Some(non_null) = NonNull::new(ptr.cast_mut()) else {
            continue;
        };
        let entry_type = unsafe { non_null.cast::<CFType>().as_ref() };
        let Some(dict) = entry_type.downcast_ref::<CFDictionary>() else {
            continue;
        };
        let Some(pid) = dict_i64(dict, &pid_key) else {
            continue;
        };
        let owner_matches = dict_i64(dict, &uid_key).is_none_or(|owner| owner == uid);
        if owner_matches
            && let Ok(pid) = i32::try_from(pid)
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

fn dict_i64(dict: &CFDictionary, key: &CFString) -> Option<i64> {
    let raw = unsafe { dict.value((&raw const *key).cast()) };
    let non_null = NonNull::new(raw.cast_mut())?;
    let value = unsafe { non_null.cast::<CFType>().as_ref() };
    value.downcast_ref::<CFNumber>()?.as_i64()
}

fn executable_path(pid: i32) -> Option<String> {
    let mut buffer = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buffer.len()).ok()?;
    let length = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
    buffer.truncate(usize::try_from(length).ok().filter(|len| *len > 0)?);
    String::from_utf8(buffer).ok()
}

/// Extracts the outermost `.app` bundle name from an executable path, falling
/// back to the executable filename.
#[must_use]
pub fn app_name(path: &str) -> Option<String> {
    let path = Path::new(path);
    let bundle = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .find_map(|component| component.strip_suffix(".app"))
        .filter(|name| !name.is_empty());
    bundle
        .or_else(|| path.file_name()?.to_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_extracts_outermost_bundle() {
        assert_eq!(
            app_name("/Applications/1Password.app/Contents/MacOS/1Password").as_deref(),
            Some("1Password")
        );
        assert_eq!(
            app_name(
                "/Applications/Google Chrome.app/Contents/Frameworks/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
            )
            .as_deref(),
            Some("Google Chrome")
        );
    }

    #[test]
    fn app_name_falls_back_to_executable() {
        assert_eq!(app_name("/usr/bin/sudo").as_deref(), Some("sudo"));
        assert_eq!(app_name("/"), None);
    }

    #[test]
    fn session_probe_is_read_only() {
        let _ = enabled();
        if let Some(holder) = holder() {
            assert!(holder.pid > 0);
        }
    }
}
