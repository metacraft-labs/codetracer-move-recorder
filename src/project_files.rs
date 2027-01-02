//! The files of a Move project whose text a recording may carry.
//!
//! A build names its sources by path, and the path can be anything: of
//! another computer, of a folder the package was copied from, or a link. A
//! text is taken only from a Move source file in the package's own project.

#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::kept_files;

/// The ending of a Move source file.
const SOURCE: &[&str] = &["move"];

/// The endings of the texts in a replay's folder: a disassembly as Sui
/// writes it, one as Aptos does, and a published source.
const REPLAY: &[&str] = &["mvb", "masm", "move"];

/// The largest source file that is read, far above any Move source.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The same for debug info, which is many times as long as its source.
const MAX_DATA_BYTES: u64 = 16 * MAX_BYTES;

const NO_PROJECT: &str = "the home folder and those above it are no project";
const BEHIND_A_LINK: &str = "it is behind a link";

/// The folders a recording's texts can be in.
pub struct Project {
    /// Without links. `None` when no folder can be the project: no text is
    /// taken then.
    root: Option<PathBuf>,
    endings: &'static [&'static str],
    /// The folder of the package or the replay, as it was given and without
    /// links.
    given: PathBuf,
    folder: PathBuf,
    /// In a replay's folder no link is followed.
    is_replay: bool,
    /// The source the user named, without links. It can be in any folder.
    named: Option<PathBuf>,
}

/// Why a file's text is not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum NotTaken {
    /// It is not there or not readable, as when the package was built on
    /// another computer.
    Missing(String),
    /// It is there and no text of the project.
    Refused(String),
}

impl std::fmt::Display for NotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Missing(reason) | Self::Refused(reason)) = self;
        f.write_str(reason)
    }
}

impl Project {
    /// The project of the package in `folder`: the nearest folder at or
    /// above it with a `.git`, else the nearest with a `Move.toml`, else
    /// `folder` itself.
    ///
    /// The user's home folder and the folders above it are no project,
    /// whatever they hold, so a package right in one of them has none. When
    /// no home folder is known, the project is `folder` itself.
    pub fn of_package(folder: &Path) -> std::io::Result<Self> {
        Self::of_package_with_homes(folder, &homes())
    }

    fn of_package_with_homes(given: &Path, homes: &[PathBuf]) -> std::io::Result<Self> {
        // A relative path of one part has the parent "".
        let is_here = given.as_os_str().is_empty();
        let folder = fs::canonicalize(if is_here { Path::new(".") } else { given })?;
        let marks: &[&str] = if homes.is_empty() {
            &[]
        } else {
            &[".git", "Move.toml"]
        };
        let root = marks
            .iter()
            .find_map(|mark| {
                let nearest = folder.ancestors().find(|f| f.join(mark).exists())?;
                can_be_project(nearest, homes).then_some(nearest)
            })
            .or_else(|| can_be_project(&folder, homes).then_some(&*folder));
        Ok(Self {
            root: root.map(Path::to_path_buf),
            endings: SOURCE,
            given: given.to_path_buf(),
            folder,
            is_replay: false,
            named: None,
        })
    }

    /// The same project, and the file the user named as the source.
    pub fn and_named(mut self, source: &Path) -> Self {
        self.named = fs::canonicalize(source).ok();
        self
    }

    /// The folder of replayed transactions: the one the user named, or one
    /// made for this run. Its tools write ordinary files there and no links.
    /// The home folder and the folders above it are none.
    pub fn of_replay(folder: &Path) -> std::io::Result<Self> {
        Self::of_replay_with_homes(folder, &homes())
    }

    fn of_replay_with_homes(given: &Path, homes: &[PathBuf]) -> std::io::Result<Self> {
        let folder = fs::canonicalize(given)?;
        Ok(Self {
            root: can_be_project(&folder, homes).then(|| folder.clone()),
            endings: REPLAY,
            given: given.to_path_buf(),
            folder,
            is_replay: true,
            named: None,
        })
    }

    /// Whether any folder can be the project.
    pub fn has_folder(&self) -> bool {
        self.root.is_some()
    }

    /// The bytes of `path`, if the file it leads to, links resolved, is in
    /// this project and has the ending of its texts.
    pub fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, NotTaken> {
        self.check_links(path)?;
        read_checked(path, self.endings, MAX_BYTES, |file| match &self.root {
            _ if self.named.as_deref() == Some(file) => Ok(()),
            Some(root) if file.starts_with(root) => Ok(()),
            Some(root) => Err(format!("it is outside of the project {}", shown(root))),
            None => Err(NO_PROJECT.to_string()),
        })
    }

