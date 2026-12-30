//! Portable merge metadata. A merge has no single engine, host, or run time.
//! Keep direct inputs distinct from the hashes inherited from older merges.
use crate::export::{check_cancelled, Dataset};
use crate::tools::REC_BYTES;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub(crate) fn companion(path: &Path, extension: &str) -> PathBuf {
    if path.extension().is_some_and(|ext| ext == "data") {
        path.with_extension(extension)
    } else {
        path.with_added_extension(extension)
    }
}

// Shared subset of a generated run and a previous merge. Never follow paths
// from the JSON. Associate a sidecar only with bytes this merge actually read.
#[derive(Deserialize)]
struct Details {
    kind: Option<String>,
    shuffled: Option<bool>,
    sources: Option<Vec<RecordedSource>>,
    run_id: Option<String>,
    data_file: String,
    data_bytes: u64,
    record_bytes: usize,
    total_positions: u64,
    sha256: String,
    contributor: String,
    total_games: Option<u64>,
    white_wins: Option<u64>,
    draws: Option<u64>,
    black_wins: Option<u64>,
}

#[derive(Deserialize)]
struct RecordedSource {
    data_file: String,
    data_bytes: u64,
    sha256: String,
    #[serde(flatten)]
    lineage: Lineage,
}

// A group records one way of constructing a dataset. Two verified copies
// can have the same bytes but different groupings (e.g. A+B+C and AB+C).
#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct SourceGroup {
    pub sha256: String,
    pub source_hashes: Vec<String>,
}

// Keep direct inputs and the earlier links between them, so resolving AB
// later still reveals the repeat in a merge of AB and BC. A flat set loses
// this information when an intermediate file is removed.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub(crate) struct Lineage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_history: Vec<SourceGroup>,
}

impl Lineage {
    pub fn add_group(&mut self, root: &str, sha256: &str, hashes: &[String]) {
        if hashes.is_empty() {
            return;
        }
        if root == sha256 && self.source_hashes.is_empty() {
            self.source_hashes = hashes.to_vec();
        } else {
            self.source_history.push(SourceGroup {
                sha256: sha256.to_owned(),
                source_hashes: hashes.to_vec(),
            });
        }
    }

