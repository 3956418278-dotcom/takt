//! Minimal zero-bloat ZIP reader (via `miniz_oxide`) and streaming RFC-4180 CSV reader.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub struct ZipEntryInfo {
    pub compression_method: u16,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
}

pub struct ZipArchive {
    file: File,
    entries: HashMap<String, ZipEntryInfo>,
}

impl ZipArchive {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let file_len = file.seek(SeekFrom::End(0))?;

        // Locate End of Central Directory (EOCD) signature 0x06054b50 in last 65KB
        let search_len = file_len.min(65557) as usize;
        file.seek(SeekFrom::Start(file_len - search_len as u64))?;
        let mut tail = vec![0u8; search_len];
        file.read_exact(&mut tail)?;

        let eocd_pos = (0..=search_len.saturating_sub(22))
            .rev()
            .find(|&i| &tail[i..i + 4] == b"PK\x05\x06")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "ZIP EOCD not found"))?;

        let cd_size = u32::from_le_bytes(tail[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as u64;
        let cd_offset = u32::from_le_bytes(tail[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as u64;

        file.seek(SeekFrom::Start(cd_offset))?;
        let mut cd = vec![0u8; cd_size as usize];
        file.read_exact(&mut cd)?;

        let mut entries = HashMap::new();
        let mut pos = 0usize;
        while pos + 46 <= cd.len() {
            if &cd[pos..pos + 4] != b"PK\x01\x02" {
                break;
            }
            let method = u16::from_le_bytes(cd[pos + 10..pos + 12].try_into().unwrap());
            let comp_size = u32::from_le_bytes(cd[pos + 20..pos + 24].try_into().unwrap()) as u64;
            let uncomp_size = u32::from_le_bytes(cd[pos + 24..pos + 28].try_into().unwrap()) as u64;
            let name_len = u16::from_le_bytes(cd[pos + 28..pos + 30].try_into().unwrap()) as usize;
            let extra_len = u16::from_le_bytes(cd[pos + 30..pos + 32].try_into().unwrap()) as usize;
            let comment_len = u16::from_le_bytes(cd[pos + 32..pos + 34].try_into().unwrap()) as usize;
            let local_off = u32::from_le_bytes(cd[pos + 42..pos + 46].try_into().unwrap()) as u64;

            let name_start = pos + 46;
            let name_end = name_start + name_len;
            if name_end > cd.len() {
                break;
            }
            let raw_name = String::from_utf8_lossy(&cd[name_start..name_end]).to_string();
            // Store both full path and basename (some GTFS zips wrap files in a subfolder)
            let base_name = raw_name.rsplit('/').next().unwrap_or(&raw_name).to_string();
            let info = ZipEntryInfo {
                compression_method: method,
                compressed_size: comp_size,
                uncompressed_size: uncomp_size,
                local_header_offset: local_off,
            };
            entries.insert(base_name, info);
            pos = name_end + extra_len + comment_len;
        }

        Ok(Self { file, entries })
    }

    pub fn has(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    pub fn read_entry(&mut self, name: &str) -> io::Result<Vec<u8>> {
        let info = self.entries.get(name).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("missing ZIP entry: {}", name))
        })?;
        let local_off = info.local_header_offset;
        let method = info.compression_method;
        let comp_size = info.compressed_size as usize;
        let uncomp_size = info.uncompressed_size as usize;

        self.file.seek(SeekFrom::Start(local_off))?;
        let mut lh = [0u8; 30];
        self.file.read_exact(&mut lh)?;
        if &lh[0..4] != b"PK\x03\x04" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid local ZIP header"));
        }
        let name_len = u16::from_le_bytes(lh[26..28].try_into().unwrap()) as u64;
        let extra_len = u16::from_le_bytes(lh[28..30].try_into().unwrap()) as u64;
        self.file.seek(SeekFrom::Start(local_off + 30 + name_len + extra_len))?;

        let mut comp = vec![0u8; comp_size];
        self.file.read_exact(&mut comp)?;

        match method {
            0 => Ok(comp),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(&comp, uncomp_size.max(comp_size * 16).max(512 * 1024 * 1024))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("deflate error: {:?}", e))),
            m => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported ZIP compression method {}", m),
            )),
        }
    }
}

