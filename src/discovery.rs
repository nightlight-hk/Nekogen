//! Discover verified datasets for the interactive merge on quit.
use crate::export::Dataset;
use crate::metadata::Lineage;
use crate::tools::STREAM_BYTES;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

// Only scan these two directory levels. Ignore symlinks, archives and files
// without sibling metadata, including any unfinished export.
fn collect_pairs(dir: &Path, current: &Path, cancelled: &AtomicBool) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let entry = entry?;
        let path = entry.path();
        if path != current
            && path.extension().is_some_and(|ext| ext == "data")
            && entry.file_type()?.is_file()
            && path
                .with_extension("meta.json")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

// Older JSON only recorded direct inputs. Join those links by content hash,
// never by filename. An iterative walk also terminates on cyclic metadata.
#[derive(Default)]
struct History<'a> {
    // Deduplicate identical links, retaining alternate groupings for a digest.
    parents: HashMap<&'a str, BTreeSet<&'a [String]>>,
}

impl<'a> History<'a> {
    fn new(inputs: &'a [Dataset]) -> Self {
        let mut history = Self::default();
        for input in inputs {
            let lineage = &input.lineage;
            if !lineage.source_hashes.is_empty() {
                history
                    .parents
                    .entry(&input.sha256)
                    .or_default()
                    .insert(&lineage.source_hashes);
            }
            for group in &lineage.source_history {
                history
                    .parents
                    .entry(&group.sha256)
                    .or_default()
                    .insert(&group.source_hashes);
            }
        }
        history
    }

    fn expand(&self, root: &'a str, cancelled: &AtomicBool) -> HashSet<&'a str> {
        let mut seen = HashSet::new();
        let mut todo = vec![root];
        while let Some(hash) = todo.pop() {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if seen.insert(hash) {
                if let Some(groups) = self.parents.get(hash) {
                    for group in groups {
                        todo.extend(group.iter().map(String::as_str));
                    }
                }
            }
        }
        seen
    }

    // Compare the direct inputs of each merge separately. Alternative
    // decompositions of the same bytes are not additional copies.
    fn has_repeats(&self, group: &'a [String], cancelled: &AtomicBool) -> bool {
        let mut used = HashSet::new();
        for hash in group {
            if self.parents.contains_key(hash.as_str()) {
                if self
                    .expand(hash, cancelled)
                    .into_iter()
                    .any(|h| !used.insert(h))
                {
                    return true;
                }
            } else if !used.insert(hash.as_str()) {
                return true;
            }
        }
        false
    }

    fn lineage(&self, root: &str, hashes: &HashSet<&str>) -> Lineage {
        let mut lineage = Lineage::default();
        for &hash in hashes {
            if let Some(groups) = self.parents.get(hash) {
                for group in groups {
                    lineage.add_group(root, hash, group);
                }
            }
        }
        lineage.source_history.sort_unstable();
        lineage
    }
}

pub(crate) fn prior_runs(
    current: &mut Dataset,
    cancelled: &AtomicBool,
) -> io::Result<Vec<Dataset>> {
    let dir = current
        .path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut files = collect_pairs(dir, &current.path, cancelled)?;
    let exports = dir.join("exports");
    if exports.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        match collect_pairs(&exports, &current.path, cancelled) {
            Ok(more) => files.extend(more),
            Err(e) => eprintln!("Cannot check previous exports ({e})."),
        }
    }
    if files.is_empty() {
        return Ok(Vec::new());
    }
    println!(
        "Checking {} earlier dataset(s) against their metadata...",
        files.len()
    );
    let mut verified = Vec::new();
    let mut buf = vec![0; STREAM_BYTES];
    for path in files {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        if let Some(input) = crate::metadata::verified_candidate(&path, &mut buf, cancelled) {
            verified.push(input);
            continue;
        }
        println!("Skipping incomplete or mismatched dataset {path:?}.");
    }

    // An explicit CLI merge can contain repeats. The automatic workflow
    // cannot safely split such a file, especially after shuffling.
    let history = History::new(&verified);
    let repeated: HashSet<_> = history
        .parents
        .iter()
        .filter(|(_, groups)| {
            groups
                .iter()
                .any(|group| history.has_repeats(group, cancelled))
        })
        .map(|(&hash, _)| hash)
        .collect();
    let current_hashes = history.expand(&current.sha256, cancelled);
    current.lineage = history.lineage(&current.sha256, &current_hashes);
    let mut seen = HashSet::new();
    let mut eligible = Vec::new();
    for input in &verified {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        if !seen.insert(&input.sha256) {
            println!("Skipping identical dataset {:?}.", input.path);
            continue;
        }
        let hashes = history.expand(&input.sha256, cancelled);
        if !hashes.is_disjoint(&current_hashes) || !hashes.is_disjoint(&repeated) {
            println!(
                "Skipping {:?} because it overlaps the current run or contains repeated sources.",
                input.path
            );
        } else {
            eligible.push(Dataset {
                lineage: history.lineage(&input.sha256, &hashes),
                path: input.path.clone(),
                sha256: input.sha256.clone(),
                bytes: input.bytes,
                originals: input.originals.clone(),
            });
        }
    }
    Ok(eligible)
}
