//! The C libraries linked into the exe (`c_api!`), and libbluray's BD-J jars inside it:
//! Java loads those only from files, so they're unpacked to a folder of their own, checked
//! byte for byte and held open (read-only) until exit, so what was checked is what loads.

use std::ffi::{CString, c_char, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr;

macro_rules! native {
    ($($name:literal),* $(,)?) => {
        [$(($name, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/native/windows/", $name)) as &[u8])),*]
    };
}

/// The jars in native/windows, built into the exe.
const NATIVE: [(&str, &[u8]); 2] = native!["libbluray-j2se-1.5.1.jar", "libbluray-awt-j2se-1.5.1.jar"];

/// Declares C functions linked into the exe (build.rs), and `API`: pointers to them all,
/// for the callers' `(api.name)(...)`. `name = "c_name"` calls the C function by another name.
macro_rules! c_api {
    ($($name:ident $(= $c_name:literal)?: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        unsafe extern "C" {
            $($(#[link_name = $c_name])? fn $name($(_: $arg),*) $(-> $ret)?;)*
        }
        #[derive(Clone, Copy)]
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }
        const API: Api = Api { $($name,)* };
    };
}
pub(crate) use c_api;

/// Sets an environment variable for the C code linked in (libbluray's getenv), in UTF-8 as
/// libbluray takes paths: std::env::set_var doesn't reach the C runtime's copy.
pub fn set_c_env(name: &str, value: &str) {
    let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
    unsafe { _putenv_s(name.as_ptr(), value.as_ptr()) };
}

unsafe extern "C" {
    fn _putenv_s(name: *const c_char, value: *const c_char) -> i32;
}

/// Unpacks the jars into %LOCALAPPDATA%\KBluRay\jars\<version> and returns it.
pub fn unpack() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    let root = base.join("KBluRay").join("jars");
    let dir = root.join(env!("CARGO_PKG_VERSION"));
    for (name, bytes) in NATIVE {
        let path = dir.join(name);
        let file = match open_checked(&path, bytes) {
            Some(file) => file,
            None => {
                // Written aside and renamed: a second window starting now never loads half a file.
                let part = dir.join(format!("{name}.{}", std::process::id()));
                fs::create_dir_all(&dir).and_then(|_| fs::write(&part, bytes)).map_err(|e| format!("Can't unpack {name} into {}: {e}", dir.display()))?;
                if fs::rename(&part, &path).is_err() {
                    _ = fs::remove_file(&part);
                }
                open_checked(&path, bytes).ok_or_else(|| format!("Can't unpack {name} into {}", dir.display()))?
            }
        };
        std::mem::forget(file); // held open until exit
    }
    clean(&root, &dir);
    Ok(dir)
}

const FILE_SHARE_READ: u32 = 1;

/// `path` opened read-only (no writes or deletes while open), if it holds exactly `bytes`.
fn open_checked(path: &Path, bytes: &[u8]) -> Option<File> {
    let mut file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).ok()?;
    let mut on_disk = Vec::with_capacity(bytes.len());
    file.read_to_end(&mut on_disk).ok()?;
    (on_disk == bytes).then_some(file)
}

/// Removes the other versions' folders and any stray file in `ours`. Folders a running
/// window holds stay. File by file: fs::remove_dir_all fails under some antivirus filters.
fn clean(root: &Path, ours: &Path) {
    let entries = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
    for dir in entries(root) {
        if dir != ours {
            entries(&dir).for_each(|file| _ = fs::remove_file(file));
            _ = fs::remove_dir(&dir);
        }
    }
    for file in entries(ours) {
        if !NATIVE.iter().any(|(name, _)| file.file_name().is_some_and(|n| n == *name)) {
            _ = fs::remove_file(file);
        }
    }
}

/// Windows' own error boxes off for this process: an empty drive's "insert a disk" box,
/// and "Bad Image" for a DLL Smart App Control blocks (Java's, an AACS library's), which
/// would hold the load until someone clicked OK; now the load just fails.
pub fn quiet_errors() {
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
}

const SEM_FAILCRITICALERRORS: u32 = 1;

pub struct Dll {
    module: *mut c_void,
    name: String,
}

// A module handle is valid on any thread.
unsafe impl Send for Dll {}

impl Dll {
    /// Loads one of Windows' own DLLs, from System32.
    pub fn system(name: &str) -> Result<Dll, String> {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let module = unsafe { LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err(format!("could not load {name}"));
        }
        Ok(Dll { module, name: name.to_string() })
    }

    /// Looks up `symbol` as a function pointer of type `T`.
    ///
    /// # Safety
    /// `T` must be the function's actual signature.
    pub unsafe fn sym<T: Copy>(&self, symbol: &str) -> Result<T, String> {
        let c_name = CString::new(symbol).unwrap();
        let p = unsafe { GetProcAddress(self.module, c_name.as_ptr()) };
        if p.is_null() {
            return Err(format!("{} has no {symbol}", self.name));
        }
        Ok(unsafe { std::mem::transmute_copy(&p) })
    }
}

impl Drop for Dll {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.module) };
    }
}

const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
    fn SetErrorMode(mode: u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_holds_and_cleans() {
        let root = std::env::temp_dir().join(format!("kbluray-dll-test-{}", std::process::id()));
        let (ours, old) = (root.join("1.0.0"), root.join("0.9.0"));
        fs::create_dir_all(&ours).unwrap();
        fs::create_dir_all(&old).unwrap();
        let (jar, stray) = (ours.join("a.jar"), ours.join("a.jar.1234"));
        fs::write(&jar, b"right").unwrap();
        fs::write(&stray, b"half").unwrap();
        fs::write(old.join("a.jar"), b"older").unwrap();

        assert!(open_checked(&jar, b"wrong").is_none(), "same size, other bytes");
        let held = open_checked(&jar, b"right").expect("matches");
        assert!(fs::remove_file(&jar).is_err() && fs::write(&jar, b"other").is_err(), "held: no delete or write");

        clean(&root, &ours);
        assert!(!old.exists() && !stray.exists() && jar.exists());
        drop(held);
        fs::remove_dir_all(&root).unwrap();
    }
}
