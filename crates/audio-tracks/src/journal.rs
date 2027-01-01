//! `take.journal`: one JSON object per line, appended by the disk thread, read back by repair.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use studiocraft_media::message::Message;

/// The journal's file name in a take's folder.
pub const FILE_NAME: &str = "take.journal";

/// The largest journal that is read back whole. A sync line lists only the tracks whose files
/// grew, by track number, so a take of [`crate::MAX_TRACKS`] tracks writes about 1 KiB every
/// 5 seconds: about 17 MiB a day, so the limit covers a take of about two weeks.
pub const MAX_BYTES: u64 = 256 << 20;

/// The version in the `Start` line of a journal without a `Rename` line.
pub const BASE_VERSION: u32 = 1;

/// The version in the `Start` line of a journal with a `Rename` line, and the newest one this
/// build reads. Journals written before version 2 can hold a `Rename` line and name version 1.
pub const VERSION: u32 = 2;

/// How a `Start` line begins, up to its version.
const START: &str = "{\"start\":{\"version\":";

/// Bytes from the end of the journal that [`ended`] reads.
const TAIL_BYTES: u64 = 64 << 10;

/// One line of the journal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line {
    /// The take began; the files are 32-bit float WAV at this rate and channel count.
    ///
    /// `anchor` names the timeline the files are placed on: `recording`, `stream`, or `none` when
    /// the take follows no output. Take frame 0 is `offset_frames` frames into that timeline, at
    /// `origin_tick` on the studio's clock (none when frame 0 is the first block the take got).
    /// Each file's `bext` time reference is `offset_frames` plus the file's `first_frame`.
    /// `started_unix_ms` is the wall-clock time of take frame 0, when known. `session` is true
    /// when the take made its own folder and writes a session file there (false in journals
    /// written before it). `version` is [`BASE_VERSION`] until the first `Rename` line, and
    /// [`VERSION`] from then on.
    Start {
        version: u32,
        sample_rate: u32,
        channels: u16,
        anchor: String,
        origin_tick: Option<i64>,
        offset_frames: u64,
        started_unix_ms: Option<i64>,
        #[serde(default)]
        session: bool,
    },
    /// A track's file was opened. `first_frame` is the take frame its first sample is at.
    /// `program` is true for the program mix's track (false in journals written before it).
    File {
        track: usize,
        name: String,
        file: String,
        segment: u32,
        first_frame: u64,
        #[serde(default)]
        program: bool,
    },
    /// A marker set during the take ([`crate::TakeMarkers`]), at take frame `at`. `number` is its
    /// number in the take, from 1, which a `Rename` line names (none in journals written before
    /// it).
    Marker {
        at: u64,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<u64>,
    },
    /// The take's marker `number` was renamed to `name`. A later rename of the same marker wins.
    Rename { number: u64, name: String },
    /// After a sync: frames each track's current file held on disk, for the tracks whose files
    /// grew since the last sync.
    Sync { tracks: Vec<(usize, u64)> },
    /// Audio lost before the disk; the track's file holds silence there.
    Dropout { track: usize, at: u64, frames: u64 },
    /// Frames of lost audio that have no `Dropout` line, because the list of dropouts waiting for
    /// the disk thread was full.
    Unlisted { frames: u64 },
    /// The track's files are cut back to take frame `frames`, the take's end time: a part that
    /// starts there or later is removed and the part holding it is shortened. Written before the
    /// files are changed, so repair can finish a cut that was cut short.
    Cut { track: usize, frames: u64 },
    /// The take stopped early.
    Stop { reason: String },
    /// Files repaired after the take ended without its last line, with the frames each holds.
    Repaired { files: Vec<(String, u64)> },
    /// The take ended and every file is complete.
    End { frames: u64 },
}

/// An open journal.
pub struct Journal {
    file: File,
    /// The length of the lines written whole: a write that fails is cut back to it.
    len: u64,
    /// The `Start` line has the version for a `Rename` line, or the journal has no such line to
    /// change ([`Journal::write_version`]).
    versioned: bool,
    /// Bytes after which the next write fails, for the tests of a write cut short.
    #[cfg(test)]
    fail_after: Option<usize>,
}

