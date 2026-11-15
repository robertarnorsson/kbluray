//! The log: stdout and stderr (ours and the libraries') piped through here, kept for
//! the L view, written to kbluray.log and passed on to where they went before.
//!
//! The player logs to stderr only: started from Explorer, stdout's handle slot carries
//! the monitor to open on (STARTUPINFO flag 0x400), and println! output was lost.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};

const KEPT_LINES: usize = 1000;
/// log=debug writes MBs a minute; a film left running all night shouldn't fill the disk.
const FILE_MAX_BYTES: u64 = 64 << 20;

static LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
/// Numbers the lines: the newest is LINES_EVER - 1. Changed with LINES locked.
static LINES_EVER: AtomicU64 = AtomicU64::new(0);
static PIPES: Mutex<Vec<Pipe>> = Mutex::new(Vec::new());
static FILE: OnceLock<File> = OnceLock::new();
static PATH: OnceLock<PathBuf> = OnceLock::new();
static FILE_BYTES: AtomicU64 = AtomicU64::new(0);

/// A captured std handle. Raw handles aren't Send, so they're kept as numbers.
struct Pipe {
    std_id: u32,
    previous: usize,
    write_end: usize,
    pump: JoinHandle<()>,
}

/// Pipes stdout and stderr through the log. Call before any DLL loads: a C runtime
/// takes its handles when it starts.
pub fn capture() {
    let mut failed = None;
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("KBluRay")) {
        // The first log file no other running window has claimed.
        let n = (1..=9).find(|n| crate::drive::Claim::new(&format!(r"Local\KBluRay-log-{n}")).map(std::mem::forget).is_some()).unwrap_or(1);
        let path = PATH.get_or_init(|| dir.join(if n == 1 { "kbluray.log".into() } else { format!("kbluray-{n}.log") }));
        let _ = std::fs::create_dir_all(&dir);
        // Retried: right after the previous run, something (a virus scan?) may hold it.
        for attempt in 0..10 {
            match File::create(path) {
                Ok(file) => {
                    let _ = FILE.set(file);
                    failed = None;
                    break;
                }
                Err(e) => failed = Some(format!("[LOG] couldn't write {} (try {}): {e}", path.display(), attempt + 1)),
            }
            thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
        if unsafe { CreatePipe(&mut read, &mut write, ptr::null_mut(), 0) } == 0 {
            continue;
        }
        let (read, write_end, previous) = (read as usize, write as usize, unsafe { GetStdHandle(id) } as usize);
        unsafe { SetStdHandle(id, write) };
        if let Ok(pump) = thread::Builder::new().name("log".into()).spawn(move || pump(read, previous)) {
            PIPES.lock().unwrap().push(Pipe { std_id: id, previous, write_end, pump });
        }
    }
    if let Some(failed) = failed {
        eprintln!("{failed}"); // now in the in-window log (L) at least
    }
}

/// Puts the handles back once everything written has been passed on. Just before exit.
pub fn finish() {
    let _ = std::io::stdout().flush();
    for pipe in PIPES.lock().unwrap().drain(..) {
        unsafe {
            SetStdHandle(pipe.std_id, pipe.previous as Handle);
            CloseHandle(pipe.write_end as Handle); // the pump reads what's left, then stops
        }
        let _ = pipe.pump.join();
    }
}

/// This run's log file: kbluray.log, or kbluray-2.log and on while other windows run.
pub fn path() -> Option<PathBuf> {
    PATH.get().cloned()
}

/// Changes whenever lines come in.
pub fn revision() -> u64 {
    LINES_EVER.load(Relaxed)
}

/// The number of the oldest line kept, and one past the newest.
pub fn span() -> (u64, u64) {
    let lines = LINES.lock().unwrap();
    let total = LINES_EVER.load(Relaxed);
    (total - lines.len() as u64, total)
}

/// Up to `n` lines, oldest first, ending just before line number `end` (None: the newest).
pub fn window(end: Option<u64>, n: usize) -> Vec<String> {
    slice(&LINES.lock().unwrap(), LINES_EVER.load(Relaxed), end, n)
}

