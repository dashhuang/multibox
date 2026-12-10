//! `lstat` for many paths below one root, in the order of a git index.
//!
//! Looking up `root/a/b/c.txt` makes the kernel resolve every component again,
//! and on APFS each component takes the volume's lookup locks: for a million
//! tracked files that is millions of redundant lookups. Index entries come
//! sorted, so files of one directory sit next to each other. On Unix the
//! directory is opened once and each file is then a single `fstatat` of its
//! name. At most one directory per [`Lstat`] is held open, so the number of
//! descriptors stays fixed however deep or wide the tree is.

use crate::index::Stat;
use std::path::Path;

#[cfg(unix)]
pub(crate) use unix::Lstat;

#[cfg(not(unix))]
pub(crate) use portable::Lstat;

/// The stat data git would compute for this file.
#[cfg(all(unix, test))]
pub(crate) fn stat_of(meta: &std::fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        ctime_sec: meta.ctime() as u32,
        ctime_nsec: meta.ctime_nsec() as u32,
        mtime_sec: meta.mtime() as u32,
        mtime_nsec: meta.mtime_nsec() as u32,
        dev: meta.dev() as u32,
        ino: meta.ino() as u32,
        uid: meta.uid(),
        gid: meta.gid(),
        size: meta.size() as u32,
    }
}

/// The stat data git would compute for this file. Git for Windows stores zero
/// for dev, ino, uid and gid, and the creation time as ctime.
#[cfg(not(unix))]
pub(crate) fn stat_of(meta: &std::fs::Metadata) -> Stat {
    let (ctime_sec, ctime_nsec) = time_parts(meta.created());
    let (mtime_sec, mtime_nsec) = time_parts(meta.modified());
    Stat {
        ctime_sec,
        ctime_nsec,
        mtime_sec,
        mtime_nsec,
        size: meta.len() as u32,
        ..Stat::default()
    }
}

