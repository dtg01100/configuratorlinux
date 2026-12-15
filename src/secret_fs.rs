//! Filesystem helpers for material that must stay private.
//!
//! The supervision identity's private key signs supervision profiles for
//! every device the org owns. Any other local account that can read it
//! owns that identity, so the key file is written 0600 and the
//! directories that hold it 0700 — the same shape Apple Configurator and
//! every libimobiledevice tool use.
//!
//! Both helpers are idempotent and *re-apply* the mode on an existing
//! path: `OpenOptions::mode` only takes effect when a file is created, so
//! a key that was previously written 0644 would otherwise stay 0644 for
//! ever. That is the regression the mode tests pin.

use std::fs;
use std::io;
use std::path::Path;

/// Mode for a file holding a private key: owner read/write only.
/// Unconditional (not `#[cfg(unix)]`) so `write_secret` compiles on
/// Windows too, where the mode is simply unused — ACLs govern there.
pub const SECRET_FILE_MODE: u32 = 0o600;
/// Mode for a directory holding private key material: owner only.
#[cfg(unix)]
pub const SECRET_DIR_MODE: u32 = 0o700;

/// Create `dir` (and its parents) and make it owner-only.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    restrict_dir(dir)
}

/// Tighten an existing directory to 0700 without creating anything.
pub fn restrict_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(SECRET_DIR_MODE))?;
    }
    #[cfg(not(unix))]
    {
        // Windows has no POSIX mode bits; access is governed by the ACL
        // inherited from the (per-user) config directory.
        let _ = dir;
    }
    Ok(())
}

/// Write `bytes` to `path` as an owner-only file, replacing an existing
/// file's contents *and* its mode — atomically.
///
/// The bytes go to a sibling temp file first (`.<name>.tmp-<pid>-<seq>`,
/// created `create_new` and 0600) which is synced and then renamed over
/// `path`. Replacing in place would truncate the live key before the new
/// bytes are known to be writable, so an ENOSPC mid-write destroyed the
/// supervision identity; with the rename, the target is either the old
/// file or the complete new one. The temp file is removed on every error
/// path.
///
/// Deliberately not `create_new` on the *target*: a re-import has to be
/// able to replace the key in place, and refusing would leave the
/// operator with no way to repair a store short of deleting it by hand.
///
/// Secrets only. For non-secret files that still must not be
/// truncate-in-place (built `.mobileconfig` profiles, the restore
/// scratch image), use [`write_atomic`] (umask mode) or
/// [`create_new_file`] (exclusive create, no truncation).
pub fn write_secret(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, Some(SECRET_FILE_MODE))
}

/// Atomically replace `path` with `bytes` at the process umask's mode.
///
/// Same temp-file-then-rename discipline as [`write_secret`], without
/// forcing 0600: the caller decides the destination's sensitivity.
/// A failed write never truncates the previous file, and a planted
/// symlink at the temp name is never written through (`create_new`).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, None)
}

fn write_atomic_inner(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "secret path has no file name")
    })?;
    // Dot-prefixed and not ending in the target's extension, so scans of
    // the containing directory (org JSON listing) cannot pick it up.
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = dir.join(tmp_name);

    let result = write_then_replace(&tmp, path, bytes, mode);
    if result.is_err() {
        // Best-effort cleanup: never leave a stray partial secret behind.
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_then_replace(
    tmp: &Path,
    path: &Path,
    bytes: &[u8],
    #[cfg_attr(not(unix), allow(unused_variables))] mode: Option<u32>,
) -> io::Result<()> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    // `create_new`: a planted symlink or stale temp at this name must not
    // be written through or truncated.
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options.open(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        // `mode` above only applies on creation and is masked by the
        // process umask; set the bits explicitly on the temp file so the
        // result carries the requested mode regardless of what the target
        // was. This must happen before the rename: if chmod fails here,
        // the existing target must still be untouched (and the outer
        // cleanup removes the temp) rather than having already been
        // replaced by new secret bytes with umask permissions.
        fs::set_permissions(tmp, fs::Permissions::from_mode(mode))?;
    }

    fs::rename(tmp, path)?;
    Ok(())
}

