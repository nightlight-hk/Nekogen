use crate::config::{format_duration, Config};
use bulletformat::ChessBoard;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchupStats {
    pub games: u64,
    pub positions: u64,
    pub white_wins: u64,
    pub draws: u64,
    pub black_wins: u64,
}

impl Default for MatchupStats {
    fn default() -> Self {
        Self {
            games: 0,
            positions: 0,
            white_wins: 0,
            draws: 0,
            black_wins: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMetadata {
    pub run_id: String,
    pub nekogen_version: String,
    pub contributor: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub elapsed_secs: f64,
    pub stop_reason: String,
    pub os: String,
    pub arch: String,
    pub threads: usize,
    pub variant: String,
    pub data_file: String,
    pub pgn_file: Option<String>,
    pub log_file: String,
    pub record_bytes: usize,
    pub total_games: u64,
    pub total_positions: u64,
    pub positions_per_sec: f64,
    pub games_per_min: f64,
    pub white_wins: u64,
    pub draws: u64,
    pub black_wins: u64,
    pub crashed_games: u64,
    pub discarded_unbalanced: u64,
    pub filtered_min_ply: u64,
    pub filtered_in_check: u64,
    pub filtered_noisy: u64,
    pub filtered_score: u64,
    pub filtered_label_mode: u64,
    pub filtered_sample: u64,
    pub sha256: String,
    pub data_bytes: u64,
    pub matchups: BTreeMap<String, MatchupStats>,
}

#[derive(Default)]
pub struct LiveStats {
    pub total_games: u64,
    pub total_positions: u64,
    pub white_wins: u64,
    pub draws: u64,
    pub black_wins: u64,
    pub crashed_games: u64,
    pub discarded_unbalanced: u64,
    pub filtered_min_ply: u64,
    pub filtered_in_check: u64,
    pub filtered_noisy: u64,
    pub filtered_score: u64,
    pub filtered_label_mode: u64,
    pub filtered_sample: u64,
    pub matchups: BTreeMap<String, MatchupStats>,
}

#[derive(Default)]
pub struct GameFilterCounts {
    pub min_ply: u64,
    pub in_check: u64,
    pub noisy: u64,
    pub score: u64,
    pub label_mode: u64,
    pub sample: u64,
}

pub struct GameCommit {
    pub matchup_key: String,
    pub result_white: f32,
    pub records: Vec<ChessBoard>,
    pub pgn: Option<String>,
    pub filters: GameFilterCounts,
}

pub enum CommitStatus {
    Continue,
    PositionLimit,
}

struct SinkInner {
    data_writer: Option<BufWriter<File>>,
    pgn_writer: Option<BufWriter<File>>,
    log_writer: BufWriter<File>,
    hasher: Sha256,
    data_bytes: u64,
    max_positions: Option<u64>,
    stats: LiveStats,
}

impl SinkInner {
    fn remaining_positions(&self) -> Option<u64> {
        self.max_positions
            .map(|limit| limit.saturating_sub(self.stats.total_positions))
    }
}

pub struct DataSink {
    pub run_id: String,
    pub started_at: DateTime<Utc>,
    pub started_instant: Instant,
    pub data_path: PathBuf,
    pub pgn_path: Option<PathBuf>,
    pub log_path: PathBuf,
    pub meta_path: PathBuf,
    inner: Mutex<SinkInner>,
}

impl DataSink {
    pub fn new(cfg: &Config) -> Result<Self, String> {
        Self::new_at(cfg, Utc::now())
    }

    fn new_at(cfg: &Config, started_at: DateTime<Utc>) -> Result<Self, String> {
        let data_dir = Path::new(&cfg.output.data_dir);
        let log_dir = Path::new(&cfg.output.log_dir);
        fs::create_dir_all(data_dir)
            .map_err(|e| format!("Failed creating data dir '{}': {e}", data_dir.display()))?;
        fs::create_dir_all(log_dir)
            .map_err(|e| format!("Failed creating log dir '{}': {e}", log_dir.display()))?;

        let stamp = started_at.format("%Y%m%d_%H%M%S");
        let clean_name: String = cfg
            .output
            .run_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let base = format!("{clean_name}_{stamp}");
        let mut suffix = 0u64;
        // The exclusive data file creation is the reservation. Checking for
        // existence alone races when two generators start in the same second.
        let (run_id, data_path, data_file) = loop {
            let id = if suffix == 0 {
                base.clone()
            } else {
                format!("{base}_{suffix}")
            };
            suffix += 1;
            let path = data_dir.join(format!("{id}.data"));
            if path.with_extension("meta.json").exists()
                || path.with_extension("pgn").exists()
                || log_dir.join(format!("nekogen_{id}.log")).exists()
            {
                continue;
            }
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => break (id, path, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed creating '{}': {e}", path.display())),
            }
        };
        let meta_path = data_path.with_extension("meta.json");
        let log_path = log_dir.join(format!("nekogen_{run_id}.log"));
        let pgn_path = cfg
            .output
            .write_pgn
            .then(|| data_path.with_extension("pgn"));
        let create = |path: &Path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| format!("Failed creating '{}': {e}", path.display()))
        };
        let pgn_writer = pgn_path
            .as_deref()
            .map(create)
            .transpose()?
            .map(BufWriter::new);
        let log_file = create(&log_path)?;

        Ok(Self {
            run_id,
            started_at,
            started_instant: Instant::now(),
            data_path,
            pgn_path,
            log_path,
            meta_path,
            inner: Mutex::new(SinkInner {
                data_writer: Some(BufWriter::with_capacity(256 * 1024, data_file)),
                pgn_writer,
                log_writer: BufWriter::new(log_file),
                hasher: Sha256::new(),
                data_bytes: 0,
                max_positions: cfg.general.max_positions.filter(|&n| n > 0),
                stats: LiveStats::default(),
            }),
        })
    }

    pub fn log_line(&self, msg: &str) {
        let ts = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
        let full = format!("[{ts}] {msg}");
        println!("{full}");
        if let Ok(mut g) = self.inner.lock() {
            let _ = writeln!(g.log_writer, "{full}");
            let _ = g.log_writer.flush();
        }
    }

    pub fn commit_game(&self, mut commit: GameCommit) -> Result<CommitStatus, String> {
        let mut g = self.inner.lock().map_err(|_| "DataSink mutex poisoned")?;

        // A worker may already be waiting on this lock when another fills
        // the cap. Keep the last game's full PGN and result, then ignore peers.
        let remaining = g.remaining_positions();
        let writer = g.data_writer.as_mut().ok_or("Run already finalized")?;
        if let Some(left) = remaining {
            if left == 0 {
                return Ok(CommitStatus::PositionLimit);
            }
            commit
                .records
                .truncate(usize::try_from(left).unwrap_or(usize::MAX));
        }
        if !commit.records.is_empty() {
            let raw_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    commit.records.as_ptr().cast::<u8>(),
                    commit.records.len() * std::mem::size_of::<ChessBoard>(),
                )
            };
            writer
                .write_all(raw_bytes)
                .map_err(|e| format!("Failed writing data: {e}"))?;
            g.hasher.update(raw_bytes);
            g.data_bytes += raw_bytes.len() as u64;
        }

