use crate::chess::{perft, Board, XorShift64};
use crate::export::Dataset;
use crate::metadata::InputDigest;
use crate::publication::open_input;
use crate::shutdown::check_cancelled;
use bulletformat::{BulletFormat, ChessBoard};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) const REC_BYTES: usize = std::mem::size_of::<ChessBoard>();
// Saved games have no delimiters. Reuse one record-aligned MiB for sequential copies.
pub(crate) const STREAM_BYTES: usize = 32 * 1024 * REC_BYTES;
const DEFAULT_MAX_BUCKETS: usize = 256;
// Keep headroom on systems with a low per-process file descriptor limit.
const OPEN_BUCKETS: usize = 64;

// Each bucket has a BufWriter. Beyond OPEN_BUCKETS, open the file only
// for the duration of a buffered write, preserving the seeded bucket order.
enum BucketFile<'a> {
    Open(File),
    OnDemand(&'a Path),
}

impl Write for BucketFile<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Open(file) => file.write(buf),
            Self::OnDemand(path) => File::options().append(true).open(path)?.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Open(file) => file.flush(),
            Self::OnDemand(_) => Ok(()),
        }
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(base_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(base_dir)
            .map_err(|e| format!("Failed creating temp base dir '{}': {e}", base_dir.display()))?;
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0u32..1000 {
            let candidate = base_dir.join(format!(".nekogen_merge_tmp_{pid}_{nanos}_{attempt}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "Failed creating temp dir '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        }
        Err("Failed creating unique temporary directory for merge".to_string())
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn canonicalize_output(path: &Path) -> Result<PathBuf, String> {
    // Path::file_name strips trailing separators and "/.". Never turn a
    // directory-only argument such as "result.data/" into an overwrite.
    let file_name = path
        .file_name()
        .filter(|name| {
            path.as_os_str()
                .as_encoded_bytes()
                .ends_with(name.as_encoded_bytes())
        })
        .ok_or_else(|| format!("Invalid output file path '{}'", path.display()))?;
    if path
        .try_exists()
        .map_err(|e| format!("Failed checking '{}': {e}", path.display()))?
    {
        return fs::canonicalize(path)
            .map_err(|e| format!("Failed resolving output path '{}': {e}", path.display()));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|e| {
        format!(
            "Failed creating output directory '{}': {e}",
            parent.display()
        )
    })?;
    let canon_parent = fs::canonicalize(parent).map_err(|e| {
        format!(
            "Failed resolving output directory '{}': {e}",
            parent.display()
        )
    })?;
    Ok(canon_parent.join(file_name))
}

// The output must be distinct from every path offered in the picker, even
// when the user leaves some unchecked. Only selected inputs supply records.
#[derive(Default)]
pub(crate) struct MergePlan<'a> {
    all_paths: &'a [PathBuf],
    selected: Vec<MergeInput<'a>>,
}

impl<'a> MergePlan<'a> {
    pub(crate) fn new(paths: &'a [PathBuf]) -> Result<Self, String> {
        let selected = paths
            .iter()
            .map(|p| MergeInput::snapshot(p))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            all_paths: paths,
            selected,
        })
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = (&Path, u64)> {
        self.selected
            .iter()
            .map(|input| (input.path, input.initial.len()))
    }

    pub(crate) fn select(&mut self, indices: &[usize]) {
        // The menu returns sorted indices, including separate entries for
        // repeated paths. Preserve argument order and the initial snapshots.
        let mut chosen = indices.iter().copied().peekable();
        let mut index = 0;
        self.selected.retain(|_| {
            let keep = chosen.next_if_eq(&index).is_some();
            index += 1;
            keep
        });
    }
}

struct MergeInput<'a> {
    path: &'a Path,
    initial: fs::Metadata,
    // Only original inputs to an interactive merge need provenance. Hash
    // the bytes actually read, before shuffling and without a second pass.
    digest: Option<Box<std::cell::RefCell<InputDigest>>>,
    originals: Option<Box<crate::cleanup::Originals>>,
}

impl<'a> MergeInput<'a> {
    fn snapshot(path: &'a Path) -> Result<Self, String> {
        check_cancelled()?;
        let meta =
            fs::metadata(path).map_err(|e| format!("Failed reading '{}': {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("Expected a regular file: '{}'", path.display()));
        }
        let bytes = meta.len();
        if bytes % REC_BYTES as u64 != 0 {
            return Err(format!(
                "Input '{}' is misaligned ({bytes} bytes not divisible by {REC_BYTES})",
                path.display()
            ));
        }
        Ok(Self {
            path,
            initial: meta,
            digest: None,
            originals: None,
        })
    }

    fn record(&self, chunk: &[u8]) -> std::io::Result<()> {
        if let Some(hash) = &self.digest {
            hash.borrow_mut().update(self.path, chunk)?;
        }
        Ok(())
    }

    fn verify_digest(&self) -> Result<(), String> {
        if let Some(hash) = &self.digest {
            hash.borrow().verify(self.path)?;
        }
        Ok(())
    }

    fn check_size(&self, bytes: u64) -> Result<(), String> {
        if self.initial.len() != bytes {
            return Err(format!(
                "Input size changed during merge: '{}'",
                self.path.display()
            ));
        }
        Ok(())
    }

    fn check_file(&self, meta: &fs::Metadata) -> Result<(), String> {
        self.check_size(meta.len())?;
        if !crate::publication::unchanged(&self.initial, meta) {
            return Err(format!(
                "Input changed during merge: '{}'",
                self.path.display()
            ));
        }
        Ok(())
    }

    fn open(&self) -> Result<File, String> {
        let (file, meta) = open_input(self.path)?;
        self.check_file(&meta)?;
        Ok(file)
    }

    fn stream(
        &self,
        buf: &mut [u8],
        mut consume: impl FnMut(&[u8]) -> std::io::Result<()>,
    ) -> Result<(), String> {
        self.check_size(stream_file(
            self.open()?,
            self.path,
            self.initial.len(),
            buf,
            |chunk| {
                self.record(chunk)?;
                consume(chunk)
            },
        )?)?;
        self.verify_digest()
    }
}

fn verify_inputs(inputs: &[MergeInput<'_>]) -> Result<(), String> {
    for input in inputs {
        check_cancelled()?;
        let meta = fs::metadata(input.path)
            .map_err(|e| format!("Failed reading '{}': {e}", input.path.display()))?;
        input.check_file(&meta)?;
    }
    check_cancelled()
}

fn write_merge_output(
    path: &Path,
    plan: &MergePlan<'_>,
    bytes: u64,
    scratch: Option<&Path>,
    write: impl FnOnce(&mut dyn Write) -> Result<(), String>,
) -> Result<(), String> {
    let inputs = &plan.selected;
    let dest = canonicalize_output(path)?;
    let existing = match fs::metadata(&dest) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed checking '{}': {e}", dest.display())),
    };
    if let Some(meta) = &existing {
        if !meta.is_file() {
            // Pipes and devices accept only a direct stream and cannot be synced.
            crate::space::check_merge(None, scratch, bytes)?;
            #[cfg(unix)]
            if std::os::unix::fs::FileTypeExt::is_fifo(&meta.file_type()) {
                let mut pipe = crate::fifo::PipeWriter::open(&dest, meta)?;
                write(&mut pipe)?;
                return verify_inputs(inputs);
            }
            let mut direct = File::options()
                .write(true)
                .open(&dest)
                .map_err(|e| format!("Failed opening '{}': {e}", dest.display()))?;
            crate::publication::check_stream(&dest, meta, direct.metadata())?;
            write(&mut direct)?;
            return verify_inputs(inputs);
        }
    }

    let output = crate::publication::Output::prepare(&dest, existing.as_ref())?;
    for path_in_list in plan.all_paths {
        check_cancelled()?;
        if output.aliases(path_in_list)? {
            return Err(format!(
                "Output file '{}' must not be the same as any input file",
                path.display()
            ));
        }
    }
    verify_inputs(inputs)?;
    crate::space::check_merge(dest.parent(), scratch, bytes)?;
    let mut temp = output.stage()?;
    write(temp.as_file_mut())?;
    check_cancelled()?;
    output.sync(&temp)?;
    verify_inputs(inputs)?;
    output.publish(temp)
}

fn read_aligned_chunk(reader: &mut impl Read, buf: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("Read error: {e}")),
        }
    }
    if filled % REC_BYTES != 0 {
        return Err(format!(
            "Unexpected truncated record while reading ({filled} bytes not divisible by {REC_BYTES})"
        ));
    }
    Ok(filled)
}

