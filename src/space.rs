//! Estimate merge storage before creating the staged output or shuffle buckets.
//! This does not reserve bytes. Filesystem overhead and concurrent writes can
//! still cause a later write to fail, so normal publication checks still apply.

use std::io;
use std::path::Path;

#[cfg(unix)]
fn volume_id(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(path.metadata()?.dev())
}

#[cfg(windows)]
fn volume_id(path: &Path) -> io::Result<u64> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    Ok(winapi_util::file::information(&handle)?.volume_serial_number())
}

struct Space<'a> {
    directory: &'a Path,
    volume: u64,
    available: u64,
}

impl<'a> Space<'a> {
    fn probe(directory: &'a Path) -> Result<Self, String> {
        // The user may have selected a scratch or export directory that does
        // not exist yet. Probe the filesystem that will hold it.
        let directory = if directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            directory
        };
        let fail = |e| {
            format!(
                "Failed checking disk space in '{}': {e}",
                directory.display()
            )
        };
        let mut path = std::path::absolute(directory).map_err(fail)?;
        while !path.try_exists().map_err(fail)? && path.pop() {}
        let path = path.canonicalize().map_err(fail)?;
        Ok(Self {
            directory,
            volume: volume_id(&path).map_err(fail)?,
            available: fs4::available_space(&path).map_err(fail)?,
        })
    }

    fn require(&self, purpose: &str, bytes: u128) -> Result<(), String> {
        if u128::from(self.available) < bytes {
            return Err(format!(
                "Insufficient disk space for {purpose} in '{}': {bytes} bytes required, {} bytes available",
                self.directory.display(), self.available,
            ));
        }
        Ok(())
    }
}

fn check(output: Option<Space>, scratch: Option<Space>, bytes: u64) -> Result<(), String> {
    let bytes = u128::from(bytes);
    match (output, scratch) {
        (Some(mut out), Some(tmp)) if out.volume == tmp.volume => {
            out.available = out.available.min(tmp.available);
            out.require("merged data and shuffle buckets", bytes * 2)
        }
        (out, tmp) => {
            if let Some(out) = out {
                out.require("merged data", bytes)?;
            }
            if let Some(tmp) = tmp {
                tmp.require("shuffle buckets", bytes)?;
            }
            Ok(())
        }
    }
}

pub(crate) fn check_recovery(directory: &Path, bytes: u64) -> Result<(), String> {
    Space::probe(directory)?.require("cleanup recovery copy", u128::from(bytes))
}

/// A direct stream has no output footprint. External shuffle budgets a full
/// copy for the buckets. Originals and any old output remain until publication.
pub(crate) fn check_merge(
    output: Option<&Path>,
    scratch: Option<&Path>,
    bytes: u64,
) -> Result<(), String> {
    check(
        output.map(Space::probe).transpose()?,
        scratch.map(Space::probe).transpose()?,
        bytes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(volume: u64, available: u64) -> Option<Space<'static>> {
        Some(Space {
            directory: Path::new("exports"),
            volume,
            available,
        })
    }

    #[test]
    fn exact_fit_and_one_byte_short() {
        check(disk(1, 64), None, 64).unwrap();
        let message = check(disk(1, 63), None, 64).unwrap_err();
        assert!(message.contains("exports"));
        assert!(message.contains("64 bytes required, 63 bytes available"));
    }

    #[test]
    fn shuffle_charges_each_volume_once_per_copy() {
        check(disk(1, 128), disk(1, 128), 64).unwrap();
        assert!(check(disk(1, 128), disk(1, 127), 64).is_err());
        check(disk(1, 64), disk(2, 64), 64).unwrap();
        assert!(check(disk(1, 64), disk(2, 63), 64).is_err());
        assert!(check(disk(1, 63), disk(2, 64), 64).is_err());
        check(None, disk(2, 64), 64).unwrap();
        assert!(check(None, disk(2, 63), 64).is_err());
        check(None, None, 64).unwrap();
        assert!(check(disk(1, u64::MAX), disk(1, u64::MAX), u64::MAX).is_err());
    }

    #[test]
    fn probes_missing_subdirectories_without_creating_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("tmp");
        assert_eq!(
            Space::probe(&path).unwrap().volume,
            Space::probe(dir.path()).unwrap().volume
        );
        assert!(!path.exists());
    }
}
