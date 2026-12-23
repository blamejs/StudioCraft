//! Writing a file again only when nobody else wrote it since it was read.
//!
//! [`replace_unchanged`] stages the new bytes beside the file as [`craft_atomic::atomic_write`]
//! does and reads the file once more. When it still holds the bytes it was read with, the staged
//! file takes its name in a way that keeps the file it replaces: Linux and macOS exchange the two
//! names in one step, and Windows moves the replaced file to a name of its own (`ReplaceFile`
//! with a backup name). The replaced file is then read. When it does not hold the bytes that were
//! read before, another app saved in the meantime: that save gets its name back, and the call is
//! an error.
//!
//! On Windows the file is also held open from the last read until the replaced file was read, so
//! that no app can write in it. An app that has it open for writing already makes the call an
//! error.
//!
//! What this does not detect or prevent:
//!
//! - On Linux and macOS, an app that opened the file earlier and writes in it after the replaced
//!   file was read writes to the replaced file, which is removed.
//! - On a volume that cannot exchange two names (many network and FAT volumes), a save between
//!   the last read and the rename is replaced.
//! - Saves are told apart by their bytes, since a file's number changes with its name on some
//!   volumes. While a save is put back, a further save that holds the bytes of the new file or of
//!   the save before it is taken for that file.
//! - Two files of the same length cannot be told apart when one of them cannot be read or when they
//!   are larger than 256 MiB. The save that was put back last then keeps the name, though the other
//!   file can be a later save, and the error names the other file.
//! - While another app's save is found and put back, the name holds the new bytes for a moment.
//! - On Windows, the name does not exist for a moment between the two moves.
//! - After a crash or power loss in the middle, the replaced file can remain beside the new one
//!   under its temporary name, and on Windows the file can be missing under its own name.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result};
use std::path::{Path, PathBuf};

use craft_atomic::{AtomicFs, NewFilePermissions, RealFs, RenameRetry, retry_rename};

/// Open the file at `path` to read what [`replace_unchanged`] replaces. A link and anything that
/// is not a file are refused, a named pipe without waiting for its other end.
pub fn open(path: &Path) -> Result<File> {
    crate::open::no_follow(OpenOptions::new().read(true), path)
}

/// Replace the file `path`, read as `was`, with `bytes`, unless it no longer holds `was`. A
/// changed file is left or put back as it is, and the error says it changed. The module
/// documentation says which changes are not found. When another app's save cannot be put back,
/// the error names the file that holds it.
pub fn replace_unchanged(path: &Path, was: &[u8], bytes: &[u8]) -> Result<()> {
    replace_with(path, was, bytes, &put_in_place)
}

/// Why a file was not put in another's place. `left` is the name the other file has now, when it
/// lost its own name and could not get it back.
struct NotPlaced {
    error: Error,
    left: Option<PathBuf>,
}

impl From<Error> for NotPlaced {
    fn from(error: Error) -> Self {
        NotPlaced { error, left: None }
    }
}

/// The name the replaced file has now, or why it was not replaced.
type Placed = std::result::Result<PathBuf, NotPlaced>;

/// Gives its first file the name of its second and returns the name the second has now. An error
/// of the kind [`ErrorKind::Unsupported`] means the volume cannot do this, and neither file moved.
type Place<'a> = &'a dyn Fn(&Path, &Path) -> Placed;

/// [`replace_unchanged`], with `place` putting files in place.
fn replace_with(path: &Path, was: &[u8], bytes: &[u8], place: Place<'_>) -> Result<()> {
    let fs = Unchanged { path, was, bytes, place, kept: RefCell::new(None) };
    let done = craft_atomic::atomic_write_custom(&fs, RenameRetry::platform(), path, bytes);
    match fs.kept.into_inner() {
        Some(e) => Err(Error::other(e)),
        None => done,
    }
}

/// Open the file at `path` to read it. On Windows no app can open it for writing until it is
/// closed again, while renaming and replacing it stay possible, and the open fails when an app
/// has it open for writing.
fn hold(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_DELETE
        options.share_mode(0x1 | 0x4);
    }
    crate::open::no_follow(&mut options, path)
}

