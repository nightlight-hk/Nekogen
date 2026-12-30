//! Ctrl+C is handled on the ctrlc crate's dedicated thread. The first
//! interrupt asks the current operation to finish or unwind normally.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn force_quit() -> ! {
    crate::keyboard::restore_terminal();
    eprintln!("\nForce quit requested.");
    crate::uci::terminate_all();
    std::process::exit(130);
}

// Standalone merge and its optional prompts share a cancellation flag.
pub(crate) static MERGE_CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn install_merge_handler() -> Result<(), String> {
    ctrlc::set_handler(|| {
        if MERGE_CANCELLED.swap(true, Ordering::AcqRel) {
            force_quit();
        }
        eprintln!("\nCancelling merge or optional export and cleaning up (press Ctrl+C again to force quit)...");
    })
    .map_err(|e| format!("Cannot install Ctrl+C handler: {e}"))
}

pub fn check_cancelled() -> Result<(), String> {
    if MERGE_CANCELLED.load(Ordering::Acquire) {
        Err("Merge cancelled".into())
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct StopState {
    reason: Option<&'static str>,
    interrupted: bool,
}

#[derive(Default)]
pub struct RunControl {
    // Only the control path needs a lock. Workers poll this on each move.
    pub stopped: AtomicBool,
    pub cancel_export: AtomicBool,
    state: Mutex<StopState>,
}

#[derive(Debug, PartialEq)]
enum Interrupt {
    StopGeneration,
    CancelExport,
    Force,
}

impl RunControl {
    pub fn install_handler(self: &Arc<Self>) -> Result<(), String> {
        let control = Arc::clone(self);
        ctrlc::set_handler(move || match control.interrupt() {
            Interrupt::StopGeneration => eprintln!(
                "\nCtrl+C received — stopping gracefully and saving completed games (press Ctrl+C again to force quit)..."
            ),
            Interrupt::CancelExport => eprintln!(
                "\nCancelling optional export (press Ctrl+C again to force quit)..."
            ),
            Interrupt::Force => force_quit(),
        })
        .map_err(|e| format!("Cannot install Ctrl+C handler: {e}"))
    }

    pub fn stop(&self, reason: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.reason.get_or_insert(reason);
        self.stopped.store(true, Ordering::Release);
    }

    pub fn reason(&self) -> &'static str {
        self.state.lock().unwrap().reason.unwrap_or("completed")
    }

    fn interrupt(&self) -> Interrupt {
        let mut state = self.state.lock().unwrap();
        if state.interrupted {
            return Interrupt::Force;
        }
        state.interrupted = true;
        if state.reason.is_none() {
            state.reason = Some("ctrl_c");
            self.stopped.store(true, Ordering::Release);
            Interrupt::StopGeneration
        } else {
            // A prior q or automatic stop does not count as an interrupt.
            // Keep saving the run, skipping or cancelling the optional export.
            self.cancel_export.store(true, Ordering::Release);
            Interrupt::CancelExport
        }
    }

    pub fn begin_export(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.cancel_export.load(Ordering::Acquire) {
            return false;
        }
        // Saving is complete. A Ctrl+C used to stop generation must not
        // turn a later attempt to cancel compression into a forced exit.
        state.interrupted = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_repeated_interrupt_forces_shutdown() {
        let run = RunControl::default();
        assert_eq!(run.interrupt(), Interrupt::StopGeneration);
        assert!(run.stopped.load(Ordering::Acquire));
        run.stop("duration_reached");
        assert_eq!(run.reason(), "ctrl_c");
        assert_eq!(run.interrupt(), Interrupt::Force);
    }

    #[test]
    fn export_gets_its_own_graceful_interrupt() {
        for command in [false, true] {
            let run = RunControl::default();
            if command {
                run.stop("user_command");
            } else {
                assert_eq!(run.interrupt(), Interrupt::StopGeneration);
            }
            assert!(run.begin_export());
            assert_eq!(run.interrupt(), Interrupt::CancelExport);
            assert!(run.cancel_export.load(Ordering::Acquire));
            assert_eq!(run.interrupt(), Interrupt::Force);
        }
    }

    #[test]
    fn interrupt_after_quit_keeps_saving_and_skips_the_menu() {
        let run = RunControl::default();
        run.stop("user_command");
        assert_eq!(run.interrupt(), Interrupt::CancelExport);
        assert_eq!(run.reason(), "user_command");
        assert!(!run.begin_export());
    }
}
