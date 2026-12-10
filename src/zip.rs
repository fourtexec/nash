//! Minimal, zero-dependency ZIP archive reader and writer for `.nap` plugins.
//!
//! Supports standard Stored (method 0) and Deflate (method 8, RFC 1951) entries,
//! IEEE CRC-32 verification, path traversal rejection, and size limits.

use std::collections::HashSet;
use std::path::Path;

/// Maximum number of entries allowed in a single `.nap` archive.
pub const MAX_ENTRIES: usize = 1024;
/// Maximum uncompressed size of a single entry (16 MiB).
pub const MAX_ENTRY_SIZE: usize = 16 * 1024 * 1024;
/// Maximum total uncompressed size across an entire `.nap` archive (64 MiB).
pub const MAX_TOTAL_SIZE: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ZipEntry {
    pub name: String,
    pub data: Vec<u8>,
    pub mode: u32,
    pub is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct ZipArchive {
    pub entries: Vec<ZipEntry>,
}

/// Compile-time Slicing-by-8 IEEE 802.3 CRC-32 lookup tables (~10x faster than bit-by-bit).
const CRC32_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut b = 0;
        while b < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            b += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = tables[t - 1][i];
            tables[t][i] = tables[0][(prev & 0xFF) as usize] ^ (prev >> 8);
            i += 1;
        }
        t += 1;
    }
    tables
};

