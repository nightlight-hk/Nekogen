//! One stdin reader spans generation, shutdown and all subsequent menus.
//! Keep the reader independent of the UI so SIGINT can wake an idle prompt.
use crate::export::{check_cancelled, CANCELLED};
use dialoguer::console::Key;
use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum Event {
    Key(Key),
    #[cfg(unix)]
    Paused,
}

pub(crate) struct Keyboard {
    keys: Receiver<Event>,
    #[cfg(unix)]
    reader: std::thread::Thread,
    suppress_answers: Arc<AtomicBool>,
    pending: VecDeque<Key>,
    #[cfg(windows)]
    echo: bool,
}

impl Keyboard {
    pub(crate) fn new(interactive: bool) -> Self {
        let (tx, keys) = mpsc::sync_channel(32);
        let suppress_answers = Arc::new(AtomicBool::new(false));
        let suppressed = Arc::clone(&suppress_answers);
        let _reader = std::thread::spawn(move || {
            #[cfg(unix)]
            if interactive {
                read_terminal(&tx, &suppressed);
                return;
            }
            let forward = |key| {
                // Never queue consent while the output terminal is paused
                // and the user cannot see the cleanup question yet.
                if suppressed.load(Ordering::Acquire)
                    && !matches!(key, Key::CtrlC | Key::Char('\x03'))
                {
                    return true;
                }
                tx.send(Event::Key(key)).is_ok()
            };
            #[cfg(windows)]
            if interactive {
                // ReadConsoleInputW returns individual events even in line mode.
                let term = dialoguer::console::Term::stdout();
                while let Ok(key) = term.read_key() {
                    if !forward(key) {
                        break;
                    }
                }
                return;
            }

            // Pipes and unattended command input retain line-based controls.
            for byte in io::stdin().lock().bytes().map_while(Result::ok) {
                let key = match byte {
                    b'\n' => Key::Enter,
                    b'\r' if interactive => Key::Enter,
                    c => Key::Char(char::from(c)),
                };
                if !forward(key) {
                    break;
                }
            }
        });
        Self {
            keys,
            #[cfg(unix)]
            reader: _reader.thread().clone(),
            suppress_answers,
            pending: VecDeque::new(),
            #[cfg(windows)]
            echo: interactive,
        }
    }

    fn read_key(&self, wait: Duration) -> Result<Key, RecvTimeoutError> {
        match self.keys.recv_timeout(wait)? {
            Event::Key(key) => Ok(key),
            #[cfg(unix)]
            Event::Paused => Err(RecvTimeoutError::Disconnected),
        }
    }

