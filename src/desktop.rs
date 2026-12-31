//! What the file browser needs from the desktop: the OS trash and the user's
//! applications, which are the app's (`sicompass_sdk::plugin::desktop`), and
//! symlink targets and `ls -l` details, which it reads itself.
//!
//! The trash goes through the app, not a crate of the plugin's own, so a
//! delete and its undo are the app's like every other program's.
//!
//! A trait so the tests can swap the trash: their fake moves items into a temp
//! folder, because a test must never put a fixture in the developer's real
//! trash (about a thousand runs once left 37 850 of them there). Outside
//! sicompass, [`HostDesktop`] has no app to ask, and refuses.

use sicompass_sdk::file_job::FileDesk;
use std::path::{Path, PathBuf};

/// What `ls -l` shows beyond size and date, which `std::fs::Metadata` does not
/// carry portably.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stat {
    /// Type and permission bits (`st_mode`).
    pub mode: Option<u32>,
    pub links: Option<u64>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// The user's UTC offset at the modification time, seconds east.
    pub utc_offset: i32,
}

/// An installed application: what the user reads, and what `open_with` takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub name: String,
    pub id: String,
}

pub trait Desktop {
    /// Move `path` to the OS trash, so the user can get it back.
    fn trash(&self, path: &Path) -> Result<(), String>;
    /// Restore the most recently trashed item that was at `path`.
    fn restore(&self, path: &Path) -> Result<(), String>;

    /// The whole trash, for trash mode and for its jobs, which run on a thread.
    fn desk(&self) -> Option<Box<dyn FileDesk>> {
        None
    }

    /// The user's UTC offset at `secs` since 1970, seconds east.
    fn utc_offset(&self, secs: i64) -> i32 {
        native::utc_offset_at(secs)
    }

    /// The target of the symlink at `path`.
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        std::fs::read_link(path).ok()
    }

    /// `path` through every symlink along it (`sicompass_sdk::fs_links`).
    fn resolve(&self, path: &Path) -> PathBuf {
        sicompass_sdk::fs_links::resolve_with(path, |p| self.read_link(p))
    }

    /// The entry at `path` itself (a link is not followed), as `ls -l` sees it.
    fn stat(&self, path: &Path) -> Option<Stat> {
        native::stat(path)
    }

    /// The user's installed applications, for "open file with".
    fn applications(&self) -> Vec<App> {
        Vec::new()
    }

    /// Open `path` with application `id` from [`Desktop::applications`].
    fn open_with(&self, _id: &str, _path: &Path) -> Result<(), String> {
        Err("no applications to open with".to_owned())
    }
}

/// The app's `desktop` services, for what the plugin cannot do on its own.
pub struct HostDesktop;

impl Desktop for HostDesktop {
    fn trash(&self, path: &Path) -> Result<(), String> {
        sicompass_sdk::plugin::desktop::trash(&path.to_string_lossy())
    }

    fn restore(&self, path: &Path) -> Result<(), String> {
        sicompass_sdk::plugin::desktop::restore(&path.to_string_lossy())
    }

    fn desk(&self) -> Option<Box<dyn FileDesk>> {
        Some(Box::new(sicompass_sdk::plugin::desktop::Trash))
    }

    fn applications(&self) -> Vec<App> {
        sicompass_sdk::plugin::desktop::applications()
            .into_iter()
            .map(|a| App {
                name: a.name,
                id: a.id,
            })
            .collect()
    }

    fn open_with(&self, id: &str, path: &Path) -> Result<(), String> {
        sicompass_sdk::plugin::desktop::open_with(id, &path.to_string_lossy())
    }
}

/// The defaults: the OS itself.
mod native {
    use super::Stat;
    use std::path::Path;

    #[cfg(unix)]
    pub fn stat(path: &Path) -> Option<Stat> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Stat {
            mode: Some(meta.mode()),
            links: Some(meta.nlink()),
            owner: Some(user_name(meta.uid())),
            group: Some(group_name(meta.gid())),
            utc_offset: utc_offset_at(meta.mtime()),
        })
    }

    #[cfg(not(unix))]
    pub fn stat(_path: &Path) -> Option<Stat> {
        None
    }

    #[cfg(unix)]
    pub fn utc_offset_at(secs: i64) -> i32 {
        let t = secs as libc::time_t;
        // SAFETY: `localtime_r` writes only into `tm`, which lives on this frame.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }

    /// The rules of that year, daylight saving among them.
    #[cfg(windows)]
    pub fn utc_offset_at(secs: i64) -> i32 {
        /// `SYSTEMTIME`: year, month, day of the week, day, hour, minute, second,
        /// milliseconds.
        type SystemTime = [u16; 8];
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn FileTimeToSystemTime(file: *const [u32; 2], system: *mut SystemTime) -> i32;
            fn SystemTimeToTzSpecificLocalTime(
                zone: *const std::ffi::c_void,
                utc: *const SystemTime,
                local: *mut SystemTime,
            ) -> i32;
            fn SystemTimeToFileTime(system: *const SystemTime, file: *mut [u32; 2]) -> i32;
        }
        /// Seconds from 1601, where a `FILETIME` starts, to 1970.
        const TO_1970: i64 = 11_644_473_600;
        let Ok(ticks) = u64::try_from((secs + TO_1970).saturating_mul(10_000_000)) else {
            return 0;
        };
        // `FILETIME`: the low half, then the high one.
        let utc = [ticks as u32, (ticks >> 32) as u32];
        let mut at: SystemTime = [0; 8];
        let mut there: SystemTime = [0; 8];
        let mut local = [0u32; 2];
        // SAFETY: every pointer is to a value on this frame of the size and layout the
        // call wants, and a null zone means the one the computer is set to.
        let done = unsafe {
            FileTimeToSystemTime(&utc, &mut at) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &at, &mut there) != 0
                && SystemTimeToFileTime(&there, &mut local) != 0
        };
        if !done {
            return 0;
        }
        let local = u64::from(local[1]) << 32 | u64::from(local[0]);
        (local as i64 / 10_000_000 - ticks as i64 / 10_000_000) as i32
    }

    #[cfg(not(any(unix, windows)))]
    pub fn utc_offset_at(_secs: i64) -> i32 {
        0
    }

    #[cfg(unix)]
    fn user_name(uid: u32) -> String {
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: `pwd` and `buf` outlive the call, and `buf.len()` is its
        // size; the name is read only when an entry was found.
        unsafe {
            let mut pwd: libc::passwd = std::mem::zeroed();
            let mut out: *mut libc::passwd = std::ptr::null_mut();
            if libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) == 0
                && !out.is_null()
            {
                return std::ffi::CStr::from_ptr(pwd.pw_name)
                    .to_string_lossy()
                    .into_owned();
            }
        }
        uid.to_string()
    }

    #[cfg(unix)]
    fn group_name(gid: u32) -> String {
        let mut buf = vec![0 as libc::c_char; 4096];
        // SAFETY: as in `user_name`.
        unsafe {
            let mut grp: libc::group = std::mem::zeroed();
            let mut out: *mut libc::group = std::ptr::null_mut();
            if libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut out) == 0
                && !out.is_null()
            {
                return std::ffi::CStr::from_ptr(grp.gr_name)
                    .to_string_lossy()
                    .into_owned();
            }
        }
        gid.to_string()
    }
}
