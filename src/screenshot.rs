//! Saving screenshots: kbluray_000001.jpg and on, in Pictures or screenshot_folder,
//! written as JPEG by Windows' GDI+.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

/// The file the next screenshot goes to: one past the highest number in the folder.
pub fn next_path() -> Result<PathBuf, String> {
    let folder = match &crate::config::get().screenshot_folder {
        Some(folder) => PathBuf::from(folder),
        None => pictures().ok_or("Windows didn't say where Pictures is")?,
    };
    std::fs::create_dir_all(&folder).map_err(|e| format!("can't make {}: {e}", folder.display()))?;
    let names = std::fs::read_dir(&folder).map_err(|e| format!("can't read {}: {e}", folder.display()))?;
    let last = names.flatten().filter_map(|e| number(&e.file_name().to_string_lossy())).max().unwrap_or(0);
    Ok(folder.join(format!("kbluray_{:06}.jpg", last + 1)))
}

/// The number in a screenshot's name ("kbluray_000012.jpg" is 12).
fn number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("kbluray_")?.strip_suffix(".jpg")?;
    digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse().ok())?
}

/// Writes bottom-up BGRA rows as a JPEG at screenshot_quality.
pub fn save(path: &Path, pixels: &[u8], w: i32, h: i32) -> Result<(), String> {
    assert_eq!(pixels.len(), (w * h * 4) as usize);
    let quality = crate::config::get().screenshot_quality;
    unsafe {
        let mut token = 0usize;
        let input = StartupInput { version: 1, callback: std::ptr::null(), no_thread: 0, no_codecs: 0 };
        if GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != 0 {
            return Err("GDI+ didn't start".into());
        }
        // The last row first, going up: GDI+ reads them top-down.
        let last_row = pixels.as_ptr().add(((h - 1) * w * 4) as usize).cast_mut();
        let mut bitmap = std::ptr::null_mut();
        let mut status = GdipCreateBitmapFromScan0(w, h, -w * 4, PIXEL_FORMAT_32BPP_RGB, last_row, &mut bitmap);
        if status == 0 {
            let mut quality = quality;
            let params = EncoderParameters { count: 1, param: EncoderParameter { guid: ENCODER_QUALITY, count: 1, kind: 4, value: (&raw mut quality).cast() } };
            let name: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
            status = GdipSaveImageToFile(bitmap, name.as_ptr(), &JPEG, &params);
            GdipDisposeImage(bitmap);
        }
        GdiplusShutdown(token);
        if status != 0 { Err(format!("GDI+ couldn't write it (status {status})")) } else { Ok(()) }
    }
}

/// The user's Pictures folder (wherever it's been moved, OneDrive's too).
fn pictures() -> Option<PathBuf> {
    let mut path: *mut u16 = std::ptr::null_mut();
    unsafe {
        let found = SHGetKnownFolderPath(&PICTURES, 0, std::ptr::null_mut(), &mut path) == 0;
        let len = (0..).take_while(|&i| found && *path.add(i) != 0).count();
        let folder = found.then(|| PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(path, len))));
        CoTaskMemFree(path.cast());
        folder
    }
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const PICTURES: Guid = Guid(0x33E28130, 0x4E1E, 0x4676, [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB]);
const JPEG: Guid = Guid(0x557CF401, 0x1A04, 0x11D3, [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E]);
const ENCODER_QUALITY: Guid = Guid(0x1D5BE4B5, 0xFA4A, 0x452D, [0x9C, 0xDD, 0x5D, 0xB3, 0x51, 0x05, 0xE7, 0xEB]);
const PIXEL_FORMAT_32BPP_RGB: i32 = 0x22009;

#[repr(C)]
struct StartupInput {
    version: u32,
    callback: *const c_void,
    no_thread: i32,
    no_codecs: i32,
}

#[repr(C)]
struct EncoderParameter {
    guid: Guid,
    count: u32,
    kind: u32, // 4: unsigned 32-bit numbers
    value: *mut c_void,
}

#[repr(C)]
struct EncoderParameters {
    count: u32,
    param: EncoderParameter,
}

#[link(name = "gdiplus")]
unsafe extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const StartupInput, output: *mut c_void) -> i32;
    fn GdiplusShutdown(token: usize);
    fn GdipCreateBitmapFromScan0(w: i32, h: i32, stride: i32, format: i32, scan0: *mut u8, bitmap: *mut *mut c_void) -> i32;
    fn GdipSaveImageToFile(image: *mut c_void, name: *const u16, encoder: *const Guid, params: *const EncoderParameters) -> i32;
    fn GdipDisposeImage(image: *mut c_void) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(id: *const Guid, flags: u32, token: *mut c_void, path: *mut *mut u16) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(p: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_a_saved_picture() {
        assert_eq!(number("kbluray_000012.jpg"), Some(12));
        assert_eq!(number("kbluray_1234567.jpg"), Some(1234567), "past six digits");
        assert_eq!(number("kbluray_12a.jpg"), None);
        assert_eq!(number("kbluray_000012.png"), None);
        assert!(pictures().is_some());
        // 2x2: red, green on the top row; blue, white below (bottom-up BGRA, so the bottom row first).
        let pixels = [255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255];
        let path = std::env::temp_dir().join("kbluray_test_shot.jpg");
        save(&path, &pixels, 2, 2).unwrap();
        assert!(std::fs::read(&path).unwrap().starts_with(&[0xFF, 0xD8]), "a JPEG");
        std::fs::remove_file(path).unwrap();
    }
}
