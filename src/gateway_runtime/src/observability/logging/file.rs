//! Single-owner rotating append writer; rotation never runs on a reactor.
use super::config::backup;
use std::{
    fs::{File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// Amortize file writes on busy sinks (especially VM/bind-mounted volumes).
// Queue capacity and periodic flush/rotation limits are still independent.
const FILE_BUFFER_BYTES: usize = 128 * 1024;

pub(super) struct RotatingFile {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes: u64,
    opened: Instant,
    max_bytes: u64,
    interval: Duration,
    keep: u16,
}
impl RotatingFile {
    pub fn new(path: PathBuf, max_bytes: u64, interval_secs: u64, keep: u16) -> io::Result<Self> {
        let file = open(&path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path,
            writer: Some(BufWriter::with_capacity(FILE_BUFFER_BYTES, file)),
            bytes,
            opened: Instant::now(),
            max_bytes,
            interval: Duration::from_secs(interval_secs),
            keep,
        })
    }
    fn reopen(&mut self) -> io::Result<()> {
        self.flush()?;
        let file = open(&self.path)?;
        self.bytes = file.metadata()?.len();
        self.writer = Some(BufWriter::with_capacity(FILE_BUFFER_BYTES, file));
        self.opened = Instant::now();
        Ok(())
    }
    pub fn refresh(&mut self) -> io::Result<()> {
        let replaced = match (&self.writer, self.path.metadata()) {
            (Some(writer), Ok(current)) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let old = writer.get_ref().metadata()?;
                    old.dev() != current.dev() || old.ino() != current.ino()
                }
                #[cfg(not(unix))]
                {
                    let _ = (writer, current);
                    false
                }
            }
            _ => true,
        };
        if replaced {
            self.reopen()?;
        }
        // Detect copytruncate after flushing our own buffer.
        self.flush()?;
        if let Some(writer) = &self.writer {
            self.bytes = writer.get_ref().metadata()?.len();
        }
        Ok(())
    }
    fn rotate(&mut self) -> io::Result<()> {
        self.flush()?;
        self.writer.take(); // Windows requires closing before rename.
        if self.keep == 0 {
            std::fs::remove_file(&self.path)?;
        } else {
            match std::fs::remove_file(backup(&self.path, self.keep)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            for n in (1..self.keep).rev() {
                match std::fs::rename(backup(&self.path, n), backup(&self.path, n + 1)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            std::fs::rename(&self.path, backup(&self.path, 1))?;
        }
        self.reopen()
    }
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.writer.is_none() {
            self.reopen()?;
        }
        if self.bytes > 0
            && ((self.max_bytes > 0
                && self.bytes.saturating_add(bytes.len() as u64) > self.max_bytes)
                || (!self.interval.is_zero() && self.opened.elapsed() >= self.interval))
        {
            self.rotate()?;
        }
        self.writer
            .as_mut()
            .expect("open writer")
            .write_all(bytes)?;
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        Ok(())
    }
    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().map_or(Ok(()), Write::flush)
    }
}
fn open(path: &Path) -> io::Result<File> {
    if let Ok(metadata) = path.metadata()
        && !metadata.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log sink must be a regular file",
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log sink must be a regular file",
        ));
    }
    Ok(file)
}
