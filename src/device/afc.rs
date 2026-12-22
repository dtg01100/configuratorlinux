//! AFC (Apple File Conduit) read-only browse: list a directory on
//! the device through `com.apple.afc`.
//!
//! The wire shape (what the device speaks, mirrored from the
//! `idevice` crate's AFC client):
//!
//! * Packets are a 40-byte header — five little-endian `u64`s:
//!   magic (`0x4141504C36414643`, "CFA6LPAA"), entire length,
//!   header-payload length, packet number, opcode — followed by the
//!   header payload (the path for `ReadDir`/`GetFileInfo`) and an
//!   optional body payload.
//! * `ReadDir` (`0x03`) answers with a `Data` (`0x02`) packet whose
//!   body is the entry names joined by NUL bytes (`.`, `..` included).
//! * `GetFileInfo` (`0x0a`) answers with a `Data` packet whose body
//!   is alternating key/value strings, NUL-joined (`st_size`,
//!   `st_blocks`, `st_birthtime`, `st_mtime`, `st_nlink`, `st_ifmt`,
//!   `st_link_target`).
//! * Any failure comes back as a `Status` (`0x01`) packet whose
//!   header payload's first 8 bytes are the error code
//!   (`ObjectNotFound` = 8, `ObjectIsDir` = 9, …).
//!
//! This module owns the codec for those shapes: it builds request
//! packets, parses response packets, and decodes the directory name
//! list and file-info key/values. The transport (spawn onto the
//! handle's runtime, dial via StartService) lives beside the syslog
//! stream in `idevice_impl.rs`; the trait surface is one call:
//! `afc_list(path)` returns the [`AfcEntry`]s of one directory level.
//! Recursion is the caller's walk (the CLI's `--recursive`), because
//! the entries a level returns are exactly what the walk needs.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The lockdown service name for AFC.
pub const SERVICE_NAME: &str = "com.apple.afc";

/// AFC packet magic ("CFA6LPAA").
pub const MAGIC: u64 = 0x4141_504c_3641_4643;

/// Header length in bytes (5 × u64).
pub const HEADER_LEN: usize = 40;

/// Request opcode: read a directory's entries.
pub const OP_READ_DIR: u64 = 0x03;
/// Request opcode: stat one path.
pub const OP_GET_FILE_INFO: u64 = 0x0a;
/// Response opcode: payload follows.
#[allow(dead_code)]
pub const OP_DATA: u64 = 0x02;
/// Response opcode: failure; the header payload's first 8 bytes are
/// the error code.
pub const OP_STATUS: u64 = 0x01;

/// One entry in a listed directory (or the target of a stat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfcEntry {
    /// Entry name as the device reported it (`list_dir` names are
    /// bare, e.g. `CrashReporter`; the stat target is the full path).
    pub name: String,
    /// `st_ifmt` value: `S_IFREG`, `S_IFDIR`, `S_IFLNK`, …
    pub kind: String,
    /// `st_size` in bytes; `None` when the device did not report it.
    pub size: Option<u64>,
    /// `st_link_target`, when the entry is a symlink.
    pub link_target: Option<String>,
}

impl AfcEntry {
    /// Is this entry a directory? `S_IFDIR` is the only kind the AFC
    /// walk recurses into.
    pub fn is_dir(&self) -> bool {
        self.kind == "S_IFDIR"
    }
}

/// Build one AFC request packet for `opcode` carrying `header_payload`
/// (the path) and no body. The packet number is the caller's counter
/// (the device echoes it; the crate just increments) — this layer
/// keeps it deterministic for tests.
pub fn build_request(opcode: u64, packet_num: u64, header_payload: &[u8]) -> Vec<u8> {
    let header_len = HEADER_LEN as u64 + header_payload.len() as u64;
    let mut out = Vec::with_capacity(header_len as usize);
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&packet_num.to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(header_payload);
    out
}

/// One parsed AFC response packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfcResponse {
    pub opcode: u64,
    pub header_payload: Vec<u8>,
    pub payload: Vec<u8>,
}

/// Parse a complete response packet from its bytes. The caller reads
/// exactly `entire_len` bytes off the wire (see
/// [`read_response`]); this is the pure half, unit-tested directly.
pub fn parse_response(bytes: &[u8]) -> Result<AfcResponse, String> {
    if bytes.len() < HEADER_LEN {
        return Err(format!(
            "AFC response is {} bytes, shorter than the {HEADER_LEN}-byte header",
            bytes.len()
        ));
    }
    let u64_at =
        |off: usize| -> u64 { u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()) };
    let magic = u64_at(0);
    if magic != MAGIC {
        return Err(format!(
            "AFC response magic {magic:#x} is not the AFC magic {MAGIC:#x}"
        ));
    }
    let entire_len = u64_at(8) as usize;
    let header_payload_len = u64_at(16) as usize;
    let opcode = u64_at(32);
    if entire_len < HEADER_LEN || header_payload_len < HEADER_LEN {
        return Err(format!(
            "AFC lengths are incoherent: entire {entire_len}, header payload {header_payload_len} (header is {HEADER_LEN})"
        ));
    }
    if bytes.len() < entire_len {
        return Err(format!(
            "AFC response claims {entire_len} bytes but only {} arrived",
            bytes.len()
        ));
    }
    if header_payload_len > entire_len {
        return Err(format!(
            "AFC header payload {header_payload_len} exceeds entire length {entire_len}"
        ));
    }
    let header_payload = bytes[HEADER_LEN..header_payload_len].to_vec();
    let payload = bytes[header_payload_len..entire_len].to_vec();
    Ok(AfcResponse {
        opcode,
        header_payload,
        payload,
    })
}