    pub(crate) fn command(&mut self, timeout: Duration) -> Result<String, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            let wait = deadline
                .checked_duration_since(Instant::now())
                .ok_or(RecvTimeoutError::Timeout)?;
            let key = match self.read_key(wait) {
                Ok(key) => key,
                Err(RecvTimeoutError::Disconnected) if !self.pending.is_empty() => Key::Enter,
                Err(err) => return Err(err),
            };
            #[cfg(windows)]
            if self.echo {
                use std::io::Write;
                let mut out = io::stdout().lock();
                match key {
                    Key::Char(c) if !c.is_control() => {
                        let _ = write!(out, "{c}");
                    }
                    Key::Backspace if !self.pending.is_empty() => {
                        let _ = out.write_all(b"\x08 \x08");
                    }
                    Key::Enter => {
                        let _ = writeln!(out);
                    }
                    _ => {}
                }
                let _ = out.flush();
            }
            // Commands are short. Bound memory even when a pipe never sends
            // a newline, and never execute a truncated prefix as a command.
            if self.pending.len() >= 256 {
                if key == Key::Enter {
                    self.pending.clear();
                    return Ok(String::new());
                }
                continue;
            }
            match key {
                Key::Enter => {
                    return Ok(self
                        .pending
                        .drain(..)
                        .filter_map(|key| match key {
                            Key::Char(c) => Some(c),
                            _ => None,
                        })
                        .collect())
                }
                Key::Backspace => {
                    self.pending.pop_back();
                }
                _ => self.pending.push_back(key),
            }
        }
    }

    pub(crate) fn put_back(&mut self, line: String) {
        self.pending.extend(line.chars().map(Key::Char));
        self.pending.push_back(Key::Enter);
    }

    // Ignore type-ahead until the cleanup question has reached the terminal.
    pub(crate) fn pause_answers(&mut self) -> Result<(), String> {
        self.suppress_answers.store(true, Ordering::Release);
        self.pending.clear();
        #[cfg(unix)]
        {
            // The acknowledgement follows all pre-pause keys on the same
            // channel. Even a delayed reader cannot forward them after it.
            let deadline = Instant::now() + Duration::from_secs(1);
            while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
                match self.keys.recv_timeout(wait) {
                    Ok(Event::Paused) => return Ok(()),
                    Ok(Event::Key(Key::Char('\x03'))) => return Err(CANCELLED.into()),
                    Ok(Event::Key(_)) => {}
                    Err(_) => break,
                }
            }
        }
        #[cfg(not(unix))]
        {
            // The Windows console delivers individual input events.
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline {
                match self.read_key(Duration::from_millis(12)) {
                    Ok(Key::CtrlC | Key::Char('\x03')) => return Err(CANCELLED.into()),
                    Ok(_) => {}
                    Err(_) => return Ok(()),
                }
            }
        }
        Err("Cannot pause keyboard input, keeping original files".into())
    }

    pub(crate) fn resume_answers(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            use nix::sys::termios::{tcflush, FlushArg};
            // No concurrent read is possible here. This drops even a reply
            // typed immediately before a blocked terminal resumed output.
            tcflush(io::stdin(), FlushArg::TCIFLUSH)
                .map_err(|e| format!("Cannot clear pending terminal input: {e}"))?;
        }
        self.suppress_answers.store(false, Ordering::Release);
        #[cfg(unix)]
        self.reader.unpark();
        Ok(())
    }

    fn receive(&mut self, wait: Duration) -> Result<Key, RecvTimeoutError> {
        self.pending
            .pop_front()
            .map_or_else(|| self.read_key(wait), Ok)
    }

    pub(crate) fn next_key(&mut self, cancelled: &AtomicBool) -> Result<Key, String> {
        let key = loop {
            check_cancelled(cancelled)?;
            match self.receive(Duration::from_millis(50)) {
                Ok(Key::Char('\x1b')) => break self.escape_sequence(),
                Ok(key) => break key,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break Key::Escape,
            }
        };
        check_cancelled(cancelled)?;
        match key {
            Key::CtrlC | Key::Char('\x03') => {
                cancelled.store(true, Ordering::Release);
                Err(CANCELLED.into())
            }
            Key::Char('\x04') => Ok(Key::Escape),
            Key::Char('\t') => Ok(Key::Tab),
            Key::Char('\x08' | '\x7f') => Ok(Key::Backspace),
            _ => Ok(key),
        }
    }

    // A bare Escape skips a question. Allow a short delay for a fragmented
    // CSI or SS3 arrow sequence without consuming the next prompt's answer.
    fn escape_sequence(&mut self) -> Key {
        let wait = Duration::from_millis(40);
        match self.receive(wait) {
            Ok(Key::Char('[' | 'O')) => {}
            Ok(key) => {
                self.pending.push_front(key);
                return Key::Escape;
            }
            Err(_) => return Key::Escape,
        }
        // Consume modifier parameters as part of the sequence. Otherwise
        // Ctrl+Up (ESC [ 1 ; 5 A) would leak an A and toggle every dataset.
        let mut delete = false;
        for i in 0..16 {
            return match self.receive(wait) {
                Ok(Key::Char(c @ ' '..='?')) => {
                    delete = i == 0 && c == '3';
                    continue;
                }
                Ok(Key::Char('~')) if delete => Key::Del,
                Ok(Key::Char('A')) => Key::ArrowUp,
                Ok(Key::Char('B')) => Key::ArrowDown,
                Ok(Key::Char('C')) => Key::ArrowRight,
                Ok(Key::Char('D')) => Key::ArrowLeft,
                Ok(Key::Char('H')) => Key::Home,
                Ok(Key::Char('F')) => Key::End,
                Ok(Key::Char('Z')) => Key::BackTab,
                _ => Key::Unknown,
            };
        }
        Key::Unknown
    }

    pub(crate) fn enter_menu(&self) -> Result<MenuMode, String> {
        #[cfg(unix)]
        {
            use nix::sys::termios::{
                tcgetattr, tcsetattr, LocalFlags, SetArg, SpecialCharacterIndices,
            };
            let mut saved = ORIGINAL.lock().unwrap();
            let original = tcgetattr(io::stdin()).map_err(|e| e.to_string())?;
            let mut mode = original.clone();
            // Keep ISIG and normal output processing for existing Ctrl+C handlers.
            mode.local_flags
                .remove(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ECHONL);
            mode.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
            mode.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
            tcsetattr(io::stdin(), SetArg::TCSANOW, &mode).map_err(|e| e.to_string())?;
            *saved = Some(original);
        }
        Ok(MenuMode)
    }
}

// Poll before reading so an idle terminal can acknowledge a pause. Read
// directly from the descriptor to avoid leaving bytes in a userspace buffer.
// During generation the terminal handles echo and line editing as usual.
#[cfg(unix)]
fn read_terminal(tx: &mpsc::SyncSender<Event>, paused: &AtomicBool) {
    use nix::errno::Errno;
    use nix::poll::{poll, PollFd, PollFlags};
    use std::os::fd::AsFd;
    let stdin = io::stdin();
    let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    let mut buf = [0; 256];
    loop {
        if paused.load(Ordering::Acquire) {
            if tx.send(Event::Paused).is_err() {
                return;
            }
            while paused.load(Ordering::Acquire) {
                std::thread::park();
            }
        }
        match poll(&mut fds, 25u16) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(_) => return,
        }
        let count = match nix::unistd::read(&stdin, &mut buf) {
            Ok(0) => return,
            Ok(count) => count,
            Err(Errno::EINTR | Errno::EAGAIN) => continue,
            Err(_) => return,
        };
        for &byte in &buf[..count] {
            let key = match byte {
                b'\r' | b'\n' => Key::Enter,
                c => Key::Char(char::from(c)),
            };
            if tx.send(Event::Key(key)).is_err() {
                return;
            }
        }
    }
}

#[cfg(unix)]
static ORIGINAL: std::sync::Mutex<Option<nix::sys::termios::Termios>> = std::sync::Mutex::new(None);

pub(crate) struct MenuMode;

impl Drop for MenuMode {
    fn drop(&mut self) {
        restore_terminal();
    }
}

// Forced exit bypasses destructors, so the signal handler calls this too.
pub(crate) fn restore_terminal() {
    #[cfg(unix)]
    {
        use nix::sys::termios::{tcsetattr, SetArg};
        if let Some(mode) = ORIGINAL.lock().unwrap().take() {
            let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, &mode);
        }
    }
}
