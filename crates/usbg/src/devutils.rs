//! Mounting FunctionFS and finding device nodes. The mount table parser is pure;
//! the rest is Linux.

use std::io;
use std::path::PathBuf;

/// One line of `/proc/self/mounts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub source: String,
    pub target: PathBuf,
    pub fstype: String,
}

/// Undoes the octal escapes (`\040` for a space) of the mount table.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split(' ');
            let source = unescape(it.next()?);
            let target = PathBuf::from(unescape(it.next()?));
            let fstype = unescape(it.next()?);
            Some(Mount { source, target, fstype })
        })
        .collect()
}

/// FunctionFS mounts of `instance` (the `<name>` of `ffs.<name>`).
pub fn ffs_mounts(mounts: &[Mount], instance: &str) -> Vec<PathBuf> {
    mounts.iter().filter(|m| m.fstype == "functionfs" && m.source == instance).map(|m| m.target.clone()).collect()
}

pub fn read_mounts() -> io::Result<Vec<Mount>> {
    Ok(parse_mounts(&std::fs::read_to_string("/proc/self/mounts")?))
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
    use std::path::Path;

    fn cpath(p: &Path) -> io::Result<CString> {
        CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    /// Creates `target` (mode 0750, existing is fine) and mounts the
    /// FunctionFS instance `instance` on it. Already mounted (`EBUSY`) counts
    /// as success, like `mount_ffs`.
    pub fn mount_functionfs(instance: &str, target: &Path) -> io::Result<()> {
        if instance.is_empty() || instance.contains('/') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid FunctionFS instance name"));
        }
        match std::fs::DirBuilder::new().mode(0o750).create(target) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let src = CString::new(instance).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let tgt = cpath(target)?;
        let fstype = c"functionfs";
        // SAFETY: valid NUL-terminated strings, no data argument.
        let r = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fstype.as_ptr(), 0, std::ptr::null()) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // EBUSY: mounted already. Fine only if it is mounted here; a leftover mount
        // elsewhere would leave `target` empty and fail later with a misleading ENOENT.
        if e.raw_os_error() == Some(libc::EBUSY) && ffs_mounts(&read_mounts()?, instance).iter().any(|m| m == target) { Ok(()) } else { Err(e) }
    }

    /// Mounts at `/dev/<instance>`, where the daemon expects it.
    pub fn mount_functionfs_dev(instance: &str) -> io::Result<PathBuf> {
        let target = Path::new("/dev").join(instance);
        mount_functionfs(instance, &target)?;
        Ok(target)
    }

    pub fn umount(target: &Path) -> io::Result<()> {
        let tgt = cpath(target)?;
        // SAFETY: valid NUL-terminated path.
        if unsafe { libc::umount(tgt.as_ptr()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// The character device node in `/dev` with this major:minor
    /// (`find_dev_path_from_major_minor`), `None` if there is none.
    pub fn find_dev_path(major: u32, minor: u32) -> io::Result<Option<PathBuf>> {
        let want = libc::makedev(major, minor);
        for e in std::fs::read_dir("/dev")? {
            let path = e?.path();
            if let Ok(m) = std::fs::metadata(&path)
                && m.file_type().is_char_device()
                && m.rdev() == want
            {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }
}

#[cfg(target_os = "linux")]
pub use linux::{find_dev_path, mount_functionfs, mount_functionfs_dev, umount};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts() {
        let t = "configfs /sys/kernel/config configfs rw,nosuid 0 0\n\
                 dl /dev/dl functionfs rw,relatime 0 0\n\
                 rstdl /dev/rs\\040test functionfs rw 0 0\n";
        let m = parse_mounts(t);
        assert_eq!(m.len(), 3);
        assert_eq!(ffs_mounts(&m, "dl"), vec![PathBuf::from("/dev/dl")]);
        assert_eq!(ffs_mounts(&m, "rstdl"), vec![PathBuf::from("/dev/rs test")]);
        assert!(ffs_mounts(&m, "configfs").is_empty());
    }
}