        if let (Some(ref mut pw), Some(ref pgn)) = (&mut g.pgn_writer, &commit.pgn) {
            writeln!(pw, "{pgn}\n").map_err(|e| format!("Failed writing PGN: {e}"))?;
        }

        let pos_added = commit.records.len() as u64;
        g.stats.total_games += 1;
        g.stats.total_positions += pos_added;
        g.stats.filtered_min_ply += commit.filters.min_ply;
        g.stats.filtered_in_check += commit.filters.in_check;
        g.stats.filtered_noisy += commit.filters.noisy;
        g.stats.filtered_score += commit.filters.score;
        g.stats.filtered_label_mode += commit.filters.label_mode;
        g.stats.filtered_sample += commit.filters.sample;

        if commit.result_white > 0.75 {
            g.stats.white_wins += 1;
        } else if commit.result_white < 0.25 {
            g.stats.black_wins += 1;
        } else {
            g.stats.draws += 1;
        }
        let ms = g.stats.matchups.entry(commit.matchup_key).or_default();
        ms.games += 1;
        ms.positions += pos_added;
        if commit.result_white > 0.75 {
            ms.white_wins += 1;
        } else if commit.result_white < 0.25 {
            ms.black_wins += 1;
        } else {
            ms.draws += 1;
        }

