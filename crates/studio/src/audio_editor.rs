//! Opening a take's session in the audio editor, or its folder in the file manager.
//!
//! Each opening runs on a short thread of its own ("audio-tracks-open"), so looking the editor up
//! on the `PATH`, checking the editor path and starting a process never run on the studio's
//! thread. The thread ends once the program has started; a process started for the editor is
//! waited on by a thread of its own, so it leaves no zombie process behind. When the editor cannot
//! be found or started, the take's folder opens instead and the reason comes back for a notice.

use std::path::{Path, PathBuf};
use std::process::Command;

use studiocraft_media::message;
use studiocraft_media::message::Message;

/// The audio editor's program name, looked up on the `PATH` when no editor path is set.
pub const EDITOR_PROGRAM: &str = "soundcraft";

/// Starts programs for [`open_session`] and [`show_folder`]. The studio uses [`SystemLauncher`];
/// tests use their own.
pub trait Launcher: Send + Sync {
    /// Start `program` with `session` as its one argument. Returns once the program started.
    fn open_with(&self, program: &Path, session: &Path) -> std::io::Result<()>;
    /// Show `folder` in the file manager. The error is why it could not be shown.
    fn show_folder(&self, folder: &Path) -> Result<(), Message>;
    /// The file of the program `name` in the first `PATH` folder that holds it.
    fn find_on_path(&self, name: &str) -> Option<PathBuf>;
}

/// The launcher that starts real processes.
pub struct SystemLauncher;

impl Launcher for SystemLauncher {
    fn open_with(&self, program: &Path, session: &Path) -> std::io::Result<()> {
        let mut child = Command::new(program).arg(session).spawn()?;
        // The editor runs for as long as the user keeps it open; this thread only collects its
        // exit status.
        let _ = std::thread::Builder::new().name("audio-editor-wait".into()).spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    fn show_folder(&self, folder: &Path) -> Result<(), Message> {
        studiocraft_platform::shell::open_folder(folder).map_err(Message::from)
    }

    fn find_on_path(&self, name: &str) -> Option<PathBuf> {
        find_in(&std::env::var_os("PATH")?, name)
    }
}

/// The program `name` in the first folder of `path` (a `PATH` value) that holds it. Folders that are
/// not absolute (an empty entry is the current folder) are passed over, and so on Unix is a file
/// without execute permission.
fn find_in(path: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) { vec![format!("{name}.exe"), name.to_string()] } else { vec![name.to_string()] };
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).flat_map(|dir| names.iter().map(move |n| dir.join(n))).find(|p| runnable(p))
}

#[cfg(unix)]
fn runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(p: &Path) -> bool {
    p.is_file()
}

/// What an opening did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    /// The editor started with the session.
    Editor { program: PathBuf, session: PathBuf },
    /// The folder opened in the file manager: as asked, or with the reason the editor did not
    /// start.
    Folder { folder: PathBuf, editor_error: Option<Message> },
}

/// The error when the folder of a session could not be shown.
fn not_shown(folder: &Path, e: Message) -> Message {
    message!("the folder {path} could not be shown: {error}", path = folder.display()).with("error", e)
}

/// The editor to start: the editor path when it is set, else the program found on the `PATH`.
/// The error says why there is none.
fn editor(launcher: &dyn Launcher, editor_path: &str) -> Result<PathBuf, Message> {
    if editor_path.is_empty() {
        return launcher.find_on_path(EDITOR_PROGRAM).ok_or_else(|| message!("the audio editor is not on the PATH and no editor path is set"));
    }
    let p = PathBuf::from(editor_path);
    if p.is_file() { Ok(p) } else { Err(message!("the editor path {path} is not a file", path = editor_path)) }
}

/// Open `session` in the audio editor ([`editor`]), or its folder when the editor cannot be
/// found or started. An error only when the folder could not be shown either.
pub fn open_session(launcher: &dyn Launcher, session: &Path, editor_path: &str) -> Result<Opened, Message> {
    let tried = editor(launcher, editor_path).and_then(|program| match launcher.open_with(&program, session) {
        Ok(()) => Ok(program),
        Err(e) => Err(message!("{path} could not be started: {error}", path = program.display(), error = e)),
    });
    match tried {
        Ok(program) => Ok(Opened::Editor { program, session: session.to_path_buf() }),
        Err(why) => {
            let folder = session.parent().unwrap_or(session).to_path_buf();
            match launcher.show_folder(&folder) {
                Ok(()) => Ok(Opened::Folder { folder, editor_error: Some(why) }),
                Err(e) => Err(message!("{reason}, and {error}").with("reason", why).with("error", not_shown(&folder, e))),
            }
        }
    }
}

