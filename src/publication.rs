//! Publish completed regular files in the destination directory.
use same_file::Handle;
#[cfg(unix)]
use std::fs;
use std::fs::{File, Metadata};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use tempfile::NamedTempFile;

/// Request the same creation mode as File::create. The OS applies the umask.
pub(crate) fn new_output(dir: &Path) -> io::Result<NamedTempFile> {
    #[cfg(unix)]
    return tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(dir);
    #[cfg(not(unix))]
    NamedTempFile::new_in(dir)
}

/// A path checked earlier can now be a FIFO. Open without waiting for a
/// peer, then validate the same descriptor that will supply the records.
fn open_regular(
    path: &Path,
    options: &mut std::fs::OpenOptions,
) -> Result<(File, Metadata), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("Failed opening '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Expected a regular file: '{}'", path.display()));
    }
    Ok((file, meta))
}

pub(crate) fn open_input(path: &Path) -> Result<(File, Metadata), String> {
    open_regular(path, File::options().read(true))
}

/// Direct streams bypass staging. A retry must still reach the original
/// pipe or device. Always inspect the opened handle before writing to it.
pub(crate) fn check_stream(
    path: &Path,
    expected: &Metadata,
    current: io::Result<Metadata>,
) -> Result<(), String> {
    let actual = current.map_err(|e| format!("Cannot check stream '{}': {e}", path.display()))?;
    let same = expected.file_type() == actual.file_type() && !actual.is_file();
    #[cfg(unix)]
    let same = same
        && (expected.dev(), expected.ino()) == (actual.dev(), actual.ino())
        && (expected.ctime(), expected.ctime_nsec()) == (actual.ctime(), actual.ctime_nsec());
    if !same {
        return Err(format!(
            "Output '{}' changed while opening stream",
            path.display()
        ));
    }
    Ok(())
}

struct Existing {
    handle: Handle,
    initial: Metadata,
}

pub(crate) struct Output<'a> {
    path: &'a Path,
    original: Option<Existing>,
}

impl<'a> Output<'a> {
    pub(crate) fn prepare(path: &'a Path, existing: Option<&Metadata>) -> Result<Self, String> {
        let original = if let Some(before) = existing {
            // Use the same write access required by a direct merge, without
            // truncating the old file or requiring read permission on it.
            if before.permissions().readonly() {
                return Err(format!("Output '{}' is read-only", path.display()));
            }
            let (file, initial) = open_regular(path, File::options().write(true))?;
            file.try_lock()
                .map_err(|e| format!("Cannot lock output '{}': {e}", path.display()))?;
            if !unchanged(before, &initial) {
                return Err(format!("Output '{}' changed while opening", path.display()));
            }
            let handle = Handle::from_file(file).map_err(|e| e.to_string())?;
            Some(Existing { handle, initial })
        } else {
            None
        };
        Ok(Self { path, original })
    }

    pub(crate) fn aliases(&self, input: &Path) -> Result<bool, String> {
        let Some(old) = &self.original else {
            return Ok(false);
        };
        Handle::from_file(open_input(input)?.0)
            .map(|handle| old.handle == handle)
            .map_err(|e| format!("Failed comparing '{}' to output: {e}", input.display()))
    }

    pub(crate) fn stage(&self) -> Result<NamedTempFile, String> {
        let parent = self.path.parent().ok_or("Missing output directory")?;
        if self.original.is_some() {
            // Keep replacements private until the original mode is restored.
            NamedTempFile::new_in(parent)
        } else {
            new_output(parent)
        }
        .map_err(|e| {
            format!(
                "Failed creating merge output in '{}': {e}",
                parent.display()
            )
        })
    }

    pub(crate) fn sync(&self, temp: &NamedTempFile) -> Result<(), String> {
        let file = temp.as_file();
        #[cfg(unix)]
        if let Some(old) = &self.original {
            preserve_access(file, &old.initial).map_err(|e| {
                format!(
                    "Cannot preserve permissions on '{}': {e}",
                    self.path.display()
                )
            })?;
        }
        file.sync_all()
            .map_err(|e| format!("Failed syncing '{}': {e}", self.path.display()))
    }

