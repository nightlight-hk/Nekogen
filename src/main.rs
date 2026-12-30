mod chess;
mod cleanup;
mod config;
mod discovery;
mod export;
#[cfg(unix)]
mod fifo;
mod generator;
mod keyboard;
mod menu;
mod metadata;
mod openings;
mod prompt;
mod publication;
mod shutdown;
mod space;
mod tools;
mod uci;
mod writer;
mod zip_checksum;

use clap::{Parser, Subcommand};
use config::{preset_config_toml, Config, EngineConfig, LabelMode, MatchupConfig, Variant};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Parser)]
#[command(
    name = "nekogen",
    version,
    about = "Cross-platform multi-engine chess NNUE training data generator (bulletformat)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate chess training data (.data, optional .pgn, .meta.json, logs)
    Run {
        /// Path to a TOML config file (optional if --engine is passed)
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// Quick zero-config self-play engine binary path
        #[arg(long)]
        engine: Option<String>,

        /// Optional EvalFile option passed to --engine
        #[arg(long)]
        eval_file: Option<String>,

        /// Override Hash (MB) for --engine
        #[arg(long, default_value_t = 16)]
        hash: u32,

        /// Fixed node limit per move (overrides --engine default)
        #[arg(long)]
        nodes: Option<u64>,

        /// Fixed depth limit per move (for --engine)
        #[arg(long)]
        depth: Option<u32>,

        /// Fixed movetime per move in ms (for --engine)
        #[arg(long)]
        movetime_ms: Option<u64>,

        /// Worker threads (0 = auto)
        #[arg(short, long)]
        threads: Option<usize>,

        /// Duration: "infinite", "30m", "2h", "1h30m", "45s"
        #[arg(short, long)]
        duration: Option<String>,

        /// Maximum game attempts, including discards and engine failures (0 = unlimited)
        #[arg(long)]
        max_games: Option<u64>,

        /// Maximum saved positions
        #[arg(long)]
        max_positions: Option<u64>,

        /// Game variant: standard, frc, dfrc, book
        #[arg(short, long)]
        variant: Option<String>,

        /// Opening book path (EPD/FEN/PGN) when variant = book
        #[arg(long)]
        book: Option<String>,

        /// Contributor name recorded in logs & metadata
        #[arg(long)]
        contributor: Option<String>,

        /// Output directory for .data/.meta.json/.pgn
        #[arg(short, long)]
        out_dir: Option<String>,

        /// Log directory
        #[arg(long)]
        log_dir: Option<String>,

        /// Run name prefix
        #[arg(long)]
        run_name: Option<String>,

        /// Save PGN alongside .data
        #[arg(long)]
        pgn: bool,

        /// Optional stop file path (creating this file triggers graceful stop)
        #[arg(long)]
        stop_file: Option<String>,

        /// Skip the merge, compression and cleanup menu on interactive quit
        #[arg(long)]
        no_prompt: bool,
    },

    /// Write a starter TOML config file
    Init {
        /// Preset: nekochess or multi
        #[arg(long, default_value = "nekochess")]
        preset: String,

        /// Output TOML path
        #[arg(short, long, default_value = "nekogen.toml")]
        output: PathBuf,
    },

    /// Validate and inspect a bulletformat .data file
    Inspect {
        /// Path to .data file
        file: PathBuf,
    },

    /// Merge (and optionally shuffle) multiple .data files
    Merge {
        /// Output .data file
        output: PathBuf,

        /// Input .data files
        inputs: Vec<PathBuf>,

        /// Pick a subset of the input files using the keyboard
        #[arg(long, conflicts_with = "no_prompt")]
        select: bool,

        /// Uniformly shuffle all merged records (uses bounded-RAM external bucket shuffle for large files)
        #[arg(long)]
        shuffle: bool,

        /// RNG seed for shuffling (0 = clock)
        #[arg(long, default_value_t = 0)]
        seed: u64,

        /// Record buffer budget in MiB for --shuffle. Plain merges stream with a fixed buffer.
        #[arg(long, default_value_t = 16)]
        mem_mb: usize,

        /// Optional directory for temporary shuffle buckets (defaults next to output)
        #[arg(long)]
        temp_dir: Option<PathBuf>,

        /// Skip the JSON, ZIP and cleanup questions in interactive terminals
        #[arg(long)]
        no_prompt: bool,
    },

    /// Run Standard + Chess960/DFRC perft and bulletformat self-tests
    Perft,
}