/// Show the folder of `session` in the file manager.
pub fn show_folder(launcher: &dyn Launcher, session: &Path) -> Result<Opened, Message> {
    let folder = session.parent().unwrap_or(session).to_path_buf();
    match launcher.show_folder(&folder) {
        Ok(()) => Ok(Opened::Folder { folder, editor_error: None }),
        Err(e) => Err(not_shown(&folder, e)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A launcher that records what it was asked to start and fails as it is told.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub(crate) on_path: Option<PathBuf>,
        pub(crate) editor_fails: bool,
        pub(crate) folder_fails: bool,
        pub(crate) log: Mutex<Vec<String>>,
    }

    impl Launcher for Fake {
        fn open_with(&self, program: &Path, session: &Path) -> std::io::Result<()> {
            if self.editor_fails {
                return Err(std::io::Error::other("no such program"));
            }
            self.log.lock().unwrap().push(format!("editor {} {}", program.display(), session.display()));
            Ok(())
        }

        fn show_folder(&self, folder: &Path) -> Result<(), Message> {
            if self.folder_fails {
                return Err("no file manager".into());
            }
            self.log.lock().unwrap().push(format!("folder {}", folder.display()));
            Ok(())
        }

        fn find_on_path(&self, name: &str) -> Option<PathBuf> {
            assert_eq!(name, EDITOR_PROGRAM);
            self.on_path.clone()
        }
    }

    #[test]
    fn a_missing_editor_shows_the_folder_and_says_why() {
        let session = Path::new("Videos").join("Show Audio").join("Show.scraft");
        let folder = session.parent().unwrap().to_path_buf();
        let fake = Fake::default();
        let got = open_session(&fake, &session, "").unwrap();
        assert_eq!(
            got,
            Opened::Folder { folder: folder.clone(), editor_error: Some("the audio editor is not on the PATH and no editor path is set".into()) }
        );
        let missing = std::env::temp_dir().join(format!("studiocraft-no-editor-{}", std::process::id()));
        let Opened::Folder { editor_error: Some(why), .. } = open_session(&fake, &session, &missing.display().to_string()).unwrap() else {
            panic!("an editor path that is not a file shows the folder");
        };
        assert_eq!(why, message!("the editor path {path} is not a file", path = missing.display()));
        let failing = Fake { on_path: Some(PathBuf::from("/bin/editor")), editor_fails: true, ..Fake::default() };
        let Opened::Folder { editor_error: Some(why), .. } = open_session(&failing, &session, "").unwrap() else {
            panic!("an editor that does not start shows the folder");
        };
        assert_eq!(why.to_string(), "/bin/editor could not be started: no such program");
        let nothing = Fake { folder_fails: true, ..Fake::default() };
        let err = open_session(&nothing, &session, "").unwrap_err();
        let shown = format!("the folder {} could not be shown: no file manager", folder.display());
        assert_eq!(err.to_string(), format!("the audio editor is not on the PATH and no editor path is set, and {shown}"));
        assert_eq!(show_folder(&nothing, &session).unwrap_err().to_string(), shown);
        assert_eq!(*fake.log.lock().unwrap(), vec![format!("folder {}", folder.display()); 2]);
    }

    #[cfg(unix)]
    #[test]
    fn the_path_search_passes_over_a_file_that_cannot_run() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("studiocraft-path-search-{}", std::process::id()));
        let (first, second) = (root.join("first"), root.join("second"));
        for (dir, mode) in [(&first, 0o644), (&second, 0o755)] {
            std::fs::create_dir_all(dir).unwrap();
            let file = dir.join(EDITOR_PROGRAM);
            std::fs::write(&file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        std::fs::create_dir_all(root.join("empty").join(EDITOR_PROGRAM)).unwrap();
        let path = std::env::join_paths([root.join("missing"), root.join("empty"), first.clone(), second.clone()]).unwrap();
        assert_eq!(find_in(&path, EDITOR_PROGRAM), Some(second.join(EDITOR_PROGRAM)), "a folder and a file that cannot run are passed over");
        assert_eq!(find_in(&std::env::join_paths([first]).unwrap(), EDITOR_PROGRAM), None);
        assert_eq!(find_in(std::ffi::OsStr::new(""), EDITOR_PROGRAM), None, "an empty PATH holds nothing");
        // A relative folder is passed over, even when it reaches a folder that holds the program.
        let up: PathBuf = std::env::current_dir().unwrap().components().skip(1).map(|_| "..").collect();
        let relative = up.join(second.strip_prefix("/").unwrap());
        assert!(relative.join(EDITOR_PROGRAM).is_file(), "{}", relative.display());
        assert_eq!(find_in(&std::env::join_paths([relative]).unwrap(), EDITOR_PROGRAM), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_editor_on_the_path_opens_the_session_unless_an_editor_path_is_set() {
        let session = Path::new("Show Audio").join("Show.scraft");
        let fake = Fake { on_path: Some(PathBuf::from("/opt/editor")), ..Fake::default() };
        let got = open_session(&fake, &session, "").unwrap();
        assert_eq!(got, Opened::Editor { program: PathBuf::from("/opt/editor"), session: session.clone() });
        // A set path wins over the PATH.
        let exe = std::env::current_exe().unwrap();
        let got = open_session(&fake, &session, &exe.display().to_string()).unwrap();
        assert_eq!(got, Opened::Editor { program: exe.clone(), session: session.clone() });
        assert_eq!(show_folder(&fake, &session).unwrap(), Opened::Folder { folder: PathBuf::from("Show Audio"), editor_error: None });
        assert_eq!(
            *fake.log.lock().unwrap(),
            [
                format!("editor /opt/editor {}", session.display()),
                format!("editor {} {}", exe.display(), session.display()),
                "folder Show Audio".into()
            ]
        );
    }
}
