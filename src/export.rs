use crate::tools::{stream_records, REC_BYTES, STREAM_BYTES};
use flate2::Compression;
use same_file::Handle;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub(crate) const CANCELLED: &str = "Export cancelled";

pub(crate) fn check_cancelled(cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    Ok(())
}

// Keep the size and digest from the verified selection across both prompts.
#[derive(Debug, Clone)]
pub(crate) struct Dataset {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    // Earlier generations represented by this input, excluding its own hash.
    pub lineage: crate::metadata::Lineage,
    pub originals: Option<Box<crate::cleanup::Originals>>,
}

impl Dataset {
    // Each digest counts once per input, even when alternate histories of
    // identical data or a shuffle back to a previous order share a link.
    pub fn hashes(&self) -> impl Iterator<Item = &String> {
        let mut seen = HashSet::new();
        std::iter::once(&self.sha256)
            .chain(&self.lineage.source_hashes)
            .chain(
                self.lineage
                    .source_history
                    .iter()
                    .flat_map(|group| &group.source_hashes),
            )
            .filter(move |hash| seen.insert(*hash))
    }

    // Hash exactly the bytes being copied, even if the source was already scanned.
    pub fn stream_verified(
        &self,
        buf: &mut [u8],
        cancelled: &AtomicBool,
        mut consume: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), String> {
        check_cancelled(cancelled)?;
        let mut hash = Sha256::new();
        let mut remaining = self.bytes;
        let result = stream_records(&self.path, buf, |chunk| {
            check_cancelled(cancelled).map_err(io::Error::other)?;
            remaining = remaining.checked_sub(chunk.len() as u64).ok_or_else(|| {
                io::Error::other(format!(
                    "Input grew during export: '{}'",
                    self.path.display()
                ))
            })?;
            hash.update(chunk);
            consume(chunk)
        });
        check_cancelled(cancelled)?;
        result?;
        if remaining != 0 || !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&self.sha256) {
            return Err(format!("Input changed: '{}'", self.path.display()));
        }
        Ok(())
    }
}

fn regular_file(path: &Path) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Expected a regular file: '{}'", path.display()));
    }
    Ok(meta)
}

fn validate_input(input: &Dataset) -> Result<(), String> {
    let path = &input.path;
    let meta = regular_file(path)?;
    if meta.len() % REC_BYTES as u64 != 0 {
        return Err(format!(
            "Input '{}' is misaligned ({} bytes not divisible by {REC_BYTES})",
            path.display(),
            meta.len()
        ));
    }
    if meta.len() != input.bytes {
        return Err(format!("Input size changed: '{}'", path.display()));
    }
    Ok(())
}

fn validate_inputs(inputs: &[Dataset], cancelled: &AtomicBool) -> Result<u64, String> {
    if inputs.is_empty() {
        return Err("Select at least one .data file to export".into());
    }
    let mut seen = HashSet::new();
    let mut hashes = HashSet::new();
    let mut total = 0u64;
    for input in inputs {
        check_cancelled(cancelled)?;
        validate_input(input)?;
        // Enforce disjoint sources at the write boundary as well as the picker.
        for hash in input.hashes() {
            if !hashes.insert(hash.to_ascii_lowercase()) {
                return Err(format!("Overlapping source in '{}'", input.path.display()));
            }
        }
        let path = &input.path;
        if input.bytes == 0 {
            return Err(format!("Empty input file: '{}'", path.display()));
        }
        let handle = Handle::from_file(crate::publication::open_input(path)?.0)
            .map_err(|e| format!("Failed opening '{}': {e}", path.display()))?;
        // Avoid holding one descriptor per input on Unix. Windows file IDs
        // require the handles to stay open until comparisons are complete.
        #[cfg(unix)]
        let handle = (handle.dev(), handle.ino());
        if !seen.insert(handle) {
            return Err(format!("Duplicate input file: '{}'", path.display()));
        }
        total = total
            .checked_add(input.bytes)
            .ok_or("Total dataset size overflows u64")?;
    }
    Ok(total)
}