/// Whether `file`, not read yet, holds exactly `was`, read a part at a time.
fn has(file: &File, mut was: &[u8]) -> Result<bool> {
    let mut file = BufReader::new(file);
    loop {
        let part = file.fill_buf()?;
        let n = part.len();
        if n == 0 {
            return Ok(was.is_empty());
        }
        let Some(rest) = was.strip_prefix(part) else { return Ok(false) };
        was = rest;
        file.consume(n);
    }
}

/// Whether `path` names a file of `len` bytes, and not a link. This does not open the file, so it
/// also tells a file apart that is large or may not be read.
fn has_size(path: &Path, len: u64) -> Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(meta.is_file() && meta.len() == len)
}

/// The file at `path`, open as [`hold`] opens it, when it holds exactly `was`, and `None` when it
/// does not. A file that an app on Windows has open for writing does not, since that app is saving
/// it. A file that cannot be read is an error: what it holds is not known.
fn holding(path: &Path, was: &[u8]) -> Result<Option<File>> {
    if !has_size(path, u64::try_from(was.len()).unwrap_or(u64::MAX))? {
        return Ok(None);
    }
    let file = match hold(path) {
        #[cfg(windows)]
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => return Ok(None),
        file => file?,
    };
    Ok(has(&file, was)?.then_some(file))
}

/// Give the file `put` the name `path`, and return the name the file at `path` has now.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn put_in_place(put: &Path, path: &Path) -> Placed {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, put, CWD, path, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(put.to_path_buf()),
        Err(e) if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&e) => Err(Error::from(ErrorKind::Unsupported).into()),
        Err(e) => Err(Error::from(e).into()),
    }
}

/// Give the file `put` the name `path`, and return the name the file at `path` has now.
#[cfg(windows)]
fn put_in_place(put: &Path, path: &Path) -> Placed {
    use winsafe::co::REPLACEFILE;
    let out = path.with_file_name(craft_atomic::temp_name(&path.file_name().unwrap_or_default().to_string_lossy()));
    // The attributes and access rights of the replaced file are taken over where possible.
    let flags = REPLACEFILE::IGNORE_MERGE_ERRORS | REPLACEFILE::IGNORE_ACL_ERRORS;
    let Err(e) = winsafe::ReplaceFile(&system_name(path)?, &system_name(put)?, Some(&system_name(&out)?), flags) else {
        return Ok(out);
    };
    let error = match e.raw() {
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_CALL_NOT_IMPLEMENTED
        1 | 50 | 120 => Error::from(ErrorKind::Unsupported),
        code => Error::from_raw_os_error(code.cast_signed()),
    };
    if std::fs::symlink_metadata(&out).is_err() {
        return Err(error.into());
    }
    // The replaced file has moved and the new one did not take its name
    // (ERROR_UNABLE_TO_MOVE_REPLACEMENT_2). `MoveFile` does not replace a file another app has
    // saved there since.
    let back = winsafe::MoveFile(&system_name(&out)?, &system_name(path)?);
    // Not `Unsupported`, nor an error that is tried again: the files have moved.
    Err(NotPlaced { error: Error::other(error), left: back.is_err().then_some(out) })
}

/// The error of a file that another app has open in a way that rules out the call.
#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;

/// Give the file `put` the name `path` with two moves, and return the name the file at `path` has
/// now. Neither move replaces a file.
#[cfg(windows)]
fn move_in_place(put: &Path, path: &Path) -> Placed {
    let failed = |e: winsafe::co::ERROR| Error::from_raw_os_error(e.raw().cast_signed());
    let out = path.with_file_name(craft_atomic::temp_name(&path.file_name().unwrap_or_default().to_string_lossy()));
    let (put_name, path_name, out_name) = (system_name(put)?, system_name(path)?, system_name(&out)?);
    winsafe::MoveFile(&path_name, &out_name).map_err(failed)?;
    let Err(e) = winsafe::MoveFile(&put_name, &path_name) else { return Ok(out) };
    let back = winsafe::MoveFile(&out_name, &path_name);
    Err(NotPlaced { error: failed(e), left: back.is_err().then_some(out) })
}

/// Give the file `put` the name `path`, and return the name the file at `path` has now.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple", windows)))]
fn put_in_place(_: &Path, _: &Path) -> Placed {
    Err(Error::from(ErrorKind::Unsupported).into())
}

