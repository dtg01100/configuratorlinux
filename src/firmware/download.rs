//! Fetching firmware builds.
//!
//! Two things happen here, and they are deliberately separate:
//!
//! * **Catalog fetch** — pull the device list and the per-device build
//!   list from `ipsw.me`. See [`crate::firmware::catalog`] for what the
//!   data means and why it answers the compatibility question.
//! * **Download** — stream an IPSW to disk, hashing it as it goes, and
//!   rename it into place only once the digest matches.
//!
//! The rename is the point. An IPSW is 6–13 GB; a download interrupted at
//! 90% leaves a file that *looks* like a firmware image and is not one.
//! Writing to `<name>.ipsw.part` and renaming after the hash checks out
//! means a partial file is never mistaken for a usable one — the
//! extension says so, and the file picker only offers `.ipsw`.
//!
//! On a digest mismatch the partial file is **deleted**. Design decision
//! (2026-10-30): a corrupt IPSW that stays on disk gets picked up by a
//! later restore and fails in the middle of a device operation, which is
//! a far worse place to find out than here.
//!
//! # Stopping a fetch
//!
//! A download takes a [`DownloadSession`]. The UI keeps a clone and the loop
//! holds another; `cancel()` stops the fetch within one chunk, or at once if
//! the server has stalled (the chunk read is raced against the cancel, not
//! merely polled between chunks). A cancelled download deletes its partial
//! file, because nothing here can resume one.
//!
//! # https only
//!
//! The digest proves the bytes are the ones the catalog named; it says nothing
//! about the channel that delivered them. So a catalog entry that is not
//! `https` is refused before a request is made, and the client itself is
//! https-only — which also refuses a redirect from https to plain http, the
//! half a pre-flight check on the entry cannot see.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::firmware::catalog::{Catalog, CatalogError, DeviceCatalog, FirmwareEntry};

/// The extension used while a download is in flight.
pub const PARTIAL_EXTENSION: &str = "part";

/// How old an abandoned partial file has to be before a new download
/// reclaims its space. Long enough that a download in progress — in this
/// process or another one — is never mistaken for garbage.
const PARTIAL_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How long to wait for a TCP/TLS connection to be established.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long one read may block with no bytes arriving.
///
/// This is an **idle** timeout, not a total one. A 6–13 GB IPSW legitimately
/// takes far longer than any fixed total on a slow link, so a total budget
/// would kill healthy downloads; a body that stops producing bytes, on the
/// other hand, must not pin the task (and the UI's Cancel) for ever.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Total budget for one catalog request — a few hundred kilobytes of JSON.
const CATALOG_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// A fault while fetching or downloading firmware.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("the firmware catalog could not be reached: {0}")]
    Catalog(String),
    #[error("the download failed: {0}")]
    Transport(String),
    #[error("the server returned {status} for {url}")]
    HttpStatus { status: u16, url: String },
    #[error("the download was interrupted: {0}")]
    Interrupted(String),
    #[error("refusing to download {url}: {reason}")]
    InsecureUrl { url: String, reason: String },
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    DigestMismatch(String),
    #[error("{0}")]
    MissingDigest(String),
}

/// How a download is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// Bytes written so far.
    pub done: u64,
    /// Total bytes expected, when the server told us.
    pub total: u64,
    /// The build being fetched.
    pub label: String,
}

impl Progress {
    /// Completion as a fraction, when the total is known.
    #[cfg(test)]
    pub fn fraction(&self) -> Option<f32> {
        if self.total == 0 {
            None
        } else {
            Some((self.done as f32 / self.total as f32).clamp(0.0, 1.0))
        }
    }

    /// One-line rendering for the activity log.
    #[cfg(test)]
    pub fn render(&self) -> String {
        let done = humansize::format_size(self.done, humansize::DECIMAL);
        match self.total {
            0 => format!("{} — {done}", self.label),
            t => {
                let total = humansize::format_size(t, humansize::DECIMAL);
                let pct = (self.fraction().unwrap_or(0.0) * 100.0) as u32;
                format!("{} — {done} / {total} ({pct}%)", self.label)
            }
        }
    }
}

/// A cooperative cancel handle for one download.
///
/// Mirrors [`crate::firmware::restore::RestoreSession`]: the UI keeps a clone
/// and the running download holds another, so `cancel()` reaches a fetch that
/// is already streaming. One difference is load-bearing. A restore checks its
/// flag at protocol checkpoints it reaches on its own, so a flag is enough
/// there; a download spends almost all of its life inside `resp.chunk().await`,
/// which returns when the server sends something and not before. On a stalled
/// or throttled CDN a flag alone would never be looked at, so `cancel()` also
/// wakes the loop and the loop races the chunk read against it.
#[derive(Debug, Clone, Default)]
pub struct DownloadSession {
    cancelled: Arc<AtomicBool>,
    /// Wakes the chunk loop out of a pending read.
    wake: Arc<Notify>,
}

impl DownloadSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the download to stop. Returns immediately; the loop stops at its
    /// next checkpoint — within one chunk, or at once if it is waiting on a
    /// body that has stalled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // `notify_one` leaves a permit behind when nothing is waiting, so a
        // cancel that lands between the loop's flag check and its `await` is
        // not lost. `notified()` and the check are re-run in a loop, so a
        // spurious wake (a stale permit) simply re-reads the flag.
        self.wake.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolve once a cancel has been requested; returns at once if it already
    /// has.
    async fn cancelled(&self) {
        while !self.is_cancelled() {
            self.wake.notified().await;
        }
    }
}

/// Delete a partial file and describe the outcome for an error message.
///
/// Every non-success exit that has written bytes goes through this. The note
/// is part of the error text because the operator has to know whether a
/// multi-gigabyte file is still occupying the directory — and a deletion that
/// failed must not be reported as if it had succeeded.
async fn discard_partial(path: &Path) -> String {
    match tokio::fs::remove_file(path).await {
        Ok(()) => "the partial file was deleted — a download does not resume".to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "the partial file was already gone".to_string()
        }
        Err(e) => format!(
            "the partial file {} could not be deleted ({e}) — remove it by hand",
            path.display()
        ),
    }
}

/// The error a cancelled download returns, after getting rid of what it wrote.
///
/// The partial file is **deleted**, not kept for a retry, and the reason is
/// that there is nothing to resume: this downloader always starts from an empty
/// file. A kept partial would therefore be 6–13 GB that nothing will ever read;
/// worse, its per-run name means a retry would not adopt it — the retry writes
/// its own `.part` beside it, and both sit there until
/// [`clear_partials_for`] reclaims them an hour later. Cancelling is usually
/// the operator making space, so the bytes go now.
///
/// A deletion that fails is reported rather than swallowed: a multi-gigabyte
/// file the operator thinks is gone is the kind of thing to say out loud.
async fn cancelled_interrupted(partial_path: Option<&Path>) -> DownloadError {
    let note = match partial_path {
        None => "nothing had been written yet".to_string(),
        Some(path) => discard_partial(path).await,
    };
    DownloadError::Interrupted(format!("cancelled by the operator; {note}"))
}