impl Journal {
    fn new(file: File, len: u64) -> Journal {
        Journal {
            file,
            len,
            versioned: false,
            #[cfg(test)]
            fail_after: None,
        }
    }

    /// Create the journal in `dir`, locked until it is released or closed. [`Journal::open_idle`]
    /// skips a locked journal, so repair never touches a take that is still being written.
    pub fn create(dir: &Path) -> std::io::Result<Journal> {
        // Write access, not append: cutting back a failed write sets the length, which needs it
        // on Windows.
        let file = OpenOptions::new().create_new(true).read(true).write(true).open(dir.join(FILE_NAME))?;
        file.lock()?;
        Ok(Journal::new(file, 0))
    }

    /// Open the journal in `dir` to append to it, with its lines, locked while it is open. `None`
    /// when another journal handle holds the lock: the take is still being written or repaired.
    /// A last line cut short by a crash is removed, so the lines appended next read back. A
    /// journal that is a link, or that has more than one name (hard link), is refused.
    pub fn open_idle(dir: &Path) -> std::io::Result<Option<(Journal, Vec<Line>)>> {
        let path = dir.join(FILE_NAME);
        let file = crate::open::no_follow(OpenOptions::new().read(true).write(true), &path)?;
        crate::open::one_name(&file, &path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        // The journal unlocks the file when it closes, an error below included.
        let mut j = Journal::new(file, 0);
        // Read through the locked handle: on Windows another handle cannot read a locked file.
        let bytes = read_bounded(&mut j.file)?;
        let (lines, cut) = parse(&bytes)?;
        let whole = whole_len(&bytes);
        if cut {
            j.file.set_len(whole as u64)?;
        }
        j.len = j.file.seek(SeekFrom::End(0))?;
        if !cut && whole < bytes.len() {
            // The last line read but has no newline: end it so the next line starts on its own.
            j.file.write_all(b"\n")?;
            j.len += 1;
        }
        Ok(Some((j, lines)))
    }

    /// Append `line`. It reaches the disk with the next [`Journal::sync`]. A write that fails
    /// part way, as on a full disk, is cut back, so the journal holds only whole lines and the
    /// next line starts on its own. The first `Rename` line changes the version in the `Start` line
    /// to [`VERSION`] once the line has been appended.
    pub fn write(&mut self, line: &Line) -> std::io::Result<()> {
        let mut text = serde_json::to_string(line).map_err(std::io::Error::other)?;
        text.push('\n');
        match self.write_bytes(text.as_bytes()).and_then(|()| {
            if matches!(line, Line::Rename { .. }) {
                self.write_version()?;
            }
            Ok(())
        }) {
            Ok(()) => {
                self.len += text.len() as u64;
                Ok(())
            }
            Err(e) => {
                // The cut is best effort: the error that stopped the write is the one reported.
                let _ = self.file.set_len(self.len);
                Err(e)
            }
        }
    }

    /// Change the version in the journal's `Start` line from [`BASE_VERSION`] to [`VERSION`], in
    /// place. A journal that does not begin with a `Start` line of that version is not changed.
    fn write_version(&mut self) -> std::io::Result<()> {
        // One digit takes the place of the other, so the line keeps its length.
        const { assert!(BASE_VERSION < 10 && VERSION < 10) };
        if self.versioned {
            return Ok(());
        }
        let base = format!("{START}{BASE_VERSION},");
        let mut begins = Vec::with_capacity(base.len());
        self.file.seek(SeekFrom::Start(0))?;
        (&mut self.file).take(base.len() as u64).read_to_end(&mut begins)?;
        if begins == base.as_bytes() {
            self.file.seek(SeekFrom::Start(START.len() as u64))?;
            self.file.write_all(VERSION.to_string().as_bytes())?;
        }
        self.versioned = true;
        Ok(())
    }

    /// Write `bytes` after the lines written whole, wherever the last read or write left the file's
    /// position.
    fn write_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(self.len))?;
        #[cfg(test)]
        if let Some(n) = self.fail_after.take() {
            self.file.write_all(bytes.get(..n.min(bytes.len())).unwrap_or_default())?;
            return Err(std::io::Error::new(std::io::ErrorKind::StorageFull, "no space left on the disk"));
        }
        self.file.write_all(bytes)
    }

    pub fn sync(&mut self) -> std::io::Result<()> {
        self.file.sync_data()
    }

    /// Release the lock once the `End` line is on the disk. Repair leaves a take that ended alone,
    /// and on Windows a locked journal cannot be read through another handle, so [`read`] and
    /// [`ended`] answer for the take while this handle is still open.
    pub fn release(&mut self) -> std::io::Result<()> {
        self.file.unlock()
    }

    /// Another handle to the journal's open file, as a child process started while the journal is
    /// open has, for tests.
    #[cfg(test)]
    pub(crate) fn file_copy(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }
}