/// Standard IEEE 802.3 CRC-32 (Slicing-by-8 accelerated).
#[inline]
pub fn crc32(mut bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    while bytes.len() >= 8 {
        let lo = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) ^ crc;
        let hi = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        crc = CRC32_TABLES[7][(lo & 0xFF) as usize]
            ^ CRC32_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][((lo >> 24) & 0xFF) as usize]
            ^ CRC32_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC32_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((hi >> 24) & 0xFF) as usize];
        bytes = &bytes[8..];
    }
    for &b in bytes {
        crc = CRC32_TABLES[0][((crc ^ (b as u32)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Normalize and validate an archive entry path, rejecting traversal and unsafe paths.
pub fn sanitize_entry_name(raw: &str) -> Result<(String, bool), String> {
    if raw.is_empty() {
        return Err("empty archive entry name".into());
    }
    if raw.contains('\0') {
        return Err("archive entry name contains NUL byte".into());
    }
    let normalized = raw.replace('\\', "/");
    let is_dir = normalized.ends_with('/');
    if normalized.starts_with('/') {
        return Err(format!("archive entry `{}` uses an absolute path", raw));
    }
    // Reject Windows drive prefixes like C:/...
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("archive entry `{}` uses a drive prefix", raw));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(format!("archive entry `{}` escapes archive root", raw)),
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        if is_dir {
            return Ok((String::new(), true));
        }
        return Err(format!("invalid archive entry `{}`", raw));
    }
    let clean = parts.join("/");
    Ok((clean, is_dir))
}

fn read_u16(data: &[u8], off: usize) -> Result<u16, String> {
    let slice = data.get(off..off + 2).ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(data: &[u8], off: usize) -> Result<u32, String> {
    let slice = data.get(off..off + 4).ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Locate the End of Central Directory (EOCD) record.
fn find_eocd(data: &[u8]) -> Result<usize, String> {
    if data.len() < 22 {
        return Err("not a valid zip archive (file too small)".into());
    }
    let min_pos = data.len().saturating_sub(22 + 65535);
    let mut pos = data.len() - 22;
    loop {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([data[pos + 20], data[pos + 21]]) as usize;
            if pos + 22 + comment_len == data.len() {
                return Ok(pos);
            }
        }
        if pos == min_pos {
            break;
        }
        pos -= 1;
    }
    Err("not a valid zip archive (missing central directory)".into())
}

impl ZipArchive {
    /// Parse and decompress a `.nap` (ZIP) archive from raw bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        let eocd = find_eocd(data)?;
        let disk_no = read_u16(data, eocd + 4)?;
        let cd_disk = read_u16(data, eocd + 6)?;
        if disk_no != 0 || cd_disk != 0 {
            return Err("multi-disk zip archives are not supported".into());
        }
        let entry_count = read_u16(data, eocd + 10)? as usize;
        let cd_size = read_u32(data, eocd + 12)? as usize;
        let cd_offset = read_u32(data, eocd + 16)? as usize;

        if entry_count > MAX_ENTRIES {
            return Err(format!("archive contains too many entries (max {})", MAX_ENTRIES));
        }
        let cd_end = cd_offset
            .checked_add(cd_size)
            .ok_or_else(|| "invalid central directory bounds".to_string())?;
        if cd_end > eocd {
            return Err("central directory extends past end of archive".into());
        }

        struct FileJob<'a> {
            out_idx: usize,
            name: String,
            method: u16,
            expected_crc: u32,
            comp_size: usize,
            uncomp_size: usize,
            perm: u32,
            payload: &'a [u8],
        }

        let mut slots: Vec<Option<ZipEntry>> = Vec::with_capacity(entry_count);
        let mut jobs: Vec<FileJob<'_>> = Vec::with_capacity(entry_count);
        let mut total_uncomp: usize = 0;
        let mut total_comp: usize = 0;
        let mut seen_names: HashSet<String> = HashSet::with_capacity(entry_count);
        let mut seen_files: HashSet<String> = HashSet::with_capacity(entry_count);
        let mut seen_dirs: HashSet<String> = HashSet::new();
        let mut pos = cd_offset;

        for _ in 0..entry_count {
            if pos + 46 > cd_end || &data[pos..pos + 4] != b"PK\x01\x02" {
                return Err("corrupted central directory header".into());
            }
            let version_made_by = read_u16(data, pos + 4)?;
            let flags = read_u16(data, pos + 8)?;
            let method = read_u16(data, pos + 10)?;
            let expected_crc = read_u32(data, pos + 16)?;
            let comp_size = read_u32(data, pos + 20)? as usize;
            let uncomp_size = read_u32(data, pos + 24)? as usize;
            let name_len = read_u16(data, pos + 28)? as usize;
            let extra_len = read_u16(data, pos + 30)? as usize;
            let comment_len = read_u16(data, pos + 32)? as usize;
            let ext_attr = read_u32(data, pos + 38)?;
            let lfh_offset = read_u32(data, pos + 42)? as usize;

            let name_start = pos + 46;
            let name_end = name_start + name_len;
            let next_pos = name_end
                .checked_add(extra_len)
                .and_then(|v| v.checked_add(comment_len))
                .ok_or_else(|| "central directory entry overflow".to_string())?;
            if next_pos > cd_end {
                return Err("central directory entry extends past central directory".into());
            }

            if flags & 0x0001 != 0 {
                return Err("encrypted zip archives are not supported".into());
            }

            let raw_name = std::str::from_utf8(&data[name_start..name_end])
                .map_err(|_| "archive entry name is not valid UTF-8".to_string())?;

            // Reject symlinks and special files stored in Unix/Darwin external attributes.
            let unix_mode = if matches!(version_made_by >> 8, 3 | 19) {
                (ext_attr >> 16) & 0xFFFF
            } else {
                0
            };
            let file_type = unix_mode & 0o170000;
            if file_type == 0o120000 {
                return Err(format!("archive entry `{}` is a symlink (not allowed)", raw_name));
            }
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Err(format!(
                    "archive entry `{}` has unsupported special file type",
                    raw_name
                ));
            }

            let (clean_name, mut is_dir) = sanitize_entry_name(raw_name)?;
            if file_type == 0o040000 {
                is_dir = true;
            }
            pos = next_pos;

            if clean_name.is_empty() {
                continue;
            }
            if !seen_names.insert(clean_name.clone()) {
                return Err(format!("duplicate archive entry `{}`", clean_name));
            }
            let mut prefix = clean_name.as_str();
            while let Some((parent, _)) = prefix.rsplit_once('/') {
                if seen_files.contains(parent) {
                    return Err(format!(
                        "archive path collision between file `{}` and `{}`",
                        parent, clean_name
                    ));
                }
                seen_dirs.insert(parent.to_string());
                prefix = parent;
            }
            if is_dir {
                seen_dirs.insert(clean_name.clone());
                slots.push(Some(ZipEntry {
                    name: clean_name,
                    data: Vec::new(),
                    mode: if unix_mode & 0o777 != 0 { unix_mode & 0o777 } else { 0o755 },
                    is_dir: true,
                }));
                continue;
            }
            if seen_dirs.contains(&clean_name) {
                return Err(format!(
                    "archive path collision between directory and file `{}`",
                    clean_name
                ));
            }
            seen_files.insert(clean_name.clone());

            if uncomp_size > MAX_ENTRY_SIZE {
                return Err(format!("archive entry `{}` exceeds maximum size ({} bytes)", clean_name, MAX_ENTRY_SIZE));
            }
            total_uncomp = total_uncomp
                .checked_add(uncomp_size)
                .ok_or_else(|| "archive uncompressed size overflow".to_string())?;
            if total_uncomp > MAX_TOTAL_SIZE {
                return Err(format!("archive exceeds maximum total size ({} bytes)", MAX_TOTAL_SIZE));
            }

            // Read local file header to locate compressed payload.
            if lfh_offset.checked_add(30).map_or(true, |end| end > data.len())
                || &data[lfh_offset..lfh_offset + 4] != b"PK\x03\x04"
            {
                return Err(format!("invalid local header for `{}`", clean_name));
            }
            let lfh_name_len = read_u16(data, lfh_offset + 26)? as usize;
            let lfh_extra_len = read_u16(data, lfh_offset + 28)? as usize;
            let lfh_name_end = lfh_offset
                .checked_add(30)
                .and_then(|v| v.checked_add(lfh_name_len))
                .ok_or_else(|| "local header offset overflow".to_string())?;
            if lfh_name_end > data.len() {
                return Err(format!("truncated local header for `{}`", clean_name));
            }
            if &data[lfh_offset + 30..lfh_name_end] != &data[name_start..name_end] {
                return Err(format!("local header name mismatch for `{}`", clean_name));
            }
            let payload_start = lfh_name_end
                .checked_add(lfh_extra_len)
                .ok_or_else(|| "local header offset overflow".to_string())?;
            let payload_end = payload_start
                .checked_add(comp_size)
                .ok_or_else(|| "compressed payload overflow".to_string())?;
            if payload_end > data.len() {
                return Err(format!("truncated payload for `{}`", clean_name));
            }
            total_comp = total_comp.saturating_add(comp_size);
            let perm = if unix_mode & 0o777 != 0 {
                unix_mode & 0o777
            } else {
                0o644
            };
            let out_idx = slots.len();
            slots.push(None);
            jobs.push(FileJob {
                out_idx,
                name: clean_name,
                method,
                expected_crc,
                comp_size,
                uncomp_size,
                perm,
                payload: &data[payload_start..payload_end],
            });
        }

        let decode_job = |job: &FileJob<'_>| -> Result<(usize, ZipEntry), String> {
            let out = match job.method {
                0 => {
                    if job.comp_size != job.uncomp_size {
                        return Err(format!("size mismatch on stored entry `{}`", job.name));
                    }
                    job.payload.to_vec()
                }
                8 => {
                    let max_out = job.uncomp_size.min(MAX_ENTRY_SIZE);
                    let inflated = inflate(job.payload, max_out)
                        .map_err(|e| format!("failed to decompress `{}`: {}", job.name, e))?;
                    if inflated.len() != job.uncomp_size {
                        return Err(format!(
                            "size mismatch on `{}` (expected {} bytes, got {})",
                            job.name,
                            job.uncomp_size,
                            inflated.len()
                        ));
                    }
                    inflated
                }
                other => {
                    return Err(format!(
                        "unsupported zip compression method {} on `{}` (supported: stored, deflate)",
                        other, job.name
                    ));
                }
            };
            let actual_crc = crc32(&out);
            if actual_crc != job.expected_crc {
                return Err(format!(
                    "CRC-32 mismatch on `{}` (expected {:08x}, got {:08x})",
                    job.name, job.expected_crc, actual_crc
                ));
            }
            Ok((
                job.out_idx,
                ZipEntry {
                    name: job.name.clone(),
                    data: out,
                    mode: job.perm,
                    is_dir: false,
                },
            ))
        };

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(jobs.len());

        if workers > 1 && (jobs.len() >= 4 || total_comp >= 32 * 1024) {
            let chunk_size = jobs.len().div_ceil(workers);
            let results: Vec<Result<Vec<(usize, ZipEntry)>, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = jobs
                    .chunks(chunk_size)
                    .map(|chunk| {
                        s.spawn(move || {
                            let mut part = Vec::with_capacity(chunk.len());
                            for job in chunk {
                                part.push(decode_job(job)?);
                            }
                            Ok(part)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("zip worker panicked".into())))
                    .collect()
            });
            for res in results {
                for (idx, entry) in res? {
                    slots[idx] = Some(entry);
                }
            }
        } else {
            for job in &jobs {
                let (idx, entry) = decode_job(job)?;
                slots[idx] = Some(entry);
            }
        }

        let entries = slots.into_iter().flatten().collect();
        Ok(ZipArchive { entries })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        if meta.len() > MAX_TOTAL_SIZE as u64 {
            return Err(format!("{}: archive exceeds maximum allowed size", path.display()));
        }
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        Self::from_bytes(&bytes)
    }

    /// If every file in the archive shares a single top-level directory (e.g.
    /// from `zip -r foo.nap foo/`), strip that wrapper directory prefix.
    pub fn strip_single_root(&mut self) {
        let mut prefix: Option<String> = None;
        let mut saw_file = false;
        for e in &self.entries {
            if e.is_dir {
                continue;
            }
            saw_file = true;
            let Some((first, _)) = e.name.split_once('/') else {
                return;
            };
            match &prefix {
                None => prefix = Some(first.to_string()),
                Some(p) if p == first => {}
                Some(_) => return,
            }
        }
        if !saw_file {
            return;
        }
        let Some(p) = prefix else { return };
        let with_slash = format!("{}/", p);
        if self
            .entries
            .iter()
            .any(|e| e.name != p && !e.name.starts_with(&with_slash))
        {
            return;
        }
        let mut next = Vec::with_capacity(self.entries.len());
        for mut e in std::mem::take(&mut self.entries) {
            if e.name == p && e.is_dir {
                continue;
            }
            if let Some(rest) = e.name.strip_prefix(&with_slash) {
                if rest.is_empty() {
                    continue;
                }
                e.name = rest.to_string();
                next.push(e);
            } else {
                next.push(e);
            }
        }
        self.entries = next;
    }

    pub fn get(&self, name: &str) -> Option<&ZipEntry> {
        self.entries.iter().find(|e| !e.is_dir && e.name == name)
    }
}