    fn normalize(&mut self, root: &str) -> Option<()> {
        if self.source_hashes.is_empty() && !self.source_history.is_empty() {
            return None;
        }
        for group in &mut self.source_history {
            if !valid_hash(&group.sha256) || group.source_hashes.is_empty() {
                return None;
            }
            group.sha256.make_ascii_lowercase();
        }
        for h in self.source_hashes.iter_mut().chain(
            self.source_history
                .iter_mut()
                .flat_map(|group| &mut group.source_hashes),
        ) {
            if !valid_hash(h) {
                return None;
            }
            h.make_ascii_lowercase();
        }
        self.source_history.sort_unstable();
        self.source_history.dedup();
        // An unrelated link must never alter the history of a different
        // dataset in the picker. Walk only groups reachable from this input.
        let mut links = std::collections::HashMap::new();
        for group in &self.source_history {
            links
                .entry(group.sha256.as_str())
                .or_insert_with(Vec::new)
                .extend(group.source_hashes.iter().map(String::as_str));
        }
        let mut pending = vec![root];
        pending.extend(self.source_hashes.iter().map(String::as_str));
        while let Some(hash) = pending.pop() {
            if let Some(children) = links.remove(hash) {
                pending.extend(children);
            }
        }
        links.is_empty().then_some(())
    }
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Details {
    fn describes(&self, path: &Path, bytes: u64) -> bool {
        self.data_file.rsplit(['/', '\\']).next() == path.file_name().and_then(|s| s.to_str())
            && self.data_bytes == bytes
            && self.record_bytes == REC_BYTES
            && self.total_positions.checked_mul(REC_BYTES as u64) == Some(bytes)
    }

    fn matches(&self, input: &Dataset) -> bool {
        self.describes(&input.path, input.bytes) && self.sha256.eq_ignore_ascii_case(&input.sha256)
    }

    fn lineage(&self) -> Option<Lineage> {
        if self.kind.as_deref() != Some("merge") {
            return None;
        }
        let mut total = 0u64;
        let mut lineage = Lineage::default();
        let root = self.sha256.to_ascii_lowercase();
        for source in self
            .sources
            .as_ref()
            .filter(|sources| !sources.is_empty())?
        {
            if source.data_file.is_empty()
                || source.data_bytes % REC_BYTES as u64 != 0
                || !valid_hash(&source.sha256)
                || (source.lineage.source_hashes.is_empty()
                    && !source.lineage.source_history.is_empty())
            {
                return None;
            }
            total = total.checked_add(source.data_bytes)?;
            if source.data_bytes == 0 {
                // These sources supply no chunks to the segment verifier.
                if !source
                    .sha256
                    .eq_ignore_ascii_case(&format!("{:x}", Sha256::digest([])))
                    || !source.lineage.source_hashes.is_empty()
                {
                    return None;
                }
                continue;
            }
            let hash = source.sha256.to_ascii_lowercase();
            // Preserve multiplicity in each group. A one-input copy can
            // share its source's digest and should inherit its links.
            if hash != root {
                lineage.source_hashes.push(hash.clone());
            } else if source.data_bytes != self.data_bytes {
                return None;
            }
            lineage.add_group(&root, &hash, &source.lineage.source_hashes);
            lineage
                .source_history
                .extend_from_slice(&source.lineage.source_history);
        }
        lineage.normalize(&root)?;
        (total == self.data_bytes).then_some(lineage)
    }
}

// Verify plain source ranges as they pass through either the quit scan or
// the standalone merger. A range can start or end anywhere inside a buffer.
struct Segments {
    pending: VecDeque<(u64, String)>,
    hash: Sha256,
}

impl Segments {
    fn new(details: Details) -> Option<Self> {
        if details.shuffled == Some(true) {
            return None; // Only the whole-file digest survives a shuffle.
        }
        let pending = details
            .sources?
            .into_iter()
            .filter(|part| part.data_bytes > 0)
            .map(|part| (part.data_bytes, part.sha256))
            .collect();
        Some(Self {
            pending,
            hash: Sha256::new(),
        })
    }

    fn update(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let (left, expected) = self
                .pending
                .front_mut()
                .ok_or_else(|| std::io::Error::other("Missing source"))?;
            let n = (*left).min(bytes.len() as u64) as usize;
            self.hash.update(&bytes[..n]);
            bytes = &bytes[n..];
            *left -= n as u64;
            if *left == 0 {
                if !format!("{:x}", self.hash.finalize_reset()).eq_ignore_ascii_case(expected) {
                    return Err(std::io::Error::other("Source hash mismatch"));
                }
                self.pending.pop_front();
            }
        }
        Ok(())
    }
}

fn is_merge(value: &serde_json::Value) -> bool {
    value.get("kind").is_some() || value.get("sources").is_some()
}

// Only interactive CLI merges can create new JSON or offer source cleanup.
// Capture the history before reading and validate it against those exact
// bytes, including when a new shuffle destroys their original boundaries.
#[derive(Default)]
pub(crate) struct InputDigest {
    whole: Sha256,
    expected: Option<String>,
    segments: Option<Segments>,
    lineage: Lineage,
}

impl InputDigest {
    pub(crate) fn new(path: &Path, bytes: u64) -> Result<Self, String> {
        let sidecar = companion(path, "meta.json");
        let invalid = || format!("Invalid merge history in '{}'", sidecar.display());
        let (file, _) = crate::publication::open_input(&sidecar)?;
        let value = serde_json::from_reader(BufReader::new(file)).map_err(|_| invalid())?;
        if !is_merge(&value) {
            return Ok(Self::default());
        }
        let details: Details = serde_json::from_value(value).map_err(|_| invalid())?;
        if !details.describes(path, bytes) || !valid_hash(&details.sha256) {
            return Err(invalid());
        }
        let lineage = details.lineage().ok_or_else(invalid)?;
        Ok(Self {
            whole: Sha256::new(),
            expected: Some(details.sha256.to_ascii_lowercase()),
            segments: Segments::new(details),
            lineage,
        })
    }