/// Closing a journal unlocks it first. On Linux and macOS the lock is held by the open file, which a
/// child process started on another thread shares until it runs its program, so closing the handle
/// alone can leave the take locked after the journal is closed.
impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The lines of the journal in `dir`. A last line cut short by a crash is left out; other lines
/// that do not read are an error, and so is a journal that is a link or that names a version newer
/// than [`VERSION`].
pub fn read(dir: &Path) -> std::io::Result<Vec<Line>> {
    parse(&read_bounded(&mut crate::open::no_follow(OpenOptions::new().read(true), &dir.join(FILE_NAME))?)?).map(|(lines, _)| lines)
}

/// Whether the journal in `dir` ends with its `End` line, read from its last 64 KiB only, so a
/// journal of any length is answered without reading it whole.
pub fn ended(dir: &Path) -> std::io::Result<bool> {
    let mut file = crate::open::no_follow(OpenOptions::new().read(true), &dir.join(FILE_NAME))?;
    let len = file.metadata()?.len();
    let from = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::with_capacity((len - from) as usize);
    (&mut file).take(TAIL_BYTES).read_to_end(&mut tail)?;
    let last = tail.split(|&b| b == b'\n').rev().find(|l| !l.iter().all(u8::is_ascii_whitespace));
    Ok(last.and_then(|l| serde_json::from_slice::<Line>(l).ok()).is_some_and(|l| matches!(l, Line::End { .. })))
}

/// The bytes of `file` from its start, or an error when it holds more than [`MAX_BYTES`]. The size
/// is checked before anything is read, and the read stops at the limit if the file grows.
fn read_bounded(file: &mut File) -> std::io::Result<Vec<u8>> {
    let too_big = || std::io::Error::new(std::io::ErrorKind::InvalidData, format!("journal is larger than {MAX_BYTES} bytes"));
    let len = file.metadata()?.len();
    if len > MAX_BYTES {
        return Err(too_big());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    (&mut *file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_big());
    }
    Ok(bytes)
}

/// The length of the newline-terminated part of `bytes`.
fn whole_len(bytes: &[u8]) -> usize {
    bytes.iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1)
}

/// A journal written with a version this build does not understand.
#[derive(Debug)]
pub struct NewerVersion(u64);

impl NewerVersion {
    pub fn message(&self) -> Message {
        studiocraft_media::message!(
            "the journal was written by a newer StudioCraft (journal version {version}, this build reads up to {supported})",
            version = self.0,
            supported = VERSION
        )
    }
}

impl std::fmt::Display for NewerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message().fmt(f)
    }
}

impl std::error::Error for NewerVersion {}

/// An error when `first`, a journal's first line, is a `Start` line with a version newer than
/// [`VERSION`]. Only the version is read, so a newer line whose other fields do not read gives this
/// error too.
pub(crate) fn check_version(first: &[u8]) -> std::io::Result<()> {
    #[derive(Deserialize)]
    struct First {
        start: Start,
    }
    #[derive(Deserialize)]
    struct Start {
        version: u64,
    }
    match serde_json::from_slice::<First>(first) {
        Ok(First { start: Start { version } }) if version > u64::from(VERSION) => {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidData, NewerVersion(version)))
        }
        _ => Ok(()),
    }
}

