//! A streaming tar codec, the formats Docker's archive API produces and accepts (Go's
//! `archive/tar`): USTAR headers, PAX extended headers (`x`, global `g`) and GNU long names
//! (`L`, `K`), octal and base-256 numbers.
//!
//! [`Writer`] writes PAX-format archives as Moby's `go-archive` does: a USTAR header for every
//! entry, preceded by a PAX header only for what USTAR cannot hold (long or non-ASCII names, large
//! sizes and IDs, extended attributes). [`Reader`] pulls entries from any [`Read`], one header and
//! its data at a time, so neither side ever holds a whole archive in memory. Pure logic, tested on
//! the host.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

/// Size of a tar block.
pub const BLOCK: usize = 512;

/// Prefix of PAX records that carry extended attributes (`SCHILY.xattr.<name>`).
pub const PAX_XATTR: &str = "SCHILY.xattr.";

/// Longest PAX header or GNU long name accepted (Go's `maxSpecialFileSize`).
const MAX_SPECIAL_SIZE: u64 = 1 << 20;

/// The type of an entry (tar's type flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Regular,
    HardLink,
    Symlink,
    Char,
    Block,
    Directory,
    Fifo,
    /// A PAX global header (`g`); its records do not describe a file.
    GlobalHeader,
    /// Any other type flag (contiguous files, GNU sparse files, …).
    Other(u8),
}

impl Kind {
    fn flag(self) -> u8 {
        match self {
            Self::Regular => b'0',
            Self::HardLink => b'1',
            Self::Symlink => b'2',
            Self::Char => b'3',
            Self::Block => b'4',
            Self::Directory => b'5',
            Self::Fifo => b'6',
            Self::GlobalHeader => b'g',
            Self::Other(flag) => flag,
        }
    }

    fn from_flag(flag: u8) -> Self {
        match flag {
            b'0' => Self::Regular,
            b'1' => Self::HardLink,
            b'2' => Self::Symlink,
            b'3' => Self::Char,
            b'4' => Self::Block,
            b'5' => Self::Directory,
            b'6' => Self::Fifo,
            b'g' => Self::GlobalHeader,
            other => Self::Other(other),
        }
    }

    /// Entries without data, whatever their size field says (Go's `isHeaderOnlyType`).
    fn header_only(self) -> bool {
        matches!(
            self,
            Self::HardLink
                | Self::Symlink
                | Self::Char
                | Self::Block
                | Self::Directory
                | Self::Fifo
        )
    }
}

/// One entry of an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The path in the archive, as bytes (Linux file names need not be UTF-8).
    pub name: Vec<u8>,
    pub kind: Kind,
    /// Permission bits with set-user-ID, set-group-ID and sticky (`0o7777`).
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    /// Data length; 0 for entries without data.
    pub size: u64,
    /// Modification time, seconds and nanoseconds since the epoch.
    pub mtime: (i64, u32),
    /// Access time, if a PAX header carried one.
    pub atime: Option<(i64, u32)>,
    /// Target of a link.
    pub link_name: Vec<u8>,
    pub dev_major: u32,
    pub dev_minor: u32,
    /// Extended attributes (`SCHILY.xattr.*` records), name → value.
    pub xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Header {
    /// An entry of `kind` named `name`, everything else zero.
    #[must_use]
    pub fn new(name: Vec<u8>, kind: Kind) -> Self {
        Self {
            name,
            kind,
            mode: 0,
            uid: 0,
            gid: 0,
            size: 0,
            mtime: (0, 0),
            atime: None,
            link_name: Vec::new(),
            dev_major: 0,
            dev_minor: 0,
            xattrs: BTreeMap::new(),
        }
    }
}

/// A malformed or truncated archive.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TarError {
    /// Go's `archive/tar: invalid tar header`.
    #[error("archive/tar: invalid tar header")]
    InvalidHeader,
    /// The stream ended inside an entry (Go's `unexpected EOF`).
    #[error("unexpected EOF")]
    UnexpectedEof,
    #[error("{0}")]
    Io(String),
}