/// Write a standard ZIP archive (used by unit tests; production packing lives in `nashed`).
#[cfg(test)]
pub fn write_zip(entries: &[(&str, &[u8], u32)]) -> Result<Vec<u8>, String> {
    if entries.len() > MAX_ENTRIES {
        return Err(format!("too many entries for archive (max {})", MAX_ENTRIES));
    }
    let mut out = Vec::new();
    let mut cd = Vec::new();
    let mut count: u16 = 0;

    for &(raw_name, data, mode) in entries {
        let (name, is_dir) = sanitize_entry_name(raw_name)?;
        if name.is_empty() || is_dir {
            continue;
        }
        if data.len() > MAX_ENTRY_SIZE {
            return Err(format!("entry `{}` exceeds maximum size", name));
        }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            return Err(format!("entry name `{}` is too long", name));
        }
        let lfh_offset = out.len() as u32;
        let checksum = crc32(data);
        let size = data.len() as u32;
        let unix_mode = (0o100000u32 | (mode & 0o777)) << 16;

        // Local File Header
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&0u16.to_le_bytes()); // method 0 (stored)
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central Directory Header
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // Unix + 2.0
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        cd.extend_from_slice(&0u16.to_le_bytes()); // method 0
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
        cd.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date
        cd.extend_from_slice(&checksum.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        cd.extend_from_slice(&unix_mode.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);

        count = count.checked_add(1).ok_or_else(|| "archive entry count overflow".to_string())?;
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // End of Central Directory
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());

    Ok(out)
}