/// `path` as `ReplaceFile` takes it, in the form without a length limit when its folder has one.
#[cfg(windows)]
fn system_name(path: &Path) -> Result<String> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    // A name that is not valid Unicode cannot be handed over.
    dir.join(path.file_name().unwrap_or_default()).into_os_string().into_string().map_err(|_| Error::from(ErrorKind::Unsupported))
}

/// [`RealFs`], except that the rename over `path` replaces it only when it still holds `was`.
struct Unchanged<'a> {
    path: &'a Path,
    was: &'a [u8],
    bytes: &'a [u8],
    place: Place<'a>,
    /// Set when a file stays under a temporary name: the message that names it. The files beside
    /// `path` are then left as they are.
    kept: RefCell<Option<String>>,
}

impl Unchanged<'_> {
    fn changed(&self) -> Error {
        Error::other(format!("{} changed after it was read", self.path.display()))
    }

    /// Note that a file stays under a temporary name, as `message` says after the file's path.
    fn keep(&self, message: &str) -> Error {
        let text = format!("{} {message}", self.path.display());
        self.kept.replace(Some(text.clone()));
        Error::other(text)
    }

    /// Note that a save was put back and replaced `out`, and that because of `error` it is not known
    /// whether `out` is a later save.
    fn not_compared(&self, out: &Path, error: &Error) -> Error {
        self.keep(&format!(
            "changed after it was read, and whether it was saved more than once could not be checked ({error}): the other file is now named {}",
            out.display()
        ))
    }

    /// [`Unchanged::place`], tried again while another process holds a file for a moment.
    fn place_again(&self, put: &Path, path: &Path) -> Placed {
        let mut out = PathBuf::new();
        let mut left = None;
        let placed = retry_rename(RenameRetry::platform(), || {
            (self.place)(put, path).map(|o| out = o).map_err(|e| {
                left = e.left;
                e.error
            })
        });
        #[cfg(windows)]
        if left.is_none() && placed.as_ref().is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)) {
            // `ReplaceFile` does not take a file that an app still has open for writing.
            return move_in_place(put, path);
        }
        placed.map(|()| out).map_err(|error| NotPlaced { error, left })
    }

    /// Put `saved`, which another app saved at `path` before the new bytes got that name, back.
    /// Each exchange shows whether yet another save came in between: that one is then the file to
    /// put back. When that cannot be told, the file that was put back keeps the name.
    fn put_back(&self, saved: &Path, path: &Path) -> Error {
        let mut put = saved.to_path_buf();
        // What `path` holds when no app has saved it since; the first time, the new bytes.
        let mut there: Option<Save> = None;
        for _ in 0..MAX_PUT_BACK {
            let putting = Save::at(&put);
            let out = match self.place_again(&put, path) {
                Ok(out) => out,
                Err(NotPlaced { error, left }) => {
                    let left = left.map(|l| format!(", and the file that had its name {}", l.display())).unwrap_or_default();
                    return self.keep(&format!(
                        "changed after it was read, and the changed file could not get its name back ({error}): it is now named {}{left}",
                        put.display()
                    ));
                }
            };
            if let Some(earlier) = &there {
                match earlier.is_in(&out) {
                    Ok(true) => {
                        return self.keep(&format!("was saved more than once after it was read: an earlier save is now named {}", out.display()));
                    }
                    Ok(false) => {}
                    Err(e) => return self.not_compared(&out, &e),
                }
            } else {
                match holding(&out, self.bytes) {
                    Ok(Some(ours)) => {
                        let _ = remove(&out);
                        drop(ours);
                        return self.changed();
                    }
                    Ok(None) => {}
                    Err(e) => return self.not_compared(&out, &e),
                }
            }
            // `out` is a later save than the one that has just got its name back.
            there = match putting {
                Ok(putting) => Some(putting),
                Err(e) => return self.not_compared(&out, &e),
            };
            put = out;
        }
        self.keep(&format!("was saved more than once after it was read: another save is now named {}", put.display()))
    }
}

/// How often a save is put back while an app goes on saving the file.
const MAX_PUT_BACK: usize = 8;

/// The most bytes of a file that are read to tell it from another save: the largest session file. A
/// timeline that can be renamed is smaller.
const MAX_COMPARED_BYTES: u64 = craft_scraft_format::MAX_SESSION_BYTES;

