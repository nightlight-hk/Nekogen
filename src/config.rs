use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub game: GameConfig,
    #[serde(default)]
    pub filter: FilterConfig,
    #[serde(default)]
    pub adjudication: AdjudicationConfig,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(default)]
    pub engines: Vec<EngineConfig>,
    #[serde(default)]
    pub matchups: Vec<MatchupConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Worker threads (0 = auto: logical CPUs - 1, min 1).
    pub threads: usize,
    /// Run duration: "infinite", "0", "45s", "30m", "2h", "1h30m".
    pub duration: String,
    /// Optional hard limit on game attempts (None or 0 = unlimited).
    pub max_games: Option<u64>,
    /// Optional hard limit on saved positions (None or 0 = unlimited).
    pub max_positions: Option<u64>,
    /// Optional contributor tag stored in metadata & logs.
    pub contributor: String,
    /// Periodic stats interval in seconds.
    pub log_interval_secs: u64,
    /// Optional path; if this file is created, generation stops gracefully.
    pub stop_file: Option<String>,
    /// Optional RNG seed (0 or None = seeded from system clock).
    pub seed: Option<u64>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            threads: 0,
            duration: "infinite".to_string(),
            max_games: None,
            max_positions: None,
            contributor: "anonymous".to_string(),
            log_interval_secs: 10,
            stop_file: None,
            seed: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Variant {
    Standard,
    Frc,
    Dfrc,
    Book,
}

impl Default for Variant {
    fn default() -> Self {
        Variant::Dfrc
    }
}

impl std::fmt::Display for Variant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Variant::Standard => write!(f, "standard"),
            Variant::Frc => write!(f, "frc"),
            Variant::Dfrc => write!(f, "dfrc"),
            Variant::Book => write!(f, "book"),
        }
    }
}

