//! Drives a storage location can be put on.

use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use tide_cache::free_bytes;

/// A mounted drive that can be written to, besides the startup disk.
pub struct Volume {
    pub name: String,
    pub path: PathBuf,
    pub free: u64,
}

#[cfg(target_os = "macos")]
fn stat(path: &Path) -> Option<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a C string and `stat` is written before it is read.
    unsafe { (libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) == 0).then(|| stat.assume_init()) }
}

/// Drives to offer first when adding a location. Only macOS lists them; other
/// systems go straight to the folder picker.
pub fn writable_volumes() -> Vec<Volume> {
    #[cfg(target_os = "macos")]
    {
        let mut volumes: Vec<Volume> = std::fs::read_dir("/Volumes")
            .into_iter()
            .flatten()
            .flatten()
            // The startup disk appears as a link.
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                let read_only = stat(&path)?.f_flag & libc::ST_RDONLY != 0;
                (!name.starts_with('.') && !read_only).then(|| Volume {
                    free: free_bytes(&path).unwrap_or(0),
                    name,
                    path,
                })
            })
            .collect();
        volumes.sort_by(|a, b| a.name.cmp(&b.name));
        volumes
    }
    #[cfg(not(target_os = "macos"))]
    Vec::new()
}

/// Where TIDE suggests keeping music on a drive: out of the way of the
/// listener's own files.
pub fn recommended_folder(volume: &Path) -> PathBuf {
    volume.join(".cache").join("tidal-rust")
}

/// Create `folder` and prove a file can be written there.
pub fn check_writable(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    let mut attempt = 0u64;
    loop {
        let probe = folder.join(format!(".tide-write-test-{}-{attempt}", std::process::id()));
        match std::fs::File::create_new(&probe) {
            Ok(file) => {
                drop(file);
                return std::fs::remove_file(probe);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recommended_folder_is_a_hidden_cache_on_the_drive() {
        assert_eq!(
            recommended_folder(Path::new("/Volumes/Atlas")),
            Path::new("/Volumes/Atlas/.cache/tidal-rust")
        );
    }

    #[test]
    fn checking_a_folder_preserves_existing_files_and_leaves_no_probe() {
        let dir = std::env::temp_dir().join(format!("tide_probe_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let existing = [
            dir.join(".tide-write-test"),
            dir.join(format!(".tide-write-test-{}-0", std::process::id())),
        ];
        for path in &existing {
            std::fs::write(path, b"preserve").unwrap();
        }
        check_writable(&dir).unwrap();
        for path in existing {
            assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tide_ro_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check_writable(&dir).is_ok());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(check_writable(&dir).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