impl From<io::Error> for TarError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Self::UnexpectedEof
        } else {
            Self::Io(error.to_string())
        }
    }
}

// --- Writing ---------------------------------------------------------------------------------------

/// Largest value of an octal field of `len` bytes (one byte is the terminating NUL).
fn octal_max(len: usize) -> u64 {
    (1 << (3 * (len - 1))) - 1
}

/// Writes `value` as zero-padded octal digits plus a NUL into `field`.
fn put_octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

fn put_bytes(field: &mut [u8], value: &[u8]) {
    let len = value.len().min(field.len());
    field[..len].copy_from_slice(&value[..len]);
}

/// A PAX record: `"<len> <key>=<value>\n"`, `len` counting the whole record.
fn pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
    let body = key.len() + value.len() + 3; // space, '=', newline
    let mut len = body + 1;
    while len.to_string().len() + body != len {
        len = len.to_string().len() + body;
    }
    let mut record = format!("{len} ").into_bytes();
    record.extend_from_slice(key);
    record.push(b'=');
    record.extend_from_slice(value);
    record.push(b'\n');
    record
}

/// The USTAR block of `header` with `name` and `link_name` as given (already shortened).
fn ustar_block(header: &Header, name: &[u8], link_name: &[u8], size: u64) -> [u8; BLOCK] {
    let mut block = [0; BLOCK];
    put_bytes(&mut block[0..100], name);
    put_octal(&mut block[100..108], u64::from(header.mode & 0o7777));
    // Values USTAR cannot hold are in the PAX header; their fields stay zero.
    let fit = |value: u64, len: usize| if value > octal_max(len) { 0 } else { value };
    put_octal(&mut block[108..116], fit(header.uid, 8));
    put_octal(&mut block[116..124], fit(header.gid, 8));
    put_octal(&mut block[124..136], size);
    let mtime = u64::try_from(header.mtime.0).unwrap_or(0);
    put_octal(&mut block[136..148], fit(mtime, 12));
    block[156] = header.kind.flag();
    put_bytes(&mut block[157..257], link_name);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    if matches!(header.kind, Kind::Char | Kind::Block) {
        put_octal(&mut block[329..337], u64::from(header.dev_major));
        put_octal(&mut block[337..345], u64::from(header.dev_minor));
    }
    set_checksum(&mut block);
    block
}

fn set_checksum(block: &mut [u8; BLOCK]) {
    block[148..156].fill(b' ');
    let sum: u64 = block.iter().map(|&b| u64::from(b)).sum();
    put_octal(&mut block[148..155], sum);
    block[155] = b' ';
}