// Publish each completed step separately. Cancelling ZIP creation leaves
// the plain merge and optional JSON intact.
fn write_new<T>(
    destination: &Path,
    cancelled: &AtomicBool,
    verify: impl FnOnce() -> Result<(), String>,
    write: impl FnOnce(&mut BufWriter<&fs::File>) -> Result<T, String>,
) -> Result<T, String> {
    check_cancelled(cancelled)?;
    if destination.symlink_metadata().is_ok() {
        return Err(format!(
            "Output already exists: '{}'",
            destination.display()
        ));
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating '{}': {e}", parent.display()))?;
    let temp = crate::publication::new_output(parent)
        .map_err(|e| format!("Failed creating export in '{}': {e}", parent.display()))?;
    let mut writer = BufWriter::new(temp.as_file());
    let result = write(&mut writer)?;
    writer
        .flush()
        .map_err(|e| format!("Failed flushing export: {e}"))?;
    drop(writer);
    check_cancelled(cancelled)?;
    temp.as_file()
        .sync_all()
        .map_err(|e| format!("Failed syncing export: {e}"))?;
    check_cancelled(cancelled)?;
    verify()?;
    check_cancelled(cancelled)?;
    temp.persist_noclobber(destination)
        .map_err(|e| format!("Failed saving '{}': {e}", destination.display()))?;
    Ok(result)
}

pub(crate) fn merge_verified(
    inputs: &[Dataset],
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<Dataset, String> {
    let bytes = validate_inputs(inputs, cancelled)?;
    crate::space::check_merge(destination.parent(), None, bytes)?;
    write_new(
        destination,
        cancelled,
        || Ok(()),
        |out| {
            let mut buf = vec![0; STREAM_BYTES];
            let mut merged = Sha256::new();
            for input in inputs {
                input.stream_verified(&mut buf, cancelled, |chunk| {
                    merged.update(chunk);
                    out.write_all(chunk)
                })?;
            }
            Ok(Dataset {
                path: destination.to_owned(),
                lineage: Default::default(),
                originals: None,
                bytes,
                sha256: format!("{:x}", merged.finalize()),
            })
        },
    )
}

pub(crate) fn write_json(
    data: &Dataset,
    path: &Path,
    bytes: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), String> {
    // A different same-size file can arrive even before the JSON prompt.
    // Check the digest that was computed while merging, then check the
    // file identity again immediately before publishing the sidecar.
    let verify = || {
        let before = regular_file(&data.path)?;
        data.stream_verified(&mut vec![0; STREAM_BYTES], cancelled, |_| Ok(()))?;
        if !crate::publication::unchanged(&before, &regular_file(&data.path)?) {
            return Err(format!("Merged file changed: '{}'", data.path.display()));
        }
        Ok(())
    };
    write_new(path, cancelled, verify, |out| {
        out.write_all(bytes)
            .map_err(|e| format!("Failed writing '{}': {e}", path.display()))
    })
}

// Use flat, portable entry names. A backslash in a Unix filename can
// become a path separator when the same archive is opened on Windows.
fn entry_name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.contains(['\\', ':']))
        .ok_or_else(|| format!("Invalid ZIP filename: '{}'", path.display()))
}

fn zip_options(bytes: u64) -> SimpleFileOptions {
    // Reserve ZIP64 size fields before streaming. Include headroom for
    // DEFLATE expansion when a nearly 4 GiB entry is incompressible.
    let large = bytes.saturating_add(bytes / 100) >= u64::from(u32::MAX);
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(Compression::fast().level().into()))
        .large_file(large)
}

