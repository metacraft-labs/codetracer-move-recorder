//! Writing into the folder a replay is kept in.
//!
//! A file is made under a new name beside its place and put there by
//! renaming, so the name always stands for a whole file. What was there
//! before is replaced and not written into, also when it is a link. On Unix
//! the new file has the rights of the ordinary file it replaces. The folders
//! below the one the user named are ordinary folders.

use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Component, Path};

use crate::project_files::shown;

/// How often another name is tried when one is taken.
const TRIES: u32 = 1000;

/// Write `bytes` to `below` in `folder`, a path without links. Folders that
/// are missing on the way are made.
pub fn write(folder: &Path, below: &Path, bytes: &[u8]) -> Result<()> {
    let (folders, name) = parts_of(below)?;
    #[cfg(unix)]
    return by_handle::write(folder, &folders, &name, bytes);
    #[cfg(not(unix))]
    return by_path::write(folder, &folders, &name, bytes);
}

/// The folders of `below`, a path that stays in its folder, and its name.
fn parts_of(below: &Path) -> Result<(Vec<OsString>, OsString)> {
    let mut parts = Vec::new();
    for part in below.components() {
        match part {
            Component::Normal(part) if is_one_part(part) => parts.push(part.to_os_string()),
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "its path leaves the folder",
                ));
            }
        }
    }
    match parts.pop() {
        Some(name) => Ok((parts, name)),
        None => Err(Error::new(ErrorKind::InvalidInput, "it has no name")),
    }
}

/// Whether `part` is one ordinary part on its own too. On Windows `C:x` is one
/// inside a path, and a path of its own with a drive.
fn is_one_part(part: &OsStr) -> bool {
    let mut alone = Path::new(part).components();
    matches!(alone.next(), Some(Component::Normal(one)) if one == part) && alone.next().is_none()
}

/// The name a file is made under. A run that is cut short can leave it.
fn new_name(number: u32) -> String {
    format!(".partial-{}-{number}", std::process::id())
}