/// The blocks of `header`: a PAX header first if USTAR cannot hold everything. `header.size`
/// must be 0 for kinds without data.
#[must_use]
pub fn encode(header: &Header) -> Vec<u8> {
    let mut records: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let fits = |value: &[u8]| value.len() <= 100 && value.is_ascii();
    if !fits(&header.name) {
        records.insert(b"path".to_vec(), header.name.clone());
    }
    if !fits(&header.link_name) {
        records.insert(b"linkpath".to_vec(), header.link_name.clone());
    }
    if header.size > octal_max(12) {
        records.insert(b"size".to_vec(), header.size.to_string().into_bytes());
    }
    if header.uid > octal_max(8) {
        records.insert(b"uid".to_vec(), header.uid.to_string().into_bytes());
    }
    if header.gid > octal_max(8) {
        records.insert(b"gid".to_vec(), header.gid.to_string().into_bytes());
    }
    if header.mtime.0 < 0 || header.mtime.0.unsigned_abs() > octal_max(12) {
        records.insert(b"mtime".to_vec(), header.mtime.0.to_string().into_bytes());
    }
    for (name, value) in &header.xattrs {
        let mut key = PAX_XATTR.as_bytes().to_vec();
        key.extend_from_slice(name);
        records.insert(key, value.clone());
    }
    let ascii = |value: &[u8]| -> Vec<u8> {
        value
            .iter()
            .copied()
            .filter(u8::is_ascii)
            .take(100)
            .collect()
    };
    let size = if header.size > octal_max(12) {
        0
    } else {
        header.size
    };
    let mut out = Vec::with_capacity(BLOCK * 3);
    if !records.is_empty() {
        let body: Vec<u8> = records
            .iter()
            .flat_map(|(key, value)| pax_record(key, value))
            .collect();
        // Go's name for the extended header: `<dir>/PaxHeaders.0/<base>`.
        let name = ascii(&header.name);
        let trimmed = name.strip_suffix(b"/").unwrap_or(&name);
        let (dir, base) = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(at) => (&trimmed[..at], &trimmed[at + 1..]),
            None => (&b"."[..], trimmed),
        };
        let mut pax_name = dir.to_vec();
        pax_name.extend_from_slice(b"/PaxHeaders.0/");
        pax_name.extend_from_slice(base);
        let mut pax = Header::new(Vec::new(), Kind::Other(b'x'));
        pax.mtime = (0, 0);
        let len = u64::try_from(body.len()).unwrap_or(u64::MAX);
        out.extend_from_slice(&ustar_block(&pax, &pax_name, b"", len));
        out.extend_from_slice(&body);
        out.resize(out.len() + padding(len), 0);
    }
    out.extend_from_slice(&ustar_block(
        header,
        &ascii(&header.name),
        &ascii(&header.link_name),
        size,
    ));
    out
}

/// Zero bytes that fill the last block of `size` bytes of data.
#[must_use]
pub fn padding(size: u64) -> usize {
    let block = BLOCK as u64;
    usize::try_from((block - size % block) % block).unwrap_or(0)
}

/// Writes an archive to `W`.
#[derive(Debug)]
pub struct Writer<W> {
    out: W,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }

    /// Appends `header` and exactly `header.size` bytes of `data`: a shorter `data` (a file that
    /// shrank while it was read) is padded with zeros, a longer one is cut off, so the archive
    /// stays valid. Returns how many bytes came from `data`.
    pub fn append(&mut self, header: &Header, data: &mut dyn Read) -> io::Result<u64> {
        self.out.write_all(&encode(header))?;
        let mut copied = 0;
        let mut buffer = vec![0; 64 << 10];
        while copied < header.size {
            let want = usize::try_from(header.size - copied)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let n = match data.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            self.out.write_all(&buffer[..n])?;
            copied += n as u64;
        }
        let mut missing = header.size - copied;
        buffer.fill(0);
        while missing > 0 {
            let n = usize::try_from(missing)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            self.out.write_all(&buffer[..n])?;
            missing -= n as u64;
        }
        self.out.write_all(&[0; BLOCK][..padding(header.size)])?;
        Ok(copied)
    }

    /// Ends the archive (two zero blocks, as Go's `tar.Writer.Close`) and returns the output.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(&[0; 2 * BLOCK])?;
        self.out.flush()?;
        Ok(self.out)
    }
}

// --- Reading ---------------------------------------------------------------------------------------

/// Reads `R` entry by entry.
#[derive(Debug)]
pub struct Reader<R> {
    input: R,
    /// Data bytes of the current entry not read yet.
    remaining: u64,
    /// Padding after the current entry's data.
    pad: usize,
    done: bool,
}