/// What tells a save apart from others. An open file would keep Windows from giving it another name
/// in one step, so the file is not held.
struct Save {
    len: u64,
    /// An error when the file could not be read or is too large.
    digest: Result<Digest>,
}

impl Save {
    /// The save that the file at `path` holds.
    fn at(path: &Path) -> Result<Self> {
        let digest = digest(path);
        let len = match &digest {
            Ok(digest) => digest.len,
            Err(_) => std::fs::symlink_metadata(path)?.len(),
        };
        Ok(Save { len, digest })
    }

    /// Whether the file at `path` holds this save. A file of another length does not, and is not
    /// read.
    fn is_in(&self, path: &Path) -> Result<bool> {
        if !has_size(path, self.len)? {
            return Ok(false);
        }
        match &self.digest {
            Ok(own) => Ok(digest(path)? == *own),
            Err(e) => Err(Error::new(e.kind(), e.to_string())),
        }
    }
}

/// The length and SHA-256 of a file.
#[derive(Debug, PartialEq, Eq)]
struct Digest {
    len: u64,
    sha256: [u8; 32],
}

/// The [`Digest`] of the file at `path`. A file larger than [`MAX_COMPARED_BYTES`] is an error.
fn digest(path: &Path) -> Result<Digest> {
    let file = open(path)?;
    if file.metadata()?.len() > MAX_COMPARED_BYTES {
        return Err(too_large(MAX_COMPARED_BYTES));
    }
    digest_of(file, MAX_COMPARED_BYTES)
}

/// The [`Digest`] of what `file` holds, read a part at a time. More than `limit` bytes are an
/// error, also when the file grows while it is read.
fn digest_of(file: impl Read, limit: u64) -> Result<Digest> {
    use sha2::Digest as _;
    let mut file = BufReader::new(file.take(limit.saturating_add(1)));
    let mut hasher = sha2::Sha256::new();
    let mut len = 0u64;
    loop {
        let part = file.fill_buf()?;
        let n = part.len();
        if n == 0 {
            return Ok(Digest { len, sha256: hasher.finalize().into() });
        }
        len = len.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if len > limit {
            return Err(too_large(limit));
        }
        hasher.update(part);
        file.consume(n);
    }
}

fn too_large(limit: u64) -> Error {
    Error::new(ErrorKind::InvalidData, format!("larger than {limit} bytes"))
}

/// Remove the file at `path`, trying again while another process holds it for a moment.
fn remove(path: &Path) -> Result<()> {
    retry_rename(RenameRetry::platform(), || RealFs.remove(path))
}