fn main() {
    let cli = Cli::parse();
    let res = match cli.command {
        Commands::Run {
            config,
            engine,
            eval_file,
            hash,
            nodes,
            depth,
            movetime_ms,
            threads,
            duration,
            max_games,
            max_positions,
            variant,
            book,
            contributor,
            out_dir,
            log_dir,
            run_name,
            pgn,
            stop_file,
            no_prompt,
        } => {
            let mut cfg = if let Some(path) = config {
                match Config::load(&path) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            } else if let Some(eng_path) = engine {
                let mut opts = BTreeMap::new();
                opts.insert("Hash".to_string(), hash.to_string());
                opts.insert("Threads".to_string(), "1".to_string());
                if let Some(ef) = eval_file {
                    opts.insert("EvalFile".to_string(), ef);
                }
                let mut c = Config {
                    general: Default::default(),
                    game: Default::default(),
                    filter: Default::default(),
                    adjudication: Default::default(),
                    output: Default::default(),
                    engines: vec![EngineConfig {
                        name: "NekoChess".to_string(),
                        path: eng_path,
                        args: Vec::new(),
                        uci_options: opts,
                        nodes: if depth.is_none() && movetime_ms.is_none() {
                            Some(nodes.unwrap_or(5000))
                        } else {
                            None
                        },
                        depth,
                        movetime_ms,
                        tc: None,
                        score_scale: 1.0,
                        startup_timeout_secs: 20,
                        move_timeout_secs: 60,
                    }],
                    matchups: vec![MatchupConfig {
                        white: "NekoChess".to_string(),
                        black: "NekoChess".to_string(),
                        weight: 1.0,
                        swap_colors: false,
                        label_mode: LabelMode::Mover,
                    }],
                };
                c.output.run_name = "selfplay".to_string();
                c
            } else {
                eprintln!("Error: specify either --config <file.toml> or --engine <path>");
                std::process::exit(1);
            };

            if let Some(t) = threads {
                cfg.general.threads = t;
            }
            if let Some(d) = duration {
                cfg.general.duration = d;
            }
            if let Some(mg) = max_games {
                cfg.general.max_games = Some(mg);
            }
            if let Some(mp) = max_positions {
                cfg.general.max_positions = Some(mp);
            }
            if let Some(v) = variant {
                match Variant::from_str(&v) {
                    Ok(var) => cfg.game.variant = var,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            if let Some(bp) = book {
                cfg.game.book_path = Some(bp);
                cfg.game.variant = Variant::Book;
            }
            if let Some(c) = contributor {
                cfg.general.contributor = c;
            }
            if let Some(o) = out_dir {
                cfg.output.data_dir = o;
            }
            if let Some(l) = log_dir {
                cfg.output.log_dir = l;
            }
            if let Some(r) = run_name {
                cfg.output.run_name = r;
            }
            if pgn {
                cfg.output.write_pgn = true;
            }
            if let Some(sf) = stop_file {
                cfg.general.stop_file = Some(sf);
            }
            if let Some(n) = nodes {
                for eng in &mut cfg.engines {
                    if eng.depth.is_none() && eng.movetime_ms.is_none() && eng.tc.is_none() {
                        eng.nodes = Some(n);
                    }
                }
            }
            let interactive = !no_prompt && io::stdin().is_terminal() && io::stdout().is_terminal();
            generator::run_generation(cfg, interactive).map(|_| ())
        }

        Commands::Init { preset, output } => preset_config_toml(&preset).and_then(|toml_text| {
            fs::write(&output, toml_text)
                .map_err(|e| format!("Failed writing '{}': {e}", output.display()))?;
            println!("Wrote preset '{preset}' config to {}", output.display());
            Ok(())
        }),

        Commands::Inspect { file } => tools::inspect_data(&file),

        Commands::Merge {
            output,
            inputs,
            select,
            shuffle,
            seed,
            mem_mb,
            temp_dir,
            no_prompt,
        } => shutdown::install_merge_handler().and_then(|()| {
            let interactive = !no_prompt && io::stdin().is_terminal() && io::stdout().is_terminal();
            let mut keyboard = None;
            if select && !interactive {
                return Err("--select requires an interactive terminal".into());
            }
            let mut plan = tools::MergePlan::new(&inputs)?;
            if select {
                if inputs.is_empty() {
                    return Err("Provide at least one input .data file to select from".into());
                }
                let keys = keyboard.insert(keyboard::Keyboard::new(true));
                if !prompt::select_cli_inputs(keys, &mut plan)? {
                    println!("No datasets selected. Merge skipped.");
                    return Ok(());
                }
            }
            // Only regular destinations can publish metadata or offer cleanup.
            // Keep direct streams and symlink outputs on the raw merge path.
            let offer_export = interactive
                && match output.symlink_metadata() {
                    Ok(meta) => meta.is_file(),
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                };
            let (merged, sources) = tools::merge_data(
                &output,
                plan,
                shuffle,
                seed,
                mem_mb,
                temp_dir.as_deref(),
                offer_export,
            )?;
            if offer_export && output.symlink_metadata().is_ok_and(|m| m.is_file()) {
                let keys = keyboard.get_or_insert_with(|| keyboard::Keyboard::new(true));
                prompt::offer_cli_export(keys, &merged, &sources, shuffle)?;
            }
            Ok(())
        }),

        Commands::Perft => tools::run_perft_selftest(),
    };

    if let Err(e) = res {
        eprintln!("Error: {e}");
        let code = if shutdown::check_cancelled().is_err() {
            130
        } else {
            1
        };
        std::process::exit(code);
    }
}