/// What a PAX or GNU header says about the next entry.
#[derive(Debug, Default)]
struct Overrides {
    name: Option<Vec<u8>>,
    link_name: Option<Vec<u8>>,
    pax: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl<R: Read> Reader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            remaining: 0,
            pad: 0,
            done: false,
        }
    }

    /// The next entry, `None` at the end of the archive (two zero blocks, or the input's end
    /// where a header would start). The data of the previous entry is skipped if not read.
    pub fn next_header(&mut self) -> Result<Option<Header>, TarError> {
        if self.done {
            return Ok(None);
        }
        self.skip_rest()?;
        let mut overrides = Overrides::default();
        loop {
            let Some(block) = self.read_header_block()? else {
                self.done = true;
                return Ok(None);
            };
            let mut header = parse_block(&block)?;
            match header.kind {
                Kind::Other(b'x') => {
                    let body = self.read_special(header.size)?;
                    parse_pax(&body, &mut overrides.pax)?;
                }
                Kind::Other(b'L') => {
                    let body = self.read_special(header.size)?;
                    overrides.name = Some(until_nul(&body).to_vec());
                }
                Kind::Other(b'K') => {
                    let body = self.read_special(header.size)?;
                    overrides.link_name = Some(until_nul(&body).to_vec());
                }
                Kind::GlobalHeader => {
                    // Returned (Moby skips it); its records apply to no file here.
                    let body = self.read_special(header.size)?;
                    let mut records = BTreeMap::new();
                    parse_pax(&body, &mut records)?;
                    header.size = 0;
                    return Ok(Some(header));
                }
                _ => {
                    apply(&mut header, overrides)?;
                    if header.kind.header_only() {
                        self.remaining = 0;
                        self.pad = 0;
                    } else {
                        self.remaining = header.size;
                        self.pad = padding(header.size);
                    }
                    if header.kind.header_only() {
                        // Go keeps the size field; nothing to read either way.
                        header.size = 0;
                    }
                    return Ok(Some(header));
                }
            }
        }
    }

    /// Reads data of the current entry; `Ok(0)` at its end.
    pub fn read_data(&mut self, buf: &mut [u8]) -> Result<usize, TarError> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = loop {
            match self.input.read(&mut buf[..want]) {
                Ok(0) => return Err(TarError::UnexpectedEof),
                Ok(n) => break n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        };
        self.remaining -= n as u64;
        Ok(n)
    }

    /// The current entry's data as a [`Read`].
    pub fn data(&mut self) -> EntryData<'_, R> {
        EntryData(self)
    }

    fn skip_rest(&mut self) -> Result<(), TarError> {
        let mut buffer = [0; 8192];
        while self.remaining > 0 {
            self.read_data(&mut buffer)?;
        }
        let mut pad = [0; BLOCK];
        let pad_len = std::mem::take(&mut self.pad);
        self.input.read_exact(&mut pad[..pad_len])?;
        Ok(())
    }

    /// The next header block, `None` at the end of the archive.
    fn read_header_block(&mut self) -> Result<Option<[u8; BLOCK]>, TarError> {
        let mut block = [0; BLOCK];
        if !self.fill(&mut block)? {
            return Ok(None);
        }
        if block.iter().all(|&b| b == 0) {
            // A second zero block ends the archive; so does the input's end after the first.
            if !self.fill(&mut block)? || block.iter().all(|&b| b == 0) {
                return Ok(None);
            }
            return Err(TarError::InvalidHeader);
        }
        Ok(Some(block))
    }

    /// Fills `block`; `false` if the input ended before its first byte.
    fn fill(&mut self, block: &mut [u8; BLOCK]) -> Result<bool, TarError> {
        let mut filled = 0;
        while filled < BLOCK {
            match self.input.read(&mut block[filled..]) {
                Ok(0) if filled == 0 => return Ok(false),
                Ok(0) => return Err(TarError::UnexpectedEof),
                Ok(n) => filled += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(true)
    }

    fn read_special(&mut self, size: u64) -> Result<Vec<u8>, TarError> {
        if size > MAX_SPECIAL_SIZE {
            return Err(TarError::InvalidHeader);
        }
        let len = usize::try_from(size).map_err(|_| TarError::InvalidHeader)?;
        let mut body = vec![0; len + padding(size)];
        self.input.read_exact(&mut body)?;
        body.truncate(len);
        Ok(body)
    }
}

/// The data of the current entry of a [`Reader`].
#[derive(Debug)]
pub struct EntryData<'a, R>(&'a mut Reader<R>);

