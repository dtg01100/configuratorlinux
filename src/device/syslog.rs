//! syslog relay tail: the `com.apple.syslog_relay` stream, one line
//! per device log message.
//!
//! The wire shape (what the device sends over the service socket):
//! syslog lines are NUL-terminated and framed `<line>\n\x00` — the
//! `idevice` crate's `SyslogRelayClient::next()` reads until `\n\x00`
//! and returns the line without the delimiter. This module owns that
//! framing for the trait side: bytes are split incrementally as they
//! arrive (lines can straddle reads), and the finished lines are
//! filtered before display.
//!
//! Two shapes of the same stream matter here:
//!
//!   * the CLI prints each matching line to stdout and runs until
//!     the relay ends (or the operator interrupts);
//!   * the GUI appends matching lines to a bounded side panel.
//!
//! Both share [`split_syslog_lines`] and [`line_matches`].

/// The lockdown service name for the syslog relay.
pub const SERVICE_NAME: &str = "com.apple.syslog_relay";

/// Split one chunk of relay bytes into complete log lines.
///
/// The relay frames each message as `<line>\n\x00` (the delimiter
/// `idevice` reads on). Lines arrive in arbitrary chunk boundaries,
/// so this is a stateful splitter: feed it each chunk with the
/// leftover tail and keep the new tail.
///
/// Returns `(complete_lines, leftover)` where `leftover` is the
/// unterminated tail to prepend to the next chunk. A trailing
/// partial delimiter (`\n` with no following `\x00` yet) stays in the
/// leftover — the line is not complete until the `\x00` lands, which
/// is exactly what `read_until_delim` in the crate guarantees for its
/// own framing.
pub fn split_syslog_lines(chunk: &[u8], pending: &[u8]) -> (Vec<String>, Vec<u8>) {
    let mut buf = Vec::with_capacity(pending.len() + chunk.len());
    buf.extend_from_slice(pending);
    buf.extend_from_slice(chunk);

    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == 0 {
            lines.push(String::from_utf8_lossy(&buf[start..i]).into_owned());
            i += 2;
            start = i;
        } else {
            i += 1;
        }
    }
    (lines, buf[start..].to_vec())
}

/// Does `line` pass every `--filter` substring? Filters are ANDed:
/// a line must contain each one. No filters = everything passes.
pub fn line_matches(line: &str, filters: &[String]) -> bool {
    filters.iter().all(|f| line.contains(f.as_str()))
}

/// Take the lines from `chunk` (with `pending` carried over) that
/// pass `filters`, returning `(kept_lines, new_pending)`.
#[allow(dead_code)]
pub fn filter_lines(chunk: &[u8], pending: &[u8], filters: &[String]) -> (Vec<String>, Vec<u8>) {
    let (lines, leftover) = split_syslog_lines(chunk, pending);
    (
        lines
            .into_iter()
            .filter(|l| line_matches(l, filters))
            .collect(),
        leftover,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_newline_nul_delimiter() {
        let (lines, leftover) = split_syslog_lines(b"Oct 14 a\n\x00Oct 14 b\n\x00", b"");
        assert_eq!(lines, vec!["Oct 14 a", "Oct 14 b"]);
        assert!(leftover.is_empty());
    }

    #[test]
    fn a_line_split_across_chunks_stays_pending() {
        let (lines, pending) = split_syslog_lines(b"Oct 14 Spring", b"");
        assert!(lines.is_empty());
        assert_eq!(pending, b"Oct 14 Spring".to_vec());

        let (lines, pending) = split_syslog_lines(b"Board[72]: hi\n\x00next", &pending);
        assert_eq!(lines, vec!["Oct 14 SpringBoard[72]: hi"]);
        assert_eq!(pending, b"next".to_vec());
    }

    #[test]
    fn the_delimiter_may_straddle_a_chunk_boundary() {
        // `\n` at the end of one chunk, `\x00` at the start of the next:
        // the line is complete only once the NUL lands.
        let (lines, pending) = split_syslog_lines(b"line one\n", b"");
        assert!(lines.is_empty(), "no NUL yet, so no complete line");
        let (lines, _) = split_syslog_lines(b"\x00", &pending);
        assert_eq!(lines, vec!["line one"]);
    }

    #[test]
    fn a_bare_nul_or_newline_is_not_a_delimiter() {
        let (lines, pending) = split_syslog_lines(b"a\nb\x00c\n\x00", b"");
        assert_eq!(lines, vec!["a\nb\x00c"]);
        assert!(pending.is_empty());
    }

    #[test]
    fn filters_are_anded_substrings() {
        let filters = vec!["SpringBoard".to_string(), "error".to_string()];
        assert!(line_matches("Oct 14 SpringBoard error: boom", &filters));
        assert!(
            !line_matches("Oct 14 SpringBoard ok", &filters),
            "missing the second filter"
        );
        assert!(
            !line_matches("Oct 14 error elsewhere", &filters),
            "missing the first filter"
        );
        assert!(line_matches("anything", &[]), "no filters passes all");
    }

    #[test]
    fn filtering_keeps_pending_across_chunks() {
        let filters = vec!["keep".to_string()];
        let (lines, pending) = filter_lines(b"drop this\n\x00keep that\n\x00tai", b"", &filters);
        assert_eq!(lines, vec!["keep that"]);
        assert_eq!(pending, b"tai".to_vec());
        let (lines, _) = filter_lines(b"l\n\x00", &pending, &filters);
        assert!(lines.is_empty(), "'tail' does not contain the filter");
    }
}