    /// [`read_bytes`](Self::read_bytes) as text.
    pub fn read(&self, path: &Path) -> Result<String, NotTaken> {
        self.read_bytes(path).and_then(as_text)
    }

    /// [`read`](Self::read), with a refused file named on stderr.
    pub fn read_or_warn(&self, path: &Path) -> Option<String> {
        match self.read(path) {
            Ok(text) => Some(text),
            Err(NotTaken::Missing(_)) => None,
            Err(NotTaken::Refused(reason)) => {
                warn(path, &reason);
                None
            }
        }
    }

    /// The bytes of a file the tools wrote into the package or the replay:
    /// debug info, a source map or a compiled module. No link leads out of
    /// the project to it. The home folder has such files like any other.
    pub fn read_data(&self, path: &Path) -> Result<Vec<u8>, NotTaken> {
        self.check_links(path)?;
        read_checked(path, &[], MAX_DATA_BYTES, |file| {
            self.check_data(path, file)
        })
    }

    /// [`read_data`](Self::read_data) of a JSON file. An error says where
    /// the file differs from the expected form, and not what is there.
    pub fn read_json<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Result<T, NotTaken> {
        serde_json::from_slice(&self.read_data(path)?).map_err(|e| {
            NotTaken::Missing(format!(
                "it is not of the expected form at line {}, column {}",
                e.line(),
                e.column()
            ))
        })
    }

    /// Write a file of a replay into its folder, whole or not at all. No
    /// link is followed: one in the file's place is replaced, and one in
    /// place of a folder is an error.
    pub fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let below = path.strip_prefix(&self.given);
        let below = below.map_err(|_| std::io::ErrorKind::InvalidInput)?;
        kept_files::write(&self.folder, below, bytes)
    }

    /// Refuse a trace or a folder that a link leads out of the project for.
    pub fn check(&self, path: &Path) -> Result<(), NotTaken> {
        self.check_links(path)?;
        let file = fs::canonicalize(path).map_err(missing)?;
        self.check_data(path, &file).map_err(NotTaken::Refused)
    }

    /// `file` is where `path` leads.
    fn check_data(&self, path: &Path, file: &Path) -> Result<(), String> {
        let is_in_root = self
            .root
            .as_ref()
            .is_some_and(|root| file.starts_with(root));
        let is_in_place = || {
            path.strip_prefix(&self.given)
                .is_ok_and(|below| file == self.folder.join(below))
        };
        if is_in_root || is_in_place() {
            Ok(())
        } else {
            Err("a link leads out of the project to it".to_string())
        }
    }

    fn check_links(&self, path: &Path) -> Result<(), NotTaken> {
        let mut below = path.ancestors().take_while(|part| *part != self.given);
        if self.is_replay && below.any(Path::is_symlink) {
            return Err(NotTaken::Refused(BEHIND_A_LINK.to_string()));
        }
        Ok(())
    }
}

/// The text of a file the user named as the source. It can be in any
/// folder.
pub fn read_named(path: &Path) -> Result<String, NotTaken> {
    read_checked(path, SOURCE, MAX_BYTES, |_| Ok(())).and_then(as_text)
}

/// Name a refused file on stderr.
pub fn warn(path: &Path, reason: &str) {
    eprintln!(
        "[codetracer-move-recorder] warning: {} is not used as a source: {reason}",
        shown(path)
    );
}

/// The same for debug info.
pub fn warn_of_data(path: &Path, reason: &str) {
    eprintln!(
        "[codetracer-move-recorder] warning: {} is not used: {reason}",
        shown(path)
    );
}

/// `path` for a message, on one line: a line end, a color code or another
/// character that is not printed stands as its escape.
pub fn shown(path: &Path) -> String {
    let escaped = path.to_string_lossy().escape_debug().to_string();
    let shown = escaped.replace("\\\"", "\"").replace("\\'", "'");
    if cfg!(windows) {
        shown.replace("\\\\", "\\")
    } else {
        shown
    }
}

/// The user's home folders, without links: the one of the environment, and
/// the one the system has for the user. They differ when `HOME` is set to
/// another folder for a run.
fn homes() -> Vec<PathBuf> {
    homes_of(std::env::var_os("HOME"), home_of_the_user())
}