impl<R: Read> Read for EntryData<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_data(buf).map_err(|error| match error {
            TarError::UnexpectedEof => io::Error::from(io::ErrorKind::UnexpectedEof),
            other => io::Error::other(other.to_string()),
        })
    }
}

fn until_nul(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .position(|&b| b == 0)
        .map_or(bytes, |end| &bytes[..end])
}

/// A numeric field: octal (spaces and NULs around it allowed) or GNU base-256.
fn parse_number(field: &[u8]) -> Result<u64, TarError> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            // Negative base-256 numbers describe nothing we store.
            return Err(TarError::InvalidHeader);
        }
        let mut value: u64 = u64::from(field[0] & 0x3f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or(TarError::InvalidHeader)?;
        }
        return Ok(value);
    }
    let text = until_nul(field);
    let text = std::str::from_utf8(text).map_err(|_| TarError::InvalidHeader)?;
    let text = text.trim_matches(|c| c == ' ' || c == '\0');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| TarError::InvalidHeader)
}

fn checksum_ok(block: &[u8; BLOCK]) -> Result<bool, TarError> {
    let stored = parse_number(&block[148..156])?;
    let mut unsigned: u64 = 0;
    let mut signed: i64 = 0;
    for (i, &byte) in block.iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { byte };
        unsigned += u64::from(byte);
        #[allow(
            clippy::cast_possible_wrap,
            reason = "signed checksums sum bytes as i8"
        )]
        let as_signed = i64::from(byte as i8);
        signed += as_signed;
    }
    Ok(stored == unsigned || i64::try_from(stored).is_ok_and(|s| s == signed))
}

fn parse_block(block: &[u8; BLOCK]) -> Result<Header, TarError> {
    if !checksum_ok(block)? {
        return Err(TarError::InvalidHeader);
    }
    let flag = block[156];
    let mut name = until_nul(&block[0..100]).to_vec();
    // USTAR and PAX keep a name prefix; GNU uses those bytes for other things.
    if &block[257..263] == b"ustar\0" {
        let prefix = until_nul(&block[345..500]);
        if !prefix.is_empty() {
            let mut full = prefix.to_vec();
            full.push(b'/');
            full.extend_from_slice(&name);
            name = full;
        }
    }
    let kind = match flag {
        // Old regular files (`\0`, Go's `TypeRegA`): a directory if the name says so.
        0 if name.ends_with(b"/") => Kind::Directory,
        0 => Kind::Regular,
        other => Kind::from_flag(other),
    };
    let mode = u32::try_from(parse_number(&block[100..108])? & 0o7777).unwrap_or(0);
    let mtime = i64::try_from(parse_number(&block[136..148])?).unwrap_or(i64::MAX);
    Ok(Header {
        name,
        kind,
        mode,
        uid: parse_number(&block[108..116])?,
        gid: parse_number(&block[116..124])?,
        size: parse_number(&block[124..136])?,
        mtime: (mtime, 0),
        atime: None,
        link_name: until_nul(&block[157..257]).to_vec(),
        dev_major: u32::try_from(parse_number(&block[329..337])?).unwrap_or(0),
        dev_minor: u32::try_from(parse_number(&block[337..345])?).unwrap_or(0),
        xattrs: BTreeMap::new(),
    })
}

/// Parses PAX records into `records` (later records win).
fn parse_pax(mut body: &[u8], records: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), TarError> {
    while !body.is_empty() {
        let space = body
            .iter()
            .position(|&b| b == b' ')
            .ok_or(TarError::InvalidHeader)?;
        let len: usize = std::str::from_utf8(&body[..space])
            .ok()
            .and_then(|text| text.parse().ok())
            .filter(|&len| len > space + 1 && len <= body.len())
            .ok_or(TarError::InvalidHeader)?;
        let record = &body[space + 1..len];
        let record = record.strip_suffix(b"\n").ok_or(TarError::InvalidHeader)?;
        let equals = record
            .iter()
            .position(|&b| b == b'=')
            .ok_or(TarError::InvalidHeader)?;
        records.insert(record[..equals].to_vec(), record[equals + 1..].to_vec());
        body = &body[len..];
    }
    Ok(())
}

