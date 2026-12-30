//! A normal blocking FIFO open or write can wait forever without a reader.
//! Keep those waits interruptible so merge can also clean up shuffle files.
use crate::publication::check_stream;
use crate::shutdown::check_cancelled;
use nix::libc::{ENXIO, O_NONBLOCK};
use nix::poll::{poll, PollFd, PollFlags};
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

const POLL_MS: u16 = 50;

pub(crate) struct PipeWriter(File);

impl PipeWriter {
    pub fn open(path: &Path, expected: &Metadata) -> Result<Self, String> {
        // Pin the inode without connecting a reader. Linux can otherwise
        // immediately reuse the same inode number after unlink + mkfifo.
        #[cfg(target_os = "linux")]
        let _pin = {
            // On musl O_ACCMODE includes O_PATH, so OpenOptions masks it
            // out of custom_flags and would block opening the FIFO for read.
            use rustix::fs::{open, Mode, OFlags};
            let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = open(path, flags, Mode::empty())
                .map(File::from)
                .map_err(|e| format!("Failed checking pipe '{}': {e}", path.display()))?;
            check_stream(path, expected, file.metadata())?;
            file
        };
        let mut options = File::options();
        options.write(true).custom_flags(O_NONBLOCK);
        loop {
            check_cancelled()?;
            match options.open(path) {
                Ok(file) => {
                    check_stream(path, expected, file.metadata())?;
                    return Ok(Self(file));
                }
                Err(e) if e.raw_os_error() == Some(ENXIO) => {
                    // No reader yet. Stop retrying if the pipe was replaced.
                    check_stream(path, expected, path.symlink_metadata())?;
                    std::thread::sleep(Duration::from_millis(POLL_MS.into()));
                }
                Err(e) => return Err(format!("Failed opening pipe '{}': {e}", path.display())),
            }
        }
    }
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            check_cancelled().map_err(io::Error::other)?;
            match self.0.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut fds = [PollFd::new(self.0.as_fd(), PollFlags::POLLOUT)];
                    poll(&mut fds, POLL_MS)?;
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