/// Read an entire CSV file from either a ZIP archive or a directory path.
pub enum GtfsSource {
    Zip(ZipArchive),
    Dir(std::path::PathBuf),
}

impl GtfsSource {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let p = path.as_ref();
        if p.is_dir() {
            Ok(GtfsSource::Dir(p.to_path_buf()))
        } else {
            Ok(GtfsSource::Zip(ZipArchive::open(p)?))
        }
    }

    pub fn read_optional(&mut self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match self {
            GtfsSource::Zip(z) => {
                if !z.has(name) {
                    return Ok(None);
                }
                z.read_entry(name).map(Some)
            }
            GtfsSource::Dir(d) => {
                let p = d.join(name);
                if !p.exists() {
                    return Ok(None);
                }
                std::fs::read(p).map(Some)
            }
        }
    }
}

/// Fast RFC-4180 CSV parser iterating rows over a byte slice without per-row heap churn.
pub struct CsvReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> CsvReader<'a> {
    pub fn new(mut data: &'a [u8]) -> Self {
        // Strip UTF-8 BOM if present
        if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
            data = &data[3..];
        }
        Self { data, pos: 0 }
    }

    /// Read next CSV record into `fields`, returning false at EOF.
    pub fn next_record(&mut self, fields: &mut Vec<String>) -> bool {
        fields.clear();
        let bytes = self.data;
        let n = bytes.len();
        // Skip blank empty lines
        while self.pos < n && (bytes[self.pos] == b'\r' || bytes[self.pos] == b'\n') {
            self.pos += 1;
        }
        if self.pos >= n {
            return false;
        }

        loop {
            if self.pos < n && bytes[self.pos] == b'"' {
                // Quoted field
                self.pos += 1;
                let mut val = String::new();
                while self.pos < n {
                    let b = bytes[self.pos];
                    if b == b'"' {
                        if self.pos + 1 < n && bytes[self.pos + 1] == b'"' {
                            val.push('"');
                            self.pos += 2;
                        } else {
                            self.pos += 1;
                            break;
                        }
                    } else {
                        let start = self.pos;
                        while self.pos < n && bytes[self.pos] != b'"' {
                            self.pos += 1;
                        }
                        val.push_str(&String::from_utf8_lossy(&bytes[start..self.pos]));
                    }
                }
                fields.push(val);
                // Consume delimiter or EOL
                if self.pos < n && bytes[self.pos] == b',' {
                    self.pos += 1;
                    continue;
                }
                while self.pos < n && bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                if self.pos < n && bytes[self.pos] == b'\n' {
                    self.pos += 1;
                }
                break;
            } else {
                // Unquoted field
                let start = self.pos;
                while self.pos < n
                    && bytes[self.pos] != b','
                    && bytes[self.pos] != b'\n'
                    && bytes[self.pos] != b'\r'
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&bytes[start..self.pos])
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| String::from_utf8_lossy(&bytes[start..self.pos]).into_owned());
                fields.push(s);
                if self.pos < n && bytes[self.pos] == b',' {
                    self.pos += 1;
                    continue;
                }
                if self.pos < n && bytes[self.pos] == b'\r' {
                    self.pos += 1;
                }
                if self.pos < n && bytes[self.pos] == b'\n' {
                    self.pos += 1;
                }
                break;
            }
        }
        true
    }
}

/// Map header column names to indices.
pub fn header_map(fields: &[String]) -> HashMap<String, usize> {
    let mut m = HashMap::new();
    for (i, f) in fields.iter().enumerate() {
        m.insert(f.trim().to_string(), i);
    }
    m
}

#[inline]
pub fn get_col<'a>(fields: &'a [String], idx: Option<usize>) -> &'a str {
    idx.and_then(|i| fields.get(i)).map(|s| s.trim()).unwrap_or("")
}