fn slice(lines: &VecDeque<String>, total: u64, end: Option<u64>, n: usize) -> Vec<String> {
    let oldest = total - lines.len() as u64;
    let stop = (end.unwrap_or(total).clamp(oldest, total) - oldest) as usize;
    lines.range(stop.saturating_sub(n)..stop).cloned().collect()
}

fn pump(read: usize, previous: usize) {
    let mut buf = [0u8; 4096];
    let mut partial = Vec::new();
    loop {
        let mut n = 0;
        if unsafe { ReadFile(read as Handle, buf.as_mut_ptr(), buf.len() as u32, &mut n, ptr::null_mut()) } == 0 || n == 0 {
            return; // the write end closed (finish)
        }
        if previous != 0 && previous != usize::MAX {
            let mut written = 0;
            unsafe { WriteFile(previous as Handle, buf.as_ptr(), n, &mut written, ptr::null_mut()) };
        }
        partial.extend_from_slice(&buf[..n as usize]);
        let mut lines = LINES.lock().unwrap();
        // Whole lines only, under the lock: stdout's and stderr's don't get mixed up.
        if let (Some(mut file), Some(end)) = (FILE.get(), partial.iter().rposition(|&b| b == b'\n')) {
            let written = FILE_BYTES.fetch_add(end as u64 + 1, Relaxed);
            if written + (end as u64) < FILE_MAX_BYTES {
                let _ = file.write_all(&partial[..=end]);
            } else if written <= FILE_MAX_BYTES {
                let _ = file.write_all(b"[LOG] the file stops here, at 64 MB\n");
            }
        }
        LINES_EVER.fetch_add(take_lines(&mut partial, &mut lines), Relaxed);
    }
}

/// Moves `partial`'s complete lines to `lines` (empty ones dropped: Java ends each of
/// its lines with one), keeping the last KEPT_LINES. Returns how many were added.
fn take_lines(partial: &mut Vec<u8>, lines: &mut VecDeque<String>) -> u64 {
    let mut added = 0;
    while let Some(end) = partial.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = partial.drain(..=end).collect();
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        lines.push_back(line);
        added += 1;
        if lines.len() > KEPT_LINES {
            lines.pop_front();
        }
    }
    added
}

type Handle = *mut c_void;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreatePipe(read: *mut Handle, write: *mut Handle, security: *mut c_void, size: u32) -> i32;
    fn GetStdHandle(id: u32) -> Handle;
    fn SetStdHandle(id: u32, handle: Handle) -> i32;
    fn ReadFile(file: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn WriteFile(file: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_split_kept_whole_and_capped() {
        let mut lines = VecDeque::new();
        let mut partial = b"[VIDEO] 23.98 fps\r\n\r\n[AUDIO] tra".to_vec();
        assert_eq!(take_lines(&mut partial, &mut lines), 1);
        assert_eq!(lines, ["[VIDEO] 23.98 fps"]);
        assert_eq!(partial, b"[AUDIO] tra"); // waits for the rest of its line
        partial.extend_from_slice(b"ck\n");
        take_lines(&mut partial, &mut lines);
        assert_eq!(lines.back().unwrap(), "[AUDIO] track");
        for i in 0..KEPT_LINES {
            partial.extend_from_slice(format!("{i}\n").as_bytes());
        }
        take_lines(&mut partial, &mut lines);
        assert_eq!(lines.len(), KEPT_LINES);
        assert_eq!(lines.front().unwrap(), "0");
    }

    #[test]
    fn a_window_ends_where_asked_within_what_is_kept() {
        // Lines 10..15 kept of 15 so far.
        let lines: VecDeque<String> = (10..15).map(|i| i.to_string()).collect();
        assert_eq!(slice(&lines, 15, None, 2), ["13", "14"]);
        assert_eq!(slice(&lines, 15, Some(13), 2), ["11", "12"]);
        assert_eq!(slice(&lines, 15, Some(12), 9), ["10", "11"]);
        assert_eq!(slice(&lines, 15, Some(3), 2), Vec::<String>::new()); // scrolled past what's kept
    }
}