/// Make a file with `create`, which fails when the name is taken.
fn create_new<T>(create: impl Fn(&str) -> Result<T>) -> Result<(String, T)> {
    for number in 0..TRIES {
        let name = new_name(number);
        match create(&name) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            other => return other.map(|file| (name, file)),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

fn no_folder(path: &Path, error: Error) -> Error {
    if path.is_symlink() {
        Error::new(error.kind(), format!("{} is a link", shown(path)))
    } else {
        Error::new(error.kind(), format!("{}: {error}", shown(path)))
    }
}

/// Every folder is opened from the one above it, and the file is made and
/// renamed in the folder that is open.
#[cfg(unix)]
mod by_handle {
    use super::*;
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    use crate::project_files::{FOLDER, open_at, open_without_links};

    pub fn write(folder: &Path, folders: &[OsString], name: &OsStr, bytes: &[u8]) -> Result<()> {
        let mut path = folder.to_path_buf();
        let mut opened = open_without_links(folder, FOLDER).map_err(|e| no_folder(&path, e))?;
        for part in folders {
            path.push(part);
            opened = open_or_make(&opened, part).map_err(|e| no_folder(&path, e))?;
        }
        const NEW: i32 = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        let name = CString::new(name.as_bytes())?;
        let rights = rights_of(&opened, &name)?;
        // Nobody else can open the file before it has the rights it is to have.
        let mode = if rights.is_some() { 0o600 } else { 0o666 };
        let (made, mut file) = create_new(|new| open_at(&opened, OsStr::new(new), NEW, mode))?;
        let made = CString::new(made)?;
        let written = rights
            .map_or(Ok(()), |rights| set_rights(&file, rights))
            .and_then(|()| file.write_all(bytes))
            .and_then(|()| file.sync_all())
            .and_then(|()| rename(&opened, &made, &name));
        if written.is_err() {
            // SAFETY: the folder is open and the name ends with a NUL.
            unsafe { libc::unlinkat(opened.as_raw_fd(), made.as_ptr(), 0) };
        }
        written
    }

    /// The rights of the ordinary file `name`. What a link leads to has no
    /// say.
    fn rights_of(folder: &File, name: &CString) -> Result<Option<libc::mode_t>> {
        // SAFETY: zeroes are a valid `stat`.
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        // SAFETY: the folder is open, the name ends with a NUL, and `found`
        // has room for the answer.
        if unsafe { libc::fstatat(folder.as_raw_fd(), name.as_ptr(), &mut found, flags) } != 0 {
            let error = Error::last_os_error();
            return match error.kind() {
                ErrorKind::NotFound => Ok(None),
                _ => Err(error),
            };
        }
        let is_file = found.st_mode & libc::S_IFMT == libc::S_IFREG;
        Ok(is_file.then_some(found.st_mode & 0o777))
    }

    fn set_rights(file: &File, rights: libc::mode_t) -> Result<()> {
        // SAFETY: the file is open.
        match unsafe { libc::fchmod(file.as_raw_fd(), rights) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }

    fn open_or_make(folder: &File, name: &OsStr) -> Result<File> {
        match open_at(folder, name, FOLDER, 0) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let c_name = CString::new(name.as_bytes())?;
                // SAFETY: the folder is open and the name ends with a NUL.
                let made = unsafe { libc::mkdirat(folder.as_raw_fd(), c_name.as_ptr(), 0o777) };
                let error = Error::last_os_error();
                if made != 0 && error.kind() != ErrorKind::AlreadyExists {
                    return Err(error);
                }
                open_at(folder, name, FOLDER, 0)
            }
            other => other,
        }
    }

    fn rename(folder: &File, from: &CString, to: &CString) -> Result<()> {
        let folder = folder.as_raw_fd();
        // SAFETY: the folder is open and both names end with a NUL.
        match unsafe { libc::renameat(folder, from.as_ptr(), folder, to.as_ptr()) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }
}

/// Every folder is looked at by its path, and the file is made and renamed
/// by its path. A folder that is replaced in between is not noticed.
#[cfg(any(not(unix), test))]
mod by_path {
    use super::*;
    use std::fs::{self, OpenOptions};

    pub fn write(folder: &Path, folders: &[OsString], name: &OsStr, bytes: &[u8]) -> Result<()> {
        let mut path = folder.to_path_buf();
        for part in folders {
            path.push(part);
            // It is there, or another run makes it, or this one.
            match fs::create_dir(&path) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(no_folder(&path, e)),
                _ => {}
            }
            if !fs::symlink_metadata(&path)?.is_dir() {
                return Err(no_folder(&path, ErrorKind::NotADirectory.into()));
            }
        }
        let create = |name: &str| {
            let mut new = OpenOptions::new();
            new.write(true).create_new(true).open(path.join(name))
        };
        let (made, mut file) = create_new(create)?;
        let made = path.join(made);
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        let written = written.and_then(|()| fs::rename(&made, path.join(name)));
        if written.is_err() {
            let _ = fs::remove_file(&made);
        }
        written
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    type Write = fn(&Path, &[OsString], &std::ffi::OsStr, &[u8]) -> Result<()>;
    const WAYS: [Write; 2] = [by_handle::write, by_path::write];

    fn put(way: Write, folder: &Path, below: &str, text: &str) -> Result<()> {
        let (folders, name) = parts_of(Path::new(below))?;
        way(folder, &folders, &name, text.as_bytes())
    }

    fn names(folder: &Path) -> Vec<OsString> {
        let entries = fs::read_dir(folder).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_replaces_what_is_there_and_its_folders_are_made() {
        for way in WAYS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let outside = root.join("outside");
            fs::write(&outside, "outside").unwrap();
            let kept = root.join("kept");
            fs::create_dir(&kept).unwrap();

            put(way, &kept, "a/b/new", "1").unwrap();
            assert_eq!(fs::read_to_string(kept.join("a/b/new")).unwrap(), "1");
            symlink(&outside, kept.join("link")).unwrap();
            symlink(root.join("missing"), kept.join("nowhere")).unwrap();
            fs::hard_link(&outside, kept.join("same")).unwrap();
            fs::write(kept.join("old"), "old").unwrap();
            for name in ["link", "nowhere", "same", "old"] {
                put(way, &kept, name, "2").unwrap();
                let found = fs::symlink_metadata(kept.join(name)).unwrap();
                assert!(found.is_file(), "{name}");
                assert_eq!(fs::read_to_string(kept.join(name)).unwrap(), "2");
            }
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
            assert!(!root.join("missing").exists());
            assert_eq!(names(&kept), ["a", "link", "nowhere", "old", "same"]);
        }
    }

    #[test]
    fn a_folder_that_is_a_link_is_refused() {
        for way in WAYS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let (kept, outside) = (root.join("kept"), root.join("outside"));
            fs::create_dir(&kept).unwrap();
            fs::create_dir(&outside).unwrap();
            symlink(&outside, kept.join("link")).unwrap();
            symlink(root.join("missing"), kept.join("nowhere")).unwrap();
            fs::write(kept.join("file"), "").unwrap();
            for below in ["link/a", "link/b/a", "nowhere/a"] {
                let error = put(way, &kept, below, "1").unwrap_err().to_string();
                assert!(error.ends_with("is a link"), "{below}: {error}");
            }
            assert!(put(way, &kept, "file/a", "1").is_err());
            assert!(names(&outside).is_empty());
            assert!(!root.join("missing").exists());
        }
    }

    #[test]
    fn a_file_stays_in_its_folder() {
        for way in WAYS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let kept = root.join("kept");
            fs::create_dir(&kept).unwrap();
            for below in ["../a", "a/../../a", "/a", ""] {
                assert!(put(way, &kept, below, "1").is_err(), "{below}");
            }
            assert_eq!(names(&root), ["kept"]);
            assert!(names(&kept).is_empty());
        }
    }

    #[test]
    fn a_file_keeps_its_rights_and_a_link_gives_none() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let rights = |name: &str| {
            let found = fs::symlink_metadata(root.join(name)).unwrap();
            assert!(found.is_file());
            found.permissions().mode() & 0o777
        };
        let set = |name: &str, mode| {
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        fs::write(root.join("ordinary"), "").unwrap();
        for mode in [0o600, 0o640, 0o400, 0o666] {
            fs::write(root.join("a"), "old").unwrap();
            set("a", mode);
            put(by_handle::write, &root, "a", "new").unwrap();
            assert_eq!(rights("a"), mode);
            assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "new");
            fs::remove_file(root.join("a")).unwrap();

            fs::write(root.join("behind"), "old").unwrap();
            set("behind", mode);
            symlink(root.join("behind"), root.join("link")).unwrap();
            put(by_handle::write, &root, "link", "new").unwrap();
            assert_eq!(rights("link"), rights("ordinary"));
            assert_eq!(rights("behind"), mode);
            fs::remove_file(root.join("link")).unwrap();
            fs::remove_file(root.join("behind")).unwrap();
        }
    }

    /// Two that write one file at once each have a file of their own.
    #[test]
    fn a_file_that_two_write_at_once_is_one_of_theirs() {
        for way in WAYS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let texts = ["1".repeat(50_000), "2".repeat(70_000)];
            std::thread::scope(|scope| {
                for text in &texts {
                    scope.spawn(|| {
                        for _ in 0..20 {
                            put(way, &root, "a/b", text).unwrap();
                            let found = fs::read_to_string(root.join("a/b")).unwrap();
                            assert!(texts.contains(&found), "{} bytes", found.len());
                        }
                    });
                }
            });
            assert_eq!(names(&root.join("a")), ["b"]);
        }
    }

    /// A file that can't be put in its place leaves nothing behind, and a
    /// name that is taken, as by a link, is passed over.
    #[test]
    fn a_new_file_has_a_name_of_its_own() {
        for way in WAYS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let kept = root.join("kept");
            fs::create_dir_all(kept.join("folder")).unwrap();
            assert!(put(way, &kept, "folder", "1").is_err());
            assert_eq!(names(&kept), ["folder"]);

            symlink(root.join("missing"), kept.join(new_name(0))).unwrap();
            put(way, &kept, "a", "1").unwrap();
            assert_eq!(fs::read_to_string(kept.join("a")).unwrap(), "1");
            assert!(!root.join("missing").exists());
            assert_eq!(names(&kept), [new_name(0).as_str(), "a", "folder"]);
        }
    }
}