/// A PAX time: seconds with an optional fraction.
fn parse_pax_time(value: &[u8]) -> Result<(i64, u32), TarError> {
    let text = std::str::from_utf8(value).map_err(|_| TarError::InvalidHeader)?;
    let (seconds, fraction) = text.split_once('.').unwrap_or((text, ""));
    let seconds: i64 = seconds.parse().map_err(|_| TarError::InvalidHeader)?;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TarError::InvalidHeader);
    }
    let mut digits: String = fraction.chars().take(9).collect();
    while digits.len() < 9 {
        digits.push('0');
    }
    let mut nanos: u32 = digits.parse().map_err(|_| TarError::InvalidHeader)?;
    let negative = text.starts_with('-');
    if negative && nanos > 0 {
        // -1.5 is 1.5 seconds before the epoch: -2 seconds plus 0.5.
        nanos = 1_000_000_000 - nanos;
        return Ok((seconds - 1, nanos));
    }
    Ok((seconds, nanos))
}

fn pax_number(value: &[u8]) -> Result<u64, TarError> {
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(TarError::InvalidHeader)
}

fn apply(header: &mut Header, overrides: Overrides) -> Result<(), TarError> {
    if let Some(name) = overrides.name {
        header.name = name;
    }
    if let Some(link_name) = overrides.link_name {
        header.link_name = link_name;
    }
    for (key, value) in overrides.pax {
        match key.as_slice() {
            b"path" => header.name = value,
            b"linkpath" => header.link_name = value,
            b"size" => header.size = pax_number(&value)?,
            b"uid" => header.uid = pax_number(&value)?,
            b"gid" => header.gid = pax_number(&value)?,
            b"mtime" => header.mtime = parse_pax_time(&value)?,
            b"atime" => header.atime = Some(parse_pax_time(&value)?),
            key if key.starts_with(PAX_XATTR.as_bytes()) => {
                header.xattrs.insert(key[PAX_XATTR.len()..].to_vec(), value);
            }
            // GNU sparse files are refused later as an unhandled type flag; other records
            // (ctime, uname, gname, comments) change nothing Docker applies.
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, data: &[u8]) -> (Header, Vec<u8>) {
        let mut header = Header::new(name.as_bytes().to_vec(), Kind::Regular);
        header.mode = 0o644;
        header.size = data.len() as u64;
        header.mtime = (1_700_000_000, 0);
        (header, data.to_vec())
    }

    fn archive(entries: &[(Header, Vec<u8>)]) -> Vec<u8> {
        let mut writer = Writer::new(Vec::new());
        for (header, data) in entries {
            writer.append(header, &mut data.as_slice()).expect("append");
        }
        writer.finish().expect("finish")
    }

    fn read_all(bytes: &[u8]) -> Result<Vec<(Header, Vec<u8>)>, TarError> {
        let mut reader = Reader::new(bytes);
        let mut entries = Vec::new();
        while let Some(header) = reader.next_header()? {
            let mut data = Vec::new();
            reader
                .data()
                .read_to_end(&mut data)
                .map_err(TarError::from)?;
            entries.push((header, data));
        }
        Ok(entries)
    }

    #[test]
    fn round_trips_every_kind() {
        let mut dir = Header::new(b"dir/".to_vec(), Kind::Directory);
        dir.mode = 0o755 | 0o1000;
        dir.uid = 1000;
        dir.gid = 1000;
        let mut link = Header::new(b"dir/link".to_vec(), Kind::Symlink);
        link.link_name = b"../target".to_vec();
        let mut hard = Header::new(b"dir/hard".to_vec(), Kind::HardLink);
        hard.link_name = b"dir/file".to_vec();
        let mut device = Header::new(b"dev/null".to_vec(), Kind::Char);
        device.dev_major = 1;
        device.dev_minor = 3;
        let fifo = Header::new(b"pipe".to_vec(), Kind::Fifo);
        let entries = vec![
            (dir, Vec::new()),
            file("dir/file", b"hello"),
            (link, Vec::new()),
            (hard, Vec::new()),
            (device, Vec::new()),
            (fifo, Vec::new()),
        ];
        assert_eq!(read_all(&archive(&entries)).expect("read"), entries);
    }

    #[test]
    fn long_and_non_ascii_names_use_pax() {
        let long = format!("{}/file", "d".repeat(150));
        let mut header = file(&long, b"x").0;
        header.link_name = Vec::new();
        let mut symlink = Header::new("ünïcode".as_bytes().to_vec(), Kind::Symlink);
        symlink.link_name = "t".repeat(120).into_bytes();
        let mut big = Header::new(b"ids".to_vec(), Kind::Directory);
        big.uid = 1 << 40;
        big.gid = 5_000_000;
        big.mtime = (-5, 0);
        big.xattrs
            .insert(b"security.capability".to_vec(), vec![1, 0, 0, 2, 0xff]);
        let entries = vec![
            (header, b"x".to_vec()),
            (symlink, Vec::new()),
            (big, Vec::new()),
        ];
        let bytes = archive(&entries);
        assert_eq!(read_all(&bytes).expect("read"), entries);
        // Each of them got an extended header (type `x`) in front.
        let flags: Vec<u8> = bytes.chunks(BLOCK).map(|block| block[156]).collect();
        assert_eq!(flags.split(|&flag| flag == b'x').count() - 1, 3);
    }

    #[test]
    fn pax_records_count_their_own_length() {
        assert_eq!(pax_record(b"path", b"a"), b"9 path=a\n");
        // 98 + 2 digits would be 100, which needs 3 digits: the length becomes 101.
        let value = vec![b'v'; 88];
        let record = pax_record(b"comment", &value);
        assert_eq!(record.len(), 101);
        assert!(record.starts_with(b"101 comment="));
    }

    #[test]
    fn data_is_padded_and_truncated_to_the_header_size() {
        let (mut header, _) = file("f", b"");
        header.size = 4;
        let mut writer = Writer::new(Vec::new());
        // A file that shrank: two bytes for a size of four.
        let copied = writer.append(&header, &mut &b"ab"[..]).expect("append");
        assert_eq!(copied, 2);
        header.name = b"g".to_vec();
        // One that grew: only four bytes go in.
        writer
            .append(&header, &mut &b"abcdefgh"[..])
            .expect("append");
        let bytes = writer.finish().expect("finish");
        let entries = read_all(&bytes).expect("read");
        assert_eq!(entries[0].1, b"ab\0\0");
        assert_eq!(entries[1].1, b"abcd");
        assert_eq!(bytes.len(), 4 * BLOCK + 2 * BLOCK);
    }

    #[test]
    fn reads_gnu_long_names_and_old_regular_files() {
        let mut bytes = Vec::new();
        let name = "n".repeat(200);
        let mut long = Header::new(b"././@LongLink".to_vec(), Kind::Other(b'L'));
        long.size = name.len() as u64 + 1;
        let block = ustar_block(&long, b"././@LongLink", b"", long.size);
        bytes.extend_from_slice(&block);
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
        bytes.resize(bytes.len() + padding(long.size), 0);
        let mut old = Header::new(Vec::new(), Kind::Other(0));
        old.size = 3;
        bytes.extend_from_slice(&ustar_block(&old, b"short", b"", 3));
        bytes.extend_from_slice(b"abc");
        bytes.resize(bytes.len() + padding(3), 0);
        let mut old_dir = Header::new(Vec::new(), Kind::Other(0));
        old_dir.mode = 0o755;
        bytes.extend_from_slice(&ustar_block(&old_dir, b"d/", b"", 0));
        bytes.extend_from_slice(&[0; 2 * BLOCK]);
        let entries = read_all(&bytes).expect("read");
        assert_eq!(entries[0].0.name, name.as_bytes());
        assert_eq!(entries[0].0.kind, Kind::Regular);
        assert_eq!(entries[0].1, b"abc");
        assert_eq!(entries[1].0.kind, Kind::Directory);
    }

    #[test]
    fn global_headers_are_returned_without_data() {
        let mut bytes = Vec::new();
        let body = pax_record(b"comment", b"hello");
        let mut global = Header::new(Vec::new(), Kind::GlobalHeader);
        global.size = body.len() as u64;
        bytes.extend_from_slice(&ustar_block(
            &global,
            b"pax_global_header",
            b"",
            global.size,
        ));
        bytes.extend_from_slice(&body);
        bytes.resize(bytes.len() + padding(global.size), 0);
        bytes.extend_from_slice(&archive(&[file("f", b"1")]));
        let entries = read_all(&bytes).expect("read");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0.kind, Kind::GlobalHeader);
        assert_eq!(entries[0].1, b"");
        assert_eq!(entries[1].1, b"1");
    }

    #[test]
    fn empty_input_and_a_single_zero_block_are_empty_archives() {
        assert_eq!(read_all(&[]).expect("empty").len(), 0);
        assert_eq!(read_all(&[0; BLOCK]).expect("one block").len(), 0);
    }

    #[test]
    fn broken_archives_fail() {
        let bytes = archive(&[file("f", b"hello world")]);
        // Cut inside the data.
        assert_eq!(
            read_all(&bytes[..BLOCK + 5]).expect_err("truncated"),
            TarError::UnexpectedEof
        );
        // A header with a wrong checksum.
        let mut corrupt = bytes.clone();
        corrupt[0] ^= 1;
        assert_eq!(
            read_all(&corrupt).expect_err("checksum"),
            TarError::InvalidHeader
        );
        // A zero block followed by garbage.
        let mut garbage = vec![0; BLOCK];
        garbage.extend_from_slice(&[1; BLOCK]);
        assert_eq!(
            read_all(&garbage).expect_err("garbage"),
            TarError::InvalidHeader
        );
        // Text that is not a tar at all.
        assert_eq!(
            read_all(&[b'a'; BLOCK]).expect_err("not a tar"),
            TarError::InvalidHeader
        );
    }

    #[test]
    fn numbers_in_octal_and_base_256() {
        assert_eq!(parse_number(b"0000755\0").expect("octal"), 0o755);
        assert_eq!(parse_number(b"  755 \0").expect("spaces"), 0o755);
        assert_eq!(parse_number(b"\0\0\0").expect("empty"), 0);
        let mut field = [0u8; 12];
        field[0] = 0x80;
        field[11] = 1;
        field[10] = 2;
        assert_eq!(parse_number(&field).expect("base-256"), 0x201);
        assert!(parse_number(b"9\0").is_err());
    }

    #[test]
    fn pax_times_with_fractions() {
        assert_eq!(parse_pax_time(b"1.5").expect("time"), (1, 500_000_000));
        assert_eq!(parse_pax_time(b"-1.5").expect("time"), (-2, 500_000_000));
        assert_eq!(parse_pax_time(b"12").expect("time"), (12, 0));
        assert!(parse_pax_time(b"1.x").is_err());
    }

    #[test]
    fn unread_data_is_skipped() {
        let bytes = archive(&[file("a", &[7; 1000]), file("b", b"2")]);
        let mut reader = Reader::new(bytes.as_slice());
        assert_eq!(reader.next_header().expect("a").expect("a").name, b"a");
        let b = reader.next_header().expect("b").expect("b");
        assert_eq!(b.name, b"b");
        let mut data = Vec::new();
        reader.data().read_to_end(&mut data).expect("data");
        assert_eq!(data, b"2");
        assert!(reader.next_header().expect("end").is_none());
    }
}
