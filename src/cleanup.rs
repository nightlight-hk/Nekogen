//! Opt-in removal of the verified pairs used in one successful merge.
//! Never derive deletion paths from user-provided JSON.
use crate::export::{check_cancelled, Dataset};
use crate::metadata::{companion, matching_pair};
use crate::publication::{matches_file, open_input, unchanged};
use crate::tools::STREAM_BYTES;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Debug)]
pub(crate) struct Original {
    path: PathBuf,
    initial: Metadata,
    id: (u64, u64),
}

#[cfg(unix)]
fn file_id(_: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path, _: &Metadata) -> Option<(u64, u64)> {
    let file = winapi_util::Handle::from_path(path).ok()?;
    let info = winapi_util::file::information(&file).ok()?;
    Some((info.volume_serial_number(), info.file_index()))
}

impl Original {
    pub(crate) fn snapshot(path: &Path) -> Option<Self> {
        let initial = path.symlink_metadata().ok()?;
        if !initial.is_file() {
            return None;
        }
        Some(Self {
            path: path.canonicalize().ok()?,
            id: file_id(path, &initial)?,
            initial,
        })
    }

    fn matches(&self, path: &Path, renamed: bool) -> bool {
        path.symlink_metadata().is_ok_and(|now| {
            let same = if renamed { matches_file } else { unchanged };
            same(&self.initial, &now) && file_id(path, &now) == Some(self.id)
        })
    }

    fn check(&self, renamed: bool) -> Result<(), String> {
        if self.matches(&self.path, renamed) {
            Ok(())
        } else {
            Err(format!(
                "File changed before cleanup: '{}'",
                self.path.display()
            ))
        }
    }
}

// Capture identities before the merge. Neither a late ZIP nor a replacement
// checksum record can authorize deletion.
#[derive(Clone, Debug)]
struct Archive {
    zip: Original,
    receipt: Original,
}

impl Archive {
    fn snapshot(path: &Path) -> Option<Self> {
        let zip = Original::snapshot(path)?;
        let receipt = Original::snapshot(&crate::zip_checksum::receipt_path(path))?;
        Some(Self { zip, receipt })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Originals {
    data: Original,
    json: Option<Original>,
    archives: Vec<Archive>,
}

impl Originals {
    pub(crate) fn snapshot(path: &Path) -> Option<Box<Self>> {
        let data = Original::snapshot(path)?;
        let json = Original::snapshot(&companion(path, "meta.json"));
        let mut archives = Vec::new();
        // CLI exports are siblings. Single-run archives go in exports/.
        let zip = companion(path, "zip");
        if let Some(archive) = Archive::snapshot(&zip) {
            archives.push(archive);
        }
        let exports = path.with_file_name("exports");
        if exports.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            if let Some(archive) = Archive::snapshot(&exports.join(zip.file_name()?)) {
                archives.push(archive);
            }
        }
        if json.is_none() && archives.is_empty() {
            return None;
        }
        Some(Box::new(Self {
            data,
            json,
            archives,
        }))
    }

    pub(crate) fn matches(&self, path: &Path) -> bool {
        self.data.matches(path, false)
            && self
                .json
                .as_ref()
                .is_some_and(|json| json.matches(&companion(path, "meta.json"), false))
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Dataset,
    Archive,
}

// A picker row describes a file and its sibling metadata or checksum.
#[derive(Clone, Copy)]
pub(crate) struct Pair<'a> {
    file: &'a Original,
    sidecar: &'a Original,
    input: &'a Dataset,
    kind: Kind,
}

impl Pair<'_> {
    pub(crate) fn path(&self) -> &Path {
        &self.file.path
    }

    pub(crate) fn is_zip(&self) -> bool {
        matches!(self.kind, Kind::Archive)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.file
            .initial
            .len()
            .saturating_add(self.sidecar.initial.len())
    }