/// Of both, the ones that are a folder.
fn homes_of(environment: Option<OsString>, system: Option<PathBuf>) -> Vec<PathBuf> {
    let environment = environment.map(PathBuf::from);
    [environment, system]
        .into_iter()
        .flatten()
        .filter(|home| home.is_absolute())
        .filter_map(|home| fs::canonicalize(home).ok())
        .filter(|home| home.is_dir())
        .collect()
}

/// The home folder in the system's user database.
#[cfg(unix)]
fn home_of_the_user() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut strings = vec![0; 16 * 1024];
    loop {
        // SAFETY: an all-zero `passwd` is valid, its strings being null.
        let mut user: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call, and `strings` has
        // the length that is given.
        let error = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut user,
                strings.as_mut_ptr(),
                strings.len(),
                &mut found,
            )
        };
        if error == libc::ERANGE && strings.len() < 1 << 20 {
            strings.resize(strings.len() * 2, 0);
            continue;
        }
        if error != 0 || found.is_null() || user.pw_dir.is_null() {
            return None;
        }
        // SAFETY: `pw_dir` is a string in `strings`, which is not changed.
        let home = unsafe { std::ffi::CStr::from_ptr(user.pw_dir) };
        return Some(OsString::from_vec(home.to_bytes().to_vec()).into());
    }
}

#[cfg(not(unix))]
fn home_of_the_user() -> Option<PathBuf> {
    std::env::home_dir()
}

/// Whether `folder` is below the folders that hold everything a user has.
fn can_be_project(folder: &Path, homes: &[PathBuf]) -> bool {
    folder.parent().is_some() && !homes.iter().any(|home| home.starts_with(folder))
}

fn as_text(bytes: Vec<u8>) -> Result<String, NotTaken> {
    String::from_utf8(bytes).map_err(|e| NotTaken::Missing(e.to_string()))
}

fn missing(error: std::io::Error) -> NotTaken {
    NotTaken::Missing(error.to_string())
}

/// Read `path` if the file it leads to has one of `endings`, when there are
/// any, and `is_inside` does not refuse its path.
fn read_checked(
    path: &Path,
    endings: &[&str],
    max_bytes: u64,
    is_inside: impl Fn(&Path) -> Result<(), String>,
) -> Result<Vec<u8>, NotTaken> {
    let refused = |reason: String| Err(NotTaken::Refused(reason));
    let file = fs::canonicalize(path).map_err(missing)?;
    is_inside(&file).map_err(NotTaken::Refused)?;
    let ending = file.extension().unwrap_or_default();
    if !endings.is_empty() && !endings.iter().any(|e| ending == *e) {
        return refused(format!("it is no .{} file", endings.join(", .")));
    }
    // What was judged is what is read: the file that is at this path, with
    // no link on the way.
    let opened = match open_to_read(&file) {
        Ok(opened) => opened,
        Err(_) if fs::canonicalize(path).ok().as_ref() != Some(&file) => {
            return refused("it was replaced while it was read".to_string());
        }
        Err(e) => return Err(missing(e)),
    };
    if !opened.metadata().map_err(missing)?.is_file() {
        return refused("it is no ordinary file".to_string());
    }
    let mut bytes = Vec::new();
    opened
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(missing)?;
    if bytes.len() as u64 > max_bytes {
        return refused(format!("it is larger than {} MB", max_bytes >> 20));
    }
    Ok(bytes)
}

/// A pipe is opened without waiting for its other end.
#[cfg(unix)]
fn open_to_read(file: &Path) -> std::io::Result<File> {
    open_without_links(file, libc::O_RDONLY | libc::O_NONBLOCK)
}

/// The flags of a folder that is opened for what is in it. It can be one
/// that is not readable itself.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const FOLDER: i32 = libc::O_PATH | libc::O_DIRECTORY;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub(crate) const FOLDER: i32 = libc::O_RDONLY | libc::O_DIRECTORY;

/// Open `file`, an absolute path, folder by folder. A link in any part of
/// it is an error.
#[cfg(unix)]
pub(crate) fn open_without_links(file: &Path, flags: i32) -> std::io::Result<File> {
    use std::path::Component;

    let mut opened = File::open("/")?;
    let mut parts = file.components().skip(1).peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        let is_last = parts.peek().is_none();
        opened = open_at(&opened, name, if is_last { flags } else { FOLDER }, 0)?;
    }
    Ok(opened)
}

