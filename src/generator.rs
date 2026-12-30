use crate::chess::{Board, Color, XorShift64};
use crate::config::{
    parse_duration_str, Config, EngineConfig, LabelMode, MatchupConfig, SearchLimit,
};
use crate::openings::OpeningSource;
use crate::shutdown::RunControl;
use crate::uci::UciEngine;
use crate::writer::{CommitStatus, DataSink, GameCommit, GameFilterCounts, RunMetadata};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

struct CandidatePos {
    board: Board,
    score_white_cp: i16,
}

#[derive(Clone)]
struct GameJob {
    matchup_idx: usize,
    swapped: bool,
    opening_fen: String,
    chess960: bool,
}

struct GameLimit {
    remaining: AtomicU64,
    workers: AtomicUsize,
}

impl GameLimit {
    fn reserve(&self, control: &RunControl) -> bool {
        // A discarded opening or failed engine still consumes one attempt.
        if self
            .remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return true;
        }
        // Retire this worker. Only the last one can signal a global stop
        // without interrupting a game that another worker already reserved.
        if self.workers.fetch_sub(1, Ordering::Relaxed) == 1 {
            control.stop("max_games");
        }
        false
    }
}

pub fn run_generation(cfg: Config, interactive: bool) -> Result<RunMetadata, String> {
    let mut cfg = cfg;
    cfg.validate()?;
    let threads = cfg.resolve_threads();
    let max_duration = parse_duration_str(&cfg.general.duration)?;
    let max_games = cfg.general.max_games.filter(|&n| n > 0);
    let openings = Arc::new(OpeningSource::new(
        cfg.game.variant,
        cfg.game.book_path.as_deref(),
        &cfg.game.book_order,
    )?);

    let control = Arc::new(RunControl::default());
    control.install_handler()?;
    let sink = Arc::new(DataSink::new(&cfg)?);
    sink.log_line(&format!(
        "Starting Nekogen v{} | run_id={} | os={}/{} | threads={} | duration={} | variant={} | contributor={}",
        env!("CARGO_PKG_VERSION"),
        sink.run_id,
        std::env::consts::OS,
        std::env::consts::ARCH,
        threads,
        cfg.general.duration,
        cfg.game.variant,
        cfg.general.contributor
    ));
    if openings.book_len() > 0 {
        sink.log_line(&format!(
            "Loaded {} opening(s) from book",
            openings.book_len()
        ));
    }
    for m in &cfg.matchups {
        sink.log_line(&format!(
            "  Matchup: {} vs {} (weight={:.2}, swap={}, label={:?})",
            m.white, m.black, m.weight, m.swap_colors, m.label_mode
        ));
    }
    sink.log_line(
        "Stop gracefully anytime: press Ctrl+C, or type 'q' + Enter (type 's' + Enter for stats).",
    );

    // A single reader owns stdin throughout generation and the optional quit menu.
    // After Ctrl+C it may already be waiting for the first answer.
    let mut input = crate::keyboard::Keyboard::new(interactive);

    // Weighted matchup CDF
    let total_w: f64 = cfg.matchups.iter().map(|m| m.weight).sum();
    let mut cdf = Vec::with_capacity(cfg.matchups.len());
    let mut acc = 0.0;
    for m in &cfg.matchups {
        acc += m.weight / total_w;
        cdf.push(acc);
    }
    if let Some(last) = cdf.last_mut() {
        *last = 1.0;
    }

    let base_seed = cfg
        .general
        .seed
        .filter(|&s| s != 0)
        .unwrap_or_else(|| XorShift64::from_clock().next_u64());

    let game_limit = max_games.map(|limit| {
        Arc::new(GameLimit {
            remaining: AtomicU64::new(limit),
            workers: AtomicUsize::new(threads),
        })
    });
    let mut handles = Vec::with_capacity(threads);

    for tid in 0..threads {
        let cfg_w = cfg.clone();
        let openings_w = Arc::clone(&openings);
        let sink_w = Arc::clone(&sink);
        let worker = Arc::clone(&control);
        let limit = game_limit.clone();
        let cdf_w = cdf.clone();
        let worker_seed =
            base_seed.wrapping_add((tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));

        handles.push(thread::spawn(move || {
            let mut rng = XorShift64::new(worker_seed);
            let mut engines: HashMap<(String, bool), UciEngine> = HashMap::new();
            let mut pending_swap: Option<GameJob> = None;

            loop {
                if worker.stopped.load(Ordering::Acquire) {
                    break;
                }
                if limit.as_ref().is_some_and(|l| !l.reserve(&worker)) {
                    break;
                }

                let job = if let Some(sw) = pending_swap.take() {
                    sw
                } else {
                    let u = rng.next_f64();
                    let mut midx = 0;
                    while midx + 1 < cdf_w.len() && u > cdf_w[midx] {
                        midx += 1;
                    }
                    let op = openings_w.next_opening(&mut rng);
                    if cfg_w.matchups[midx].swap_colors {
                        pending_swap = Some(GameJob {
                            matchup_idx: midx,
                            swapped: true,
                            opening_fen: op.fen.clone(),
                            chess960: op.chess960,
                        });
                    }
                    GameJob {
                        matchup_idx: midx,
                        swapped: false,
                        opening_fen: op.fen,
                        chess960: op.chess960,
                    }
                };

                let matchup = &cfg_w.matchups[job.matchup_idx];
                match play_one_game(
                    &cfg_w,
                    matchup,
                    &job,
                    &mut engines,
                    &mut rng,
                    &worker.stopped,
                    &sink_w,
                ) {
                    Ok(Some(commit)) => match sink_w.commit_game(commit) {
                        Ok(CommitStatus::Continue) => {}
                        Ok(CommitStatus::PositionLimit) => {
                            worker.stop("max_positions");
                            break;
                        }
                        Err(error) => {
                            worker.stop("write_error");
                            return Err(error);
                        }
                    },
                    Ok(None) => {
                        // Aborted cleanly (stop_flag) or discarded unbalanced opening
                    }
                    Err(_) if worker.stopped.load(Ordering::Acquire) => break,
                    Err(e) => {
                        sink_w.record_crash();
                        sink_w.log_line(&format!("[WARN][T{tid}] Game error (recovering): {e}"));
                        // Drop cached engines so they respawn cleanly on next game
                        engines.clear();
                    }
                }
            }
            Ok(())
        }));
    }

    // Monitor loop: enforces duration, stop_file, and prints periodic training log stats
    let interval = Duration::from_secs(cfg.general.log_interval_secs.max(1));
    let mut last_log = Instant::now();
    let stop_file_path = cfg.general.stop_file.as_deref().map(Path::new);
    let monitor_start = Instant::now();

    while !control.stopped.load(Ordering::Acquire) {
        // A panicking worker can skip normal retirement. Let join report it.
        if handles.iter().all(thread::JoinHandle::is_finished) {
            break;
        }
        let poll = Duration::from_millis(200);
        match input.command(poll) {
            // Ctrl+C may have stopped generation while recv_timeout was waiting.
            // The first line after the stop belongs to the export menu.
            Ok(line) if control.stopped.load(Ordering::Acquire) => {
                input.put_back(line);
                break;
            }
            Ok(line) => match line.trim().to_ascii_lowercase().as_str() {
                cmd @ ("q" | "quit" | "stop" | "exit") => {
                    control.stop("user_command");
                    sink.log_line(&format!(
                        "Command '{cmd}' received — stopping gracefully..."
                    ));
                    break;
                }
                "s" | "stats" | "status" => sink.log_line(&sink.format_status(max_duration)),
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(poll),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some(dur) = max_duration {
            if monitor_start.elapsed() >= dur {
                control.stop("duration_reached");
                break;
            }
        }
        if let Some(sf) = stop_file_path {
            if sf.exists() {
                sink.log_line(&format!(
                    "Stop file '{}' detected — stopping gracefully...",
                    sf.display()
                ));
                control.stop("stop_file");
                break;
            }
        }
        if last_log.elapsed() >= interval {
            sink.log_line(&sink.format_status(max_duration));
            last_log = Instant::now();
        }
    }

    // Always join all workers before closing the output, even on a write error.
    let mut result = Ok(());
    for handle in handles {
        let worker = handle
            .join()
            .unwrap_or_else(|_| Err("Generation worker panicked".into()));
        result = result.and(worker);
    }
    result?;

    let final_reason = control.reason();
    let meta = sink.finalize(&cfg, threads, final_reason)?;
    sink.log_line(&sink.format_status(max_duration));
    sink.log_line(&format!(
        "Saved {} ({:.2} MB, {} positions, {} games, sha256={})",
        meta.data_file,
        meta.data_bytes as f64 / (1024.0 * 1024.0),
        meta.total_positions,
        meta.total_games,
        &meta.sha256[..16]
    ));
    sink.log_line(&format!(
        "Metadata: {} | Log: {}",
        sink.meta_path.display(),
        sink.log_path.display()
    ));
    if interactive
        && meta.total_positions > 0
        && matches!(final_reason, "user_command" | "ctrl_c")
        && control.begin_export()
    {
        let cancelled = &control.cancel_export;
        // An interrupt can race a cleanup failure. Never hide an error
        // containing the location of the only remaining recovery copy.
        if let Err(e) = crate::prompt::offer_export(&meta, input, cancelled) {
            if e != crate::export::CANCELLED {
                return Err(format!("Optional export failed: {e}"));
            }
            sink.log_line("Optional export cancelled.");
        }
    }
    Ok(meta)
}

fn ensure_engine<'a>(
    engines: &'a mut HashMap<(String, bool), UciEngine>,
    cfg: &EngineConfig,
    chess960: bool,
    stop: &AtomicBool,
) -> Result<&'a mut UciEngine, String> {
    let key = (cfg.name.clone(), chess960);
    if !engines.contains_key(&key) {
        let eng = UciEngine::spawn(cfg, chess960, stop)?;
        engines.insert(key.clone(), eng);
    }
    Ok(engines.get_mut(&key).expect("just inserted"))
}