/// The lines in `bytes`, and whether the part after the last newline was left out because it
/// does not read, as when a crash cuts a line short, inside a character or not. The version is
/// checked before any other line is read.
fn parse(bytes: &[u8]) -> std::io::Result<(Vec<Line>, bool)> {
    let invalid = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    if let Some(first) = bytes.split(|&b| b == b'\n').find(|l| !l.iter().all(u8::is_ascii_whitespace)) {
        check_version(first)?;
    }
    let whole = whole_len(bytes);
    let text = std::str::from_utf8(&bytes[..whole]).map_err(|e| invalid(format!("journal: {e}")))?;
    let mut lines = Vec::new();
    for (n, l) in text.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        lines.push(serde_json::from_str::<Line>(l).map_err(|e| invalid(format!("journal line {}: {e}", n + 1)))?);
    }
    let tail = &bytes[whole..];
    if tail.iter().all(u8::is_ascii_whitespace) {
        return Ok((lines, false));
    }
    match std::str::from_utf8(tail).ok().and_then(|t| serde_json::from_str::<Line>(t).ok()) {
        Some(line) => {
            lines.push(line);
            Ok((lines, false))
        }
        None => Ok((lines, true)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("studiocraft-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_write_cut_short_by_a_full_disk_leaves_only_whole_lines() {
        let dir = scratch("cut-write");
        let mut j = Journal::create(&dir).unwrap();
        j.write(&Line::Dropout { track: 0, at: 0, frames: 1 }).unwrap();
        // The disk takes 10 bytes of the next line, then is full.
        j.fail_after = Some(10);
        assert!(j.write(&Line::Sync { tracks: vec![(0, 1024)] }).is_err());
        j.write(&Line::Stop { reason: "the disk is full".into() }).unwrap();
        drop(j);
        let lines = read(&dir).unwrap();
        assert_eq!(lines, [Line::Dropout { track: 0, at: 0, frames: 1 }, Line::Stop { reason: "the disk is full".into() }]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whether_a_journal_ended_is_read_from_its_end_alone() {
        let dir = scratch("ended");
        let mut j = Journal::create(&dir).unwrap();
        // Lines well past the part that is read.
        for n in 0..4_000 {
            j.write(&Line::Sync { tracks: vec![(0, n), (1, n)] }).unwrap();
        }
        // On Windows a journal is read through another handle only once its lock is off.
        drop(j);
        assert!(!ended(&dir).unwrap());
        let (mut j, _) = Journal::open_idle(&dir).unwrap().unwrap();
        j.write(&Line::End { frames: 4_000 }).unwrap();
        drop(j);
        assert!(std::fs::metadata(dir.join(FILE_NAME)).unwrap().len() > TAIL_BYTES);
        assert!(ended(&dir).unwrap());
        // A journal past the limit for reading it whole still answers.
        let f = OpenOptions::new().write(true).open(dir.join(FILE_NAME)).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        drop(f);
        assert!(!ended(&dir).unwrap(), "a journal that ends in zeros did not end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_journal_with_another_name_is_not_opened_for_repair() {
        let dir = scratch("hard-link");
        let take = dir.join("take");
        std::fs::create_dir_all(&take).unwrap();
        // A last line cut short, which opening for repair would remove.
        let text = b"{\"stop\":{\"reason\":\"x\"}}\n{\"st";
        std::fs::write(dir.join("elsewhere"), text).unwrap();
        std::fs::hard_link(dir.join("elsewhere"), take.join(FILE_NAME)).unwrap();
        let err = Journal::open_idle(&take).err().unwrap_or_else(|| panic!("a journal with two names was opened"));
        assert!(err.to_string().contains("2 names"), "{err}");
        assert_eq!(std::fs::read(dir.join("elsewhere")).unwrap(), text, "the other name's file is unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_line_without_a_number_still_reads() {
        let old: Line = serde_json::from_str(r#"{"marker":{"at":5,"name":"Goal"}}"#).unwrap();
        assert_eq!(old, Line::Marker { at: 5, name: "Goal".into(), number: None });
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"marker":{"at":5,"name":"Goal"}}"#, "a marker without a number is written as before");
        let line = Line::Marker { at: 5, name: "Goal".into(), number: Some(3) };
        assert_eq!(serde_json::to_string(&line).unwrap(), r#"{"marker":{"at":5,"name":"Goal","number":3}}"#);
        let rename = Line::Rename { number: 3, name: "Kickoff".into() };
        assert_eq!(serde_json::to_string(&rename).unwrap(), r#"{"rename":{"number":3,"name":"Kickoff"}}"#);
        assert_eq!(serde_json::from_str::<Line>(r#"{"rename":{"number":3,"name":"Kickoff"}}"#).unwrap(), rename);
    }

    fn start(version: u32) -> Line {
        Line::Start {
            version,
            sample_rate: 48_000,
            channels: 2,
            anchor: "none".into(),
            origin_tick: None,
            offset_frames: 0,
            started_unix_ms: None,
            session: true,
        }
    }

    #[test]
    fn a_rename_changes_the_version_in_the_start_line_and_no_other_line() {
        let dir = scratch("version");
        let marker = Line::Marker { at: 5, name: "Goal".into(), number: Some(1) };
        let rename = |name: &str| Line::Rename { number: 1, name: name.into() };
        let mut j = Journal::create(&dir).unwrap();
        j.write(&start(1)).unwrap();
        j.write(&marker).unwrap();
        j.release().unwrap();
        assert_eq!(read(&dir).unwrap(), [start(1), marker.clone()], "a journal without a rename keeps version 1");
        // An interrupted first rename leaves both the journal version and complete lines intact.
        j.fail_after = Some(3);
        assert!(j.write(&rename("Lost")).is_err());
        assert_eq!(read(&dir).unwrap(), [start(1), marker.clone()], "a failed first rename keeps version 1");
        j.write(&rename("Kickoff")).unwrap();
        j.write(&rename("Opening goal")).unwrap();
        // A version change that fails leaves the file's position in the start line.
        j.file.seek(SeekFrom::Start(START.len() as u64)).unwrap();
        j.write(&Line::End { frames: 9 }).unwrap();
        drop(j);
        let want = [start(2), marker, rename("Kickoff"), rename("Opening goal"), Line::End { frames: 9 }];
        assert_eq!(read(&dir).unwrap(), want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_version_1_journal_with_a_rename_still_reads() {
        let text = |lines: &[Line]| lines.iter().map(|l| serde_json::to_string(l).unwrap() + "\n").collect::<String>();
        let lines = [start(1), Line::Rename { number: 1, name: "Kickoff".into() }];
        assert_eq!(parse(text(&lines).as_bytes()).unwrap(), (lines.to_vec(), false));
    }

    #[test]
    fn a_journal_of_a_newer_version_is_refused_and_left_as_it_is() {
        let dir = scratch("newer");
        // The start line has a field of another type, the next line is unknown and the last one is
        // cut short: the version is what the error names.
        let text = "{\"start\":{\"version\":3,\"channels\":\"stereo\"}}\n{\"mood\":{\"at\":1}}\n{\"en";
        std::fs::write(dir.join(FILE_NAME), text).unwrap();
        let want = "the journal was written by a newer StudioCraft (journal version 3, this build reads up to 2)";
        assert_eq!(read(&dir).unwrap_err().to_string(), want);
        assert_eq!(Journal::open_idle(&dir).err().map(|e| e.to_string()).as_deref(), Some(want));
        assert_eq!(std::fs::read_to_string(dir.join(FILE_NAME)).unwrap(), text, "the line cut short is not removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_released_journal_reads_while_its_handle_is_open() {
        let dir = scratch("released");
        let mut j = Journal::create(&dir).unwrap();
        j.write(&Line::End { frames: 0 }).unwrap();
        j.sync().unwrap();
        j.release().unwrap();
        assert_eq!(read(&dir).unwrap(), [Line::End { frames: 0 }]);
        assert!(ended(&dir).unwrap());
        assert!(Journal::open_idle(&dir).unwrap().is_some(), "the lock is off");
        drop(j);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_journal_is_unlocked_while_a_copy_of_its_file_is_open() {
        // A copy of the handle stands in for a child process started while the journal was open,
        // which shares the open file until it runs its program.
        let dir = scratch("closed-copy");
        let j = Journal::create(&dir).unwrap();
        let copy = j.file_copy().unwrap();
        drop(j);
        let (j, _) = Journal::open_idle(&dir).unwrap().unwrap_or_else(|| panic!("the closed journal is still locked"));
        let again = j.file_copy().unwrap();
        drop(j);
        assert!(Journal::open_idle(&dir).unwrap().is_some(), "the journal open_idle gave is unlocked when it closes");
        drop((copy, again));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