/// The HTTP client used for both the catalog and the downloads.
///
/// One client for the app: connection pooling is worth having for a
/// 12 GB download, and TLS configuration lives in exactly one place.
///
/// The rustls crypto provider is installed here rather than relied on
/// from `main()`. `reqwest` with the `rustls-no-provider` feature
/// **panics** when a client is built and no provider is set:
///
/// ```text
/// No rustls crypto provider is configured. When using the
/// `rustls-no-provider` feature you must install a crypto provider
/// before building a Client.
/// ```
///
/// That makes provider installation a hard precondition of building a
/// client, not a nice-to-have the entry point happens to do. Installing
/// it where the client is made means the dependency is satisfied
/// wherever a client gets built — the app, a test, a future CLI
/// subcommand — with no ordering to remember.
fn try_client() -> Result<reqwest::Client, DownloadError> {
    client_with_https_only(true)
}

/// The one HTTP client builder, with the https-only policy as a parameter.
///
/// `https_only` is `true` everywhere the app runs — [`try_client`] is the only
/// production entry point. It is a parameter only so this module's own
/// streaming tests, which serve a loopback `http://` socket, can build a client
/// that differs in exactly this one flag rather than re-implementing the
/// builder (and drifting from it).
fn client_with_https_only(https_only: bool) -> Result<reqwest::Client, DownloadError> {
    crate::install_crypto_provider();
    reqwest::Client::builder()
        .user_agent("configuratorlinux/0.1")
        // The catalog is a third-party feed and the CDN redirects. `https_only`
        // refuses a plain-http URL *and* a redirect to one, which is the half a
        // pre-flight check on the catalog entry cannot see: the entry can be
        // https and the first hop still 302 to http.
        .https_only(https_only)
        // Without these a server that accepts the connection and then goes
        // silent pins the task (and the row's Cancel button) indefinitely.
        // `read_timeout` is per read, so a long download survives while a
        // stalled one fails.
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        // Building the client can fail even with the provider installed (a
        // broken TLS backend config, exhausted resources). Propagate it as a
        // transport error instead of panicking mid-download.
        .map_err(|e| DownloadError::Transport(format!("failed to build HTTP client: {e}")))
}

/// Refuse a URL we will not fetch over the wire.
///
/// Two refusals, both before a request is made:
///
/// * **the scheme must be https.** A firmware image fetched over http is a
///   firmware image anything between here and the CDN can rewrite, and the
///   digest only proves the *catalog's* claim about bytes we then refused to
///   verify a channel for.
/// * **the URL must parse.** A catalog entry with a garbage URL should say so
///   once, here, rather than as a transport error that reads like a network
///   fault.
///
/// `.https_only(true)` on the client is the second layer: it also refuses a
/// plain-http redirect mid-fetch.
fn require_https(url: &str) -> Result<(), DownloadError> {
    let parsed = url::Url::parse(url).map_err(|e| DownloadError::InsecureUrl {
        url: url.to_string(),
        reason: format!("the firmware URL is not a usable URL ({e})"),
    })?;
    if parsed.scheme() != "https" {
        return Err(DownloadError::InsecureUrl {
            url: url.to_string(),
            reason: format!(
                "the firmware URL must use https, not {} — an image fetched over {} can be \
                 rewritten in transit",
                parsed.scheme(),
                parsed.scheme()
            ),
        });
    }
    Ok(())
}

/// Fetch the full device list.
pub async fn fetch_catalog() -> Result<Catalog, DownloadError> {
    let url = format!("{}/devices", crate::firmware::catalog::API_ROOT);
    let body = get_text(&url).await?;
    Catalog::parse_devices(&body).map_err(|CatalogError::Parse(m)| DownloadError::Catalog(m))
}

/// Fetch the build list for one product type, e.g. `iPad7,11`.
pub async fn fetch_device_catalog(identifier: &str) -> Result<DeviceCatalog, DownloadError> {
    let url = format!(
        "{}/device/{}",
        crate::firmware::catalog::API_ROOT,
        urlencode(identifier)
    );
    let body = get_text(&url).await?;
    Catalog::parse_device(&body).map_err(|CatalogError::Parse(m)| DownloadError::Catalog(m))
}

async fn get_text(url: &str) -> Result<String, DownloadError> {
    // The client's read timeout bounds a stalled socket; this bounds the whole
    // request too, so the screen's "Loading firmware catalog…" cannot stay up
    // for ever behind a server that dribbles bytes.
    let fetch = async {
        let resp = try_client()?
            .get(url)
            .send()
            .await
            .map_err(|e| DownloadError::Transport(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(DownloadError::HttpStatus {
                status: status.as_u16(),
                url: url.to_string(),
            });
        }
        resp.text()
            .await
            .map_err(|e| DownloadError::Transport(e.to_string()))
    };
    match tokio::time::timeout(CATALOG_REQUEST_TIMEOUT, fetch).await {
        Ok(result) => result,
        Err(_) => Err(DownloadError::Transport(format!(
            "the firmware catalog did not answer within {} seconds",
            CATALOG_REQUEST_TIMEOUT.as_secs()
        ))),
    }
}

/// Percent-encode a path segment. Product types contain a comma
/// (`iPhone15,2`) which is legal in a path but is encoded anyway so
/// the URL is unambiguous.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Where a download should land, and under what name.
///
/// The name is Apple's own — `{identifier}_{version}_{buildid}_Restore.ipsw`
/// — because that name carries the three facts that matter when someone
/// is looking at a directory full of IPSWs.
pub fn destination_for(dir: &Path, entry: &FirmwareEntry) -> PathBuf {
    dir.join(entry.file_name())
}

/// The in-flight name for a download. The `.part` extension is what
/// distinguishes an unfinished download from a usable firmware image.
///
/// This is the *unowned* form of the name — the one an older build of the
/// app wrote, and the one [`is_partial_of`] still recognises so a leftover
/// from it gets reclaimed. A live download uses
/// [`partial_path_for_run`], which adds a per-run suffix.
#[cfg(test)]
pub fn partial_path_for(dir: &Path, entry: &FirmwareEntry) -> PathBuf {
    dir.join(format!("{}.{PARTIAL_EXTENSION}", entry.file_name()))
}

/// The in-flight name for one *run* of a download.
///
/// The `.part` extension says "unfinished". The per-run suffix says
/// "this run's, not anyone else's" — and that half is load-bearing.
/// With one deterministic name per build, a second download of the same
/// build deleted the first run's file, created its own in its place, and
/// the first run then renamed *the second run's still-being-written file*
/// into the final name. It reported success, because the digest it
/// checked was of the bytes it had streamed itself; the file on disk was
/// somebody else's partial. A truncated IPSW at the verified path is the
/// one failure this module exists to prevent.
///
/// The suffix comes from [`next_run_suffix`] — pid plus a process-local
/// counter plus a timestamp, so two threads, two processes, and a stale
/// file from last week can never share a name.
pub fn partial_path_for_run(dir: &Path, entry: &FirmwareEntry, suffix: &str) -> PathBuf {
    dir.join(format!(
        "{}.{suffix}.{PARTIAL_EXTENSION}",
        entry.file_name()
    ))
}

/// Whether `name` is an in-flight (or abandoned) partial of `file_name`.
///
/// Matches both spellings: the per-run `<file>.<suffix>.part` and the
/// older deterministic `<file>.part`. Everything else — the finished
/// `<file>` itself, another build's partial — is false.
fn is_partial_of(file_name: &str, name: &str) -> bool {
    if name == format!("{file_name}.{PARTIAL_EXTENSION}") {
        return true;
    }
    match name.strip_prefix(file_name) {
        Some(rest) => {
            let Some(middle) = rest.strip_suffix(&format!(".{PARTIAL_EXTENSION}")) else {
                return false;
            };
            middle.starts_with('.') && middle.len() > 1
        }
        None => false,
    }
}

/// A name fragment that identifies this run of the app.
///
/// Pid and a monotonic counter make it unique in this process; the
/// timestamp keeps it unique across a restart that reuses the pid.
fn run_suffix(pid: u32, seq: u64, nanos: u128) -> String {
    format!("{pid:x}-{seq:x}-{nanos:x}")
}

/// [`run_suffix`] for this run, from the live process.
fn next_run_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    run_suffix(std::process::id(), seq, nanos)
}

