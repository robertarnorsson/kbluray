//! The discs tried, in %LOCALAPPDATA%\KBluRay\discs.txt (kept on this PC only): one
//! line per disc and player version (date, version, status, ID, name, details), in columns.
//! FAILED says why; OPENED (video was read from it) stays once reached, with what the disc is.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Status {
    Failed,
    Opened,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Failed => "FAILED",
            Status::Opened => "OPENED",
        }
    }

    fn parse(s: &str) -> Option<Status> {
        [Status::Failed, Status::Opened].into_iter().find(|t| t.name() == s)
    }
}

/// The disc playing, and how far it has got this time.
pub struct Tried {
    pub name: String,
    pub id: String,    // libbluray's disc ID, as hex; "-" if none
    pub about: String, // what the disc is, for its OPENED line: "UHD, BD-J, AACS"
    best: Option<Status>,
}

impl Tried {
    pub fn new(name: String, disc_id: &[u8; 20], about: String) -> Tried {
        let id = if disc_id.iter().all(|&b| b == 0) { "-".into() } else { disc_id.iter().map(|b| format!("{b:02x}")).collect() };
        Tried { name: one_line(&name), id, about, best: None }
    }

    /// Video was read from the disc.
    pub fn opened(&mut self) {
        let about = self.about.clone();
        self.reached(Status::Opened, about);
    }

    /// The disc couldn't be played, for `why` (the message the window shows).
    pub fn failed(&mut self, why: &str) {
        self.reached(Status::Failed, one_line(why));
    }

    /// The file changes only when `status` is further than this run has got.
    fn reached(&mut self, status: Status, details: String) {
        if self.best.is_some_and(|b| b >= status) {
            return;
        }
        self.best = Some(status);
        let Some(path) = path() else { return };
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let line = Line { date: today(), version: env!("CARGO_PKG_VERSION").into(), status, id: self.id.clone(), name: self.name.clone(), details };
        let tmp = path.with_extension("tmp");
        // Whole, then renamed over: a crash mid-write leaves the old list.
        if let Err(e) = std::fs::write(&tmp, merge(&old, line)).and_then(|()| std::fs::rename(&tmp, &path)) {
            eprintln!("[DISC] couldn't update {}: {e}", path.display());
        }
    }
}

/// A tab or line break would split the file's line.
fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Line {
    date: String,
    version: String,
    status: Status,
    id: String,
    name: String,
    details: String,
}

/// `text` with `new` replacing the line for the same disc and version, or appended, and
/// the columns lined up again. An OPENED line stays OPENED (with its details); only its date moves on.
fn merge(text: &str, new: Line) -> String {
    let mut rows: Vec<Vec<String>> = text.lines().map(fields).filter(|f| !f.is_empty()).collect();
    let (mut status, mut details) = (new.status, if new.details.is_empty() { "-".into() } else { new.details });
    let at = rows.iter().position(|f| f.len() == 6 && f[1] == new.version && f[3] == new.id && f[4] == new.name);
    if let Some(old) = at.and_then(|i| Status::parse(&rows[i][2])).filter(|&s| s > status) {
        (status, details) = (old, rows[at.unwrap()][5].clone());
    }
    let row = vec![new.date, new.version, status.name().into(), new.id, new.name, details];
    match at {
        Some(i) => rows[i] = row,
        None => rows.push(row),
    }
    // Each column as wide as its widest field, then two spaces.
    let mut widths = [0; 5];
    for row in rows.iter().filter(|r| r.len() == 6) {
        widths.iter_mut().zip(row).for_each(|(w, f)| *w = (*w).max(f.chars().count()));
    }
    let mut out = String::new();
    for row in &rows {
        for (i, f) in row.iter().enumerate() {
            out += f;
            if i + 1 < row.len() {
                let width = if row.len() == 6 { widths[i] } else { 0 };
                out += &" ".repeat(width.saturating_sub(f.chars().count()) + 2);
            }
        }
        out.push('\n');
    }
    out
}

/// A line's fields: apart by two or more spaces (one_line leaves no field with two), or by
/// tabs in a list from before 1.0.
fn fields(line: &str) -> Vec<String> {
    let gap = if line.contains('\t') { "\t" } else { "  " };
    line.split(gap).map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect()
}

fn path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("KBluRay");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("discs.txt"))
}

/// Today's local date, as 2026-11-07.
fn today() -> String {
    let mut t = SystemTime::default();
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}-{:02}-{:02}", t.year, t.month, t.day)
}

#[repr(C)]
#[derive(Default)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(time: *mut SystemTime);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(date: &str, version: &str, status: Status, name: &str, details: &str) -> Line {
        Line { date: date.into(), version: version.into(), status, id: "ae4c".into(), name: name.into(), details: details.into() }
    }

    #[test]
    fn one_line_per_disc_and_version_and_opened_stays() {
        let text = merge("", line("2026-11-06", "1.0.0", Status::Failed, "Film", "encrypted"));
        assert_eq!(text, "2026-11-06  1.0.0  FAILED  ae4c  Film  encrypted\n");
        let text = merge(&text, line("2026-11-07", "1.0.0", Status::Opened, "Film", "BD, HDMV"));
        assert_eq!(text, "2026-11-07  1.0.0  OPENED  ae4c  Film  BD, HDMV\n");
        // Failing later: the date moves on, OPENED and its details stay.
        let text = merge(&text, line("2026-11-08", "1.0.0", Status::Failed, "Film", "read errors"));
        assert_eq!(text, "2026-11-08  1.0.0  OPENED  ae4c  Film  BD, HDMV\n");
        // A longer name widens its column on every line; a tab-separated line from before
        // 1.0 is read too, and a line that isn't a disc's stays as it is.
        let old = format!("old  line\n2026-11-01\t0.9.0\tOPENED\tae4c\tFilm\t-\n{text}");
        let text = merge(&old, line("2026-11-08", "1.1.0", Status::Failed, "Other Film", ""));
        assert_eq!(
            text,
            "old  line\n\
             2026-11-01  0.9.0  OPENED  ae4c  Film        -\n\
             2026-11-08  1.0.0  OPENED  ae4c  Film        BD, HDMV\n\
             2026-11-08  1.1.0  FAILED  ae4c  Other Film  -\n"
        );
        assert!(Status::parse("OPENED") == Some(Status::Opened) && today().len() == 10);
        let tried = Tried::new("Film\tSpecial\r\nEdition".into(), &[0; 20], String::new());
        assert_eq!((tried.name.as_str(), tried.id.as_str()), ("Film Special Edition", "-"));
        assert_eq!(one_line("This disc is encrypted (AACS):\nKBluRay can't"), "This disc is encrypted (AACS): KBluRay can't");
    }
}