pub(crate) fn time_parts(time: std::io::Result<std::time::SystemTime>) -> (u32, u32) {
    time.ok()
        .and_then(|time| time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map_or((0, 0), |since| {
            (since.as_secs() as u32, since.subsec_nanos())
        })
}

#[cfg(unix)]
mod unix {
    use super::{Path, Stat};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    /// Splits `a/b/c.txt` into `a/b` and `c.txt`; a top-level name has no
    /// directory.
    fn split(rel: &str) -> (&str, &str) {
        rel.rsplit_once('/').unwrap_or(("", rel))
    }

    const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

    fn open(at: RawFd, path: &[u8], flags: libc::c_int) -> std::io::Result<OwnedFd> {
        let path = CString::new(path)?;
        loop {
            let fd = unsafe { libc::openat(at, path.as_ptr(), flags) };
            if fd >= 0 {
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn fstatat(at: RawFd, name: &str) -> Option<Stat> {
        let name = CString::new(name).ok()?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        loop {
            let rc = unsafe {
                libc::fstatat(
                    at,
                    name.as_ptr(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return None;
            }
        }
        let st = unsafe { st.assume_init() };
        Some(Stat {
            ctime_sec: st.st_ctime as u32,
            ctime_nsec: st.st_ctime_nsec as u32,
            mtime_sec: st.st_mtime as u32,
            mtime_nsec: st.st_mtime_nsec as u32,
            dev: st.st_dev as u32,
            ino: st.st_ino as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            size: st.st_size as u32,
        })
    }

    /// Why the directory of the last path could not be used.
    enum Unusable {
        /// Gone, not a directory, or a link: its files are not looked at.
        Missing,
        /// Searchable but not readable, as with mode 0711: its files are
        /// looked up from the root instead.
        Unreadable,
    }

    pub(crate) struct Lstat {
        root: Option<OwnedFd>,
        /// The directory the last path was in, relative to the root.
        dir: Option<(String, OwnedFd)>,
        /// A directory that could not be opened, so it is not retried.
        unusable: Option<(String, Unusable)>,
    }

    impl Lstat {
        pub(crate) fn new(root: &Path) -> Lstat {
            Lstat {
                root: open(libc::AT_FDCWD, root.as_os_str().as_bytes(), DIR_FLAGS).ok(),
                dir: None,
                unusable: None,
            }
        }

        /// The directory to look up names in: `Ok` with its descriptor, or
        /// why there is none.
        fn dir_fd(&mut self, dir: &str) -> Result<RawFd, &Unusable> {
            let root = match &self.root {
                Some(root) => root.as_raw_fd(),
                None => return Err(&Unusable::Missing),
            };
            if dir.is_empty() {
                return Ok(root);
            }
            if let Some((open_dir, fd)) = &self.dir {
                if open_dir == dir {
                    return Ok(fd.as_raw_fd());
                }
            }
            if self
                .unusable
                .as_ref()
                .is_some_and(|(known, _)| known == dir)
            {
                return Err(&self.unusable.as_ref().unwrap().1);
            }
            // Dropping the previous directory first keeps one descriptor open.
            self.dir = None;
            // The last component must be a real directory, as git requires of
            // a tracked path's parents.
            match open(root, dir.as_bytes(), DIR_FLAGS | libc::O_NOFOLLOW) {
                Ok(fd) => {
                    let raw = fd.as_raw_fd();
                    self.dir = Some((dir.to_owned(), fd));
                    self.unusable = None;
                    Ok(raw)
                }
                Err(err) => {
                    let why = if err.raw_os_error() == Some(libc::EACCES) {
                        Unusable::Unreadable
                    } else {
                        Unusable::Missing
                    };
                    Err(&self.unusable.insert((dir.to_owned(), why)).1)
                }
            }
        }

        /// The stat data of `rel`, a `/`-separated path below the root,
        /// without following a link it names.
        pub(crate) fn stat(&mut self, rel: &str) -> Option<Stat> {
            let (dir, name) = split(rel);
            match self.dir_fd(dir) {
                Ok(at) => fstatat(at, name),
                Err(Unusable::Unreadable) => fstatat(self.root.as_ref()?.as_raw_fd(), rel),
                Err(Unusable::Missing) => None,
            }
        }
    }
}

#[cfg(not(unix))]
mod portable {
    use super::{Path, Stat, stat_of};
    use std::path::PathBuf;

    pub(crate) struct Lstat {
        root: PathBuf,
    }

    impl Lstat {
        pub(crate) fn new(root: &Path) -> Lstat {
            Lstat {
                root: root.to_path_buf(),
            }
        }

        /// The stat data of `rel`, a `/`-separated path below the root,
        /// without following a link it names.
        pub(crate) fn stat(&mut self, rel: &str) -> Option<Stat> {
            std::fs::symlink_metadata(self.root.join(rel))
                .ok()
                .map(|meta| stat_of(&meta))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn matches_symlink_metadata_for_every_kind_of_entry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for rel in [
            "top.txt",
            "a/b.txt",
            "a/b/c.txt",
            "a/b/d/e.txt",
            "a/c.txt",
            "z.txt",
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel.as_bytes()).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("b.txt", root.join("a/link")).unwrap();
        // Index order: a directory's files interleave with its subdirectories.
        let mut paths = vec![
            "a/b.txt",
            "a/b/c.txt",
            "a/b/d/e.txt",
            "a/c.txt",
            "a/missing.txt",
            "gone/x.txt",
            "gone/y.txt",
            "top.txt",
            "z.txt",
        ];
        if cfg!(unix) {
            paths.insert(4, "a/link");
        }
        let mut lstat = Lstat::new(root);
        for rel in paths {
            let expected = fs::symlink_metadata(root.join(rel))
                .ok()
                .map(|meta| stat_of(&meta));
            assert_eq!(lstat.stat(rel), expected, "{rel}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn does_not_look_through_a_directory_replaced_by_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/file.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("real", root.join("dir")).unwrap();
        let mut lstat = Lstat::new(root);
        // Git sees no file beyond a link, so neither does this.
        assert_eq!(lstat.stat("dir/file.txt"), None);
        assert!(lstat.stat("real/file.txt").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_can_be_searched_but_not_listed_still_works() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("locked")).unwrap();
        fs::write(root.join("locked/file.txt"), b"x").unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o311)).unwrap();
        let expected = fs::symlink_metadata(root.join("locked/file.txt"))
            .ok()
            .map(|meta| stat_of(&meta));
        let mut lstat = Lstat::new(root);
        let found = lstat.stat("locked/file.txt");
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(expected.is_some());
        assert_eq!(found, expected);
    }

    #[test]
    fn a_missing_root_finds_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let mut lstat = Lstat::new(&temp.path().join("nowhere"));
        assert_eq!(lstat.stat("a.txt"), None);
        assert_eq!(lstat.stat("a/b.txt"), None);
    }
}