impl std::str::FromStr for Variant {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" | "std" | "normal" => Ok(Variant::Standard),
            "frc" | "chess960" | "960" => Ok(Variant::Frc),
            "dfrc" => Ok(Variant::Dfrc),
            "book" | "epd" | "fen" | "pgn" => Ok(Variant::Book),
            other => Err(format!(
                "Invalid variant '{other}' (expected: standard, frc, dfrc, book)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GameConfig {
    pub variant: Variant,
    /// Path to EPD/FEN/PGN opening book when variant = "book".
    pub book_path: Option<String>,
    /// Book traversal order: "random" or "sequential".
    pub book_order: String,
    /// Number of random legal plies played after the starting position.
    pub random_plies: usize,
    /// Optional balance check after random plies (skip if |score| > threshold).
    pub random_balance_max_cp: Option<i32>,
}

impl Default for GameConfig {
    fn default() -> Self {
        Self {
            variant: Variant::Dfrc,
            book_path: None,
            book_order: "random".to_string(),
            random_plies: 8,
            random_balance_max_cp: Some(600),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub min_ply: usize,
    pub skip_in_check: bool,
    pub skip_noisy: bool,
    pub max_abs_score: i32,
    /// Keep fraction of eligible quiet positions in (0.0, 1.0].
    pub sample_rate: f64,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            min_ply: 16,
            skip_in_check: true,
            skip_noisy: true,
            max_abs_score: 3000,
            sample_rate: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdjudicationConfig {
    pub win_cp: i32,
    pub win_plies: usize,
    pub draw_cp: i32,
    pub draw_plies: usize,
    pub draw_min_ply: usize,
    pub max_plies: usize,
}

impl Default for AdjudicationConfig {
    fn default() -> Self {
        Self {
            win_cp: 1000,
            win_plies: 5,
            draw_cp: 15,
            draw_plies: 8,
            draw_min_ply: 80,
            max_plies: 400,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub data_dir: String,
    pub log_dir: String,
    pub run_name: String,
    pub write_pgn: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            data_dir: "output".to_string(),
            log_dir: "logs".to_string(),
            run_name: "nekogen".to_string(),
            write_pgn: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub uci_options: BTreeMap<String, String>,
    /// Fixed node limit per move (e.g. 5000).
    pub nodes: Option<u64>,
    /// Fixed depth limit per move (e.g. 8).
    pub depth: Option<u32>,
    /// Fixed movetime per move in ms (e.g. 50).
    pub movetime_ms: Option<u64>,
    /// Time control string "base_ms+inc_ms" or "base_s+inc_s" with suffix (e.g. "5000+50" or "5s+0.05s").
    pub tc: Option<String>,
    /// Multiplicative score normalization factor applied before saving cp labels.
    #[serde(default = "default_score_scale")]
    pub score_scale: f64,
    #[serde(default = "default_startup_timeout")]
    pub startup_timeout_secs: u64,
    #[serde(default = "default_move_timeout")]
    pub move_timeout_secs: u64,
}

fn default_score_scale() -> f64 {
    1.0
}
fn default_startup_timeout() -> u64 {
    20
}
fn default_move_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchLimit {
    Nodes(u64),
    Depth(u32),
    MovetimeMs(u64),
    Clock { base_ms: u64, inc_ms: u64 },
}

impl EngineConfig {
    pub fn search_limit(&self) -> Result<SearchLimit, String> {
        let mut count = 0;
        let mut res = None;
        if let Some(n) = self.nodes {
            count += 1;
            res = Some(SearchLimit::Nodes(n.max(1)));
        }
        if let Some(d) = self.depth {
            count += 1;
            res = Some(SearchLimit::Depth(d.max(1)));
        }
        if let Some(mt) = self.movetime_ms {
            count += 1;
            res = Some(SearchLimit::MovetimeMs(mt.max(1)));
        }
        if let Some(ref tc) = self.tc {
            count += 1;
            let (base_ms, inc_ms) = parse_tc(tc)?;
            res = Some(SearchLimit::Clock { base_ms, inc_ms });
        }
        if count > 1 {
            return Err(format!(
                "Engine '{}' specifies multiple search limits (pick exactly one of nodes, depth, movetime_ms, tc)",
                self.name
            ));
        }
        Ok(res.unwrap_or(SearchLimit::Nodes(5000)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LabelMode {
    /// Label each position with the moving engine's search score.
    Mover,
    /// Label only positions moved by the engine playing White in that game.
    White,
    /// Label only positions moved by the engine playing Black in that game.
    Black,
    /// Label only positions moved by the named engine (regardless of side).
    Primary(String),
}

impl Default for LabelMode {
    fn default() -> Self {
        LabelMode::Mover
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchupConfig {
    pub white: String,
    pub black: String,
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default = "default_true")]
    pub swap_colors: bool,
    #[serde(default)]
    pub label_mode: LabelMode,
}

fn default_weight() -> f64 {
    1.0
}
fn default_true() -> bool {
    true
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read config '{}': {e}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
            .map_err(|e| format!("Failed to parse TOML config '{}': {e}", path.display()))?;
        Ok(cfg)
    }

    pub fn resolve_threads(&self) -> usize {
        if self.general.threads > 0 {
            return self.general.threads;
        }
        let logical = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        logical.saturating_sub(1).max(1)
    }

    pub fn validate(&mut self) -> Result<(), String> {
        if self.engines.is_empty() {
            return Err("No engines configured (define [[engines]] or pass --engine)".to_string());
        }
        let mut names = HashSet::new();
        for eng in &self.engines {
            if eng.name.trim().is_empty() {
                return Err("Engine name cannot be empty".to_string());
            }
            if eng.path.trim().is_empty() {
                return Err(format!("Engine '{}' has empty path", eng.name));
            }
            if !names.insert(eng.name.clone()) {
                return Err(format!("Duplicate engine name '{}'", eng.name));
            }
            eng.search_limit()?;
            if !(eng.score_scale.is_finite() && eng.score_scale > 0.0) {
                return Err(format!("Engine '{}' score_scale must be > 0", eng.name));
            }
        }
        if self.matchups.is_empty() {
            let first = self.engines[0].name.clone();
            self.matchups.push(MatchupConfig {
                white: first.clone(),
                black: first,
                weight: 1.0,
                swap_colors: false,
                label_mode: LabelMode::Mover,
            });
        }
        for m in &self.matchups {
            if !names.contains(&m.white) {
                return Err(format!("Matchup references unknown engine '{}'", m.white));
            }
            if !names.contains(&m.black) {
                return Err(format!("Matchup references unknown engine '{}'", m.black));
            }
            if !(m.weight.is_finite() && m.weight > 0.0) {
                return Err(format!(
                    "Matchup '{} vs {}' weight must be > 0",
                    m.white, m.black
                ));
            }
            if let LabelMode::Primary(ref p) = m.label_mode {
                if !names.contains(p) {
                    return Err(format!(
                        "Matchup '{} vs {}' label_mode primary references unknown engine '{p}'",
                        m.white, m.black
                    ));
                }
            }
        }
        if self.game.variant == Variant::Book && self.game.book_path.as_deref().unwrap_or("").is_empty() {
            return Err("variant = 'book' requires game.book_path".to_string());
        }
        if !(0.0 < self.filter.sample_rate && self.filter.sample_rate <= 1.0) {
            return Err("filter.sample_rate must be in (0.0, 1.0]".to_string());
        }
        parse_duration_str(&self.general.duration)?;
        Ok(())
    }

    pub fn engine_by_name(&self, name: &str) -> Option<&EngineConfig> {
        self.engines.iter().find(|e| e.name == name)
    }
}

/// Parses "infinite", "inf", "0", or compound durations like "90s", "30m", "2h", "1h30m15s".
/// Returns `Ok(None)` for infinite duration.
pub fn parse_duration_str(raw: &str) -> Result<Option<Duration>, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "infinite" || s == "inf" || s == "none" || s == "0" {
        return Ok(None);
    }
    if let Ok(secs) = s.parse::<u64>() {
        return Ok(if secs == 0 {
            None
        } else {
            Some(Duration::from_secs(secs))
        });
    }

    let mut total_secs: u64 = 0;
    let mut num = String::new();
    let mut saw_unit = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else if ch.is_ascii_whitespace() {
            continue;
        } else {
            if num.is_empty() {
                return Err(format!("Invalid duration '{raw}'"));
            }
            let val: u64 = num
                .parse()
                .map_err(|_| format!("Duration number overflow in '{raw}'"))?;
            num.clear();
            let mult = match ch {
                's' => 1u64,
                'm' => 60u64,
                'h' => 3600u64,
                'd' => 86400u64,
                _ => {
                    return Err(format!(
                        "Unknown duration unit '{ch}' in '{raw}' (use s, m, h, d, or 'infinite')"
                    ))
                }
            };
            total_secs = total_secs
                .checked_add(val.saturating_mul(mult))
                .ok_or_else(|| format!("Duration overflow in '{raw}'"))?;
            saw_unit = true;
        }
    }
    if !num.is_empty() {
        return Err(format!("Trailing digits without unit in duration '{raw}'"));
    }
    if !saw_unit || total_secs == 0 {
        return Ok(None);
    }
    Ok(Some(Duration::from_secs(total_secs)))
}

/// Parses a time control like "10+0.1" (seconds) or "5000+50" (milliseconds if base >= 100 and no decimal).
/// Always accepts explicit "s" or "ms" suffixes, e.g. "5s+0.05s" or "1000ms+20ms".
pub fn parse_tc(raw: &str) -> Result<(u64, u64), String> {
    let s = raw.trim().to_ascii_lowercase();
    let (base_str, inc_str) = match s.split_once('+') {
        Some((b, i)) => (b.trim(), i.trim()),
        None => (s.as_str(), "0"),
    };
    let explicit_ms = base_str.ends_with("ms") || inc_str.ends_with("ms");
    let explicit_s =
        (base_str.ends_with('s') && !base_str.ends_with("ms")) ||
        (inc_str.ends_with('s') && !inc_str.ends_with("ms"));

    let parse_part = |p: &str, treat_as_seconds: bool| -> Result<u64, String> {
        if let Some(v) = p.strip_suffix("ms") {
            let f: f64 = v.trim().parse().map_err(|_| format!("Invalid tc '{raw}'"))?;
            return Ok(f.max(0.0).round() as u64);
        }
        if let Some(v) = p.strip_suffix('s') {
            let f: f64 = v.trim().parse().map_err(|_| format!("Invalid tc '{raw}'"))?;
            return Ok((f.max(0.0) * 1000.0).round() as u64);
        }
        let f: f64 = p.trim().parse().map_err(|_| format!("Invalid tc '{raw}'"))?;
        Ok(if treat_as_seconds {
            (f.max(0.0) * 1000.0).round() as u64
        } else {
            f.max(0.0).round() as u64
        })
    };

    let has_decimal = base_str.contains('.') || inc_str.contains('.');
    let base_num = base_str
        .trim_end_matches("ms")
        .trim_end_matches('s')
        .parse::<f64>()
        .map_err(|_| format!("Invalid tc '{raw}'"))?;
    let treat_as_seconds = if explicit_ms {
        false
    } else if explicit_s || has_decimal || base_num < 100.0 {
        true
    } else {
        false
    };
    let base_ms = parse_part(base_str, treat_as_seconds)?.max(1);
    let inc_ms = parse_part(inc_str, treat_as_seconds)?;
    Ok((base_ms, inc_ms))
}

pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

pub fn preset_config_toml(preset: &str) -> Result<&'static str, String> {
    match preset.trim().to_ascii_lowercase().as_str() {
        "nekochess" | "selfplay" | "default" => Ok(PRESET_NEKOCHESS),
        "multi" | "sparring" => Ok(PRESET_MULTI),
        other => Err(format!(
            "Unknown preset '{other}' (expected: nekochess, multi)"
        )),
    }
}

pub const PRESET_NEKOCHESS: &str = r#"# Nekogen configuration — NekoChess DFRC self-play
# Stop gracefully anytime with Ctrl+C or by typing 'q' + Enter.

[general]
threads = 0                  # 0 = auto (logical CPUs - 1)
duration = "infinite"        # "infinite", "30m", "2h", "1h30m", "90s"
contributor = "your-name"
log_interval_secs = 10
# max_games = 10000
# max_positions = 1000000
# stop_file = "STOP"

[game]
variant = "dfrc"             # "standard", "frc", "dfrc", "book"
random_plies = 8
random_balance_max_cp = 600
# book_path = "openings.epd"
# book_order = "random"

[filter]
min_ply = 16
skip_in_check = true
skip_noisy = true
max_abs_score = 3000
sample_rate = 1.0

[adjudication]
win_cp = 1000
win_plies = 5
draw_cp = 15
draw_plies = 8
draw_min_ply = 80
max_plies = 400

[output]
data_dir = "output"
log_dir = "logs"
run_name = "nekochess_selfplay"
write_pgn = false

[[engines]]
name = "NekoChess"
path = "./nekochess"         # or "nekochess.exe" on Windows
nodes = 5000                 # or depth = 8 / movetime_ms = 50 / tc = "5+0.05"
[engines.uci_options]
Hash = "16"
Threads = "1"
EvalFile = "./nekochess.neko"

[[matchups]]
white = "NekoChess"
black = "NekoChess"
weight = 1.0
swap_colors = false
label_mode = "mover"
"#;

pub const PRESET_MULTI: &str = r#"# Nekogen configuration — NekoChess multi-engine sparring
# Mixes NekoChess self-play with diverse opponents (aggressive, positional, top AB).
# Uses primary-engine labeling so training scores stay calibrated to NekoChess.

[general]
threads = 0                  # 0 = auto (logical CPUs - 1)
duration = "2h"
contributor = "your-name"
log_interval_secs = 10

[game]
variant = "standard"
random_plies = 8
random_balance_max_cp = 600

[filter]
min_ply = 16
skip_in_check = true
skip_noisy = true
max_abs_score = 3000
sample_rate = 1.0

[adjudication]
win_cp = 1000
win_plies = 5
draw_cp = 15
draw_plies = 8
draw_min_ply = 80
max_plies = 400

[output]
data_dir = "output"
log_dir = "logs"
run_name = "nekochess_sparring"
write_pgn = false

[[engines]]
name = "NekoChess"
path = "./nekochess"
nodes = 8000
[engines.uci_options]
Hash = "16"
Threads = "1"
EvalFile = "./nekochess.neko"

[[engines]]
name = "Patricia"
path = "./patricia"
movetime_ms = 20             # Patricia 5.1 handles movetime reliably (avoid go nodes)
[engines.uci_options]
Hash = "16"
Threads = "1"

[[engines]]
name = "Stockfish"
path = "./stockfish"
movetime_ms = 25
[engines.uci_options]
Hash = "16"
Threads = "1"
UCI_LimitStrength = "true"
UCI_Elo = "3100"

[[matchups]]
white = "NekoChess"
black = "NekoChess"
weight = 0.50
swap_colors = false
label_mode = "mover"

[[matchups]]
white = "NekoChess"
black = "Patricia"
weight = 0.25
swap_colors = true
label_mode = { primary = "NekoChess" }

[[matchups]]
white = "NekoChess"
black = "Stockfish"
weight = 0.25
swap_colors = true
label_mode = { primary = "NekoChess" }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duration_parsing() {
        assert_eq!(parse_duration_str("infinite").unwrap(), None);
        assert_eq!(parse_duration_str("0").unwrap(), None);
        assert_eq!(parse_duration_str("45s").unwrap(), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration_str("30m").unwrap(), Some(Duration::from_secs(1800)));
        assert_eq!(parse_duration_str("1h30m15s").unwrap(), Some(Duration::from_secs(5415)));
        assert_eq!(parse_duration_str("1d").unwrap(), Some(Duration::from_secs(86400)));
        assert!(parse_duration_str("abc").is_err());
    }

    #[test]
    fn test_tc_parsing() {
        assert_eq!(parse_tc("10+0.1").unwrap(), (10_000, 100));
        assert_eq!(parse_tc("5000+50").unwrap(), (5_000, 50));
        assert_eq!(parse_tc("5s+0.05s").unwrap(), (5_000, 50));
        assert_eq!(parse_tc("1000ms+20ms").unwrap(), (1_000, 20));
    }

    #[test]
    fn test_presets_parse_and_validate() {
        let mut c1: Config = toml::from_str(PRESET_NEKOCHESS).unwrap();
        c1.validate().unwrap();
        let mut c2: Config = toml::from_str(PRESET_MULTI).unwrap();
        c2.validate().unwrap();
    }
}