fn should_label(label_mode: &LabelMode, mover_name: &str, mover_color: Color) -> bool {
    match label_mode {
        LabelMode::Mover => true,
        LabelMode::White => mover_color == Color::White,
        LabelMode::Black => mover_color == Color::Black,
        LabelMode::Primary(p) => mover_name == p,
    }
}

fn play_one_game(
    cfg: &Config,
    matchup: &MatchupConfig,
    job: &GameJob,
    engines: &mut HashMap<(String, bool), UciEngine>,
    rng: &mut XorShift64,
    stop_flag: &AtomicBool,
    sink: &DataSink,
) -> Result<Option<GameCommit>, String> {
    let (w_name, b_name) = if job.swapped {
        (matchup.black.as_str(), matchup.white.as_str())
    } else {
        (matchup.white.as_str(), matchup.black.as_str())
    };
    let w_cfg = cfg.engine_by_name(w_name).ok_or("missing white engine")?;
    let b_cfg = cfg.engine_by_name(b_name).ok_or("missing black engine")?;
    let w_limit = w_cfg.search_limit()?;
    let b_limit = b_cfg.search_limit()?;

    let mut board = Board::from_fen(&job.opening_fen, job.chess960)?;
    let mut uci_moves: Vec<String> = Vec::with_capacity(256);

    // Random legal opening plies for maximum diversity
    for _ in 0..cfg.game.random_plies {
        if board.is_draw_rule() {
            break;
        }
        let legal = board.generate_legal();
        if legal.is_empty() {
            break;
        }
        let m = legal[rng.next_usize(legal.len())];
        uci_moves.push(board.move_to_uci(m));
        board.make_move(m);
    }

    // Check if random opening already hit terminal state
    if board.generate_legal().is_empty() || board.is_draw_rule() {
        return Ok(None);
    }

    // Reset engines cleanly (only one ucinewgame when self-play shares the same engine instance)
    ensure_engine(engines, w_cfg, job.chess960, stop_flag)?.new_game(stop_flag)?;
    if b_name != w_name {
        ensure_engine(engines, b_cfg, job.chess960, stop_flag)?.new_game(stop_flag)?;
    }

    let (mut w_clock, w_inc) = match w_limit {
        SearchLimit::Clock { base_ms, inc_ms } => (base_ms, inc_ms),
        _ => (0, 0),
    };
    let (mut b_clock, b_inc) = match b_limit {
        SearchLimit::Clock { base_ms, inc_ms } => (base_ms, inc_ms),
        _ => (0, 0),
    };

    let mut candidates: Vec<CandidatePos> = Vec::with_capacity(200);
    let mut filters = GameFilterCounts::default();
    let mut win_streak = 0i32; // >0 favoring White, <0 favoring Black
    let mut draw_streak = 0usize;
    let mut balance_checked = false;

    let result_white: f32 = loop {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(None);
        }

        let ply = board.ply_count();
        if board.is_draw_rule() || ply >= cfg.adjudication.max_plies {
            break 0.5;
        }
        let legal = board.generate_legal();
        if legal.is_empty() {
            if board.in_check() {
                break if board.stm == Color::White { 0.0 } else { 1.0 };
            } else {
                break 0.5;
            }
        }

        let mover_color = board.stm;
        let (ecfg, elimit, inc_ms) = if mover_color == Color::White {
            (w_cfg, &w_limit, w_inc)
        } else {
            (b_cfg, &b_limit, b_inc)
        };

        let move_start = Instant::now();
        let search_res = {
            let eng = ensure_engine(engines, ecfg, job.chess960, stop_flag)?;
            eng.search(
                &job.opening_fen,
                &uci_moves,
                elimit,
                w_clock,
                b_clock,
                inc_ms,
                stop_flag,
            )
        };
        let out = match search_res {
            Ok(o) => o,
            Err(_) if stop_flag.load(Ordering::Acquire) => return Ok(None),
            Err(e) => {
                // Retry once on unexpected crash by dropping this engine and respawning
                engines.remove(&(ecfg.name.clone(), job.chess960));
                sink.log_line(&format!("[WARN] Engine '{}' restarted: {e}", ecfg.name));
                return Err(e);
            }
        };
        if out.aborted || stop_flag.load(Ordering::Relaxed) {
            return Ok(None);
        }

        // Update simulated clocks for tc-mode engines
        let spent_ms = move_start.elapsed().as_millis() as u64;
        if mover_color == Color::White {
            if matches!(w_limit, SearchLimit::Clock { .. }) {
                w_clock = w_clock.saturating_sub(spent_ms).saturating_add(w_inc);
            }
        } else if matches!(b_limit, SearchLimit::Clock { .. }) {
            b_clock = b_clock.saturating_sub(spent_ms).saturating_add(b_inc);
        }

        let Some(chosen) = board.uci_to_move(&out.best_move) else {
            return Err(format!(
                "Engine '{}' returned illegal move '{}' in FEN '{}'",
                ecfg.name,
                out.best_move,
                board.to_fen()
            ));
        };

        let score_white_cp = if mover_color == Color::White {
            out.score_cp
        } else {
            -out.score_cp
        };

        // Optional random-opening balance guard
        if !balance_checked {
            balance_checked = true;
            if let Some(max_bal) = cfg.game.random_balance_max_cp {
                if score_white_cp.abs() > max_bal {
                    sink.record_unbalanced();
                    return Ok(None);
                }
            }
        }

        // Filter & record candidate position (using the position BEFORE playing `chosen`)
        if ply < cfg.filter.min_ply {
            filters.min_ply += 1;
        } else if cfg.filter.skip_in_check && board.in_check() {
            filters.in_check += 1;
        } else if cfg.filter.skip_noisy && chosen.is_noisy() {
            filters.noisy += 1;
        } else if out.is_mate || score_white_cp.abs() > cfg.filter.max_abs_score {
            filters.score += 1;
        } else if !should_label(&matchup.label_mode, &ecfg.name, mover_color) {
            filters.label_mode += 1;
        } else if cfg.filter.sample_rate < 1.0 && rng.next_f64() > cfg.filter.sample_rate {
            filters.sample += 1;
        } else {
            let clamped = score_white_cp.clamp((i16::MIN + 1) as i32, (i16::MAX - 1) as i32) as i16;
            candidates.push(CandidatePos {
                board: board.clone(),
                score_white_cp: clamped,
            });
        }

        // Play move
        uci_moves.push(board.move_to_uci(chosen));
        board.make_move(chosen);

        // Adjudication (win / draw streaks based on White-POV score)
        if score_white_cp >= cfg.adjudication.win_cp {
            win_streak = if win_streak >= 0 { win_streak + 1 } else { 1 };
            draw_streak = 0;
        } else if score_white_cp <= -cfg.adjudication.win_cp {
            win_streak = if win_streak <= 0 { win_streak - 1 } else { -1 };
            draw_streak = 0;
        } else if ply >= cfg.adjudication.draw_min_ply && score_white_cp.abs() <= cfg.adjudication.draw_cp {
            draw_streak += 1;
            win_streak = 0;
        } else {
            win_streak = 0;
            draw_streak = 0;
        }

        if cfg.adjudication.win_plies > 0 && win_streak.unsigned_abs() as usize >= cfg.adjudication.win_plies {
            break if win_streak > 0 { 1.0 } else { 0.0 };
        }
        if cfg.adjudication.draw_plies > 0 && draw_streak >= cfg.adjudication.draw_plies {
            break 0.5;
        }
    };

    let mut records = Vec::with_capacity(candidates.len());
    for c in candidates {
        if let Some(rec) = c.board.to_bulletformat(c.score_white_cp, result_white) {
            records.push(rec);
        }
    }

    let pgn = if cfg.output.write_pgn {
        let res_str = if result_white > 0.75 {
            "1-0"
        } else if result_white < 0.25 {
            "0-1"
        } else {
            "1/2-1/2"
        };
        let mut s = format!(
            "[Event \"Nekogen\"]\n[White \"{}\"]\n[Black \"{}\"]\n[Result \"{}\"]\n[Variant \"{}\"]\n[FEN \"{}\"]\n\n",
            w_name,
            b_name,
            res_str,
            if job.chess960 { "Chess960" } else { "Standard" },
            job.opening_fen
        );
        for (i, mv) in uci_moves.iter().enumerate() {
            if i % 2 == 0 {
                s.push_str(&format!("{}. ", i / 2 + 1));
            }
            s.push_str(mv);
            s.push(' ');
        }
        s.push_str(res_str);
        Some(s)
    } else {
        None
    };

    let matchup_key = if w_name == b_name {
        w_name.to_string()
    } else {
        format!("{w_name} vs {b_name}")
    };

    Ok(Some(GameCommit {
        matchup_key,
        result_white,
        records,
        pgn,
        filters,
    }))
}