pub(crate) fn stream_records(
    path: &Path,
    buf: &mut [u8],
    consume: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<u64, String> {
    let (reader, meta) = open_input(path)?;
    stream_file(reader, path, meta.len(), buf, consume)
}

fn stream_file(
    mut reader: File,
    path: &Path,
    expected: u64,
    buf: &mut [u8],
    mut consume: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<u64, String> {
    let mut bytes = 0;
    loop {
        check_cancelled()?;
        let n = read_aligned_chunk(&mut reader, buf)?;
        bytes += n as u64;
        if bytes > expected || (n == 0 && bytes != expected) {
            return Err(format!(
                "Input size changed during read: '{}'",
                path.display()
            ));
        }
        if n == 0 {
            return Ok(bytes);
        }
        consume(&buf[..n]).map_err(|e| format!("Failed processing '{}': {e}", path.display()))?;
    }
}

fn round_down_rec(bytes: u64) -> usize {
    let aligned = (bytes / REC_BYTES as u64) * REC_BYTES as u64;
    (aligned as usize).max(REC_BYTES)
}

fn shuffle_and_write_files(
    inputs: &[MergeInput<'_>],
    total_bytes: u64,
    out: &mut dyn Write,
    hasher: &mut Sha256,
    rng: &mut XorShift64,
    delete_inputs_after: bool,
) -> Result<(), String> {
    check_cancelled()?;
    let size = usize::try_from(total_bytes).map_err(|_| "Shuffle buffer is too large")?;
    let mut all = vec![0u8; size];
    let mut offset = 0usize;
    for input in inputs {
        check_cancelled()?;
        let mut f = input.open()?;
        let bytes = input.initial.len();
        if bytes > (size - offset) as u64 {
            return Err(format!(
                "Input size changed during shuffle: '{}'",
                input.path.display()
            ));
        }
        let end = offset + bytes as usize;
        for chunk in all[offset..end].chunks_mut(STREAM_BYTES) {
            check_cancelled()?;
            f.read_exact(chunk)
                .map_err(|e| format!("Failed reading '{}': {e}", input.path.display()))?;
            input.record(chunk).map_err(|e| e.to_string())?;
        }
        input.verify_digest()?;
        offset = end;
    }
    if offset != size {
        return Err("Input size changed during shuffle".into());
    }

    for i in (1..size / REC_BYTES).rev() {
        if i % (STREAM_BYTES / REC_BYTES) == 0 {
            check_cancelled()?;
        }
        let j = rng.next_usize(i + 1);
        if i != j {
            let (head, tail) = all.split_at_mut(i * REC_BYTES);
            head[j * REC_BYTES..][..REC_BYTES].swap_with_slice(&mut tail[..REC_BYTES]);
        }
    }

    for chunk in all.chunks(STREAM_BYTES) {
        check_cancelled()?;
        out.write_all(chunk)
            .map_err(|e| format!("Failed writing shuffled output: {e}"))?;
        hasher.update(chunk);
    }

    if delete_inputs_after {
        for inp in inputs {
            let _ = fs::remove_file(inp.path);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn external_shuffle_into(
    inputs: &[MergeInput<'_>],
    out: &mut dyn Write,
    hasher: &mut Sha256,
    rng: &mut XorShift64,
    mem_budget_bytes: u64,
    max_buckets: usize,
    tmp_root: &Path,
    depth: usize,
    delete_inputs_after: bool,
) -> Result<(), String> {
    check_cancelled()?;
    let total_bytes: u64 = inputs.iter().map(|i| i.initial.len()).sum();
    if total_bytes == 0 {
        if delete_inputs_after {
            for inp in inputs {
                let _ = fs::remove_file(inp.path);
            }
        }
        return Ok(());
    }

    if total_bytes <= mem_budget_bytes {
        return shuffle_and_write_files(inputs, total_bytes, out, hasher, rng, delete_inputs_after);
    }

    // An oversized bucket coexists with its children while we partition it.
    if depth > 0 {
        crate::space::check_merge(None, Some(tmp_root), total_bytes)?;
    }

    let target = (mem_budget_bytes / 4 * 3).max(REC_BYTES as u64);
    let num_buckets = total_bytes.div_ceil(target)
        .clamp(2, max_buckets.max(2) as u64) as usize;
    // Divide a single budget across the writers, even for many small buckets.
    let buf_cap = round_down_rec((mem_budget_bytes / 4 / num_buckets as u64).min(256 * 1024));
    let read_cap = round_down_rec((mem_budget_bytes / 8).min(64 * 1024));

    if depth == 0 {
        println!(
            "External shuffle: {} records ({:.2} MB) across {num_buckets} temp buckets (RAM budget: {:.2} MB)...",
            total_bytes / REC_BYTES as u64,
            total_bytes as f64 / (1024.0 * 1024.0),
            mem_budget_bytes as f64 / (1024.0 * 1024.0)
        );
    }

    let nonce = rng.next_u64();
    let bucket_paths: Vec<_> = (0..num_buckets)
        .map(|b| tmp_root.join(format!("d{depth}_b{b}_{nonce:016x}.tmp")))
        .collect();
    let mut bucket_writers = Vec::with_capacity(num_buckets);
    for (b, bp) in bucket_paths.iter().enumerate() {
        check_cancelled()?;
        let f = File::create(bp)
            .map_err(|e| format!("Failed creating temp bucket '{}': {e}", bp.display()))?;
        let bucket = if b < OPEN_BUCKETS {
            BucketFile::Open(f)
        } else {
            BucketFile::OnDemand(bp)
        };
        bucket_writers.push(BufWriter::with_capacity(buf_cap, bucket));
    }

    // Pass 1: every position can land in any bucket, regardless of input order.
    // With independent uniform draws, shuffling within each bucket then
    // concatenating the buckets gives a uniform permutation of the whole input.
    let mut read_buf = vec![0u8; read_cap];
    for inp in inputs {
        inp.stream(&mut read_buf, |chunk| {
            for rec in chunk.chunks_exact(REC_BYTES) {
                let b = rng.next_usize(num_buckets);
                bucket_writers[b].write_all(rec)?;
            }
            Ok(())
        })?;
    }
    drop(read_buf);

    // Flush and close every Pass-1 writer before opening Pass-2 files (Windows locks & FD limit).
    for (b, mut w) in bucket_writers.into_iter().enumerate() {
        check_cancelled()?;
        w.flush()
            .map_err(|e| format!("Failed flushing temp bucket {b}: {e}"))?;
    }

    if delete_inputs_after {
        for inp in inputs {
            let _ = fs::remove_file(inp.path);
        }
    }

    // Pass 2: shuffle each bucket in RAM (or split recursively if still > mem_budget_bytes).
    for bp in bucket_paths {
        external_shuffle_into(
            &[MergeInput::snapshot(&bp)?],
            out,
            hasher,
            rng,
            mem_budget_bytes,
            max_buckets,
            tmp_root,
            depth + 1,
            true,
        )?;
    }
    Ok(())
}

pub fn inspect_data(path: &Path) -> Result<(), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Failed reading metadata for '{}': {e}", path.display()))?;
    let size = meta.len();
    if size % REC_BYTES as u64 != 0 {
        return Err(format!(
            "Invalid .data alignment: {} bytes is not divisible by {REC_BYTES}",
            size
        ));
    }
    let total = size / REC_BYTES as u64;
    let mut reader = BufReader::with_capacity(1024 * 1024, File::open(path).map_err(|e| e.to_string())?);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 32 * 1024 * REC_BYTES];

    let mut wins = 0u64;
    let mut draws = 0u64;
    let mut losses = 0u64;
    let mut score_sum = 0.0f64;
    let mut abs_score_sum = 0.0f64;
    let mut min_score = i16::MAX;
    let mut max_score = i16::MIN;
    let mut piece_hist = [0u64; 33];

    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) => return Err(format!("Read error: {e}")),
            }
        }
        if filled == 0 {
            break;
        }
        hasher.update(&buf[..filled]);
        let count = filled / REC_BYTES;
        let recs: &[ChessBoard] = unsafe {
            std::slice::from_raw_parts(buf.as_ptr().cast::<ChessBoard>(), count)
        };
        for r in recs {
            let sc = r.score();
            let res = r.result();
            if res > 0.75 {
                wins += 1;
            } else if res < 0.25 {
                losses += 1;
            } else {
                draws += 1;
            }
            score_sum += sc as f64;
            abs_score_sum += (sc as f64).abs();
            min_score = min_score.min(sc);
            max_score = max_score.max(sc);
            let pc = r.occ().count_ones() as usize;
            if pc <= 32 {
                piece_hist[pc] += 1;
            }
        }
    }

    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    println!("File      : {}", path.display());
    println!("Size      : {size} bytes ({:.2} MB)", size as f64 / (1024.0 * 1024.0));
    println!("Records   : {total} ({REC_BYTES} bytes/record, aligned OK)");
    println!("SHA-256   : {sha256}");
    if total > 0 {
        println!(
            "STM W/D/L : {wins} ({:.1}%) / {draws} ({:.1}%) / {losses} ({:.1}%)",
            wins as f64 * 100.0 / total as f64,
            draws as f64 * 100.0 / total as f64,
            losses as f64 * 100.0 / total as f64
        );
        println!(
            "Scores cp : mean={:+.1} | mean|s|={:.1} | min={min_score} | max={max_score}",
            score_sum / total as f64,
            abs_score_sum / total as f64
        );
        let avg_pc: f64 = piece_hist
            .iter()
            .enumerate()
            .map(|(pc, &cnt)| (pc as f64) * (cnt as f64))
            .sum::<f64>()
            / total as f64;
        println!("Pieces    : avg={avg_pc:.2}");
    }
    Ok(())
}

pub fn merge_data(
    out_path: &Path,
    plan: MergePlan<'_>,
    shuffle: bool,
    seed: u64,
    mem_mb: usize,
    temp_dir: Option<&Path>,
    collect_sources: bool,
) -> Result<(Dataset, Vec<Dataset>), String> {
    if mem_mb == 0 {
        return Err("--mem-mb must be at least 1".to_string());
    }
    let mem_budget_bytes = (mem_mb as u64).saturating_mul(1024 * 1024);
    merge_data_impl(
        out_path,
        plan,
        shuffle,
        seed,
        mem_budget_bytes,
        DEFAULT_MAX_BUCKETS,
        temp_dir,
        collect_sources,
    )
}

#[allow(clippy::too_many_arguments)]
fn merge_data_impl(
    out_path: &Path,
    mut plan: MergePlan<'_>,
    shuffle: bool,
    seed: u64,
    mem_budget_bytes: u64,
    max_buckets: usize,
    temp_dir: Option<&Path>,
    collect_sources: bool,
) -> Result<(Dataset, Vec<Dataset>), String> {
    if plan.selected.is_empty() {
        return Err("Provide at least one input .data file".to_string());
    }
    let mem_budget_bytes = mem_budget_bytes.max((64 * REC_BYTES) as u64);

    if collect_sources {
        for input in &mut plan.selected {
            check_cancelled()?;
            input.originals = crate::cleanup::Originals::snapshot(input.path);
            let digest = match &input.originals {
                Some(files) if files.matches(input.path) => {
                    InputDigest::new(input.path, input.initial.len())?
                }
                _ => InputDigest::default(),
            };
            input.digest = Some(Box::new(std::cell::RefCell::new(digest)));
        }
    }
    let inputs = &plan.selected;
    let total_bytes = inputs.iter().try_fold(0u64, |sum, input| {
        sum.checked_add(input.initial.len())
            .ok_or("Total dataset size overflows u64")
    })?;
    let total_recs = total_bytes / REC_BYTES as u64;
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut hasher = Sha256::new();
    let scratch = (shuffle && total_bytes > mem_budget_bytes).then_some(temp_dir.unwrap_or(parent));
    write_merge_output(out_path, &plan, total_bytes, scratch, |w| {
        if !shuffle {
            let mut buf = vec![0u8; STREAM_BYTES];
            for input in inputs {
                input.stream(&mut buf, |chunk| {
                    w.write_all(chunk)?;
                    hasher.update(chunk);
                    Ok(())
                })?;
            }
            return Ok(());
        }

        let mut rng = if seed == 0 {
            XorShift64::from_clock()
        } else {
            XorShift64::new(seed)
        };
        let Some(tmp_root) = scratch else {
            println!(
                "Shuffling {total_recs} record(s) ({:.2} MB) in memory...",
                total_bytes as f64 / (1024.0 * 1024.0)
            );
            return shuffle_and_write_files(inputs, total_bytes, w, &mut hasher, &mut rng, false);
        };
        let tmp_guard = TempDirGuard::create(tmp_root)?;
        external_shuffle_into(
            inputs,
            w,
            &mut hasher,
            &mut rng,
            mem_budget_bytes,
            max_buckets,
            &tmp_guard.path,
            0,
            false,
        )
    })?;

    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    println!(
        "Merged {} file(s) -> {} ({total_recs} records, shuffled={shuffle}, sha256={sha256})",
        inputs.len(),
        out_path.display()
    );
    let sources = plan
        .selected
        .into_iter()
        .filter_map(|input| {
            let (sha256, lineage) = input.digest?.into_inner().finish();
            Some(Dataset {
                path: input.path.to_owned(),
                lineage,
                originals: input.originals,
                bytes: input.initial.len(),
                sha256,
            })
        })
        .collect();
    Ok((
        Dataset {
            path: out_path.to_owned(),
            lineage: Default::default(),
            originals: None,
            bytes: total_bytes,
            sha256,
        },
        sources,
    ))
}

pub fn run_perft_selftest() -> Result<(), String> {
    let cases = [
        ("startpos-d4", "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", false, 4, 197_281u64),
        ("kiwipete-d3", "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1", false, 3, 97_862u64),
        ("pos3-ep-d4", "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1", false, 4, 43_238u64),
        ("pos4-promo-d3", "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1", false, 3, 9_467u64),
        ("c960-sp-0", "bqnb1rkr/pp3ppp/3ppn2/2p5/5P2/P2P4/NPP1P1PP/BQ1RKB1R w HF - 0 1", true, 4, 329_177u64),
        ("c960-rook-edge", "r2k3r/pp1ppppp/2n2n2/2p5/2P5/2N2N2/PP1PPPPP/R2K3R w AHah - 0 1", true, 4, 1_130_116u64),
        ("c960-swap-kr", "7k/8/8/8/8/8/8/2RKR3 w CE - 0 1", true, 4, 7_922u64),
        ("c960-pinned-rook-q", "7k/8/8/8/8/8/8/rRK2R2 w BF - 0 1", true, 4, 45_930u64),
        ("c960-k-on-c1-r-b1", "7k/8/8/8/8/8/8/1RK1R3 w BE - 0 1", true, 4, 8_593u64),
    ];

    for (name, fen, c960, depth, expected) in cases {
        let t0 = Instant::now();
        let b = Board::from_fen(fen, c960)?;
        let got = perft(&b, depth);
        let ms = t0.elapsed().as_millis();
        if got != expected {
            return Err(format!("FAIL {name}: got {got}, expected {expected}"));
        }
        println!("[PASS] {name:20} d={depth} nodes={got:10} ({ms} ms)");
    }

    // bulletformat 32-byte round-trip check
    let mut b = Board::startpos();
    let rec_w = b.to_bulletformat(42, 1.0).ok_or("bulletformat white failed")?;
    let e4 = b.uci_to_move("e2e4").ok_or("e2e4 invalid")?;
    b.make_move(e4);
    let rec_b = b.to_bulletformat(50, 1.0).ok_or("bulletformat black failed")?;
    if rec_w.score() != 42 || rec_w.result() != 1.0 || rec_b.score() != -50 || rec_b.result() != 0.0 {
        return Err("bulletformat STM round-trip check failed".to_string());
    }
    println!("[PASS] bulletformat 32-byte round-trip (W/B POV exact)");
    println!("ALL PERFT & FORMAT SELFTESTS PASSED");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rec(id: u64) -> ChessBoard {
        let wk = (id % 64) as u32;
        let bk = ((id / 64 + 17) % 64) as u32;
        let bk = if bk == wk { (bk + 1) % 64 } else { bk };
        let w_bb = 1u64 << wk;
        let b_bb = 1u64 << bk;
        let mut bb = [0u64; 8];
        bb[0] = w_bb;
        bb[1] = b_bb;
        bb[7] = w_bb | b_bb;
        let score = ((id % 2001) as i16) - 1000;
        let res = match id % 3 {
            0 => 0.0,
            1 => 0.5,
            _ => 1.0,
        };
        ChessBoard::from_raw(bb, (id & 1) as usize, score, res).expect("valid synthetic record")
    }

    fn write_recs(path: &Path, recs: &[ChessBoard]) {
        let raw = unsafe {
            std::slice::from_raw_parts(recs.as_ptr().cast::<u8>(), recs.len() * REC_BYTES)
        };
        fs::write(path, raw).expect("write synthetic .data");
    }

    fn read_raw_recs(path: &Path) -> Vec<[u8; REC_BYTES]> {
        let bytes = fs::read(path).expect("read .data");
        assert_eq!(bytes.len() % REC_BYTES, 0);
        bytes
            .chunks_exact(REC_BYTES)
            .map(|c| {
                let mut arr = [0u8; REC_BYTES];
                arr.copy_from_slice(c);
                arr
            })
            .collect()
    }

    fn sorted_recs(mut recs: Vec<[u8; REC_BYTES]>) -> Vec<[u8; REC_BYTES]> {
        recs.sort_unstable();
        recs
    }

    fn test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("nekogen_test_{name}_{}_{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn assert_no_tmp_leftovers(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.starts_with(".nekogen_merge_tmp_"),
                "leftover temp dir found: {name}"
            );
        }
    }

    #[test]
    fn test_stream_records_bounds_and_truncated_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.data");
        let bytes = vec![7u8; 2 * STREAM_BYTES + REC_BYTES];
        fs::write(&path, &bytes).unwrap();
        let mut buf = vec![0; STREAM_BYTES];
        let mut chunks = Vec::new();
        let read = stream_records(&path, &mut buf, |chunk| {
            chunks.push(chunk.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(read, bytes.len() as u64);
        assert_eq!(chunks, [STREAM_BYTES, STREAM_BYTES, REC_BYTES]);

        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        let mut consumed = 0;
        let err = stream_records(&path, &mut buf, |chunk| {
            consumed += chunk.len();
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("truncated record"));
        assert_eq!(consumed, 2 * STREAM_BYTES);
    }

    #[test]
    fn test_shuffle_rejects_size_changes_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = [dir.path().join("input.data")];
        fs::write(&inputs[0], [1; 2 * REC_BYTES]).unwrap();
        let inputs = [MergeInput::snapshot(&inputs[0]).unwrap()];
        let mut out = tempfile::tempfile().unwrap();
        for expected in [REC_BYTES, 3 * REC_BYTES] {
            let err = shuffle_and_write_files(
                &inputs,
                expected as u64,
                &mut out,
                &mut Sha256::new(),
                &mut XorShift64::new(42),
                false,
            )
            .unwrap_err();
            assert!(err.contains("size changed"));
            assert_eq!(out.metadata().unwrap().len(), 0);
        }
    }

    #[test]
    fn test_merge_streaming_concat() {
        let dir = test_dir("concat");
        let a = dir.join("a.data");
        let b = dir.join("b.data");
        let out = dir.join("out.data");
        let ra: Vec<_> = (0..33001).map(make_rec).collect();
        let rb: Vec<_> = (33001..66000).map(make_rec).collect();
        write_recs(&a, &ra);
        write_recs(&b, &rb);

        merge_data_impl(
            &out,
            MergePlan::new(&[a.clone(), b.clone()]).unwrap(),
            false,
            0,
            u64::MAX,
            256,
            None,
            false,
        )
        .unwrap();
        let mut expected = read_raw_recs(&a);
        expected.extend(read_raw_recs(&b));
        assert_eq!(read_raw_recs(&out), expected);
        assert_no_tmp_leftovers(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_in_memory_shuffle() {
        let dir = test_dir("inmem");
        let a = dir.join("a.data");
        let b = dir.join("b.data");
        let o1 = dir.join("o1.data");
        let o2 = dir.join("o2.data");
        let ra: Vec<_> = (0..250).map(make_rec).collect();
        let rb: Vec<_> = (250..500).map(make_rec).collect();
        write_recs(&a, &ra);
        write_recs(&b, &rb);

        merge_data_impl(
            &o1,
            MergePlan::new(&[a.clone(), b.clone()]).unwrap(),
            true,
            42,
            1024 * 1024,
            256,
            None,
            false,
        )
        .unwrap();
        merge_data_impl(
            &o2,
            MergePlan::new(&[a.clone(), b.clone()]).unwrap(),
            true,
            42,
            1024 * 1024,
            256,
            None,
            false,
        )
        .unwrap();

        let mut expected = read_raw_recs(&a);
        expected.extend(read_raw_recs(&b));
        let got1 = read_raw_recs(&o1);
        let got2 = read_raw_recs(&o2);
        assert_eq!(got1, got2);
        assert_ne!(got1, expected);
        assert_eq!(sorted_recs(got1), sorted_recs(expected));
        assert_no_tmp_leftovers(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_external_bucket_shuffle() {
        let dir = test_dir("ext");
        let a = dir.join("a.data");
        let b = dir.join("b.data");
        let c = dir.join("c.data");
        let o1 = dir.join("o1.data");
        let o2 = dir.join("o2.data");
        let ra: Vec<_> = (0..700).map(make_rec).collect();
        let rb: Vec<_> = (700..1400).map(make_rec).collect();
        let rc: Vec<_> = (1400..2000).map(make_rec).collect();
        write_recs(&a, &ra);
        write_recs(&b, &rb);
        write_recs(&c, &rc);

        // 2000 * 32 = 64 KB total with 8 KB budget -> multi-bucket external shuffle
        let inputs = [a.clone(), b.clone(), c.clone()];
        merge_data_impl(
            &o1,
            MergePlan::new(&inputs).unwrap(),
            true,
            1337,
            8 * 1024,
            256,
            Some(&dir),
            false,
        )
        .unwrap();
        merge_data_impl(
            &o2,
            MergePlan::new(&inputs).unwrap(),
            true,
            1337,
            8 * 1024,
            256,
            Some(&dir),
            false,
        )
        .unwrap();

        let mut expected = read_raw_recs(&a);
        expected.extend(read_raw_recs(&b));
        expected.extend(read_raw_recs(&c));
        let got1 = read_raw_recs(&o1);
        let got2 = read_raw_recs(&o2);
        assert_eq!(got1.len(), 2000);
        assert_eq!(got1, got2);
        assert_ne!(got1, expected);
        assert_eq!(sorted_recs(got1), sorted_recs(expected));
        assert_no_tmp_leftovers(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_shuffle_more_buckets_than_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = [dir.path().join("input.data")];
        let out = dir.path().join("out.data");
        // 4 KiB per leaf, 3 KiB per target bucket. Force multiple flushes
        // through the append-on-demand path and retain duplicate positions.
        let count = (OPEN_BUCKETS + 8) * 3 * 1024 / REC_BYTES;
        let rows: Vec<_> = (0..count).map(|i| make_rec((i / 2) as u64)).collect();
        write_recs(&inputs[0], &rows);
        merge_data_impl(
            &out,
            MergePlan::new(&inputs).unwrap(),
            true,
            123,
            4096,
            256,
            None,
            false,
        )
        .unwrap();
        let before = read_raw_recs(&inputs[0]);
        let after = read_raw_recs(&out);
        assert_ne!(before, after);
        assert_eq!(sorted_recs(before), sorted_recs(after));
        assert_no_tmp_leftovers(dir.path());
    }

    #[test]
    fn test_merge_recursive_external_shuffle() {
        let dir = test_dir("rec");
        let a = dir.join("a.data");
        let b = dir.join("b.data");
        let out = dir.join("out.data");
        let ra: Vec<_> = (0..1000).map(make_rec).collect();
        let rb: Vec<_> = (1000..2000).map(make_rec).collect();
        write_recs(&a, &ra);
        write_recs(&b, &rb);

        // 64 KB total, 4 KB budget, max_buckets=4 -> forces recursive multi-level splits
        merge_data_impl(
            &out,
            MergePlan::new(&[a.clone(), b.clone()]).unwrap(),
            true,
            99,
            4 * 1024,
            4,
            Some(&dir),
            false,
        )
        .unwrap();

        let mut expected = read_raw_recs(&a);
        expected.extend(read_raw_recs(&b));
        let got = read_raw_recs(&out);
        assert_eq!(got.len(), 2000);
        assert_ne!(got, expected);
        assert_eq!(sorted_recs(got), sorted_recs(expected));
        assert_no_tmp_leftovers(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_rejects_a_hard_link_to_an_input_without_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.data");
        let output = dir.path().join("alias.data");
        fs::write(&input, [3; REC_BYTES]).unwrap();
        fs::hard_link(&input, &output).unwrap();
        let err = merge_data(
            &output,
            MergePlan::new(std::slice::from_ref(&input)).unwrap(),
            false,
            0,
            1,
            None,
            false,
        )
        .unwrap_err();
        assert!(err.contains("must not be the same"));
        assert_eq!(fs::read(input).unwrap(), [3; REC_BYTES]);
        assert_eq!(fs::read(output).unwrap(), [3; REC_BYTES]);
    }

    #[test]
    fn failed_merge_preserves_existing_output_and_removes_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.data");
        let output = dir.path().join("out.data");
        fs::write(&input, [5; REC_BYTES]).unwrap();
        fs::write(&output, b"keep").unwrap();
        let inputs = MergePlan::new(std::slice::from_ref(&input)).unwrap();
        let result = write_merge_output(&output, &inputs, REC_BYTES as u64, None, |file| {
            file.write_all(&[5; REC_BYTES]).unwrap();
            // Windows denies reads through another handle during an exclusive lock.
            #[cfg(windows)]
            assert_eq!(fs::metadata(&output).unwrap().len(), 4);
            #[cfg(not(windows))]
            assert_eq!(fs::read(&output).unwrap(), b"keep");
            Err("interrupted after first chunk".into())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&output).unwrap(), b"keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        merge_data(
            &output,
            MergePlan::new(&[input]).unwrap(),
            false,
            0,
            1,
            None,
            false,
        )
        .unwrap();
        assert_eq!(fs::read(output).unwrap(), [5; REC_BYTES]);
    }

    #[test]
    fn competing_merges_cannot_publish_to_the_same_destination() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.data");
        fs::write(&output, b"old").unwrap();
        let reader = File::open(&output).unwrap();
        write_merge_output(&output, &MergePlan::default(), 0, None, |writer| {
            let other = write_merge_output(&output, &MergePlan::default(), 0, None, |_| Ok(()));
            assert!(other.is_err());
            // Windows denies reads through another handle during an exclusive lock.
            #[cfg(windows)]
            assert_eq!(fs::metadata(&output).unwrap().len(), 3);
            #[cfg(not(windows))]
            assert_eq!(fs::read(&output).unwrap(), b"old");
            writer.write_all(b"winner").unwrap();
            Ok(())
        })
        .unwrap();
        // Existing readers keep the original file. New opens see the replacement.
        assert_eq!(std::io::read_to_string(reader).unwrap(), "old");
        assert_eq!(fs::read(output).unwrap(), b"winner");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn merge_refuses_edits_deletions_and_late_arrivals() {
        for action in ["edit", "unlink", "create"] {
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("out.data");
            if action != "create" {
                fs::write(&output, b"old").unwrap();
            }
            let result = write_merge_output(&output, &MergePlan::default(), 0, None, |_| {
                if action == "unlink" {
                    fs::remove_file(&output).unwrap();
                } else {
                    fs::write(&output, b"changed").unwrap();
                }
                Ok(())
            });
            assert!(result.is_err(), "{action}");
            if action == "unlink" {
                assert!(!output.exists());
            } else {
                assert_eq!(fs::read(&output).unwrap(), b"changed");
            }
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                usize::from(output.exists())
            );
        }
    }

    #[test]
    fn changed_inputs_with_the_same_total_size_prevent_publication() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.data");
        let b = dir.path().join("b.data");
        let output = dir.path().join("out.data");
        fs::write(&a, [1; REC_BYTES]).unwrap();
        fs::write(&b, [2; REC_BYTES]).unwrap();
        let paths = [a.clone(), b.clone()];
        let inputs = MergePlan::new(&paths).unwrap();
        let err = write_merge_output(&output, &inputs, 2 * REC_BYTES as u64, None, |file| {
            file.write_all(&[0; 2 * REC_BYTES]).unwrap();
            fs::write(&a, [1; 2 * REC_BYTES]).unwrap();
            fs::write(&b, []).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("size changed"));
        assert!(!output.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn streaming_rejects_growth_by_a_full_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.data");
        fs::write(&path, [1; REC_BYTES]).unwrap();
        let mut buf = [0; REC_BYTES];
        let mut appended = false;
        let err = stream_records(&path, &mut buf, |_| {
            if !appended {
                File::options()
                    .append(true)
                    .open(&path)?
                    .write_all(&[2; REC_BYTES])?;
                appended = true;
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("size changed"));
    }

    #[cfg(unix)]
    #[test]
    fn nonregular_output_does_not_require_sync() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.data");
        fs::write(&input, [1; REC_BYTES]).unwrap();
        merge_data(
            Path::new("/dev/null"),
            MergePlan::new(&[input]).unwrap(),
            false,
            0,
            1,
            None,
            false,
        )
        .unwrap();
    }

    #[test]
    fn test_merge_rejects_output_colliding_with_input() {
        let dir = test_dir("collide");
        let a = dir.join("a.data");
        let b = dir.join("b.data");
        let ra: Vec<_> = (0..10).map(make_rec).collect();
        let rb: Vec<_> = (10..20).map(make_rec).collect();
        write_recs(&a, &ra);
        write_recs(&b, &rb);

        let before = fs::read(&a).unwrap();
        let err = merge_data_impl(
            &a,
            MergePlan::new(&[a.clone(), b]).unwrap(),
            true,
            1,
            64 * 1024,
            256,
            None,
            false,
        )
        .expect_err("must reject overwriting input");
        assert!(err.contains("must not be the same"));
        assert_eq!(fs::read(&a).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }
}