    fn verify_zip(&self, buf: &mut [u8], cancelled: &AtomicBool) -> Result<(), String> {
        self.file.check(false)?;
        self.sidecar.check(false)?;
        crate::zip_checksum::verify(self.input, self.path(), &self.sidecar.path, buf, cancelled)?;
        self.file.check(false)?;
        self.sidecar.check(false)
    }
}

pub(crate) fn candidates<'a>(
    inputs: &'a [Dataset],
    cancelled: &AtomicBool,
) -> Result<Vec<Pair<'a>>, String> {
    let mut seen = HashSet::new();
    let mut rejected = BTreeMap::new();
    let mut pairs = Vec::new();
    let mut archives = Vec::new();
    let mut buf = Vec::new();
    for input in inputs {
        check_cancelled(cancelled)?;
        let Some(originals) = input.originals.as_deref() else {
            continue;
        };
        let Originals {
            data,
            json,
            archives: snapshots,
        } = originals;
        if data.initial.len() != input.bytes || !data.matches(&input.path, false) {
            continue;
        }
        // Only original data/metadata pairs require a nonempty .data file.
        // CLI archives are bound to the actual input, including custom names.
        if let Some(json) = json {
            if input.bytes > 0
                && input.path.extension().is_some_and(|e| e == "data")
                && matching_pair(input)
                && seen.insert(&data.path)
            {
                pairs.push(Pair {
                    file: data,
                    sidecar: json,
                    input,
                    kind: Kind::Dataset,
                });
            }
        }
        for snapshot in snapshots {
            // Different inputs can point to the same ZIP, e.g. sample and
            // sample.data. Only a valid association claims the archive.
            let association = (&snapshot.zip.path, &data.path);
            if seen.contains(&snapshot.zip.path) || rejected.contains_key(&association) {
                continue;
            }
            if buf.is_empty() {
                println!("Checking previous ZIP checksums...");
                buf.resize(STREAM_BYTES, 0);
            }
            let pair = Pair {
                file: &snapshot.zip,
                sidecar: &snapshot.receipt,
                input,
                kind: Kind::Archive,
            };
            if let Err(error) = pair.verify_zip(&mut buf, cancelled) {
                check_cancelled(cancelled)?;
                rejected.insert(association, error);
            } else {
                seen.insert(&snapshot.zip.path);
                archives.push(pair);
            }
        }
    }
    // Report a rejected archive once, and only if no other input matched.
    for ((path, _), error) in rejected {
        if seen.insert(path) {
            eprintln!("Keeping unverified ZIP {path:?} ({error}).");
        }
    }
    // Keep the existing data row order and allow ZIPs to be checked separately.
    pairs.extend(archives);
    Ok(pairs)
}

// Only files included in the newly published ZIP may be offered separately.
// The new ZIP and checksum are never deletion targets.
pub(crate) struct MergedCopy {
    data: Original,
    json: Option<Original>,
    archive: Archive,
    expected: crate::zip_checksum::Receipt,
}