/// Delete partial files of this build that an earlier run abandoned.
///
/// A per-run name means a fresh download can never append to an old file,
/// so this is about disk, not correctness: an abandoned partial is 6–13 GB.
/// It also clears the deterministic `.part` name an older build of the app
/// wrote.
///
/// Only *abandoned* files are removed — one whose mtime is at least
/// [`PARTIAL_STALE_AFTER`] old. A file being written right now, by this
/// process or by another one on the same machine, is left alone: deleting
/// it would fail that run at its rename, and it is the one case where
/// "clean up" and "do not corrupt" pull in opposite directions. A file
/// whose mtime cannot be read is left alone too — deleting something we
/// could not inspect is worse than keeping it.
async fn clear_partials_for(dir: &Path, entry: &FirmwareEntry) -> Result<(), DownloadError> {
    let file_name = entry.file_name();
    let now = std::time::SystemTime::now();
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry_on_disk) = entries.next_entry().await? {
        let name = entry_on_disk.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_partial_of(&file_name, name) {
            continue;
        }
        let Ok(metadata) = entry_on_disk.metadata().await else {
            continue;
        };
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        if age.is_some_and(|age| age >= PARTIAL_STALE_AFTER) {
            remove_stale_partial(&entry_on_disk.path()).await?;
        }
    }
    Ok(())
}

/// Remove an abandoned partial; a file that vanished concurrently
/// (`NotFound`) is already reclaimed.
async fn remove_stale_partial(path: &Path) -> Result<(), std::io::Error> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Download a build into `dir`.
///
/// `on_progress` is called as bytes land, so the UI can show a live bar.
/// The callback is synchronous and must not block — it is called from
/// the async task that owns the socket.
///
/// `session` is the cooperative cancel handle. The loop checks it between
/// chunks *and* races it against the chunk read, so a body that stalls
/// part-way cannot pin the fetch: without the race a 12 GB download could only
/// be stopped by quitting the app. A cancelled download deletes its partial
/// file and returns [`DownloadError::Interrupted`] — see
/// [`cancelled_interrupted`] for why nothing is kept for a retry.
///
/// On success the file is renamed into its final name. On a digest
/// mismatch the partial file is deleted and the error names both
/// digests.
pub async fn download_ipsw<F>(
    entry: &FirmwareEntry,
    dir: &Path,
    session: DownloadSession,
    on_progress: F,
) -> Result<PathBuf, DownloadError>
where
    F: FnMut(Progress),
{
    // The URL policy lives here, on the entry point the app uses, and it runs
    // before anything is created or requested: a catalog entry with no URL or
    // a non-https one must not even open a socket.
    if entry.url.is_empty() {
        return Err(DownloadError::Transport(
            "the catalog entry has no URL".into(),
        ));
    }
    require_https(&entry.url)?;

    download_ipsw_with(&try_client()?, entry, dir, session, on_progress).await
}

/// [`download_ipsw`] without the URL policy or the client, both of which the
/// caller supplies.
///
/// The app goes through [`download_ipsw`]: the https-only client and
/// [`require_https`] are applied there. The module's tests are the only other
/// caller — they serve a loopback `http://` socket, so the scheme check would
/// refuse them by design, and they pass the same client builder with the
/// https-only policy relaxed. Everything below — the request, the chunk loop,
/// the hash, the rename — is the code the app runs.
async fn download_ipsw_with<F>(
    http: &reqwest::Client,
    entry: &FirmwareEntry,
    dir: &Path,
    session: DownloadSession,
    mut on_progress: F,
) -> Result<PathBuf, DownloadError>
where
    F: FnMut(Progress),
{
    tokio::fs::create_dir_all(dir).await?;

    let final_path = destination_for(dir, entry);

    // A cancel that arrived before this run started leaves no trace at all:
    // no directory scanned, no partial written.
    if session.is_cancelled() {
        return Err(cancelled_interrupted(None).await);
    }

    // Reclaim the space an abandoned partial is holding, and clear the
    // deterministic name an older build of the app wrote. Resume is a
    // separate feature; this run always starts from an empty file that
    // belongs to it alone.
    clear_partials_for(dir, entry).await?;
    let partial_path = partial_path_for_run(dir, entry, &next_run_suffix());

    // Cancel must cover the wait for the response headers too: a server that
    // accepts the connection and then says nothing is the case where a flag
    // checked only between chunks is never looked at. Nothing has been written
    // yet at this point, so the cancel note says so.
    let mut resp = tokio::select! {
        biased;
        () = session.cancelled() => {
            return Err(cancelled_interrupted(None).await);
        }
        resp = http.get(&entry.url).send() => {
            resp.map_err(|e| DownloadError::Transport(e.to_string()))?
        }
    };
    let status = resp.status();
    if !status.is_success() {
        return Err(DownloadError::HttpStatus {
            status: status.as_u16(),
            url: entry.url.clone(),
        });
    }

    // Trust the server's total when it gives one; fall back to the
    // catalog's file size, which the CDN's Content-Length matched
    // exactly when checked.
    let total = resp
        .content_length()
        .filter(|t| *t > 0)
        .unwrap_or(entry.filesize);

    let mut file = tokio::fs::File::from_std(crate::secret_fs::create_new_file(&partial_path)?);
    let mut hasher = Sha256::new();
    let mut done: u64 = 0;

    on_progress(Progress {
        done,
        total,
        label: entry.file_name(),
    });

    loop {
        let chunk = tokio::select! {
            // `biased` so a cancel that is already pending wins over a chunk
            // that is also ready.
            biased;
            () = session.cancelled() => {
                // Close the handle before unlinking: Windows refuses to
                // delete a file that is still open, and this app ships there.
                drop(file);
                return Err(cancelled_interrupted(Some(&partial_path)).await);
            }
            chunk = resp.chunk() => chunk,
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(e) => {
                // A dropped connection leaves a partial that nothing will
                // resume, so delete it now instead of leaving it for
                // `clear_partials_for` to reclaim an hour later.
                drop(file);
                let note = discard_partial(&partial_path).await;
                return Err(DownloadError::Transport(format!("{e}; {note}")));
            }
        };

        use tokio::io::AsyncWriteExt;
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let note = discard_partial(&partial_path).await;
            let what = if e.kind() == std::io::ErrorKind::StorageFull {
                "the destination filesystem is full"
            } else {
                "writing the download failed"
            };
            return Err(DownloadError::Transport(format!("{what} ({e}); {note}")));
        }
        hasher.update(&chunk);
        done += chunk.len() as u64;
        on_progress(Progress {
            done,
            total,
            label: entry.file_name(),
        });
    }

    use tokio::io::AsyncWriteExt;
    if let Err(e) = file.flush().await {
        drop(file);
        let note = discard_partial(&partial_path).await;
        return Err(DownloadError::Interrupted(format!(
            "flushing the download failed: {e}; {note}"
        )));
    }
    drop(file);

    // A cancel that landed while the last chunk was being written still wins.
    // "Cancelled" means no file, and a complete-but-unverified body is not
    // worth arguing about.
    if session.is_cancelled() {
        return Err(cancelled_interrupted(Some(&partial_path)).await);
    }

    let actual = hex(&hasher.finalize());

    // No digest to check against. This used to accept the file on the
    // grounds that it was no worse than fetching it by hand — but "no
    // worse" is not what a rename into `…_Restore.ipsw` claims. That name
    // says *verified*, and a truncated body is indistinguishable from a
    // good one without a digest, so an unverified file is refused and
    // deleted. Every catalog entry carries a digest (confirmed against the
    // live API), so nothing real is lost by refusing.
    if entry.sha256sum.is_empty() {
        let note = discard_partial(&partial_path).await;
        return Err(DownloadError::MissingDigest(format!(
            "{} — the catalog entry carries no sha256, so the download cannot be \
             verified; {note}",
            entry.file_name()
        )));
    }

    if !entry.sha256sum.eq_ignore_ascii_case(&actual) {
        // Delete the corrupt file. Leaving it on disk means the next
        // restore picks it up and fails half-way through a device
        // operation.
        let note = discard_partial(&partial_path).await;
        return Err(DownloadError::DigestMismatch(format!(
            "{} — expected sha256 {}, got {}; {note}",
            entry.file_name(),
            entry.sha256sum,
            actual
        )));
    }

    if let Err(e) = tokio::fs::rename(&partial_path, &final_path).await {
        // The bytes verified but never became the usable file, so the partial
        // must not survive either — and a failed unlink has to be reported.
        let note = discard_partial(&partial_path).await;
        return Err(DownloadError::Io(std::io::Error::other(format!(
            "renaming {} into place failed: {e}; {note}",
            partial_path.display()
        ))));
    }
    Ok(final_path)
}

