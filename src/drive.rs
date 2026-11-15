//! The optical drives: finding them, whether a disc is ready (TEST UNIT READY), and
//! stopping the disc when done or ejecting it (START STOP UNIT), through SCSI pass-through.

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr;

/// What a drive says about its disc.
#[derive(Debug, PartialEq)]
pub enum State {
    Ready,
    NoDisc,
    TrayOpen,
    Loading, // spinning up, or the disc just changed
    Other(String),
}

/// The drive letter `path` names, if it's a whole drive ("E:", "E:\"), not a folder.
pub fn drive_letter(path: &str) -> Option<char> {
    match path.as_bytes() {
        [l, b':'] | [l, b':', b'\\' | b'/'] if l.is_ascii_alphabetic() => Some(*l as char),
        _ => None,
    }
}

/// The CD/DVD/Blu-ray drives' letters.
pub fn optical_drives() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (b'A'..=b'Z')
        .filter(|l| mask & (1 << (l - b'A')) != 0)
        .map(char::from)
        .filter(|l| {
            let root: Vec<u16> = format!("{l}:\\").encode_utf16().chain([0]).collect();
            unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_CDROM }
        })
        .collect()
}

/// The name of the disc in the drive (its volume label), if it has one.
pub fn label(letter: char) -> Option<String> {
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    let mut name = [0u16; 64];
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), 0) };
    let len = name.iter().position(|&c| c == 0).unwrap_or(0);
    (ok != 0 && len > 0).then(|| String::from_utf16_lossy(&name[..len]))
}

/// Whether the drive has a disc ready to read, and if not, why not.
pub fn state(letter: char) -> State {
    match command(letter, [0; 6]) {
        Err(e) => State::Other(e),
        Ok((0, _)) => State::Ready,
        Ok((_, sense)) => from_sense(sense[2] & 0x0f, sense[12], sense[13]),
    }
}

/// Reads the sense key, ASC and ASCQ of a drive that isn't ready (MMC's codes).
fn from_sense(key: u8, asc: u8, ascq: u8) -> State {
    match (key, asc, ascq) {
        (2, 0x04, 0x02) => State::Ready, // stopped (START STOP UNIT): the first read starts it
        (2, 0x3a, 2) => State::TrayOpen,
        (2, 0x3a, _) => State::NoDisc,
        (2, 0x04, _) | (6, 0x28, _) => State::Loading, // becoming ready; medium may have changed
        _ => State::Other(format!("sense {key:x}/{asc:02x}/{ascq:02x}")),
    }
}

/// Stops the disc in the drive `path` names; if that fails, its idle timer will.
pub fn spin_down(path: &str) {
    let Some(letter) = drive_letter(path) else { return };
    // START STOP UNIT: Immed (don't wait for the spindle), Start = 0, LoEj = 0 (no eject).
    match command(letter, [0x1b, 0x01, 0, 0, 0x00, 0]) {
        Ok((0, _)) => {}
        Ok((status, _)) => eprintln!("[DRIVE] {letter}: didn't take the stop command (status {status})"),
        Err(e) => eprintln!("[DRIVE] {e}"),
    }
}

/// Opens the tray, or closes it if it's open (a slot-loading or laptop drive can't).
pub fn eject(letter: char) {
    let close = state(letter) == State::TrayOpen;
    // PREVENT ALLOW MEDIUM REMOVAL, allow: a lock left by another program or Windows stops some drives.
    let _ = command(letter, [0x1e, 0, 0, 0, 0, 0]);
    // START STOP UNIT, Immed: LoEj with Start loads (closes the tray), without it ejects.
    eprintln!("[DRIVE] {letter}: {}", if close { "closing the tray" } else { "ejecting" });
    match command(letter, [0x1b, 0x01, 0, 0, if close { 0x03 } else { 0x02 }, 0]) {
        Ok((0, _)) => {}
        Ok((status, sense)) => {
            let why = if close { "can't close its tray itself (most slim drives can't): push it in" } else { "didn't eject" };
            eprintln!("[DRIVE] {letter}: {why} (status {status}, sense {:x}/{:02x}/{:02x})", sense[2] & 0x0f, sense[12], sense[13]);
        }
        Err(e) => eprintln!("[DRIVE] {e}"),
    }
}

/// A named mutex one KBluRay window holds (a drive, a log file); a crash releases it too.
pub struct Claim(*mut c_void);

// Only closed, from whichever thread drops it.
unsafe impl Send for Claim {}