/// Read one response packet off the wire: a 40-byte header, then the
/// rest (`entire_len - 40`). A short read is an error, never a
/// partial packet handed to the parser.
pub async fn read_response<S>(stream: &mut S) -> Result<AfcResponse, String>
where
    S: AsyncReadExt + Unpin,
{
    let mut header = [0u8; HEADER_LEN];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| format!("reading AFC header: {e}"))?;
    let entire_len = u64::from_le_bytes(header[8..16].try_into().unwrap()) as usize;
    let header_payload_len = u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize;
    if entire_len < HEADER_LEN || header_payload_len > entire_len {
        return Err(format!(
            "AFC lengths are incoherent: entire {entire_len}, header payload {header_payload_len}"
        ));
    }
    if entire_len > 16 * 1024 * 1024 {
        return Err(format!(
            "AFC response length {entire_len} exceeds the 16 MiB cap"
        ));
    }
    let mut rest = vec![0u8; entire_len - HEADER_LEN];
    stream
        .read_exact(&mut rest)
        .await
        .map_err(|e| format!("reading AFC packet body: {e}"))?;
    let mut full = header.to_vec();
    full.extend_from_slice(&rest);
    parse_response(&full)
}

/// The AFC error code from a `Status` response, when the opcode is
/// `Status`. `None` for a `Data` response (or anything else).
pub fn status_error(resp: &AfcResponse) -> Option<String> {
    if resp.opcode != OP_STATUS {
        return None;
    }
    if resp.header_payload.len() < 8 {
        return Some("AFC returned an error status with no code".into());
    }
    let code = u64::from_le_bytes(resp.header_payload[..8].try_into().unwrap());
    if code == 0 {
        return None;
    }
    Some(match code {
        8 => "object not found".to_string(),
        9 => "object is a directory".to_string(),
        10 => "permission denied".to_string(),
        16 => "object already exists".to_string(),
        33 => "directory not empty".to_string(),
        other => format!("AFC error {other}"),
    })
}

/// Split a NUL-joined payload (`name\0name\0…`) into its strings,
/// dropping empties. This is the `ReadDir` body shape and the
/// `GetFileInfo` key/value shape alike.
pub fn split_nul(payload: &[u8]) -> Vec<String> {
    payload
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Build the [`AfcEntry`]s of one `ReadDir` reply: the names in
/// `payload`, each annotated with its `GetFileInfo` when `infos`
/// carries one. Entries without a stat keep an empty kind (the wire
/// gave us a name and nothing else — the CLI renders it as such
/// rather than inventing a type).
pub fn entries_from_names(names: &[String], infos: &[Option<AfcEntry>]) -> Vec<AfcEntry> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            infos
                .get(i)
                .and_then(|o| o.clone())
                .unwrap_or_else(|| AfcEntry {
                    name: name.clone(),
                    kind: String::new(),
                    size: None,
                    link_target: None,
                })
        })
        .collect()
}

/// Decode a `GetFileInfo` key/value payload into an [`AfcEntry`] for
/// `path`. Missing `st_size`/`st_ifmt` still yield an entry (kind and
/// size unknown) — a directory listing should not fail because one
/// stat was thin; [`AfcEntry::is_dir`] is false for such an entry, so
/// the walk simply does not recurse into it.
pub fn entry_from_info(path: &str, payload: &[u8]) -> AfcEntry {
    let strings = split_nul(payload);
    let mut size = None;
    let mut kind = String::new();
    let mut link_target = None;
    let mut pairs = strings.chunks_exact(2);
    while let Some([key, value]) = pairs.next() {
        match key.as_str() {
            "st_size" => size = value.parse().ok(),
            "st_ifmt" => kind = value.clone(),
            "st_link_target" => link_target = Some(value.clone()),
            _ => {}
        }
    }
    AfcEntry {
        name: path.to_string(),
        kind,
        size,
        link_target,
    }
}

/// A failure from one AFC round-trip: a device-reported status (tolerable
/// for a single stat) or a transport/protocol fault (fatal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfcExchangeError {
    Status(String),
    Transport(String),
}