/// Lower-case hex of a digest.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::catalog::FirmwareEntry;

    /// Live verification against the real catalog and Apple's CDN.
    ///
    /// Ignored by default — it hits the network. Run it deliberately:
    ///
    /// ```sh
    /// cargo test --bin configuratorlinux live_probe -- --ignored --nocapture
    /// ```
    ///
    /// It does NOT download a whole IPSW (12 GB). It checks that the
    /// catalog parses, that the board table agrees with what a real
    /// device reported, and that the CDN's length and digest headers
    /// agree with the catalog's.
    #[tokio::test]
    #[ignore = "hits the network"]
    async fn live_probe() {
        let catalog = fetch_catalog().await.expect("catalog should be reachable");
        println!("catalog: {} product types", catalog.len());
        assert!(catalog.len() > 100, "catalog looks truncated");

        // The iPad7,11 from the 2026-10-22 hardware session reported
        // BoardId 28 and HardwarePlatform "t8010" -> chip 0x8010.
        let ipad = catalog
            .by_board(28, 0x8010)
            .expect("the real device's board ids must resolve");
        assert_eq!(ipad.identifier, "iPad7,11");
        println!(
            "board 28 / chip 0x8010 -> {} ({})",
            ipad.identifier, ipad.name
        );

        let dev = fetch_device_catalog("iPad7,11")
            .await
            .expect("device catalog");
        let signed = dev.compatible(true).len();
        println!("iPad7,11: {} builds, {signed} signed", dev.firmwares.len());
        assert!(signed > 0, "some builds must still be signed");
        assert!(signed < dev.firmwares.len(), "some must be unsigned");

        let build = dev.compatible(true)[0];
        println!("checking {} against the CDN", build.file_name());
        println!("  catalog size   {}", build.filesize);
        println!("  catalog sha256 {}", build.sha256sum);

        let shipped = try_client().expect("shipped client builds");
        let resp = shipped.head(&build.url).send().await.expect("HEAD");
        assert!(resp.status().is_success(), "HEAD status {}", resp.status());
        // NB: read the header directly. `Response::content_length()` on
        // a HEAD response reports 0 — the body is empty and hyper
        // rewrites the content-length for it — so the header is the only
        // honest source of the real length.
        let len: u64 = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .expect("content-length header");
        println!("  cdn length     {len}");
        assert_eq!(len, build.filesize, "CDN length must match the catalog");

        let digest = resp
            .headers()
            .get("x-amz-meta-digest-sha256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        println!("  cdn sha256     {digest}");
        assert_eq!(
            digest.to_lowercase(),
            build.sha256sum.to_lowercase(),
            "CDN digest must match the catalog"
        );

        // The range path the downloader relies on.
        let resp = shipped
            .get(&build.url)
            .header("range", "bytes=0-1048575")
            .send()
            .await
            .expect("range GET");
        let bytes = resp.bytes().await.expect("body");
        println!("  range bytes    {}", bytes.len());
        assert_eq!(bytes.len(), 1_048_576, "range request should return 1 MiB");

        // The GET path — the one `download_ipsw` actually uses — must
        // report the true total. This is checked separately from the
        // HEAD above because hyper rewrites content-length for an empty
        // HEAD body, and a download that thinks the file is 0 bytes
        // long shows a progress bar stuck at zero.
        let resp = shipped
            .get(&build.url)
            .header("range", "bytes=0-1048575")
            .send()
            .await
            .expect("range GET");
        let range_total: u64 = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse().ok())
            .expect("content-range total");
        println!("  range total    {range_total}");
        assert_eq!(range_total, build.filesize);

        println!("live probe passed");
    }

    fn entry() -> FirmwareEntry {
        FirmwareEntry {
            identifier: "iPad7,11".into(),
            version: "18.3.2".into(),
            buildid: "22D82".into(),
            filesize: 1024,
            url: "https://example.invalid/x.ipsw".into(),
            sha256sum: String::new(),
            sha1sum: String::new(),
            md5sum: String::new(),
            signed: true,
            releasedate: "2026-03-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn a_download_lands_under_apples_own_filename() {
        let p = destination_for(Path::new("/fw"), &entry());
        assert_eq!(p, Path::new("/fw/iPad7,11_18.3.2_22D82_Restore.ipsw"));
    }

    #[test]
    fn an_in_flight_download_is_marked_as_partial() {
        // The `.part` suffix is what stops an interrupted 12 GB download
        // from looking like a usable firmware image.
        let p = partial_path_for(Path::new("/fw"), &entry());
        assert_eq!(p, Path::new("/fw/iPad7,11_18.3.2_22D82_Restore.ipsw.part"));
        assert_ne!(p, destination_for(Path::new("/fw"), &entry()));
    }

    #[test]
    fn a_product_type_is_percent_encoded_in_a_url() {
        // `iPhone15,2` contains a comma. Encoding keeps the URL
        // unambiguous and survives a server that is fussy about it.
        assert_eq!(urlencode("iPhone15,2"), "iPhone15%2C2");
        assert_eq!(urlencode("iPad7,11"), "iPad7%2C11");
        assert_eq!(urlencode("iPhone15,2-17.0"), "iPhone15%2C2-17.0");
    }

    #[test]
    fn progress_renders_with_and_without_a_known_total() {
        let with_total = Progress {
            done: 500,
            total: 1000,
            label: "x.ipsw".into(),
        };
        assert!(with_total.render().contains("50%"));
        assert_eq!(with_total.fraction(), Some(0.5));

        let without_total = Progress {
            done: 500,
            total: 0,
            label: "x.ipsw".into(),
        };
        assert_eq!(without_total.fraction(), None);
        assert!(without_total.render().contains("x.ipsw"));
    }

    #[test]
    fn progress_never_reports_more_than_whole() {
        // A server that over-reports Content-Length must not push the
        // bar past 100%.
        let p = Progress {
            done: 1200,
            total: 1000,
            label: "x".into(),
        };
        assert_eq!(p.fraction(), Some(1.0));
    }

    #[test]
    fn digests_are_lower_case_hex() {
        assert_eq!(hex(&[0x00, 0x0f, 0xff]), "000fff");
    }

    #[test]
    fn a_per_run_partial_name_is_unique_and_still_says_unfinished() {
        // The per-run suffix is the safety property: with one name per build,
        // run B's file was the one run A renamed into place.
        let first = partial_path_for_run(Path::new("/fw"), &entry(), "7f-0-1a2b");
        let second = partial_path_for_run(Path::new("/fw"), &entry(), "7f-1-1a2c");
        assert_ne!(first, second);
        for p in [&first, &second] {
            assert_ne!(*p, destination_for(Path::new("/fw"), &entry()));
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            assert!(name.ends_with(".part"), "{name}");
            assert!(
                is_partial_of("iPad7,11_18.3.2_22D82_Restore.ipsw", &name),
                "{name}"
            );
        }
    }

    #[test]
    fn only_partials_of_this_build_are_recognised() {
        // Cleanup deletes files. It must only ever match this build's own
        // in-flight spellings, and never the finished image.
        let f = "iPad7,11_18.3.2_22D82_Restore.ipsw";
        assert!(is_partial_of(f, &format!("{f}.part")));
        assert!(is_partial_of(f, &format!("{f}.7f-0-1e9.part")));

        assert!(!is_partial_of(f, f));
        assert!(!is_partial_of(f, &format!("{f}.bak")));
        assert!(!is_partial_of(f, &format!("{f}x.part")));
        assert!(!is_partial_of(f, "iPhone15,2_18.5_22F76_Restore.ipsw.part"));
    }

    #[test]
    fn a_run_suffix_distinguishes_runs() {
        assert_ne!(run_suffix(7, 0, 0), run_suffix(7, 1, 0));
        assert_ne!(run_suffix(7, 0, 0), run_suffix(8, 0, 0));
        assert_eq!(run_suffix(7, 3, 9), run_suffix(7, 3, 9));
        // Two calls in the same nanosecond still differ — the counter is
        // what guarantees it, not the clock.
        assert_ne!(next_run_suffix(), next_run_suffix());
    }

    // ── cancellation ─────────────────────────────────────────────
    //
    // The audit's P2 #3: `download_ipsw` took no cancel handle and checked
    // nothing between chunks, so a 12 GB fetch could only be stopped by
    // quitting the app.

    #[test]
    fn a_cancel_is_off_until_asked_and_shared_by_clones() {
        // The UI holds one clone and the download holds another; cancelling
        // through either has to reach the running fetch.
        let ui = DownloadSession::new();
        assert!(!ui.is_cancelled());
        let running = ui.clone();
        ui.cancel();
        assert!(
            running.is_cancelled(),
            "the clone the loop holds must see it"
        );
        assert!(ui.is_cancelled());
    }

    #[tokio::test]
    async fn a_cancel_is_not_lost_before_anyone_waits() {
        // `cancel()` uses `notify_one`, which leaves a permit behind when no
        // waiter has registered yet. Without that, a cancel landing between
        // the loop's flag check and its `await` would be lost, and the fetch
        // would sit in `chunk()` until the server spoke.
        let session = DownloadSession::new();
        session.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(250), session.cancelled())
            .await
            .expect("a cancel that landed before the wait must still be seen");
    }

    #[tokio::test]
    async fn a_cancel_after_the_waiter_registers_wakes_it() {
        let session = DownloadSession::new();
        let waiter = {
            let s = session.clone();
            tokio::spawn(async move { s.cancelled().await })
        };
        // Let the waiter register, then cancel.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        session.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(250), waiter)
            .await
            .expect("the waiter must be woken")
            .expect("join");
    }

    // ── the https policy ─────────────────────────────────────────

    #[test]
    fn only_an_https_url_is_fetchable() {
        const GOOD: &str = "https://updates.cdn-apple.com/x/iPad7,11_18.3.2_22D82_Restore.ipsw";
        assert!(require_https(GOOD).is_ok());

        for bad in [
            "http://updates.cdn-apple.com/x/iPad7,11_18.3.2_22D82_Restore.ipsw",
            "ftp://updates.cdn-apple.com/x.ipsw",
            "file:///etc/passwd",
        ] {
            match require_https(bad) {
                Err(DownloadError::InsecureUrl { url, reason }) => {
                    assert_eq!(url, bad);
                    assert!(reason.contains("must use https"), "{bad}: {reason}");
                }
                other => panic!("{bad} must be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_url_that_does_not_parse_is_refused_as_a_url_problem() {
        // Not a transport error: there is nothing to connect to, and saying
        // "the download failed" would send the operator looking at the network.
        let err = require_https("not a url at all").unwrap_err();
        assert!(matches!(err, DownloadError::InsecureUrl { .. }), "{err:?}");
        assert!(err.to_string().contains("refusing to download"), "{err}");
    }

    /// A download against a local HTTP server, so the streaming path,
    /// the hashing, the `.part` rename and the mismatch deletion are
    /// all exercised for real rather than mocked.
    mod live {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        /// The shipped client, with the https-only policy relaxed.
        ///
        /// These tests serve a loopback `http://` socket, and the shipped
        /// client refuses anything that is not https — which is the behaviour
        /// pinned by `the_shipped_client_refuses_a_plain_http_download`. Built
        /// from the same function, so the only difference is the one flag.
        fn loopback_client() -> reqwest::Client {
            client_with_https_only(false).expect("loopback client builds")
        }

        /// [`download_ipsw`] over the loopback client.
        ///
        /// Same body as the app's call: `download_ipsw` only adds `try_client()`.
        async fn download_loopback<F>(
            entry: &FirmwareEntry,
            dir: &Path,
            session: DownloadSession,
            on_progress: F,
        ) -> Result<PathBuf, DownloadError>
        where
            F: FnMut(Progress),
        {
            download_ipsw_with(&loopback_client(), entry, dir, session, on_progress).await
        }

        /// Serve one fixed body on an ephemeral port, and return the port.
        fn serve(body: Vec<u8>) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                // Read the request head, then write the body.
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).unwrap();
                sock.write_all(&body).unwrap();
                sock.flush().unwrap();
            });
            port
        }

        /// Serve `body` in two halves, holding the second half until the
        /// test opens the gate.
        ///
        /// This is what makes the concurrency test deterministic instead of
        /// a race: a gated download is provably still streaming when the
        /// test starts the other one, so the interleaving is fixed rather
        /// than hoped for. No sleeps, no wall-clock waits.
        fn serve_in_two(
            body: Vec<u8>,
            half_sent: tokio::sync::oneshot::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let half = body.len() / 2;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(&body[..half]);
                let _ = sock.flush();
                let _ = half_sent.send(());
                // Blocks until the test releases us; the receiver is dropped
                // if the test ends first, which just closes the connection.
                let _ = release.recv();
                let _ = sock.write_all(&body[half..]);
                let _ = sock.flush();
            });
            port
        }

        /// Start a download that reports when it has created its partial file,
        /// and hand back the cancel handle so a test can stop it.
        fn start_gated_download(
            entry: FirmwareEntry,
            dir: std::path::PathBuf,
        ) -> (
            tokio::task::JoinHandle<Result<PathBuf, DownloadError>>,
            tokio::sync::oneshot::Receiver<()>,
            DownloadSession,
        ) {
            let (created_tx, created_rx) = tokio::sync::oneshot::channel();
            let session = DownloadSession::new();
            let mine = session.clone();
            let task = tokio::spawn(async move {
                let mut created = Some(created_tx);
                download_loopback(&entry, &dir, mine, move |p| {
                    // The first report is `done == 0`, emitted right after the
                    // partial file is created.
                    if p.done == 0 {
                        if let Some(tx) = created.take() {
                            let _ = tx.send(());
                        }
                    }
                })
                .await
            });
            (task, created_rx, session)
        }

        #[tokio::test]
        async fn a_good_download_is_hashed_and_renamed_into_place() {
            let body = b"pretend this is an ipsw".to_vec();
            let body_len = body.len();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&body);
                hex(&h.finalize())
            };
            let port = serve(body);
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = expected.clone();

            let mut seen = Vec::new();
            let path = download_loopback(&e, dir.path(), DownloadSession::new(), |p| seen.push(p))
                .await
                .unwrap();

            // It landed under its final name, with the right bytes.
            assert_eq!(
                path.file_name().unwrap(),
                "iPad7,11_18.3.2_22D82_Restore.ipsw"
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"pretend this is an ipsw");

            // And the `.part` file is gone.
            assert!(!partial_path_for(dir.path(), &e).exists());

            // Progress was reported, and the last report is complete.
            assert!(!seen.is_empty());
            assert_eq!(seen.last().unwrap().done, body_len as u64);
        }

        #[tokio::test]
        async fn a_corrupt_download_is_deleted_and_reported() {
            // Design decision: a digest mismatch deletes the file, so a
            // corrupt IPSW cannot be picked up by a later restore.
            let body = b"these are not the bytes you are looking for".to_vec();
            let port = serve(body);
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = "0000000000000000000000000000000000000000000000000000000000000000".into();

            let err = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();

            assert!(
                matches!(err, DownloadError::DigestMismatch(_)),
                "expected DigestMismatch, got {err:?}"
            );
            assert!(err.to_string().contains("deleted"));

            // Nothing is left behind — not the partial file, not a final one.
            assert!(!partial_path_for(dir.path(), &e).exists());
            assert!(!destination_for(dir.path(), &e).exists());
            let leftovers: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .collect();
            assert!(leftovers.is_empty(), "the directory should be empty");
        }

        #[tokio::test]
        async fn a_stale_partial_file_is_replaced_not_appended_to() {
            // A previous run that died at 90% must not have its bytes
            // silently prepended to the new download.
            let body = b"fresh bytes".to_vec();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&body);
                hex(&h.finalize())
            };
            let port = serve(body);
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = expected;

            std::fs::write(partial_path_for(dir.path(), &e), b"stale").unwrap();

            let path = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"fresh bytes");
        }

        #[tokio::test]
        async fn a_missing_digest_refuses_the_file_and_deletes_it() {
            // The catalog entry carried no digest, so the body cannot be
            // verified. Renaming it into `…_Restore.ipsw` would claim
            // "checked" for a file nobody checked — a truncated body is
            // indistinguishable from a good one without a digest. Refuse.
            let body = b"no digest available".to_vec();
            let port = serve(body);
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = String::new();

            let err = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();
            assert!(
                matches!(err, DownloadError::MissingDigest(_)),
                "expected MissingDigest, got {err:?}"
            );
            assert!(err.to_string().contains("deleted"), "{err}");
            assert!(!destination_for(dir.path(), &e).exists());

            let leftovers: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .collect();
            assert!(
                leftovers.is_empty(),
                "nothing may be left behind: {leftovers:?}"
            );
        }

        #[tokio::test]
        async fn a_404_is_reported_with_its_status() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
            });

            let dir = tempfile::tempdir().unwrap();
            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/missing.ipsw");

            let err = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();
            match err {
                DownloadError::HttpStatus { status, .. } => assert_eq!(status, 404),
                other => panic!("expected HttpStatus, got {other:?}"),
            }
        }

        /// Serve headers promising `declared` bytes but send only `sent` and
        /// hang up — a dropped CDN connection.
        fn serve_truncated(declared: usize, sent: usize) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(&vec![9u8; sent]);
                let _ = sock.flush();
                // Dropping `sock` closes the connection before the promised
                // Content-Length was delivered.
            });
            port
        }

        /// Serve the request head and then never answer.
        fn serve_silence(
            accepted: tokio::sync::oneshot::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = accepted.send(());
                // Blocks until the test releases us; dropping the receiver
                // just closes the connection.
                let _ = release.recv();
                let _ = sock.flush();
            });
            port
        }

        fn leftover_names(dir: &Path) -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|d| d.ok())
                .map(|d| d.file_name().to_string_lossy().to_string())
                .collect()
        }

        /// A dropped connection must not leave a multi-gigabyte `.part` behind.
        #[tokio::test]
        async fn a_dropped_connection_deletes_the_partial_file() {
            let dir = tempfile::tempdir().unwrap();
            let mut e = entry();
            e.url = format!("http://127.0.0.1:{}/x.ipsw", serve_truncated(4096, 64));
            e.sha256sum = "0".repeat(64);

            let err = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();
            assert!(matches!(err, DownloadError::Transport(_)), "{err:?}");
            assert!(err.to_string().contains("deleted"), "{err}");
            assert!(!destination_for(dir.path(), &e).exists());
            assert!(
                leftover_names(dir.path()).is_empty(),
                "nothing may be left behind: {:?}",
                leftover_names(dir.path())
            );
        }

        /// A verified body whose rename fails must still not keep the partial.
        ///
        /// A directory at the final path is the cheapest way to make `rename`
        /// fail after the digest check — the one exit path that used to leave
        /// the `.part` in the firmware directory.
        #[tokio::test]
        async fn a_failed_rename_deletes_the_partial_file() {
            let body = b"the verified bytes".to_vec();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&body);
                hex(&h.finalize())
            };
            let port = serve(body);
            let dir = tempfile::tempdir().unwrap();
            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = expected;
            std::fs::create_dir(destination_for(dir.path(), &e)).unwrap();

            let err = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();
            assert!(matches!(err, DownloadError::Io(_)), "{err:?}");
            let message = err.to_string();
            assert!(message.contains("renaming"), "{message}");
            assert!(message.contains("deleted"), "{message}");
            assert!(
                !leftover_names(dir.path())
                    .iter()
                    .any(|n| n.ends_with(".part")),
                "a partial must not survive a failed rename: {:?}",
                leftover_names(dir.path())
            );
        }

        /// Cancel must interrupt the wait for response headers, not just the
        /// body. A server that accepts and says nothing would otherwise pin the
        /// task (and the row's Cancel button) indefinitely.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancel_stops_a_download_waiting_for_response_headers() {
            let dir = tempfile::tempdir().unwrap();
            let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let port = serve_silence(accepted_tx, release_rx);

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = "0".repeat(64);

            let session = DownloadSession::new();
            let mine = session.clone();
            let e2 = e.clone();
            let dir_path = dir.path().to_path_buf();
            let task =
                tokio::spawn(async move { download_loopback(&e2, &dir_path, mine, |_| {}).await });

            accepted_rx
                .await
                .expect("the server should accept and read the request");
            session.cancel();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("a cancel must interrupt the response wait")
                .expect("join");

            match outcome {
                Err(DownloadError::Interrupted(message)) => {
                    assert!(message.contains("cancelled by the operator"), "{message}");
                    assert!(message.contains("nothing had been written"), "{message}");
                }
                other => panic!("expected Interrupted, got {other:?}"),
            }
            assert!(
                leftover_names(dir.path()).is_empty(),
                "nothing should be created: {:?}",
                leftover_names(dir.path())
            );
            drop(release_tx);
        }

        /// A multi-megabyte body through the real streaming path.
        ///
        /// The small tests above use a few dozen bytes, which never
        /// exercises the chunk loop. This one serves 8 MiB so the
        /// download genuinely arrives in pieces, and checks the digest
        /// of the whole thing.
        #[tokio::test]
        async fn a_large_body_is_streamed_and_hashed_correctly() {
            let body: Vec<u8> = (0..8 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&body);
                hex(&h.finalize())
            };
            let port = serve(body.clone());
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/big.ipsw");
            e.filesize = body.len() as u64;
            e.sha256sum = expected.clone();

            let mut seen = Vec::new();
            let path = download_loopback(&e, dir.path(), DownloadSession::new(), |p| seen.push(p))
                .await
                .unwrap();

            assert_eq!(std::fs::read(&path).unwrap().len(), body.len());
            assert_eq!(std::fs::read(&path).unwrap(), body);
            assert!(!partial_path_for(dir.path(), &e).exists());

            // The progress total came from the server's Content-Length.
            let first = seen.first().unwrap();
            assert_eq!(first.total, body.len() as u64);
            assert_eq!(seen.last().unwrap().done, body.len() as u64);
        }

        /// A body that arrives in a different length than the catalog
        /// claims still verifies on its own content.
        ///
        /// The catalog's `filesize` is a hint for the progress bar; the
        /// digest is the authority. If a build's catalog entry has a
        /// stale size, the download must still succeed when the bytes
        /// hash correctly.
        #[tokio::test]
        async fn a_stale_catalog_size_does_not_fail_the_download() {
            let body = b"the real bytes".to_vec();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&body);
                hex(&h.finalize())
            };
            let port = serve(body.clone());
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.filesize = 999_999_999; // deliberately wrong
            e.sha256sum = expected;

            let path = download_loopback(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), body);
        }

        #[tokio::test]
        async fn removing_an_already_gone_partial_is_not_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let gone = dir.path().join("gone.part");
            remove_stale_partial(&gone)
                .await
                .expect("a concurrent cleanup must not fail the download");
        }

        /// An abandoned partial is reclaimed; a fresh one is left alone.
        ///
        /// The cleanup exists to stop a 13 GB corpse from a crashed download
        /// sitting in the firmware directory forever. It must never touch a
        /// file a download is writing right now — that is the difference
        /// between tidying and corrupting.
        #[tokio::test]
        async fn an_abandoned_partial_is_reclaimed_but_a_live_one_is_spared() {
            let dir = tempfile::tempdir().unwrap();
            let e = entry();
            let abandoned = partial_path_for_run(dir.path(), &e, "1-0-0");
            let live = partial_path_for_run(dir.path(), &e, "1-1-0");
            let legacy = partial_path_for(dir.path(), &e);
            for p in [&abandoned, &live, &legacy] {
                std::fs::write(p, b"partial bytes").unwrap();
            }
            // Age two of them past the stale threshold; leave one fresh, as a
            // download in progress would be.
            let two_hours_ago =
                std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
            for p in [&abandoned, &legacy] {
                let file = std::fs::OpenOptions::new().write(true).open(p).unwrap();
                file.set_modified(two_hours_ago).unwrap();
            }

            clear_partials_for(dir.path(), &e).await.unwrap();

            assert!(
                !abandoned.exists(),
                "an abandoned partial must be reclaimed"
            );
            assert!(!legacy.exists(), "the older deterministic name too");
            assert!(
                live.exists(),
                "a fresh partial may belong to a live download"
            );
        }

        /// Two downloads of one build at the same time must not be able to
        /// rename each other's partial file into place.
        ///
        /// This is the P1 from the 2026-11-11 audit, reproduced. The in-flight
        /// name used to be deterministic per build, so run B's `File::create`
        /// unlinked run A's file and put its own in its place; run A then
        /// hashed its own (correct) stream and renamed **B's half-written
        /// file** to `…_Restore.ipsw`, reporting success. A truncated IPSW at
        /// the path that means "verified" is the exact failure this module
        /// exists to prevent.
        ///
        /// Deterministic: both servers are gated, so both downloads are
        /// provably mid-stream at the moment A finishes.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_second_download_of_one_build_cannot_rename_the_first_runs_partial() {
            let good = b"the whole, correct ipsw body".to_vec();
            let junk = b"JUNKJUNKNOTANIPSW".to_vec();
            let expected = {
                use sha2::Digest;
                let mut h = Sha256::new();
                h.update(&good);
                hex(&h.finalize())
            };

            let dir = tempfile::tempdir().unwrap();
            let mut e = entry();
            e.sha256sum = expected;
            e.filesize = good.len() as u64;
            let file_name = e.file_name();

            // Run A: gated server, so it stays mid-stream.
            let (a_half_tx, a_half_rx) = tokio::sync::oneshot::channel();
            let (a_release_tx, a_release_rx) = std::sync::mpsc::channel();
            let port_a = serve_in_two(good.clone(), a_half_tx, a_release_rx);
            let mut entry_a = e.clone();
            entry_a.url = format!("http://127.0.0.1:{port_a}/x.ipsw");
            let (run_a, a_created, _a_session) =
                start_gated_download(entry_a, dir.path().to_path_buf());
            a_created
                .await
                .expect("run A should create its partial file");
            a_half_rx.await.expect("run A's server should send half");

            // Run B: a second download of the same build, also gated, so it is
            // still writing when A finishes.
            let (b_half_tx, b_half_rx) = tokio::sync::oneshot::channel();
            let (b_release_tx, b_release_rx) = std::sync::mpsc::channel();
            let port_b = serve_in_two(junk, b_half_tx, b_release_rx);
            let mut entry_b = e.clone();
            entry_b.url = format!("http://127.0.0.1:{port_b}/x.ipsw");
            let (run_b, b_created, _b_session) =
                start_gated_download(entry_b, dir.path().to_path_buf());
            b_created
                .await
                .expect("run B should create its partial file");
            b_half_rx.await.expect("run B's server should send half");

            // Let A finish while B is still streaming.
            let _ = a_release_tx.send(());
            let a_result = run_a.await.expect("run A join");
            let path = a_result.expect("run A hashed its own bytes, so it must succeed");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                good,
                "the file at the verified path must be the bytes run A hashed, not run B's partial"
            );
            assert!(!dir.path().join(format!("{file_name}.part")).exists());

            // B's body was junk, so it fails its own digest — and that failure
            // must not have touched A's file.
            let _ = b_release_tx.send(());
            let b_result = run_b.await.expect("run B join");
            assert!(
                matches!(b_result, Err(DownloadError::DigestMismatch(_))),
                "expected B to fail its digest, got {b_result:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), good);
        }

        // ── cancel ───────────────────────────────────────────────

        /// A cancel must reach a download that is parked in `chunk()`.
        ///
        /// The gated server sends half the body and then stops talking. A flag
        /// checked only between chunks would never be looked at here — the loop
        /// is inside `resp.chunk().await` — so the fetch would wait as long as
        /// the server stayed silent. That is the audit's P2 #3: a 12 GB fetch
        /// could only be stopped by quitting the app.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancel_stops_a_download_waiting_on_a_stalled_body() {
            let body = vec![7u8; 4096];
            let (half_tx, half_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let port = serve_in_two(body, half_tx, release_rx);
            let dir = tempfile::tempdir().unwrap();

            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = "0".repeat(64);

            let (run, created, session) = start_gated_download(e.clone(), dir.path().to_path_buf());
            created.await.expect("the partial file should be created");
            half_rx
                .await
                .expect("the server should send half the body, then stall");

            let asked = std::time::Instant::now();
            session.cancel();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), run)
                .await
                .expect("a cancel must interrupt a stalled body, not wait for it")
                .expect("join");
            let waited = asked.elapsed();

            match outcome {
                Err(DownloadError::Interrupted(message)) => {
                    assert!(message.contains("cancelled by the operator"), "{message}");
                    assert!(message.contains("deleted"), "{message}");
                }
                other => panic!("expected Interrupted, got {other:?}"),
            }
            assert!(
                waited < std::time::Duration::from_secs(2),
                "the cancel took {waited:?} — that is not promptly"
            );

            // The verified path was never created, and nothing is left behind:
            // a cancelled download deletes its partial (there is no resume).
            assert!(
                !destination_for(dir.path(), &e).exists(),
                "the final path must never exist after a cancel"
            );
            let leftovers: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|d| d.ok())
                .map(|d| d.file_name().to_string_lossy().to_string())
                .collect();
            assert!(
                leftovers.is_empty(),
                "a cancelled download leaves nothing behind: {leftovers:?}"
            );
            // Let the server thread out of its gate; it writes to a closed
            // socket and ends.
            drop(release_tx);
        }

        /// A cancel that arrived before the run started writes nothing at all.
        #[tokio::test]
        async fn a_cancel_before_the_run_writes_nothing() {
            // No server behind the URL: if the refusal were a connect error
            // this test would still be red, because it asserts on the variant.
            let dir = tempfile::tempdir().unwrap();
            let mut e = entry();
            e.url = "http://127.0.0.1:9/x.ipsw".into();
            e.sha256sum = "0".repeat(64);

            let session = DownloadSession::new();
            session.cancel();
            let err = download_loopback(&e, dir.path(), session, |_| {})
                .await
                .unwrap_err();

            assert!(matches!(err, DownloadError::Interrupted(_)), "{err:?}");
            assert!(
                err.to_string().contains("nothing had been written"),
                "{err}"
            );
            assert!(!destination_for(dir.path(), &e).exists());
            assert!(
                std::fs::read_dir(dir.path()).unwrap().next().is_none(),
                "not even the firmware directory should gain a file"
            );
        }

        // ── the https policy ─────────────────────────────────────

        /// The catalog entry's scheme is refused before the client is used.
        ///
        /// The server is live, so a request that *was* made would succeed and
        /// be visible: the refusal has to be the scheme, not a dead port.
        #[tokio::test]
        async fn a_plain_http_entry_is_refused_before_the_request() {
            let dir = tempfile::tempdir().unwrap();
            let port = serve(b"bytes nobody should get over http".to_vec());
            let mut e = entry();
            e.url = format!("http://127.0.0.1:{port}/x.ipsw");
            e.sha256sum = "0".repeat(64);

            let err = download_ipsw(&e, dir.path(), DownloadSession::new(), |_| {})
                .await
                .unwrap_err();
            match err {
                DownloadError::InsecureUrl { reason, .. } => {
                    assert!(reason.contains("must use https"), "{reason}")
                }
                other => panic!("expected InsecureUrl, got {other:?}"),
            }
            assert!(
                std::fs::read_dir(dir.path()).unwrap().next().is_none(),
                "the refusal comes before anything is created"
            );
        }

        /// `.https_only(true)` on the client the app actually builds.
        ///
        /// The pre-flight scheme check cannot see a redirect: a catalog entry
        /// can be https and the first hop still 302 to http, which is why the
        /// policy lives on the client as well. Pinned on `try_client()` itself,
        /// pointed at a listening loopback server — with the policy the request
        /// is refused without connecting; without it the server answers, and
        /// that difference is what lets this test fail.
        #[tokio::test]
        async fn the_shipped_client_refuses_a_plain_http_request() {
            let port = serve(b"answered over http".to_vec());
            let outcome = try_client()
                .expect("shipped client builds")
                .get(format!("http://127.0.0.1:{port}/x.ipsw"))
                .send()
                .await;
            assert!(
                outcome.is_err(),
                "the shipped client must not speak http — it answered {:?}",
                outcome.map(|r| r.status())
            );
            // The `serve` thread is still parked in `accept()`; it ends with
            // the process. Nothing connecting is the point.
        }
    }
}