/// Create `path` exclusively (never truncating, never following a
/// planted symlink) and return the write handle.
///
/// For scratch/output files in operator-chosen directories — the
/// restore work dir, the profiles dir — where a stale file or a
/// symlink planted at the predictable name must not be clobbered.
/// Fails with `AlreadyExists` if anything is already there; the
/// caller decides whether that is fatal or a cue to pick a new name.
pub fn create_new_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    options.open(path)
}

// Every test here checks POSIX mode bits, which Windows does not have.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).expect("stat").permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn a_new_secret_is_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("intermediate.key");
        write_secret(&key, b"key material").unwrap();
        assert_eq!(mode_of(&key), 0o600, "a private key must be 0600");
        // …and the bytes are the bytes (no mode helper that drops data).
        assert_eq!(fs::read(&key).unwrap(), b"key material");
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_loose_secret_is_tightened() {
        // The real regression: a key already on disk at 0644 (written by
        // an older build, or restored from a backup) must not stay
        // world-readable when it is rewritten.
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("intermediate.key");
        fs::write(&key, b"old").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode_of(&key), 0o644, "test setup must be loose");

        write_secret(&key, b"new").unwrap();

        assert_eq!(mode_of(&key), 0o600, "rewriting must tighten 0644 → 0600");
        assert_eq!(fs::read(&key).unwrap(), b"new", "and replace the contents");
    }

    /// Regression test: replacing an existing 0644 file via `write_secret`
    /// must result in a 0600 file with the new bytes and no temp leftover.
    ///
    /// Chmod failure injection is not feasible as the file owner (the owner
    /// can always chmod its own temp file), so the ordering invariant —
    /// mode applied to the temp path *before* `fs::rename` so a failed chmod
    /// cannot leave the target replaced — is comment-enforced in
    /// `write_then_replace`.
    #[cfg(unix)]
    #[test]
    fn replacing_a_loose_file_via_write_secret_yields_0600() {
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("intermediate.key");
        fs::write(&key, b"old").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode_of(&key), 0o644, "test setup must be loose");

        write_secret(&key, b"new secret").unwrap();

        assert_eq!(mode_of(&key), 0o600, "replacement must yield 0600");
        assert_eq!(fs::read(&key).unwrap(), b"new secret");
        assert!(
            temp_leftovers(tmp.path()).is_empty(),
            "replacement must leave no temp file: {:?}",
            temp_leftovers(tmp.path())
        );
    }

    /// Names of temp files a failed or successful `write_secret` may have
    /// left in `dir`.
    #[cfg(unix)]
    fn temp_leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_successful_write_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("intermediate.key");
        write_secret(&key, b"key material").unwrap();

        assert_eq!(mode_of(&key), 0o600);
        assert_eq!(fs::read(&key).unwrap(), b"key material");
        assert!(
            temp_leftovers(tmp.path()).is_empty(),
            "the temp file must be renamed into place, not left behind: {:?}",
            temp_leftovers(tmp.path())
        );
    }

    /// The whole point of the rename: a replace that cannot complete must
    /// leave the previous file exactly as it was, not truncated to zero.
    #[cfg(unix)]
    #[test]
    fn a_failed_replace_leaves_the_original_and_no_temp() {
        let tmp = tempfile::tempdir().unwrap();
        // A directory at the target makes the final rename fail (EISDIR /
        // ENOTEMPTY) after the temp file has been written and synced.
        let target = tmp.path().join("intermediate.key");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("still-here"), b"old").unwrap();

        let error = write_secret(&target, b"new").expect_err("rename over a dir must fail");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);

        assert!(
            target.join("still-here").is_file(),
            "the original must survive a failed replace"
        );
        assert!(
            temp_leftovers(tmp.path()).is_empty(),
            "a failed write must not leave key material in a temp file: {:?}",
            temp_leftovers(tmp.path())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_dir_is_owner_only_even_when_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("supervision").join("org-id");
        fs::create_dir_all(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o755)).unwrap();

        ensure_private_dir(&nested).unwrap();
        assert_eq!(mode_of(&nested), 0o700);
        // Only the leaf is touched: walking ancestors would reach the
        // operator's home directory. Callers tighten each level they
        // create (the store does `supervision/` and `supervision/<id>/`).

        // Idempotent.
        ensure_private_dir(&nested).unwrap();
        assert_eq!(mode_of(&nested), 0o700);
    }
}