        Ok(if g.remaining_positions() == Some(0) {
            CommitStatus::PositionLimit
        } else {
            CommitStatus::Continue
        })
    }

    pub fn record_crash(&self) {
        if let Ok(mut g) = self.inner.lock() {
            if g.remaining_positions() != Some(0) {
                g.stats.crashed_games += 1;
            }
        }
    }

    pub fn record_unbalanced(&self) {
        if let Ok(mut g) = self.inner.lock() {
            if g.remaining_positions() != Some(0) {
                g.stats.discarded_unbalanced += 1;
            }
        }
    }

    pub fn format_status(&self, max_duration: Option<Duration>) -> String {
        let elapsed = self.started_instant.elapsed();
        let secs = elapsed.as_secs_f64().max(0.001);
        let rem_str = match max_duration {
            Some(total) => format_duration(total.saturating_sub(elapsed)),
            None => "inf".to_string(),
        };
        let Ok(g) = self.inner.lock() else {
            return "stats unavailable".to_string();
        };
        let pos_s = g.stats.total_positions as f64 / secs;
        let gpm = g.stats.total_games as f64 * 60.0 / secs;
        format!(
            "elapsed={} rem={} | games={} ({:.1}/m) | pos={} ({:.0}/s) | W/D/L={}/{}/{} | crashes={} | {:.2} MB",
            format_duration(elapsed),
            rem_str,
            g.stats.total_games,
            gpm,
            g.stats.total_positions,
            pos_s,
            g.stats.white_wins,
            g.stats.draws,
            g.stats.black_wins,
            g.stats.crashed_games,
            g.data_bytes as f64 / (1024.0 * 1024.0)
        )
    }

    pub fn finalize(
        &self,
        cfg: &Config,
        threads: usize,
        stop_reason: &str,
    ) -> Result<RunMetadata, String> {
        let finished_at = Utc::now();
        let elapsed_secs = self.started_instant.elapsed().as_secs_f64().max(0.001);
        let mut g = self.inner.lock().map_err(|_| "DataSink mutex poisoned")?;
        // Close the data file before the quit menu can remove this pair.
        // The log writer remains available for status and cancellation.
        let mut writer = g.data_writer.take().ok_or("Run already finalized")?;
        writer
            .flush()
            .map_err(|e| format!("Failed flushing data: {e}"))?;
        writer
            .get_ref()
            .sync_all()
            .map_err(|e| format!("Failed syncing data: {e}"))?;
        drop(writer);
        if let Some(ref mut pw) = g.pgn_writer {
            pw.flush()
                .map_err(|e| format!("Failed flushing PGN: {e}"))?;
        }
        let _ = g.log_writer.flush();

        let digest = g.hasher.clone().finalize();
        let sha256 = digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();

        let meta = RunMetadata {
            run_id: self.run_id.clone(),
            nekogen_version: env!("CARGO_PKG_VERSION").to_string(),
            contributor: cfg.general.contributor.clone(),
            started_at: self.started_at,
            finished_at,
            elapsed_secs,
            stop_reason: stop_reason.to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            threads,
            variant: cfg.game.variant.to_string(),
            data_file: self.data_path.display().to_string(),
            pgn_file: self.pgn_path.as_ref().map(|p| p.display().to_string()),
            log_file: self.log_path.display().to_string(),
            record_bytes: std::mem::size_of::<ChessBoard>(),
            total_games: g.stats.total_games,
            total_positions: g.stats.total_positions,
            positions_per_sec: g.stats.total_positions as f64 / elapsed_secs,
            games_per_min: g.stats.total_games as f64 * 60.0 / elapsed_secs,
            white_wins: g.stats.white_wins,
            draws: g.stats.draws,
            black_wins: g.stats.black_wins,
            crashed_games: g.stats.crashed_games,
            discarded_unbalanced: g.stats.discarded_unbalanced,
            filtered_min_ply: g.stats.filtered_min_ply,
            filtered_in_check: g.stats.filtered_in_check,
            filtered_noisy: g.stats.filtered_noisy,
            filtered_score: g.stats.filtered_score,
            filtered_label_mode: g.stats.filtered_label_mode,
            filtered_sample: g.stats.filtered_sample,
            sha256,
            data_bytes: g.data_bytes,
            matchups: g.stats.matchups.clone(),
        };

        let json = serde_json::to_string_pretty(&meta)
            .map_err(|e| format!("Failed serializing metadata: {e}"))?;
        // The metadata marks a completed run. Publish it only after both
        // the data and the full JSON are on disk, without replacing a peer.
        let dir = self.meta_path.parent().unwrap_or(Path::new("."));
        let mut temp = crate::publication::new_output(dir)
            .map_err(|e| format!("Failed creating temporary metadata: {e}"))?;
        temp.write_all(json.as_bytes())
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|e| {
                format!(
                    "Failed writing metadata '{}': {e}",
                    self.meta_path.display()
                )
            })?;
        temp.persist_noclobber(&self.meta_path)
            .map_err(|e| format!("Failed saving metadata '{}': {e}", self.meta_path.display()))?;

        let _ = writeln!(
            g.log_writer,
            "[{}] RUN COMPLETE reason={} games={} positions={} sha256={} meta={}",
            finished_at.format("%Y-%m-%dT%H:%M:%SZ"),
            meta.stop_reason,
            meta.total_games,
            meta.total_positions,
            meta.sha256,
            self.meta_path.display()
        );
        let _ = g.log_writer.flush();

        Ok(meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PRESET_NEKOCHESS;

    #[test]
    fn late_worker_cannot_change_a_capped_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(PRESET_NEKOCHESS).unwrap();
        cfg.output.data_dir = dir.path().to_string_lossy().into_owned();
        cfg.output.log_dir = cfg.output.data_dir.clone();
        cfg.output.write_pgn = true;
        cfg.general.max_positions = Some(1);
        let sink = DataSink::new(&cfg).unwrap();
        // A second worker can already have completed its game before the
        // first worker signals the stop, even if it has no eligible records.
        for (name, count) in [("first", 2), ("late", 1), ("filtered", 0)] {
            sink.commit_game(GameCommit {
                matchup_key: name.into(),
                result_white: 1.0,
                records: vec![ChessBoard::default(); count],
                pgn: Some(name.into()),
                filters: GameFilterCounts {
                    min_ply: 1,
                    ..Default::default()
                },
            })
            .unwrap();
        }
        sink.record_crash();
        sink.record_unbalanced();
        let meta = sink.finalize(&cfg, 3, "max_positions").unwrap();
        assert_eq!(meta.total_positions, 1);
        assert_eq!(meta.total_games, 1);
        assert_eq!(meta.white_wins, 1);
        assert_eq!(meta.filtered_min_ply, 1);
        assert_eq!(meta.crashed_games, 0);
        assert_eq!(meta.discarded_unbalanced, 0);
        assert_eq!(meta.matchups.len(), 1);
        assert_eq!(meta.matchups["first"].positions, 1);
        assert_eq!(
            fs::read_to_string(sink.pgn_path.unwrap()).unwrap(),
            "first\n\n"
        );
    }

    #[test]
    fn same_second_runs_keep_independent_files_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(PRESET_NEKOCHESS).unwrap();
        cfg.output.data_dir = dir.path().to_string_lossy().into_owned();
        cfg.output.log_dir = cfg.output.data_dir.clone();
        cfg.output.write_pgn = true;
        let now = Utc::now();
        let first = DataSink::new_at(&cfg, now).unwrap();
        let second = DataSink::new_at(&cfg, now).unwrap();
        assert_eq!(second.run_id, format!("{}_1", first.run_id));
        assert_ne!(first.log_path, second.log_path);
        assert_ne!(first.pgn_path, second.pgn_path);

        let mut digests = Vec::new();
        for (score, run) in [(1, &first), (2, &second)] {
            run.commit_game(GameCommit {
                matchup_key: "self".into(),
                result_white: 0.5,
                records: vec![ChessBoard {
                    score,
                    ..Default::default()
                }],
                pgn: Some(format!("game {score}")),
                filters: Default::default(),
            })
            .unwrap();
            assert!(!run.meta_path.exists());
            run.finalize(&cfg, 1, "ctrl_c").unwrap();
        }
        for run in [&first, &second] {
            let meta: RunMetadata =
                serde_json::from_reader(File::open(&run.meta_path).unwrap()).unwrap();
            let bytes = fs::read(&run.data_path).unwrap();
            assert_eq!(meta.run_id, run.run_id);
            assert_eq!(meta.data_bytes, bytes.len() as u64);
            assert_eq!(meta.sha256, format!("{:x}", Sha256::digest(bytes)));
            digests.push(meta.sha256);
        }
        assert_ne!(digests[0], digests[1]);
    }

    #[test]
    fn metadata_cannot_overwrite_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(PRESET_NEKOCHESS).unwrap();
        cfg.output.data_dir = dir.path().to_string_lossy().into_owned();
        cfg.output.log_dir = cfg.output.data_dir.clone();
        let sink = DataSink::new(&cfg).unwrap();
        fs::write(&sink.meta_path, b"other run").unwrap();
        assert!(sink.finalize(&cfg, 1, "ctrl_c").is_err());
        assert_eq!(fs::read(&sink.meta_path).unwrap(), b"other run");
    }
}