impl AtomicFs for Unchanged<'_> {
    fn create_new(&self, path: &Path, permissions: NewFilePermissions) -> Result<File> {
        RealFs.create_new(path, permissions)
    }

    fn sync(&self, file: &File) -> Result<()> {
        RealFs.sync(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let held = hold(self.path)?;
        if !has(&held, self.was)? {
            return Err(self.changed());
        }
        let out = match (self.place)(from, to) {
            Ok(out) => out,
            Err(NotPlaced { error, left: Some(left) }) => {
                return Err(self.keep(&format!("could not be written again ({error}), and is now named {}", left.display())));
            }
            Err(NotPlaced { error, .. }) if error.kind() == ErrorKind::Unsupported => {
                drop(held);
                return RealFs.rename(from, to);
            }
            Err(NotPlaced { error, .. }) => return Err(error),
        };
        // Another file than `held` when an app saved one with the same bytes in the meantime.
        let replaced = holding(&out, self.was);
        drop(held);
        // A file that cannot be read may be another app's save, so it is put back too.
        let Ok(Some(replaced)) = replaced else {
            return Err(self.put_back(&out, to));
        };
        // The new bytes are in place; a replaced file that cannot be removed stays beside them.
        let _ = remove(&out);
        drop(replaced);
        Ok(())
    }

    fn hard_link(&self, from: &Path, to: &Path) -> Result<()> {
        RealFs.hard_link(from, to)
    }

    fn remove(&self, path: &Path) -> Result<()> {
        // The staged file's name can belong to another app's save by now.
        if self.kept.borrow().is_some() { Ok(()) } else { RealFs.remove(path) }
    }

    fn sync_dir(&self, dir: &Path) -> Result<()> {
        RealFs.sync_dir(dir)
    }

    fn set_permissions(&self, file: &File, perms: std::fs::Permissions) -> Result<()> {
        RealFs.set_permissions(file, perms)
    }

    #[cfg(unix)]
    fn set_group(&self, file: &File, gid: u32) -> Result<()> {
        RealFs.set_group(file, gid)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// A folder with the file `a.txt`, which holds "old".
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("studiocraft-replace-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, b"old").unwrap();
        (dir, path)
    }

    /// The names in `dir`, and what each file holds.
    fn listed(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(e.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn only(text: &str) -> Vec<(String, String)> {
        vec![("a.txt".to_string(), text.to_string())]
    }

    /// Save `text` as an app that writes a new file and renames it over the old one does.
    fn save(path: &Path, text: &str) {
        let new = path.with_file_name("editor.tmp");
        std::fs::write(&new, text).unwrap();
        std::fs::rename(&new, path).unwrap();
    }

    /// Whether the volume `dir` is on keeps the file it replaces. Without that, the tests of saves
    /// during the replacement do not apply.
    fn keeps_the_replaced(dir: &Path) -> bool {
        let (a, b) = (dir.join("probe-a"), dir.join("probe-b"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let kept = match put_in_place(&a, &b) {
            Ok(out) => {
                std::fs::remove_file(out).unwrap();
                true
            }
            Err(e) => {
                assert_eq!(e.error.kind(), ErrorKind::Unsupported, "{}", e.error);
                std::fs::remove_file(&a).unwrap();
                eprintln!("skipped: {} cannot exchange two names", dir.display());
                false
            }
        };
        std::fs::remove_file(&b).unwrap();
        kept
    }

    #[test]
    fn a_file_that_changed_after_it_was_read_is_not_replaced() {
        let (dir, path) = scratch("changed");
        replace_unchanged(&path, b"old", b"new").unwrap();
        assert_eq!(listed(&dir), only("new"), "the replaced file is removed");
        // Another writer saved the file since it was read as "new": shorter, longer, the same length.
        for saved in ["ne", "newer", "wen"] {
            std::fs::write(&path, saved).unwrap();
            let e = replace_unchanged(&path, b"new", b"mine").unwrap_err();
            assert!(e.to_string().contains("changed after it was read"), "{e}");
            assert_eq!(listed(&dir), only(saved), "no staged file is left behind");
        }
        let gone = replace_unchanged(&dir.join("none.txt"), b"", b"mine").unwrap_err();
        assert_eq!(gone.kind(), ErrorKind::NotFound, "{gone}");
        assert_eq!(listed(&dir), only("wen"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_between_the_last_read_and_the_replacement_is_kept() {
        let (dir, path) = scratch("between");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let done = replace_with(&path, b"old", b"mine", &|put, path| {
                if calls.replace(calls.get() + 1) == 0 {
                    save(path, "edited");
                }
                put_in_place(put, path)
            });
            assert_eq!(listed(&dir), only("edited"), "the other app's save has its name back, and nothing else is left");
            let e = done.unwrap_err();
            assert!(e.to_string().contains("changed after it was read"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_into_the_file_between_the_last_read_and_the_replacement_is_not_lost() {
        let (dir, path) = scratch("in-place");
        if keeps_the_replaced(&dir) {
            let wrote = Cell::new(None);
            let done = replace_with(&path, b"old", b"mine", &|put, path| {
                if wrote.get().is_none() {
                    wrote.set(Some(OpenOptions::new().write(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, b"OLD")).is_ok()));
                }
                put_in_place(put, path)
            });
            if cfg!(windows) {
                assert_eq!(wrote.get(), Some(false), "the file is held, so the other app's write is refused");
                assert_eq!(listed(&dir), only("mine"));
                done.unwrap();
            } else {
                assert_eq!(wrote.get(), Some(true));
                assert_eq!(listed(&dir), only("OLD"), "the changed file has its name back");
                let e = done.unwrap_err();
                assert!(e.to_string().contains("changed after it was read"), "{e}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn of_two_saves_during_the_replacement_the_later_one_gets_the_name() {
        let (dir, path) = scratch("two-saves");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                match calls.replace(calls.get() + 1) {
                    0 => save(path, "first"),
                    1 => save(path, "second"),
                    _ => {}
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            assert_eq!(std::fs::read(&path).unwrap(), b"second");
            let other = listed(&dir).into_iter().find(|(name, _)| name != "a.txt").unwrap();
            assert_eq!(other.1, "first", "the earlier save is not removed");
            assert!(e.to_string().contains(&other.0), "the error names the file that holds it: {e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_save_that_is_still_written_keeps_the_name_though_its_bytes_are_the_same() {
        use std::io::Write;
        let (dir, path) = scratch("writer");
        if keeps_the_replaced(&dir) {
            let writer = RefCell::new(None);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                if writer.borrow().is_none() {
                    save(path, "old");
                    *writer.borrow_mut() = Some(OpenOptions::new().append(true).open(path).unwrap());
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            assert!(e.to_string().contains("a.txt changed after it was read;"), "{e}");
            writer.take().unwrap().write_all(b" and more").unwrap();
            assert_eq!(listed(&dir), only("old and more"), "what the app writes then is in the file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_of_many_saves_during_the_replacement_gets_the_name() {
        let (dir, path) = scratch("many-saves");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                if let Some(text) = ["first", "second", "third"].get(calls.replace(calls.get() + 1)) {
                    save(path, text);
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            assert_eq!(std::fs::read(&path).unwrap(), b"third", "an older save does not take the name from a newer one");
            let other = listed(&dir).into_iter().find(|(name, _)| name != "a.txt").unwrap();
            assert_eq!(other.1, "second");
            assert!(e.to_string().contains(&other.0), "the error names the file that holds it: {e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Allow or refuse reading and writing the file at `path`. A user who may read every file still
    /// can, and then the tests of files that cannot be read do not apply.
    #[cfg(unix)]
    fn readable(path: &Path, yes: bool) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(if yes { 0o600 } else { 0 })).unwrap();
        if !yes && File::open(path).is_ok() {
            eprintln!("skipped: this user can read {}", path.display());
        }
    }

    /// The other file in the folder of `path`, made readable, and what the two files hold.
    #[cfg(unix)]
    fn other(dir: &Path, path: &Path) -> (String, String, String) {
        let other = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).find(|p| p != path).expect("a second file is kept");
        readable(&other, true);
        readable(path, true);
        let text = |p: &Path| std::fs::read_to_string(p).unwrap();
        (text(path), text(&other), other.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_name_when_the_file_it_replaces_cannot_be_read() {
        let (dir, path) = scratch("unreadable");
        readable(&path, false);
        let applies = keeps_the_replaced(&dir) && File::open(&path).is_err();
        readable(&path, true);
        if applies {
            // The new bytes cannot be read when the save gets its name back.
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                let first = calls.replace(calls.get() + 1) == 0;
                if first {
                    save(path, "edited");
                }
                let out = put_in_place(put, path);
                if first {
                    readable(path, false);
                }
                out
            })
            .unwrap_err();
            let (kept, new, name) = other(&dir, &path);
            assert_eq!((&*kept, &*new), ("edited", "mine"), "the new bytes do not take the name from the save");
            assert!(e.to_string().contains("could not be checked") && e.to_string().contains(&name), "{e}");

            // The first of two saves cannot be read when the second one gets the name.
            std::fs::remove_file(dir.join(&name)).unwrap();
            std::fs::write(&path, b"old").unwrap();
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                match calls.replace(calls.get() + 1) {
                    0 => save(path, "first"),
                    1 => save(path, "second"),
                    2 => readable(path, false),
                    _ => {}
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            let (kept, earlier, name) = other(&dir, &path);
            assert_eq!((&*kept, &*earlier), ("second", "first"), "the earlier save does not take the name back");
            assert!(e.to_string().contains("could not be checked") && e.to_string().contains(&name), "{e}");

            // A save that cannot be read is a later one when its length is another.
            std::fs::remove_file(dir.join(&name)).unwrap();
            std::fs::write(&path, b"old").unwrap();
            let calls = Cell::new(0);
            replace_with(&path, b"old", b"mine", &|put, path| {
                match calls.replace(calls.get() + 1) {
                    0 => save(path, "first"),
                    1 => {
                        save(path, "a second one");
                        readable(path, false);
                    }
                    _ => {}
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            let (kept, earlier, _) = other(&dir, &path);
            assert_eq!((&*kept, &*earlier), ("a second one", "first"), "the later save has the name");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_larger_than_the_limit_is_told_apart_without_being_read() {
        let (dir, path) = scratch("large");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                match calls.replace(calls.get() + 1) {
                    0 => {
                        save(path, "");
                        OpenOptions::new().write(true).open(path).unwrap().set_len(MAX_COMPARED_BYTES + 1).unwrap();
                    }
                    1 => save(path, "second"),
                    _ => {}
                }
                put_in_place(put, path)
            })
            .unwrap_err();
            let len = |p: &Path| std::fs::metadata(p).unwrap().len();
            assert_eq!(len(&path), 6, "the later save is told apart by its length and has the name");
            let large = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| *p != path).expect("a second file is kept");
            assert_eq!(len(&large), MAX_COMPARED_BYTES + 1, "the large save is not removed");
            let text = e.to_string();
            assert!(text.contains(&format!("(larger than {MAX_COMPARED_BYTES} bytes)")), "its bytes are not read: {text}");
            assert!(text.contains(&*large.file_name().unwrap().to_string_lossy()), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_digest_reads_no_more_than_its_limit() {
        assert_eq!(digest_of(&b"0123456789"[..], 10).unwrap().len, 10);
        // As a file that grew after its length was read.
        let mut file = std::io::repeat(b'0').take(100_000);
        let e = digest_of(&mut file, 10).unwrap_err();
        assert_eq!(e.to_string(), "larger than 10 bytes");
        assert_eq!(file.limit(), 100_000 - 11, "the rest of the file is not read");
    }

    #[test]
    fn a_replaced_file_that_lost_its_name_is_named_in_the_error() {
        let (dir, path) = scratch("lost-name");
        // The first call moves the replaced file away and then fails.
        let lost = dir.join("lost.tmp");
        let e = replace_with(&path, b"old", b"mine", &|_, path| {
            std::fs::rename(path, &lost).unwrap();
            Err(NotPlaced { error: Error::other("no permission"), left: Some(lost.clone()) })
        })
        .unwrap_err();
        assert!(e.to_string().contains("no permission") && e.to_string().contains("lost.tmp"), "{e}");
        assert_eq!(std::fs::read(&lost).unwrap(), b"old");
        std::fs::remove_dir_all(&dir).unwrap();
        // The same while another app's save is put back.
        let (dir, path) = scratch("lost-name");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                if calls.replace(calls.get() + 1) == 0 {
                    save(path, "edited");
                    return put_in_place(put, path);
                }
                std::fs::rename(path, &lost).unwrap();
                Err(NotPlaced { error: Error::other("no permission"), left: Some(lost.clone()) })
            })
            .unwrap_err();
            let other = listed(&dir).into_iter().find(|(name, _)| name != "lost.tmp").unwrap();
            assert_eq!(other.1, "edited");
            assert!(e.to_string().contains(&other.0) && e.to_string().contains("lost.tmp"), "both files are named: {e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_that_cannot_get_its_name_back_is_kept_and_named() {
        let (dir, path) = scratch("stuck");
        if keeps_the_replaced(&dir) {
            let calls = Cell::new(0);
            let e = replace_with(&path, b"old", b"mine", &|put, path| {
                if calls.replace(calls.get() + 1) == 0 {
                    save(path, "edited");
                    return put_in_place(put, path);
                }
                Err(Error::other("the disk is gone").into())
            })
            .unwrap_err();
            let other = listed(&dir).into_iter().find(|(name, _)| name != "a.txt").unwrap();
            assert_eq!(other.1, "edited", "the other app's save is not removed");
            assert!(e.to_string().contains(&other.0) && e.to_string().contains("the disk is gone"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_volume_that_cannot_keep_the_replaced_file_gets_a_plain_rename() {
        let (dir, path) = scratch("plain");
        let unsupported: Place<'_> = &|_, _| Err(Error::from(ErrorKind::Unsupported).into());
        replace_with(&path, b"old", b"mine", unsupported).unwrap();
        assert_eq!(listed(&dir), only("mine"));
        let e = replace_with(&path, b"old", b"again", unsupported).unwrap_err();
        assert!(e.to_string().contains("changed after it was read"), "{e}");
        assert_eq!(listed(&dir), only("mine"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