impl MergedCopy {
    pub(crate) fn new(
        merged: &Dataset,
        data: Original,
        metadata: Option<Original>,
        zip: &Path,
        expected: crate::zip_checksum::Receipt,
    ) -> Option<Self> {
        let archive = Archive::snapshot(zip)?;
        if !data.matches(&merged.path, false)
            || crate::zip_checksum::read_record(merged, &archive.zip.path, &archive.receipt.path)
                .ok()?
                != expected
        {
            return None;
        }
        let json = if expected.includes_json() {
            let meta = metadata?;
            if !meta.matches(&companion(&merged.path, "meta.json"), false) {
                return None;
            }
            Some(meta)
        } else {
            None
        };
        Some(Self {
            data,
            json,
            archive,
            expected,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.data.path
    }

    pub(crate) fn json(&self) -> Option<(&Path, u64)> {
        self.json
            .as_ref()
            .map(|file| (file.path.as_path(), file.initial.len()))
    }

    pub(crate) fn selection(&self, data: bool, json: bool) -> Option<MergedSelection<'_>> {
        let data = data.then_some(&self.data);
        let json = self.json.as_ref().filter(|_| json);
        (data.is_some() || json.is_some()).then_some(MergedSelection {
            copy: self,
            data,
            json,
        })
    }

    fn check_pending(&self) -> Result<(), String> {
        self.data.check(false)?;
        if let Some(json) = &self.json {
            json.check(false)?;
        }
        self.check_archive()
    }

    fn check_archive(&self) -> Result<(), String> {
        self.archive.zip.check(false)?;
        self.archive.receipt.check(false)
    }

    // Compare with the writer's in-memory receipt as well as the adjacent
    // file. Replacing both the ZIP and its record must not authorize removal.
    fn verify(
        &self,
        merged: &Dataset,
        buf: &mut [u8],
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        self.check_pending()?;
        let actual = crate::zip_checksum::verify(
            merged,
            &self.archive.zip.path,
            &self.archive.receipt.path,
            buf,
            cancelled,
        )?;
        if actual != self.expected {
            return Err("The compressed merge no longer matches the ZIP just created".into());
        }
        self.check_pending()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MergedSelection<'a> {
    copy: &'a MergedCopy,
    data: Option<&'a Original>,
    json: Option<&'a Original>,
}

impl MergedSelection<'_> {
    fn remove(self, cancelled: &AtomicBool) -> Result<(), String> {
        check_cancelled(cancelled)?;
        self.copy.check_pending()?;
        // Stage both selected files before unlinking either one. The staging
        // stack is unwound in reverse so the plain data is removed last.
        let (first, last) = match (self.json, self.data) {
            (Some(json), data) => (json, data),
            (None, Some(data)) => (data, None),
            (None, None) => return Ok(()),
        };
        let mut staged = Staged::move_files(first, last, &mut HashSet::new())?;
        staged.delete(|| {
            self.copy.check_archive()?;
            check_cancelled(cancelled)
        })?;
        println!(
            "Deleted selected merged files. Kept ZIP {:?}.",
            self.copy.archive.zip.path
        );
        Ok(())
    }
}

pub(crate) fn list(pairs: &[Pair], plain: Option<MergedSelection>) {
    if let Some(plain) = plain {
        println!(
            "Keeping the new ZIP {:?} and its checksum.",
            plain.copy.archive.zip.path
        );
        println!("Only these files will be permanently deleted:");
        if let Some(json) = plain.json {
            println!("  MERGED JSON  {:?}", json.path);
        }
        if let Some(data) = plain.data {
            println!("  MERGED DATA  {:?}", data.path);
        }
    } else {
        println!("Only these original files will be permanently deleted:");
    }
    for pair in pairs {
        println!("  {:?} and {:?}", pair.file.path, pair.sidecar.path);
    }
}

// A private directory on the same filesystem makes rename cheap. Never let a
// TempDir destructor recursively delete files we may still need to restore.
fn staging_dir(path: &Path) -> Result<PathBuf, String> {
    let mut b = tempfile::Builder::new();
    b.prefix(".nekogen-cleanup-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(fs::Permissions::from_mode(0o700));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    b.tempdir_in(parent)
        .map(|dir| dir.keep())
        .map_err(|e| format!("Cannot stage cleanup in '{}': {e}", parent.display()))
}

// Stage each pair together. Roll back on a failed move, a changed input or a
// cancellation, without overwriting another file that arrived at the old path.
struct Staged<'a> {
    dir: PathBuf,
    moved: Vec<(&'a Original, PathBuf)>,
}

impl<'a> Staged<'a> {
    fn stage(pair: &Pair<'a>, moved_ids: &mut HashSet<(u64, u64)>) -> Result<Self, String> {
        Self::move_files(pair.file, Some(pair.sidecar), moved_ids)
    }

    fn move_files(
        file: &'a Original,
        sidecar: Option<&'a Original>,
        moved_ids: &mut HashSet<(u64, u64)>,
    ) -> Result<Self, String> {
        if sidecar.is_some_and(|s| s.path.parent() != file.path.parent()) {
            return Err("Cleanup files must be in the same folder".into());
        }
        let mut stage = Self {
            dir: staging_dir(&file.path)?,
            moved: Vec::new(),
        };
        for original in sidecar.into_iter().chain([file]) {
            // A rename updates ctime for every name of a hard-linked file.
            // Ignore that field only for identities we have already moved.
            original.check(!moved_ids.insert(original.id))?;
            let target = stage
                .dir
                .join(original.path.file_name().ok_or("Missing file name")?);
            fs::rename(&original.path, &target)
                .map_err(|e| format!("Cannot stage '{}': {e}", original.path.display()))?;
            stage.moved.push((original, target));
        }
        stage.check()?;
        Ok(stage)
    }

    fn check(&self) -> Result<(), String> {
        for (original, path) in &self.moved {
            // Renaming can change ctime.
            if !original.matches(path, true) {
                return Err(format!(
                    "File changed while moving '{}'",
                    original.path.display()
                ));
            }
        }
        Ok(())
    }

    fn delete(&mut self, before_unlink: impl Fn() -> Result<(), String>) -> Result<(), String> {
        while let Some((_, path)) = self.moved.last() {
            before_unlink()?;
            fs::remove_file(path).map_err(|e| {
                format!(
                    "Cleanup incomplete, cannot remove '{}': {e}",
                    path.display()
                )
            })?;
            self.moved.pop();
        }
        Ok(())
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        for (original, path) in self.moved.iter().rev() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let restored = {
                use rustix::fs::{renameat_with, RenameFlags, CWD};
                renameat_with(CWD, path, CWD, &original.path, RenameFlags::NOREPLACE)
            };
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let restored = fs::hard_link(path, &original.path).and_then(|_| fs::remove_file(path));
            if let Err(e) = restored {
                eprintln!(
                    "Could not restore '{}'. Check '{}': {e}",
                    original.path.display(),
                    path.display()
                );
            }
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

// Prefer a copy-on-write clone on APFS and on Linux filesystems with
// reflinks. A hard link would share any in-place truncation of the result.
fn recovery_copy(
    merged: &Dataset,
    source: &fs::File,
    backup: &Path,
    buf: &mut [u8],
    cancelled: &AtomicBool,
) -> Result<(), String> {
    use std::io::Write;
    #[cfg(target_os = "macos")]
    let cloned = rustix::fs::fclonefileat(
        source,
        rustix::fs::CWD,
        backup,
        rustix::fs::CloneFlags::empty(),
    )
    .is_ok();
    #[cfg(target_os = "linux")]
    let cloned = {
        let file = fs::File::create_new(backup).map_err(|e| e.to_string())?;
        rustix::fs::ioctl_ficlone(&file, source).is_ok()
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let cloned = {
        let _ = source;
        false
    };

    if cloned {
        let copy = Dataset {
            path: backup.to_owned(),
            ..merged.clone()
        };
        copy.stream_verified(buf, cancelled, |_| Ok(()))?;
        fs::File::open(backup)
            .and_then(|file| file.sync_all())
            .map_err(|e| e.to_string())
    } else {
        crate::space::check_recovery(backup.parent().unwrap(), merged.bytes)?;
        #[cfg(target_os = "linux")]
        let file = fs::File::options().write(true).truncate(true).open(backup);
        #[cfg(not(target_os = "linux"))]
        let file = fs::File::create_new(backup);
        let mut file = file.map_err(|e| format!("Cannot make recovery copy: {e}"))?;
        merged.stream_verified(buf, cancelled, |chunk| file.write_all(chunk))?;
        file.sync_all()
            .map_err(|e| format!("Cannot sync recovery copy: {e}"))
    }
}

pub(crate) fn remove_selected(
    merged: &Dataset,
    pairs: &[Pair],
    plain: Option<MergedSelection>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    check_cancelled(cancelled)?;
    println!("Verifying the merge and original files before cleanup...");
    let (file, opened) = open_input(&merged.path)?;
    file.try_lock_shared()
        .map_err(|e| format!("Cannot lock merged data for cleanup: {e}"))?;
    let mut buf = vec![0; STREAM_BYTES];
    if let Some(selection) = plain {
        println!("Verifying the new ZIP before removing merged files...");
        selection.copy.verify(merged, &mut buf, cancelled)?;
    }
    let mut verified = HashSet::new();
    for pair in pairs {
        check_cancelled(cancelled)?;
        let input = pair.input;
        let data = &input
            .originals
            .as_ref()
            .ok_or("Missing source identity")?
            .data;
        data.check(false)?;
        if verified.insert(&data.path) {
            input.stream_verified(&mut buf, cancelled, |_| Ok(()))?;
            data.check(false)?;
        }
        if pair.is_zip() {
            pair.verify_zip(&mut buf, cancelled)?;
        } else if !matching_pair(input) {
            return Err(format!(
                "Metadata changed: '{}'",
                pair.sidecar.path.display()
            ));
        }
    }

    check_cancelled(cancelled)?;
    let initial = Original {
        path: merged.path.clone(),
        id: file_id(&merged.path, &opened).ok_or("Cannot identify merged data")?,
        initial: opened,
    };
    let check_output = || {
        if initial.matches(&merged.path, false) {
            Ok(())
        } else {
            Err("Merged file changed during cleanup".to_string())
        }
    };
    if pairs.is_empty() {
        // With no originals being removed, the plain file itself is the
        // rollback copy. Avoid needing another merge-sized allocation on disk.
        merged.stream_verified(&mut buf, cancelled, |_| Ok(()))?;
    } else {
        remove_pairs(merged, pairs, &file, &mut buf, cancelled, || {
            check_output()?;
            if let Some(selection) = plain {
                selection.copy.check_pending()?;
            }
            Ok(())
        })?;
        let zips = pairs.iter().filter(|pair| pair.is_zip()).count();
        if zips < pairs.len() {
            println!(
                "Deleted {} original data and JSON pair(s).",
                pairs.len() - zips
            );
        }
        if zips > 0 {
            println!("Deleted {zips} ZIP archive(s) and their checksum records.");
        }
    }
    // The plain merge is always last. A failure or cancellation during
    // original cleanup must leave it available.
    if let Some(selection) = plain {
        check_output()?;
        selection.remove(cancelled)?;
    }
    Ok(())
}

fn remove_pairs(
    merged: &Dataset,
    pairs: &[Pair],
    file: &fs::File,
    buf: &mut [u8],
    cancelled: &AtomicBool,
    check_output: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let dir = staging_dir(&merged.path)?;
    let backup = dir.join("merged.data");
    let mut deleting = false;
    let result = (|| {
        check_output()?;
        recovery_copy(merged, file, &backup, buf, cancelled)?;
        check_output()?;
        let mut staged = Vec::new();
        let mut moved_ids = HashSet::new();
        for pair in pairs {
            check_cancelled(cancelled)?;
            staged.push(Staged::stage(pair, &mut moved_ids)?);
        }
        for stage in &mut staged {
            check_cancelled(cancelled)?;
            stage.check()?;
            check_output()?;
            deleting = true;
            stage.delete(|| Ok(()))?;
        }
        check_output()
    })();
    if deleting {
        if let Err(error) = check_output() {
            return Err(format!(
                "{error}. Recovery file retained at '{}'",
                backup.display()
            ));
        }
    }
    if let Err(e) = fs::remove_file(&backup) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(format!(
                "Cannot remove recovery file '{}': {e}",
                backup.display()
            ));
        }
    }
    fs::remove_dir(&dir)
        .map_err(|e| format!("Check the cleanup directory '{}': {e}", dir.display()))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_survives_edits_to_the_published_file() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("published.data");
        let backup = dir.path().join("merged.data");
        let bytes = [5; 64];
        fs::write(&output, bytes).unwrap();
        let data = Dataset {
            path: output.clone(),
            lineage: Default::default(),
            originals: None,
            bytes: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        };
        let file = fs::File::open(&output).unwrap();
        recovery_copy(&data, &file, &backup, &mut [0; 32], &AtomicBool::new(false)).unwrap();
        fs::write(output, b"replaced").unwrap();
        assert_eq!(fs::read(backup).unwrap(), bytes);
    }

    #[test]
    fn staging_restores_zip_and_adjacent_receipt() {
        let root = tempfile::tempdir().unwrap();
        let zip = root.path().join("previous.zip");
        let record = crate::zip_checksum::receipt_path(&zip);
        fs::write(&zip, b"archive").unwrap();
        fs::write(&record, b"receipt").unwrap();
        let input = Dataset {
            path: root.path().join("previous.data"),
            lineage: Default::default(),
            originals: None,
            bytes: 32,
            sha256: String::new(),
        };
        let pair = Pair {
            file: &Original::snapshot(&zip).unwrap(),
            sidecar: &Original::snapshot(&record).unwrap(),
            input: &input,
            kind: Kind::Archive,
        };
        {
            let staged = Staged::stage(&pair, &mut HashSet::new()).unwrap();
            assert!(!zip.exists() && !record.exists());
            assert!(staged.dir.starts_with(root.path().canonicalize().unwrap()));
            assert!(staged.dir.join("previous.zip").is_file());
            assert!(staged.dir.join("previous.zip.sha256.json").is_file());
            // Dropping the plan before deletion simulates cancellation.
        }
        assert_eq!(fs::read(&record).unwrap(), b"receipt");
        assert_eq!(fs::read(&zip).unwrap(), b"archive");
        let pair = Pair {
            file: &Original::snapshot(&zip).unwrap(),
            sidecar: &Original::snapshot(&record).unwrap(),
            ..pair
        };
        fs::write(&zip, b"replacement").unwrap();
        assert!(Staged::stage(&pair, &mut HashSet::new()).is_err());
        assert_eq!(fs::read(&record).unwrap(), b"receipt");
        assert_eq!(fs::read(&zip).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn staging_rolls_back_on_conflict_without_replacing_a_new_file() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("source.data");
        let json = companion(&data, "meta.json");
        fs::write(&data, [1; 32]).unwrap();
        fs::write(&json, b"metadata").unwrap();
        let pair = Pair {
            file: &Original::snapshot(&data).unwrap(),
            sidecar: &Original::snapshot(&json).unwrap(),
            kind: Kind::Dataset,
            input: &Dataset {
                path: data.clone(),
                lineage: Default::default(),
                originals: None,
                bytes: 32,
                sha256: String::new(),
            },
        };
        // If the second move fails, the first (metadata) move is undone.
        fs::write(&data, b"other data").unwrap();
        assert!(Staged::stage(&pair, &mut HashSet::new()).is_err());
        assert_eq!(fs::read(&json).unwrap(), b"metadata");
        assert_eq!(fs::read(&data).unwrap(), b"other data");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);

        let pair = Pair {
            file: &Original::snapshot(&data).unwrap(),
            sidecar: &Original::snapshot(&json).unwrap(),
            kind: Kind::Dataset,
            ..pair
        };
        let staged = Staged::stage(&pair, &mut HashSet::new()).unwrap();
        let saved = staged.dir.join("source.data");
        fs::write(&data, b"new arrival").unwrap();
        drop(staged);
        assert_eq!(fs::read(&json).unwrap(), b"metadata");
        assert_eq!(fs::read(&data).unwrap(), b"new arrival");
        assert_eq!(fs::read(saved).unwrap(), b"other data");
    }
}