    pub(crate) fn publish(self, temp: NamedTempFile) -> Result<(), String> {
        let path = self.path;
        let Some(old) = self.original else {
            return temp
                .persist_noclobber(path)
                .map(|_| ())
                .map_err(|e| format!("Failed saving '{}': {e}", path.display()));
        };
        // Keep the original inode locked until the replacement is visible.
        // A peer which does not take the lock may still edit or replace it.
        let current = path.symlink_metadata();
        if !current.is_ok_and(|meta| unchanged(&old.initial, &meta)) {
            return Err(format!("Output '{}' changed during merge", path.display()));
        }
        #[cfg(not(unix))]
        if Handle::from_path(path).map_err(|e| e.to_string())? != old.handle {
            return Err(format!("Output '{}' changed during merge", path.display()));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return exchange(temp, path, &old.initial);
        #[cfg(windows)]
        return replace_locked(temp, path)
            .map_err(|e| format!("Failed saving '{}': {e}", path.display()));
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        temp.persist(path)
            .map(|_| ())
            .map_err(|e| format!("Failed saving '{}': {e}", path.display()))
    }
}

#[cfg(windows)]
fn replace_locked(temp: NamedTempFile, path: &Path) -> io::Result<()> {
    // tempfile's MoveFileExW cannot replace the open, locked destination.
    // std retries access denied with FileRenameInfoEx and POSIX semantics.
    // keep clears FILE_ATTRIBUTE_TEMPORARY and transfers cleanup to us.
    let (file, staged) = temp.keep()?;
    if let Err(error) = std::fs::rename(&staged, path) {
        drop(file);
        if let Err(cleanup) = std::fs::remove_file(&staged) {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}. Failed removing '{}': {cleanup}", staged.display()),
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn preserve_access(file: &File, old: &Metadata) -> io::Result<()> {
    let new = file.metadata()?;
    if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
        std::os::unix::fs::fchown(file, Some(old.uid()), Some(old.gid()))?;
    }
    // Never carry setuid/setgid bits over to newly written contents.
    file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o777))
}

pub(crate) fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    #[cfg(unix)]
    if (before.ctime(), before.ctime_nsec()) != (now.ctime(), now.ctime_nsec()) {
        return false;
    }
    matches_file(before, now)
}

pub(crate) fn matches_file(before: &Metadata, now: &Metadata) -> bool {
    #[cfg(unix)]
    if (before.dev(), before.ino()) != (now.dev(), now.ino()) {
        return false;
    }
    now.is_file()
        && before.len() == now.len()
        && before.permissions() == now.permissions()
        && before.modified().ok() == now.modified().ok()
}

// Swap both names so even a replacement delivered between the metadata
// check and rename survives. Renaming itself updates ctime on Linux.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(mut temp: NamedTempFile, path: &Path, original: &Metadata) -> Result<(), String> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    let swap = |other: &Path| renameat_with(CWD, other, CWD, path, RenameFlags::EXCHANGE);
    temp.as_file()
        .try_lock()
        .map_err(|e| format!("Cannot lock staged output: {e}"))?;
    let staged = temp.as_file().metadata().map_err(|e| e.to_string())?;
    swap(temp.path()).map_err(|e| format!("Failed exchanging '{}': {e}", path.display()))?;
    // The temporary name now points to someone else's file. Only remove
    // it after verification, or after moving the other file back.
    temp.disable_cleanup(true);
    if temp
        .path()
        .symlink_metadata()
        .is_ok_and(|m| matches_file(original, &m))
    {
        return fs::remove_file(temp.path()).map_err(|e| {
            format!(
                "Saved '{}' but could not remove old file '{}': {e}",
                path.display(),
                temp.path().display()
            )
        });
    }
    if path
        .symlink_metadata()
        .is_ok_and(|m| matches_file(&staged, &m))
        && swap(temp.path()).is_ok()
        && temp
            .path()
            .symlink_metadata()
            .is_ok_and(|m| matches_file(&staged, &m))
    {
        temp.disable_cleanup(false);
        return Err(format!("Output '{}' changed during merge", path.display()));
    }
    Err(format!(
        "Output '{}' changed during publication. Check the retained file at '{}'",
        path.display(),
        temp.path().display()
    ))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn failed_windows_replacement_removes_only_the_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out");
        std::fs::create_dir(&output).unwrap();
        let original = output.join("keep");
        std::fs::write(&original, b"old").unwrap();
        let temp = NamedTempFile::new_in(dir.path()).unwrap();
        let staged = temp.path().to_owned();
        assert!(replace_locked(temp, &output).is_err());
        assert!(!staged.try_exists().unwrap());
        assert_eq!(std::fs::read(original).unwrap(), b"old");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn replacement_in_last_instant_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out");
        fs::write(&output, b"old").unwrap();
        let old = File::open(&output).unwrap();
        let before = old.metadata().unwrap();
        let mut temp = NamedTempFile::new_in(dir.path()).unwrap();
        io::Write::write_all(&mut temp, b"our data").unwrap();
        fs::remove_file(&output).unwrap();
        fs::write(&output, b"new").unwrap();
        assert!(exchange(temp, &output, &before)
            .unwrap_err()
            .contains("changed"));
        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