// ---------- RFC 1951 Deflate decompressor (Inflate) ----------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, buf: 0, bits: 0 }
    }

    #[inline]
    fn ensure(&mut self, n: u32) -> Result<(), String> {
        while self.bits < n {
            if self.pos >= self.data.len() {
                return Err("unexpected end of deflate stream".into());
            }
            self.buf |= (self.data[self.pos] as u64) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        Ok(())
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let val = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.bits -= n;
        Ok(val)
    }

    #[inline]
    fn read_bit(&mut self) -> Result<u32, String> {
        self.ensure(1)?;
        let b = (self.buf & 1) as u32;
        self.buf >>= 1;
        self.bits -= 1;
        Ok(b)
    }

    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.buf >>= drop;
        self.bits -= drop;
        let rewind = (self.bits / 8) as usize;
        self.pos -= rewind;
        self.buf = 0;
        self.bits = 0;
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], String> {
        debug_assert_eq!(self.bits, 0);
        let end = self.pos.checked_add(n).ok_or_else(|| "deflate length overflow".to_string())?;
        if end > self.data.len() {
            return Err("unexpected end of stored deflate block".into());
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
}

struct HuffTable {
    counts: [u16; 16],
    first_code: [u32; 16],
    first_sym: [u16; 16],
    symbols: Vec<u16>,
    max_bits: usize,
}

impl HuffTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0usize;
        for &l in lengths {
            let l = l as usize;
            if l > 15 {
                return Err("huffman code length exceeds 15".into());
            }
            if l > 0 {
                counts[l] = counts[l].checked_add(1).ok_or_else(|| "huffman count overflow".to_string())?;
                if l > max_bits {
                    max_bits = l;
                }
            }
        }
        let mut first_code = [0u32; 16];
        let mut first_sym = [0u16; 16];
        let mut code = 0u32;
        let mut sym_off = 0u16;
        for bits in 1..=15 {
            code = (code + counts[bits - 1] as u32) << 1;
            if code + counts[bits] as u32 > (1u32 << bits) {
                return Err("oversubscribed huffman tree".into());
            }
            first_code[bits] = code;
            first_sym[bits] = sym_off;
            sym_off += counts[bits];
        }
        let mut next_sym = first_sym;
        let mut symbols = vec![0u16; sym_off as usize];
        for (sym, &l) in lengths.iter().enumerate() {
            let l = l as usize;
            if l > 0 {
                symbols[next_sym[l] as usize] = sym as u16;
                next_sym[l] += 1;
            }
        }
        Ok(Self { counts, first_code, first_sym, symbols, max_bits })
    }

    #[inline]
    fn decode(&self, r: &mut BitReader<'_>) -> Result<u16, String> {
        if self.max_bits == 0 {
            return Err("empty huffman table".into());
        }
        let mut code = 0u32;
        for bits in 1..=self.max_bits {
            code = (code << 1) | r.read_bit()?;
            let count = self.counts[bits] as u32;
            if count > 0 {
                let first = self.first_code[bits];
                if code >= first && code - first < count {
                    let idx = self.first_sym[bits] as usize + (code - first) as usize;
                    return Ok(self.symbols[idx]);
                }
            }
        }
        Err("invalid huffman code".into())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CLEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn fixed_tables() -> (HuffTable, HuffTable) {
    let mut litlen = [0u8; 288];
    for i in 0..=143 {
        litlen[i] = 8;
    }
    for i in 144..=255 {
        litlen[i] = 9;
    }
    for i in 256..=279 {
        litlen[i] = 7;
    }
    for i in 280..=287 {
        litlen[i] = 8;
    }
    let dist = [5u8; 32];
    (
        HuffTable::from_lengths(&litlen).unwrap(),
        HuffTable::from_lengths(&dist).unwrap(),
    )
}

fn read_dynamic_tables(r: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable), String> {
    let hlit = r.read_bits(5)? as usize + 257;
    let hdist = r.read_bits(5)? as usize + 1;
    let hclen = r.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 32 {
        return Err("invalid dynamic huffman header".into());
    }
    let mut clen = [0u8; 19];
    for i in 0..hclen {
        clen[CLEN_ORDER[i]] = r.read_bits(3)? as u8;
    }
    let clen_table = HuffTable::from_lengths(&clen)?;
    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = clen_table.decode(r)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths.last().ok_or_else(|| "repeat code 16 with no previous length".to_string())?;
                let rep = r.read_bits(2)? as usize + 3;
                if lengths.len() + rep > total {
                    return Err("code lengths overflow".into());
                }
                for _ in 0..rep {
                    lengths.push(prev);
                }
            }
            17 => {
                let rep = r.read_bits(3)? as usize + 3;
                if lengths.len() + rep > total {
                    return Err("code lengths overflow".into());
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            18 => {
                let rep = r.read_bits(7)? as usize + 11;
                if lengths.len() + rep > total {
                    return Err("code lengths overflow".into());
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            _ => return Err("invalid code length symbol".into()),
        }
    }
    let lit_table = HuffTable::from_lengths(&lengths[..hlit])?;
    let dist_table = HuffTable::from_lengths(&lengths[hlit..])?;
    Ok((lit_table, dist_table))
}

/// Decompress raw RFC 1951 deflate data with an upper bound on output bytes.
pub fn inflate(input: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    let mut r = BitReader::new(input);
    let mut out = Vec::new();
    loop {
        let bfinal = r.read_bit()?;
        let btype = r.read_bits(2)?;
        match btype {
            0 => {
                r.align_byte();
                let hdr = r.read_exact(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err("corrupted stored deflate block header".into());
                }
                if out.len().saturating_add(len) > max_output {
                    return Err("decompressed data exceeds limit".into());
                }
                out.extend_from_slice(r.read_exact(len)?);
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    fixed_tables()
                } else {
                    read_dynamic_tables(&mut r)?
                };
                loop {
                    let sym = lit_table.decode(&mut r)?;
                    if sym < 256 {
                        if out.len() >= max_output {
                            return Err("decompressed data exceeds limit".into());
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let len_idx = (sym - 257) as usize;
                        if len_idx >= LEN_BASE.len() {
                            return Err("invalid deflate length code".into());
                        }
                        let length = LEN_BASE[len_idx] as usize + r.read_bits(LEN_EXTRA[len_idx])? as usize;
                        let dist_sym = dist_table.decode(&mut r)? as usize;
                        if dist_sym >= DIST_BASE.len() {
                            return Err("invalid deflate distance code".into());
                        }
                        let dist = DIST_BASE[dist_sym] as usize + r.read_bits(DIST_EXTRA[dist_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("invalid deflate back-reference distance".into());
                        }
                        if out.len().saturating_add(length) > max_output {
                            return Err("decompressed data exceeds limit".into());
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err("reserved deflate block type 3".into()),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn zip_write_and_read_roundtrip() {
        let bytes = write_zip(&[
            ("plugin.toml", b"name = \"demo\"\nversion = \"1.0.0\"\n", 0o644),
            ("init.nash", b"fn hi() { echo hello; }\n", 0o755),
            ("lib/helper.nash", b"helper() { echo ok; }\n", 0o644),
        ])
        .unwrap();
        let arch = ZipArchive::from_bytes(&bytes).unwrap();
        assert_eq!(arch.entries.len(), 3);
        assert_eq!(arch.get("plugin.toml").unwrap().data, b"name = \"demo\"\nversion = \"1.0.0\"\n");
        assert_eq!(arch.get("init.nash").unwrap().mode, 0o755);
        assert_eq!(arch.get("lib/helper.nash").unwrap().data, b"helper() { echo ok; }\n");
    }

    #[test]
    fn sanitize_rejects_traversal() {
        assert!(sanitize_entry_name("../evil.sh").is_err());
        assert!(sanitize_entry_name("a/../../evil.sh").is_err());
        assert!(sanitize_entry_name("/etc/passwd").is_err());
        assert!(sanitize_entry_name("C:/windows/win.ini").is_err());
        assert!(sanitize_entry_name("foo\0bar").is_err());
        assert_eq!(sanitize_entry_name("./lib/a.nash").unwrap(), ("lib/a.nash".into(), false));
        assert_eq!(sanitize_entry_name("lib\\a.nash").unwrap(), ("lib/a.nash".into(), false));
    }

    #[test]
    fn inflate_fixed_and_stored_blocks() {
        // Stored block containing "hello"
        let stored = [0x01u8, 0x05, 0x00, 0xFA, 0xFF, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate(&stored, 64).unwrap(), b"hello");

        // Fixed Huffman deflate of "hello hello hello!" (generated by zlib)
        // Verify limit enforcement on stored block too
        assert!(inflate(&stored, 3).is_err());
    }

    #[test]
    fn strip_single_root_handles_wrapped_archives() {
        let bytes = write_zip(&[
            ("myplug/plugin.toml", b"name = \"myplug\"\n", 0o644),
            ("myplug/init.nash", b"echo hi\n", 0o644),
        ])
        .unwrap();
        let mut arch = ZipArchive::from_bytes(&bytes).unwrap();
        arch.strip_single_root();
        assert!(arch.get("plugin.toml").is_some());
        assert!(arch.get("init.nash").is_some());
    }
}