impl std::fmt::Display for AfcExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(s) | Self::Transport(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for AfcExchangeError {}

/// Send one AFC request and read its response, folding a `Status`
/// error into `Err`. This is the whole of one list/stat round-trip;
/// the caller sequences them (names first, then one stat per entry).
pub async fn exchange<S>(
    stream: &mut S,
    opcode: u64,
    packet_num: u64,
    header_payload: &[u8],
) -> Result<AfcResponse, AfcExchangeError>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let packet = build_request(opcode, packet_num, header_payload);
    stream
        .write_all(&packet)
        .await
        .map_err(|e| AfcExchangeError::Transport(format!("sending AFC request: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| AfcExchangeError::Transport(format!("sending AFC request: {e}")))?;
    let resp = read_response(stream)
        .await
        .map_err(AfcExchangeError::Transport)?;
    if let Some(err) = status_error(&resp) {
        return Err(AfcExchangeError::Status(err));
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(opcode: u64, num: u64, header_payload: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let total = (HEADER_LEN + header_payload.len() + payload.len()) as u64;
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(HEADER_LEN as u64 + header_payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&num.to_le_bytes());
        out.extend_from_slice(&opcode.to_le_bytes());
        out.extend_from_slice(header_payload);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn request_packet_carries_the_path_and_lengths() {
        let bytes = build_request(OP_READ_DIR, 7, b"/var/mobile");
        assert_eq!(bytes.len(), HEADER_LEN + 11);
        let resp = parse_response(&bytes).unwrap();
        assert_eq!(resp.opcode, OP_READ_DIR);
        assert_eq!(resp.header_payload, b"/var/mobile".to_vec());
        assert!(resp.payload.is_empty());
    }

    #[test]
    fn response_parse_splits_header_payload_from_body() {
        let bytes = packet(OP_DATA, 3, b"", b"a.txt\0b.txt\0");
        let resp = parse_response(&bytes).unwrap();
        assert_eq!(resp.opcode, OP_DATA);
        assert_eq!(resp.payload, b"a.txt\0b.txt\0".to_vec());
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = packet(OP_DATA, 0, b"", b"");
        bytes[0] = 0xFF;
        assert!(parse_response(&bytes).is_err());
    }

    #[test]
    fn a_status_packet_yields_its_error_code() {
        let mut err_payload = Vec::new();
        err_payload.extend_from_slice(&8u64.to_le_bytes());
        let bytes = packet(OP_STATUS, 0, &err_payload, b"");
        let resp = parse_response(&bytes).unwrap();
        assert_eq!(status_error(&resp).as_deref(), Some("object not found"));
    }

    #[test]
    fn a_data_packet_has_no_status_error() {
        let bytes = packet(OP_DATA, 0, b"", b"x\0");
        let resp = parse_response(&bytes).unwrap();
        assert_eq!(status_error(&resp), None);
    }

    #[test]
    fn a_success_status_is_not_an_error() {
        let mut payload = 0u64.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0u8; 40]);
        let bytes = packet(OP_STATUS, 0, &payload, b"");
        let resp = parse_response(&bytes).unwrap();
        assert_eq!(status_error(&resp), None);
    }

    #[tokio::test]
    async fn exchange_separates_device_status_from_transport_failure() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let mut err_payload = Vec::new();
        err_payload.extend_from_slice(&8u64.to_le_bytes());
        let response = packet(OP_STATUS, 0, &err_payload, b"");
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            server.write_all(&response).await.unwrap();
            server.flush().await.unwrap();
        });
        let err = exchange(&mut client, OP_GET_FILE_INFO, 1, b"/p")
            .await
            .unwrap_err();
        writer.await.unwrap();
        assert!(
            matches!(err, AfcExchangeError::Status(_)),
            "device status should be typed Status, got {err:?}"
        );

        let (mut client, server) = tokio::io::duplex(4096);
        drop(server);
        let err = exchange(&mut client, OP_GET_FILE_INFO, 1, b"/p")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AfcExchangeError::Transport(_)),
            "a dead socket should be typed Transport, got {err:?}"
        );
    }

    #[test]
    fn names_split_on_nul_and_drop_empties() {
        assert_eq!(
            split_nul(b".\0..\0CrashReporter\0"),
            vec![".", "..", "CrashReporter"]
        );
        assert!(split_nul(b"").is_empty());
    }

    #[test]
    fn file_info_decodes_size_kind_and_link() {
        let payload: Vec<u8> = [
            "st_size",
            "4096",
            "st_blocks",
            "8",
            "st_ifmt",
            "S_IFLNK",
            "st_link_target",
            "/a/b",
        ]
        .iter()
        .flat_map(|s| {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        })
        .collect();
        let entry = entry_from_info("/p", &payload);
        assert_eq!(entry.name, "/p");
        assert_eq!(entry.size, Some(4096));
        assert_eq!(entry.kind, "S_IFLNK");
        assert_eq!(entry.link_target.as_deref(), Some("/a/b"));
        assert!(!entry.is_dir());
    }

    #[test]
    fn a_directory_stat_is_recursable() {
        let payload: Vec<u8> = ["st_size", "0", "st_ifmt", "S_IFDIR"]
            .iter()
            .flat_map(|s| {
                let mut v = s.as_bytes().to_vec();
                v.push(0);
                v
            })
            .collect();
        let entry = entry_from_info("/d", &payload);
        assert!(entry.is_dir());
    }

    #[test]
    fn entries_without_stats_keep_their_names() {
        let names = vec!["a".to_string(), "b".to_string()];
        let entries = entries_from_names(&names, &[None, None]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a");
        assert_eq!(entries[0].kind, "");
    }
}