/// Open `name` in `folder`, or make it with the rights `mode`. A link is an
/// error.
#[cfg(unix)]
pub(crate) fn open_at(
    folder: &File,
    name: &OsStr,
    flags: i32,
    mode: libc::c_uint,
) -> std::io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let name = std::ffi::CString::new(name.as_bytes())?;
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the folder is open and the name ends with a NUL.
    let opened = unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), flags, mode) };
    if opened < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `openat` made it, and nothing else has it.
    Ok(unsafe { File::from_raw_fd(opened) })
}

/// Here the path is resolved again once the file is open.
#[cfg(not(unix))]
fn open_to_read(file: &Path) -> std::io::Result<File> {
    let opened = File::open(file)?;
    if fs::canonicalize(file)? != file {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<dir>/repo/pkg` with a `Move.toml`, and files inside and outside.
    fn folders() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for folder in ["repo/pkg/sources", "repo/beside", "repo-other"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in [
            "repo/pkg/Move.toml",
            "repo/pkg/sources/m.move",
            "repo/pkg/sources/m.txt",
            "repo/beside/b.move",
            "repo-other/o.move",
        ] {
            fs::write(root.join(file), file).unwrap();
        }
        (dir, root)
    }

    fn refusal(project: &Project, path: &Path) -> String {
        match project.read(path) {
            Err(NotTaken::Refused(reason)) => reason,
            other => panic!("{}: {other:?}", path.display()),
        }
    }

    #[test]
    fn the_project_is_the_repository_else_the_package() {
        let (_dir, root) = folders();
        let pkg = root.join("repo/pkg");
        let beside = root.join("repo/beside/b.move");
        let project = Project::of_package(&pkg).unwrap();
        assert!(project.read(&pkg.join("sources/m.move")).is_ok());
        assert!(refusal(&project, &beside).contains("outside"));

        // A worktree and a submodule have a file of that name.
        fs::write(root.join("repo/.git"), "gitdir: elsewhere").unwrap();
        let project = Project::of_package(&pkg).unwrap();
        assert_eq!(project.read(&beside).unwrap(), "repo/beside/b.move");
        // `repo-other` only starts with the same letters.
        let other = root.join("repo-other/o.move");
        assert!(refusal(&project, &other).contains("outside"));
    }

    /// The home folder can be in git itself, or have a `Move.toml`.
    #[test]
    fn the_home_folder_and_those_above_are_no_project() {
        let (_dir, root) = folders();
        let pkg = root.join("repo/pkg");
        let own = pkg.join("sources/m.move");
        let beside = root.join("repo/beside/b.move");
        let other = root.join("repo-other/o.move");
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("Move.toml"), "").unwrap();
        let of = |folder: &Path, home: &Path| {
            Project::of_package_with_homes(folder, &[home.to_path_buf()]).unwrap()
        };
        // With the home folder elsewhere, the repository counts.
        let project = of(&pkg, Path::new("/elsewhere/home"));
        assert!(project.read(&beside).is_ok());
        // The repository is at home, then above it: the package counts.
        for home in [root.clone(), root.join("repo")] {
            let project = of(&pkg, &home);
            assert!(project.read(&own).is_ok());
            assert!(refusal(&project, &beside).contains("outside"));
        }
        // No package either: the folder itself.
        fs::remove_file(pkg.join("Move.toml")).unwrap();
        let project = of(&pkg, &root);
        assert!(project.read(&own).is_ok());
        assert!(refusal(&project, &beside).contains("outside"));
        // That folder is the home folder, or above it.
        for home in [pkg.clone(), pkg.join("home")] {
            let project = of(&pkg, &home);
            assert!(refusal(&project, &own).contains("are no project"));
            assert!(refusal(&project, &other).contains("are no project"));
        }
        // Without a home folder the file system's root is still none.
        assert!(!can_be_project(Path::new("/"), &[]));
        assert!(can_be_project(&root, &[]));
    }

    #[test]
    fn a_path_is_judged_by_where_it_leads() {
        let (_dir, root) = folders();
        let project = Project::of_package(&root.join("repo/pkg")).unwrap();
        let sources = root.join("repo/pkg/sources");
        let up = sources.join("../../beside/b.move");
        assert!(refusal(&project, &up).contains("outside"));
        let round = sources.join("../sources/m.move");
        assert!(project.read(&round).is_ok());
        assert!(refusal(&project, &sources.join("m.txt")).contains(".move"));
        assert!(matches!(
            project.read(&sources.join("gone.move")),
            Err(NotTaken::Missing(_))
        ));
        fs::create_dir(sources.join("folder.move")).unwrap();
        assert!(refusal(&project, &sources.join("folder.move")).contains("ordinary"));
    }

    /// The folder can be reached through a link; nothing in it can.
    #[cfg(unix)]
    #[test]
    fn a_replay_has_ordinary_files_in_its_own_folder() {
        use std::os::unix::fs::symlink;
        let (_dir, root) = folders();
        let replay = root.join("replay");
        let bytecode = replay.join("0x1/bytecode");
        fs::create_dir_all(&bytecode).unwrap();
        fs::create_dir(root.join("outside")).unwrap();
        for name in ["m.mvb", "m.mv.masm", "m.move", "m.json"] {
            fs::write(bytecode.join(name), "text").unwrap();
            fs::write(root.join("outside").join(name), "text").unwrap();
        }
        symlink(&replay, root.join("linked")).unwrap();
        symlink(root.join("outside"), replay.join("0x2")).unwrap();
        symlink(&bytecode, replay.join("0x3")).unwrap();
        symlink(root.join("outside/m.mvb"), bytecode.join("out.mvb")).unwrap();
        symlink(bytecode.join("m.mvb"), bytecode.join("in.mvb")).unwrap();
        for folder in [&replay, &root.join("linked")] {
            let project = Project::of_replay_with_homes(folder, &[]).unwrap();
            let refusal = |name: &str| refusal(&project, &folder.join(name));
            for name in ["m.mvb", "m.mv.masm", "m.move"] {
                let file = folder.join("0x1/bytecode").join(name);
                assert_eq!(project.read(&file).unwrap(), "text");
            }
            assert!(refusal("0x1/bytecode/m.json").contains("it is no ."));
            for name in [
                "0x1/bytecode/out.mvb",
                "0x1/bytecode/in.mvb",
                "0x2/m.mvb",
                "0x3/m.mvb",
            ] {
                assert!(refusal(name).contains("behind a link"), "{name}");
            }
            assert!(refusal("0x1/../../outside/m.mvb").contains("outside"));
        }
        // The home folder, or one above it.
        for home in [replay.clone(), replay.join("home")] {
            let project = Project::of_replay_with_homes(&replay, &[home]).unwrap();
            assert!(refusal(&project, &bytecode.join("m.mvb")).contains("no project"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_judged_by_its_target() {
        use std::os::unix::fs::symlink;
        let (_dir, root) = folders();
        let project = Project::of_package(&root.join("repo/pkg")).unwrap();
        let sources = root.join("repo/pkg/sources");
        symlink(root.join("repo/beside/b.move"), sources.join("out.move")).unwrap();
        symlink(sources.join("m.txt"), sources.join("text.move")).unwrap();
        symlink(sources.join("m.move"), sources.join("in.move")).unwrap();
        symlink(root.join("repo/beside"), sources.join("folder")).unwrap();
        assert!(refusal(&project, &sources.join("out.move")).contains("outside"));
        assert!(refusal(&project, &sources.join("folder/b.move")).contains("outside"));
        assert!(refusal(&project, &sources.join("text.move")).contains(".move"));
        assert!(project.read(&sources.join("in.move")).is_ok());
    }

    #[test]
    fn a_source_is_read_up_to_the_size_limit() {
        let (_dir, root) = folders();
        let project = Project::of_package(&root.join("repo/pkg")).unwrap();
        let file = root.join("repo/pkg/sources/m.move");
        fs::write(&file, " ".repeat(MAX_BYTES as usize)).unwrap();
        assert!(project.read(&file).is_ok());
        fs::write(&file, " ".repeat(MAX_BYTES as usize + 1)).unwrap();
        assert!(refusal(&project, &file).contains("larger"));
    }
    /// A run can have another `HOME`, or none that is a folder.
    #[test]
    fn both_home_folders_are_no_project() {
        let (_dir, root) = folders();
        fs::create_dir(root.join("repo/.git")).unwrap();
        let pkg = root.join("repo/pkg");
        let own = pkg.join("sources/m.move");
        let beside = root.join("repo/beside/b.move");
        let elsewhere = root.join("repo-other");
        for environment in [
            None,
            Some(OsString::new()),
            Some("repo".into()),
            Some(root.join("gone").into()),
            Some(elsewhere.join("o.move").into()),
            Some(elsewhere.clone().into()),
        ] {
            let homes = homes_of(environment.clone(), Some(root.join("repo")));
            let project = Project::of_package_with_homes(&pkg, &homes).unwrap();
            assert!(project.read(&own).is_ok());
            assert!(
                refusal(&project, &beside).contains("outside"),
                "{environment:?}"
            );
            // The system doesn't know the user: the package only, unless
            // the environment has a home folder.
            let homes = homes_of(environment.clone(), None);
            let project = Project::of_package_with_homes(&pkg, &homes).unwrap();
            assert!(project.read(&own).is_ok());
            let is_known = environment == Some(elsewhere.clone().into());
            assert_eq!(project.read(&beside).is_ok(), is_known, "{environment:?}");
        }
        let homes = homes_of(Some(root.join("repo").into()), Some(elsewhere));
        let project = Project::of_package_with_homes(&pkg, &homes).unwrap();
        assert!(refusal(&project, &beside).contains("outside"));
    }

    #[cfg(unix)]
    #[test]
    fn the_system_names_the_home_folder_of_the_user() {
        use std::os::unix::fs::MetadataExt;
        let uid = tempfile::tempfile().unwrap().metadata().unwrap().uid();
        let users = fs::read_to_string("/etc/passwd").unwrap_or_default();
        let listed = users
            .lines()
            .map(|line| line.split(':').collect::<Vec<_>>())
            .find(|user| user.get(2) == Some(&uid.to_string().as_str()))
            .map(|user| PathBuf::from(user[5]));
        // A user of a directory service is not in that file.
        if listed.is_some() {
            assert_eq!(home_of_the_user(), listed);
        }
        let homes = homes();
        let home = home_of_the_user().and_then(|home| fs::canonicalize(home).ok());
        assert!(home.is_none_or(|home| homes.contains(&home) || !home.is_dir()));
    }

    /// The path has no link when it is judged; one that is there when the
    /// file is opened is not followed.
    #[cfg(unix)]
    #[test]
    fn a_link_on_the_way_is_not_opened() {
        use std::os::unix::fs::symlink;
        let (_dir, root) = folders();
        let file = root.join("repo/beside/b.move");
        let mut text = String::new();
        let mut opened = open_to_read(&file).unwrap();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "repo/beside/b.move");
        symlink(root.join("repo/beside"), root.join("repo/folder")).unwrap();
        symlink(&file, root.join("repo/beside/l.move")).unwrap();
        assert!(open_to_read(&root.join("repo/folder/b.move")).is_err());
        assert!(open_to_read(&root.join("repo/beside/l.move")).is_err());
    }

    /// Debug info comes from where the tools write it, at home too.
    #[cfg(unix)]
    #[test]
    fn data_is_read_from_the_package_itself() {
        use std::os::unix::fs::symlink;
        let (_dir, root) = folders();
        let pkg = root.join("repo/pkg");
        let private = "{\"name\": \"a private text\"}";
        fs::write(pkg.join("own.json"), "{\"version\":\n \"1\"}").unwrap();
        fs::write(root.join("outside.json"), private).unwrap();
        symlink(root.join("outside.json"), pkg.join("linked.json")).unwrap();
        for homes in [vec![], vec![root.clone()], vec![pkg.clone()]] {
            let project = Project::of_package_with_homes(&pkg, &homes).unwrap();
            assert!(project.read_data(&pkg.join("own.json")).is_ok());
            assert!(project.check(&pkg.join("own.json")).is_ok());
            for refused in [
                project.read_data(&pkg.join("linked.json")).map(drop),
                project.check(&pkg.join("linked.json")),
            ] {
                let reason = refused.unwrap_err().to_string();
                assert!(reason.contains("leads out of the project"), "{reason}");
            }
        }
        // An error names the place and not what is there.
        let project = Project::of_package_with_homes(&pkg, &[]).unwrap();
        let wrong = project.read_json::<Vec<u8>>(&pkg.join("own.json"));
        assert_eq!(
            wrong.unwrap_err().to_string(),
            "it is not of the expected form at line 1, column 0"
        );
    }
}