impl Drop for Claim {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn claim_name(letter: char) -> String {
    format!(r"Local\KBluRay-drive-{}", letter.to_ascii_uppercase())
}

impl Claim {
    /// Claims `name` (e.g. Local\KBluRay-log-2); None if another window has it.
    pub fn new(name: &str) -> Option<Claim> {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let handle = unsafe { CreateMutexW(ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Claim(handle))
    }
}

/// Claims the drive for this window; None if another window has it.
pub fn claim(letter: char) -> Option<Claim> {
    Claim::new(&claim_name(letter))
}

/// Whether a KBluRay window has claimed the drive.
pub fn claimed(letter: char) -> bool {
    let name: Vec<u16> = claim_name(letter).encode_utf16().chain([0]).collect();
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
    !handle.is_null() && unsafe { CloseHandle(handle) } != 0
}

/// Sends a 6-byte command that moves no data; returns the SCSI status and the sense data.
fn command(letter: char, cdb6: [u8; 6]) -> Result<(u8, [u8; 32]), String> {
    let device: Vec<u16> = format!(r"\\.\{letter}:").encode_utf16().chain([0]).collect();
    let handle = unsafe { CreateFileW(device.as_ptr(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, ptr::null_mut(), OPEN_EXISTING, 0, ptr::null_mut()) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!("can't open drive {letter}:"));
    }
    let mut cdb = [0; 16];
    cdb[..6].copy_from_slice(&cdb6);
    let mut req = WithSense {
        sptd: ScsiPassThroughDirect {
            length: size_of::<ScsiPassThroughDirect>() as u16,
            cdb_length: 6,
            sense_info_length: 32,
            data_in: SCSI_IOCTL_DATA_UNSPECIFIED,
            timeout_value: 10,
            sense_info_offset: offset_of!(WithSense, sense) as u32,
            cdb,
            ..Default::default()
        },
        sense: [0; 32],
    };
    let size = size_of::<WithSense>() as u32;
    let mut returned = 0;
    let p = &raw mut req as *mut c_void;
    let ok = unsafe { DeviceIoControl(handle, IOCTL_SCSI_PASS_THROUGH_DIRECT, p, size, p, size, &mut returned, ptr::null_mut()) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return Err(format!("drive {letter}: refused the command"));
    }
    Ok((req.sptd.scsi_status, req.sense))
}

#[repr(C)]
#[derive(Default)]
struct ScsiPassThroughDirect {
    length: u16,
    scsi_status: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
    cdb_length: u8,
    sense_info_length: u8,
    data_in: u8,
    data_transfer_length: u32,
    timeout_value: u32, // seconds
    data_buffer: usize, // a pointer; none here
    sense_info_offset: u32,
    cdb: [u8; 16],
}

#[repr(C)]
struct WithSense {
    sptd: ScsiPassThroughDirect,
    sense: [u8; 32],
}

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000; // pass-through needs both, though nothing is written
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x4_D014;
const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;
const DRIVE_CDROM: u32 = 5;
const ERROR_ALREADY_EXISTS: u32 = 183;
const SYNCHRONIZE: u32 = 0x10_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, security: *mut c_void, disposition: u32, flags: u32, template: *mut c_void) -> *mut c_void;
    fn DeviceIoControl(device: *mut c_void, code: u32, input: *mut c_void, input_size: u32, output: *mut c_void, output_size: u32, returned: *mut u32, overlapped: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn CreateMutexW(security: *mut c_void, owned: i32, name: *const u16) -> *mut c_void;
    fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn GetLastError() -> u32;
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationW(root: *const u16, name: *mut u16, name_size: u32, serial: *mut u32, max_component: *mut u32, flags: *mut u32, fs_name: *mut u16, fs_name_size: u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_drives_are_stopped() {
        assert_eq!(drive_letter(r"E:\"), Some('E'));
        assert_eq!(drive_letter("f:"), Some('f'));
        assert_eq!(drive_letter("E:/"), Some('E'));
        assert_eq!(drive_letter(r"D:\Films\Film"), None);
        assert_eq!(drive_letter(r"\\server\share"), None);
        assert_eq!(drive_letter(""), None);
    }

    #[test]
    fn a_drive_is_claimed_once_until_let_go() {
        let first = claim('Q').expect("free at first");
        assert!(claimed('q') && claim('Q').is_none());
        drop(first);
        assert!(!claimed('Q') && claim('Q').is_some());
    }

    #[test]
    fn sense_codes_name_the_state() {
        assert_eq!(from_sense(2, 0x3a, 2), State::TrayOpen);
        assert_eq!(from_sense(2, 0x3a, 1), State::NoDisc);
        assert_eq!(from_sense(2, 0x3a, 0), State::NoDisc);
        assert_eq!(from_sense(2, 0x04, 1), State::Loading);
        assert_eq!(from_sense(2, 0x04, 2), State::Ready);
        assert_eq!(from_sense(6, 0x28, 0), State::Loading);
        assert_eq!(from_sense(3, 0x11, 0), State::Other("sense 3/11/00".into()));
    }

    #[test]
    fn the_request_has_the_layout_windows_expects() {
        // SCSI_PASS_THROUGH_DIRECT on 64-bit Windows: 56 bytes, the CDB at 36.
        assert_eq!(size_of::<ScsiPassThroughDirect>(), 56);
        assert_eq!(offset_of!(ScsiPassThroughDirect, cdb), 36);
    }
}
