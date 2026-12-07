//! Minimal ZIP writer for test fixtures.
//!
//! `async_zip` (which `idevice` uses to *read* IPSWs) has no writer at
//! all, and nothing else in our dependency tree writes zips. The
//! firmware tests need structurally valid zipped IPSWs, so this builds
//! them — stored entries only, no compression, no zip64, no data
//! descriptors. That is the whole ZIP spec surface an IPSW fixture needs:
//! `BuildManifest.plist` is the only file these tests read.
//!
//! Not general purpose: no encryption, no unicode-path extras, no
//! streaming, no multi-disk. Adding `zip` or `zip-extract` for this
//! would be a heavier dependency than the code it replaces.

/// Builds a ZIP archive in memory.
pub struct ZipBuilder {
    /// Everything written so far: local headers + data, then the
    /// central directory appended by [`ZipBuilder::finish`].
    buf: Vec<u8>,
    /// `(name, crc32, size, local_header_offset)` per entry.
    entries: Vec<(String, u32, u32, u32)>,
}

impl ZipBuilder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Add one stored (uncompressed) entry.
    pub fn add(&mut self, name: &str, data: &[u8]) {
        let offset = self.buf.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header. Sig, version-needed, flags, method=stored,
        // time, date, crc, compressed size, uncompressed size, name len,
        // extra len — then the name and the bytes.
        self.buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf.extend_from_slice(&size.to_le_bytes()); // compressed
        self.buf.extend_from_slice(&size.to_le_bytes()); // uncompressed
        self.buf
            .extend_from_slice(&(name.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buf.extend_from_slice(name.as_bytes());
        self.buf.extend_from_slice(data);

        self.entries.push((name.to_string(), crc, size, offset));
    }

    /// Append the central directory and end-of-archive record.
    pub fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.buf.len() as u32;
        for (name, crc, size, offset) in &self.entries {
            // Central directory file header.
            self.buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
            self.buf.extend_from_slice(&crc.to_le_bytes());
            self.buf.extend_from_slice(&size.to_le_bytes()); // compressed
            self.buf.extend_from_slice(&size.to_le_bytes()); // uncompressed
            self.buf
                .extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.buf.extend_from_slice(&offset.to_le_bytes());
            self.buf.extend_from_slice(name.as_bytes());
        }
        let cd_size = self.buf.len() as u32 - cd_offset;

        // End of central directory record.
        self.buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // this disk
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        self.buf
            .extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        self.buf
            .extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len

        self.buf
    }
}

/// CRC-32 (IEEE), the checksum every ZIP entry carries.
///
/// `crc32fast` is already in the dependency tree (via `flate2`), so this
/// reuses it rather than hand-rolling the table.
fn crc32(data: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a stored entry back out of a finished archive by locating
    /// its local header. Independent of any zip library, so it can't
    /// inherit a bug from one.
    fn read_entry(archive: &[u8], name: &str) -> Option<Vec<u8>> {
        let sig = 0x0403_4b50u32.to_le_bytes();
        let mut offset = 0usize;
        while offset + 30 <= archive.len() {
            if archive[offset..offset + 4] == sig {
                let name_len =
                    u16::from_le_bytes([archive[offset + 26], archive[offset + 27]]) as usize;
                let extra_len =
                    u16::from_le_bytes([archive[offset + 28], archive[offset + 29]]) as usize;
                let size = u32::from_le_bytes([
                    archive[offset + 18],
                    archive[offset + 19],
                    archive[offset + 20],
                    archive[offset + 21],
                ]) as usize;
                let name_start = offset + 30;
                let name_end = name_start + name_len;
                let data_start = name_end + extra_len;
                if std::str::from_utf8(&archive[name_start..name_end]).ok()? == name {
                    return Some(archive[data_start..data_start + size].to_vec());
                }
                offset = data_start + size;
            } else {
                offset += 1;
            }
        }
        None
    }

    #[test]
    fn a_single_entry_round_trips() {
        let mut z = ZipBuilder::new();
        z.add("hello.txt", b"world");
        let archive = z.finish();
        assert_eq!(read_entry(&archive, "hello.txt").unwrap(), b"world");
    }

    #[test]
    fn several_entries_round_trip() {
        let mut z = ZipBuilder::new();
        z.add("BuildManifest.plist", b"<plist>manifest</plist>");
        z.add("iBEC.wtf", b"\x00\x01\x02");
        z.add("ramdisk", b"");
        let archive = z.finish();
        assert_eq!(
            read_entry(&archive, "BuildManifest.plist").unwrap(),
            b"<plist>manifest</plist>"
        );
        assert_eq!(read_entry(&archive, "iBEC.wtf").unwrap(), b"\x00\x01\x02");
        assert_eq!(read_entry(&archive, "ramdisk").unwrap(), b"");
    }

    #[test]
    fn an_absent_entry_is_none_not_a_panic() {
        let mut z = ZipBuilder::new();
        z.add("a", b"x");
        let archive = z.finish();
        assert!(read_entry(&archive, "b").is_none());
    }

    #[test]
    fn the_archive_carries_a_central_directory() {
        // Every local header has to be listed in the central directory,
        // or a conforming reader refuses the archive.
        let mut z = ZipBuilder::new();
        z.add("a", b"1");
        z.add("b", b"22");
        let archive = z.finish();
        let cd_sig = 0x0201_4b50u32.to_le_bytes();
        let eocd_sig = 0x0605_4b50u32.to_le_bytes();
        let cd_count = archive.windows(4).filter(|w| *w == cd_sig).count();
        assert_eq!(cd_count, 2, "both entries need a central header");
        assert!(
            archive.windows(4).any(|w| w == eocd_sig),
            "archive needs an end-of-central-directory record"
        );
    }

    #[test]
    fn an_empty_archive_is_still_valid() {
        let archive = ZipBuilder::new().finish();
        assert!(
            archive
                .windows(4)
                .any(|w| w == 0x0605_4b50u32.to_le_bytes()),
            "even an empty archive needs an end-of-central-directory record"
        );
    }

    #[test]
    fn crc_of_known_bytes_matches_the_reference() {
        // The canonical CRC-32 check value.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