    pub(crate) fn update(&mut self, path: &Path, chunk: &[u8]) -> std::io::Result<()> {
        self.whole.update(chunk);
        if let Some(segments) = &mut self.segments {
            segments.update(chunk).map_err(|error| {
                std::io::Error::other(format!(
                    "Invalid merge history in '{}': {error}",
                    companion(path, "meta.json").display()
                ))
            })?;
        }
        Ok(())
    }

    pub(crate) fn verify(&self, path: &Path) -> Result<(), String> {
        if self
            .segments
            .as_ref()
            .is_some_and(|s| !s.pending.is_empty())
            || self
                .expected
                .as_ref()
                .is_some_and(|hash| *hash != format!("{:x}", self.whole.clone().finalize()))
        {
            return Err(format!(
                "Invalid merge history in '{}': data checksum mismatch",
                companion(path, "meta.json").display()
            ));
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> (String, Lineage) {
        (format!("{:x}", self.whole.finalize()), self.lineage)
    }
}

// Never use a name from the sidecar to locate another file. Only the sibling
// pair opened by the directory scan can supply a dataset and its metadata.
pub(crate) fn verified_candidate(
    path: &Path,
    buf: &mut [u8],
    cancelled: &AtomicBool,
) -> Option<Dataset> {
    let originals = crate::cleanup::Originals::snapshot(path)?;
    let (file, _) = crate::publication::open_input(&companion(path, "meta.json")).ok()?;
    let value: serde_json::Value = serde_json::from_reader(BufReader::new(file)).ok()?;
    let is_merge = is_merge(&value);
    if !is_merge {
        // A generated run must have the full finalization record.
        crate::writer::RunMetadata::deserialize(&value).ok()?;
    }
    let details: Details = serde_json::from_value(value).ok()?;
    let lineage = if is_merge {
        details.lineage()?
    } else {
        Lineage::default()
    };
    let input = Dataset {
        path: path.to_owned(),
        bytes: path.metadata().ok()?.len(),
        sha256: details.sha256.to_ascii_lowercase(),
        lineage,
        originals: Some(originals),
    };
    if input.bytes == 0
        || !valid_hash(&input.sha256)
        || !details.matches(&input)
        || details.run_id.as_deref()? != path.file_stem()?.to_str()?
    {
        return None;
    }
    let mut segments = Segments::new(details);
    input
        .stream_verified(buf, cancelled, |chunk| {
            segments
                .as_mut()
                .map_or(Ok(()), |parts| parts.update(chunk))
        })
        .ok()?;
    if segments.is_some_and(|parts| !parts.pending.is_empty()) {
        return None;
    }
    input.originals.as_ref()?.matches(path).then_some(input)
}

fn matching_details(input: &Dataset) -> Option<Details> {
    let path = companion(&input.path, "meta.json");
    if !input.originals.as_ref()?.matches(&input.path) {
        return None;
    }
    let (file, _) = crate::publication::open_input(&path).ok()?;
    let details: Details = serde_json::from_reader(BufReader::new(file)).ok()?;
    details.matches(input).then_some(details)
}

pub(crate) fn matching_pair(input: &Dataset) -> bool {
    matching_details(input).is_some_and(|m| {
        m.run_id
            .as_deref()
            .is_some_and(|id| input.path.file_stem().and_then(|n| n.to_str()) == Some(id))
    })
}

#[derive(Default)]
struct Contributors {
    seen: HashSet<String>,
    names: Vec<String>,
}

impl Contributors {
    fn add(&mut self, text: &str) {
        // Also handle previously combined names. Keep literal '&' in R&D.
        for name in text.split(" & ").map(str::trim) {
            if !name.is_empty() && self.seen.insert(name.to_owned()) {
                self.names.push(name.to_owned());
            }
        }
    }
}

#[derive(Default)]
struct Games {
    total_games: u64,
    white_wins: u64,
    draws: u64,
    black_wins: u64,
}

impl Games {
    fn include(self, details: &Details) -> Option<Self> {
        let (games, white, draws, black) = (
            details.total_games?,
            details.white_wins?,
            details.draws?,
            details.black_wins?,
        );
        if white.checked_add(draws)?.checked_add(black)? != games {
            return None;
        }
        Some(Self {
            total_games: self.total_games.checked_add(games)?,
            white_wins: self.white_wins.checked_add(white)?,
            draws: self.draws.checked_add(draws)?,
            black_wins: self.black_wins.checked_add(black)?,
        })
    }
}

#[derive(Serialize)]
struct Source<'a> {
    data_file: &'a str,
    data_bytes: u64,
    sha256: &'a str,
    #[serde(flatten)]
    lineage: Lineage,
    contributor: Option<String>,
}

fn filename(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("Invalid dataset name '{}'", path.display()))
}