pub(crate) fn write_zip(
    input: &Dataset,
    json: Option<(&Path, &[u8])>,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<Option<crate::zip_checksum::Receipt>, String> {
    check_cancelled(cancelled)?;
    validate_input(input)?;
    let checksum = write_new(
        destination,
        cancelled,
        || Ok(()),
        |out| {
            let mut zip = ZipWriter::new(out);
            zip.start_file(entry_name(&input.path)?, zip_options(input.bytes))
                .map_err(|e| format!("Failed starting ZIP: {e}"))?;
            let mut buf = vec![0; STREAM_BYTES];
            input.stream_verified(&mut buf, cancelled, |chunk| zip.write_all(chunk))?;
            check_cancelled(cancelled)?;

            if let Some((path, expected)) = json {
                regular_file(path)?;
                let (mut file, meta) = crate::publication::open_input(path)?;
                let changed = || format!("Metadata changed: '{}'", path.display());
                if meta.len() != expected.len() as u64 {
                    return Err(changed());
                }
                zip.start_file(entry_name(path)?, zip_options(meta.len()))
                    .map_err(|e| format!("Failed starting ZIP metadata: {e}"))?;
                for chunk in expected.chunks(buf.len()) {
                    check_cancelled(cancelled)?;
                    let actual = &mut buf[..chunk.len()];
                    file.read_exact(actual).map_err(|_| changed())?;
                    if actual != chunk {
                        return Err(changed());
                    }
                    zip.write_all(chunk)
                        .map_err(|e| format!("Failed adding metadata to ZIP: {e}"))?;
                }
                if file.read(&mut buf[..1]).map_err(|_| changed())? != 0 {
                    return Err(changed());
                }
            }
            check_cancelled(cancelled)?;
            // ZIP rewrites headers as it seeks. Hash the finalized file, not
            // the sequence of writes, before exposing it under the final name.
            let writer = zip
                .finish()
                .map_err(|e| format!("Failed finishing ZIP: {e}"))?;
            writer
                .flush()
                .map_err(|e| format!("Failed flushing ZIP: {e}"))?;
            crate::zip_checksum::measure(writer.get_ref(), &mut buf, cancelled)
        },
    )?;
    Ok(checksum.record(input, destination, json.map(|(_, bytes)| bytes), cancelled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use zip::ZipArchive;

    fn dataset(path: &Path) -> Dataset {
        let data = fs::read(path).unwrap();
        Dataset {
            path: path.to_owned(),
            lineage: Default::default(),
            originals: None,
            bytes: data.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&data)),
        }
    }

    fn merge(paths: &[PathBuf], out: &Path) -> Result<Dataset, String> {
        let inputs: Vec<_> = paths.iter().map(|p| dataset(p)).collect();
        merge_verified(&inputs, out, &AtomicBool::new(false))
    }

    fn check_zip(path: &Path, expected: &[(&str, &[u8])]) {
        let mut zip = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        assert_eq!(zip.len(), expected.len());
        for &(name, contents) in expected {
            let mut file = zip.by_name(name).unwrap();
            assert_eq!(file.compression(), CompressionMethod::Deflated);
            let mut decoded = Vec::new();
            file.read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, contents);
        }
    }

    #[test]
    fn plain_and_zip_preserve_order_across_chunks() {
        let dir = tempdir().unwrap();
        let inputs = [dir.path().join("z.data"), dir.path().join("a.data")];
        let mut expected = vec![42; STREAM_BYTES + REC_BYTES];
        fs::write(&inputs[0], &expected).unwrap();
        fs::write(&inputs[1], [17; REC_BYTES]).unwrap();
        expected.extend([17; REC_BYTES]);

        let plain = dir.path().join("new/plain.data");
        let merged = merge(&inputs, &plain).unwrap();
        assert_eq!(merged.path, plain);
        assert_eq!(merged.bytes, expected.len() as u64);
        assert_eq!(merged.sha256, format!("{:x}", Sha256::digest(&expected)));
        assert_eq!(fs::read(&plain).unwrap(), expected);

        let cancel = AtomicBool::new(false);
        let meta = plain.with_extension("meta.json");
        let json = br#"{"contributor":"A & B"}"#;
        write_json(&merged, &meta, json, &cancel).unwrap();
        let both = plain.with_extension("zip");
        write_zip(&merged, Some((&meta, json)), &both, &cancel).unwrap();
        check_zip(
            &both,
            &[("plain.data", &expected), ("plain.meta.json", json)],
        );
        let data_only = dir.path().join("only.zip");
        write_zip(&merged, None, &data_only, &cancel).unwrap();
        check_zip(&data_only, &[("plain.data", &expected)]);
        assert_eq!(fs::read(&meta).unwrap(), json);
        assert_eq!(fs::read(&plain).unwrap(), expected);
    }

    #[test]
    fn empty_cli_result_can_be_zipped() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("empty.data");
        fs::write(&input, []).unwrap();
        let zip = input.with_extension("zip");
        write_zip(&dataset(&input), None, &zip, &AtomicBool::new(false)).unwrap();
        check_zip(&zip, &[("empty.data", &[])]);
    }

    #[test]
    fn changed_json_cannot_be_bundled() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.data");
        let meta = path.with_extension("meta.json");
        let zip = path.with_extension("zip");
        fs::write(&path, [1; REC_BYTES]).unwrap();
        let source = dataset(&path);
        let cancel = AtomicBool::new(false);
        for contents in ["[]", "{", "{}extra"] {
            fs::write(&meta, contents).unwrap();
            assert!(write_zip(&source, Some((&meta, b"{}")), &zip, &cancel).is_err());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
        fs::remove_file(&meta).unwrap();
        assert!(write_zip(&source, Some((&meta, b"{}")), &zip, &cancel).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn invalid_selection_leaves_no_export_or_temporary_files() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.data");
        let input = dir.path().join("input.data");
        let invalid = dir.path().join("invalid.data");
        fs::write(&input, [3; REC_BYTES]).unwrap();
        assert!(merge(&[], &out).is_err());
        let directory = Dataset {
            path: dir.path().to_owned(),
            ..dataset(&input)
        };
        assert!(merge_verified(&[directory], &out, &AtomicBool::new(false)).is_err());
        for size in [0, REC_BYTES - 1, REC_BYTES + 1] {
            fs::write(&invalid, vec![1; size]).unwrap();
            assert!(merge(&[input.clone(), invalid.clone()], &out).is_err());
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn overlapping_sources_are_rejected_before_writing() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("a.data");
        let second = dir.path().join("ab.data");
        let output = dir.path().join("merged.data");
        fs::write(&first, [1; REC_BYTES]).unwrap();
        fs::write(&second, [2; 2 * REC_BYTES]).unwrap();
        let a = dataset(&first);
        let mut ab = dataset(&second);
        ab.lineage.source_hashes.push(a.sha256.to_ascii_uppercase());
        let err = merge_verified(&[a, ab], &output, &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("Overlapping source"));
        assert!(!output.exists());
    }

    #[test]
    fn duplicate_paths_and_hard_links_are_rejected() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("input.data");
        let link = dir.path().join("link.data");
        let out = dir.path().join("out.data");
        fs::write(&input, [1; REC_BYTES]).unwrap();
        fs::hard_link(&input, &link).unwrap();
        for alias in [input.clone(), link] {
            assert!(merge(&[input.clone(), alias], &out).is_err());
            assert!(!out.exists());
        }
    }

    #[test]
    fn existing_destination_and_inputs_are_preserved() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("input.data");
        let out = dir.path().join("out.data");
        fs::write(&input, [1; REC_BYTES]).unwrap();
        fs::write(&out, b"keep").unwrap();
        let cancel = AtomicBool::new(false);
        for path in [&input, &out] {
            assert!(merge(std::slice::from_ref(&input), path).is_err());
            assert!(write_zip(&dataset(&input), None, path, &cancel).is_err());
            assert!(write_json(&dataset(&input), path, b"{}", &cancel).is_err());
        }
        assert_eq!(fs::read(&input).unwrap(), [1; REC_BYTES]);
        assert_eq!(fs::read(&out).unwrap(), b"keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn cancellation_stops_a_verified_copy_at_a_chunk_boundary() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("input.data");
        fs::write(&path, [1; REC_BYTES * 3]).unwrap();
        let input = dataset(&path);
        let cancelled = AtomicBool::new(false);
        let mut chunks = 0;
        let result = input.stream_verified(&mut [0; REC_BYTES], &cancelled, |_| {
            chunks += 1;
            cancelled.store(true, Ordering::Release);
            Ok(())
        });
        assert_eq!(result.unwrap_err(), "Export cancelled");
        assert_eq!(chunks, 1);
        let out = dir.path().join("out.zip");
        assert!(write_zip(&input, None, &out, &cancelled).is_err());
        assert!(write_json(&input, &path.with_extension("meta.json"), b"{}", &cancelled).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
