// The log file `config log` reads.
//
// Logs used to go only to the process's stdout (tracing's default), which
// meant a `--json` run could be corrupted by a log line, and a GUI launch had
// nowhere to look afterwards. `config log --tail` documented a file at
// `<config_dir>/logs/configuratorlinux.log` that nothing wrote.
//
// Two layers now run: the human one on stderr (so stdout stays machine
// readable) and this one on the file, without ANSI escapes. Appending is
// shared across the process's threads through a mutex; separate processes
// (a CLI verb while the GUI runs) append through the OS, which is atomic for
// small writes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::writer::MakeWriter;

/// Rotate once the file passes this size. A restore or a bench session can
/// produce a lot of `-v` output; the file is a diagnostic, not an archive.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// An append-only log file usable as a tracing writer.
#[derive(Debug, Clone)]
pub struct LogFile {
    inner: Arc<Mutex<File>>,
    #[cfg(test)]
    path: PathBuf,
}

impl LogFile {
    /// Open (or create) `path` for append, rotating a large file first.
    ///
    /// Owner-only mode on Unix: log lines carry device UDIDs and org names,
    /// which other local accounts have no business reading.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        rotate_if_large(path);
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `mode` above only applies on creation; tighten an older file.
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(file)),
            #[cfg(test)]
            path: path.to_path_buf(),
        })
    }

    /// Test-only accessor: lets tests assert the file was opened at the
    /// requested path.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = LogFileHandle;

    fn make_writer(&'a self) -> Self::Writer {
        LogFileHandle(Arc::clone(&self.inner))
    }
}

/// One event's handle on the shared file.
#[derive(Debug)]
pub struct LogFileHandle(Arc<Mutex<File>>);

impl Write for LogFileHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut file = self
            .0
            .lock()
            .map_err(|_| io::Error::other("log file mutex poisoned"))?;
        file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut file = self
            .0
            .lock()
            .map_err(|_| io::Error::other("log file mutex poisoned"))?;
        file.flush()
    }
}

/// Rename a log that grew past [`MAX_LOG_BYTES`] to `<name>.1`, replacing an
/// older rotation. Best-effort: a rotation failure warns and leaves the
/// current file in place; it must never stop logging.
fn rotate_if_large(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_LOG_BYTES {
        return;
    }
    let rotated = path.with_extension("log.1");
    let _ = fs::remove_file(&rotated);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Tighten before the rename so the rotated file is never left
        // world-readable from an older looser file.
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    match fs::rename(path, &rotated) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&rotated, fs::Permissions::from_mode(0o600));
            }
        }
        Err(error) => {
            eprintln!("warning: could not rotate log {}: {error}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_creates_the_directory_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        let log = LogFile::open(&path).unwrap();
        assert_eq!(log.path(), path);
        assert!(path.exists(), "open must create the file");
    }

    #[test]
    fn writes_append_instead_of_truncating() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        {
            let log = LogFile::open(&path).unwrap();
            let mut handle = log.make_writer();
            handle.write_all(b"first\n").unwrap();
        }
        {
            let log = LogFile::open(&path).unwrap();
            let mut handle = log.make_writer();
            handle.write_all(b"second\n").unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "first\nsecond\n");
    }

    #[test]
    fn a_rotation_failure_still_opens_and_keeps_logging() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let big = vec![b'x'; MAX_LOG_BYTES as usize + 1];
        fs::write(&path, &big).unwrap();
        // A directory where .log.1 belongs makes both remove_file and
        // rename fail.
        let rotated = path.with_extension("log.1");
        fs::create_dir_all(&rotated).unwrap();
        fs::write(rotated.join("occupied"), b"x").unwrap();

        let log = LogFile::open(&path).expect("a rotation failure must not disable file logging");
        let mut handle = log.make_writer();
        handle.write_all(b"still logging\n").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            big.len() as u64 + b"still logging\n".len() as u64,
            "the unrotated file must keep receiving log lines"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rotated_loose_log_is_tightened_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let big = vec![b'x'; MAX_LOG_BYTES as usize + 1];
        fs::write(&path, &big).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _log = LogFile::open(&path).unwrap();
        let rotated = path.with_extension("log.1");
        let mode = fs::metadata(&rotated).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a rotated log carries device identifiers and must be owner-only"
        );
    }

    #[test]
    fn a_large_log_is_rotated_on_open() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let big = vec![b'x'; MAX_LOG_BYTES as usize + 1];
        fs::write(&path, &big).unwrap();

        let _log = LogFile::open(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            0,
            "a new log starts empty"
        );
        let rotated = path.with_extension("log.1");
        assert_eq!(
            fs::metadata(&rotated).unwrap().len(),
            big.len() as u64,
            "the old content moves to .1 rather than being deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("configuratorlinux.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _log = LogFile::open(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "an existing loose log is tightened to 0600");
    }
}