pub(crate) fn merged_json(
    merged: &Dataset,
    inputs: &[Dataset],
    shuffled: bool,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut contributors = Contributors::default();
    let mut games = Some(Games::default());
    let mut sources = Vec::with_capacity(inputs.len());
    for input in inputs {
        check_cancelled(cancelled)?;
        let details = matching_details(input);
        games = games.and_then(|total| total.include(details.as_ref()?));
        // Both entry points supply verified history. Never re-import
        // unchecked source hashes from a sidecar when writing new JSON.
        let contributor = details.map(|m| m.contributor.trim().to_owned());
        if let Some(name) = &contributor {
            contributors.add(name);
        }
        sources.push(Source {
            data_file: filename(&input.path)?,
            data_bytes: input.bytes,
            sha256: &input.sha256,
            lineage: input.lineage.clone(),
            contributor,
        });
    }

    // Raw CLI inputs can lack metadata. A missing game count must not turn
    // into a plausible-looking partial total. Positions always come from bytes.
    let data_file = filename(&merged.path)?;
    let json = serde_json::json!({
        "kind": "merge",
        "run_id": data_file.strip_suffix(".data").unwrap_or(data_file),
        "nekogen_version": env!("CARGO_PKG_VERSION"),
        "merged_at": chrono::Utc::now(),
        "data_file": data_file,
        "record_bytes": REC_BYTES,
        "data_bytes": merged.bytes,
        "total_positions": merged.bytes / REC_BYTES as u64,
        "sha256": merged.sha256,
        "shuffled": shuffled,
        "contributor": contributors.names.join(" & "),
        "total_games": games.as_ref().map(|g| g.total_games),
        "white_wins": games.as_ref().map(|g| g.white_wins),
        "draws": games.as_ref().map(|g| g.draws),
        "black_wins": games.as_ref().map(|g| g.black_wins),
        "sources": sources,
    });
    serde_json::to_vec_pretty(&json).map_err(|e| format!("Cannot serialize merge metadata: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_before_deduplication_and_preserve_first_spelling_and_order() {
        let mut names = Contributors::default();
        for s in ["  Ada  ", " Béa & Ada ", " ", "Béa", "R&D", "Ada  &  Ren  "] {
            names.add(s);
        }
        assert_eq!(names.names.join(" & "), "Ada & Béa & R&D & Ren");
    }

    #[test]
    fn missing_or_stale_sidecars_never_invent_statistics() {
        let dir = tempfile::tempdir().unwrap();
        let mut input = Dataset {
            lineage: Default::default(),
            originals: None,
            path: dir.path().join("raw.data"),
            bytes: 32,
            sha256: "0".repeat(64),
        };
        std::fs::write(&input.path, [0; 32]).unwrap();
        let sidecar = companion(&input.path, "meta.json");
        let cancelled = AtomicBool::new(false);
        for stale in [false, true] {
            if stale {
                std::fs::write(
                    &sidecar,
                    serde_json::json!({
                        "data_file": "raw.data", "record_bytes":32, "total_positions":1,
                        "data_bytes":32, "sha256":"1".repeat(64), "contributor":"Wrong",
                        "total_games":1, "white_wins":1, "draws":0, "black_wins":0
                    })
                    .to_string(),
                )
                .unwrap();
            }
            input.originals = crate::cleanup::Originals::snapshot(&input.path);
            let bytes =
                merged_json(&input, std::slice::from_ref(&input), true, &cancelled).unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(doc["total_positions"], 1);
            assert!(doc["total_games"].is_null());
            assert!(doc["white_wins"].is_null());
            assert_eq!(doc["contributor"], "");
            assert_eq!(doc["shuffled"], true);
        }
    }
}
