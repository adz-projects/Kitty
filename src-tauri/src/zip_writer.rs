//! Minimal spec-compliant Stored (method 0) ZIP archive writer with zero extra
//! crate dependencies. Used on Android (and anywhere else needed) to bundle
//! output directories (`download_directory_zip`) and user data backups
//! (`export_data_backup`).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const UTF8_FLAG: u16 = 0x0800;
const VERSION_NEEDED: u16 = 20;
const VERSION_MADE_BY: u16 = 0x0314;

/// Compute the standard IEEE 802.3 CRC-32 checksum.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

struct ZipEntry {
    name: String,
    crc: u32,
    size: u32,
    local_offset: u32,
    data: Vec<u8>,
}

/// Accumulates files in memory and writes a Stored (uncompressed) ZIP archive.
#[derive(Default)]
pub struct ZipBuilder {
    entries: Vec<ZipEntry>,
    total_bytes: u64,
}

impl ZipBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one in-memory entry using forward-slash relative paths.
    pub fn add_bytes(&mut self, rel_path: &str, data: &[u8]) -> Result<(), String> {
        let normalized = rel_path.replace('\\', "/");
        let trimmed = normalized.trim_start_matches('/');
        if trimmed.is_empty() {
            return Err("ZIP entry path cannot be empty".to_string());
        }
        let size = u32::try_from(data.len())
            .map_err(|_| format!("ZIP entry {trimmed} exceeds 4 GiB limit"))?;
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        self.entries.push(ZipEntry {
            name: trimmed.to_string(),
            crc: crc32(data),
            size,
            local_offset: 0,
            data: data.to_vec(),
        });
        Ok(())
    }

    /// Recursively add files under `root` under an archive prefix `prefix`
    /// (which may be empty), skipping symlinks and dotfiles/dot-directories,
    /// enforcing a cumulative raw payload cap `max_bytes`.
    pub fn add_directory_recursive(
        &mut self,
        root: &Path,
        prefix: &str,
        max_bytes: u64,
    ) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| format!("could not inspect {}: {e}", root.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        self.walk_dir(root, prefix, max_bytes)
    }

    fn walk_dir(&mut self, dir: &Path, prefix: &str, max_bytes: u64) -> Result<(), String> {
        let mut children: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| format!("could not read directory {}: {e}", dir.display()))?
            .filter_map(|e| e.ok())
            .collect();
        children.sort_by_key(|e| e.file_name());

        for entry in children {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                self.walk_dir(&path, &rel, max_bytes)?;
            } else if meta.is_file() {
                let next_total = self.total_bytes.saturating_add(meta.len());
                if next_total > max_bytes {
                    return Err(format!(
                        "Archive exceeds the {} MB size limit.",
                        max_bytes / (1024 * 1024)
                    ));
                }
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("could not read {}: {e}", path.display()))?;
                self.add_bytes(&rel, &bytes)?;
            }
        }
        Ok(())
    }

    /// Write the finished archive to `dest` and return its byte length.
    pub fn write_to_file(mut self, dest: &Path) -> Result<u64, String> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create directory {}: {e}", parent.display()))?;
        }
        let file =
            File::create(dest).map_err(|e| format!("could not create {}: {e}", dest.display()))?;
        let mut out = BufWriter::new(file);
        let mut cursor: u64 = 0;

        for entry in &mut self.entries {
            let name_bytes = entry.name.as_bytes();
            let name_len = u16::try_from(name_bytes.len())
                .map_err(|_| format!("ZIP entry name too long: {}", entry.name))?;
            entry.local_offset =
                u32::try_from(cursor).map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;

            write_local_header(&mut out, name_len, entry.crc, entry.size, name_bytes)
                .and_then(|()| out.write_all(&entry.data))
                .map_err(|e| format!("could not write ZIP entry {}: {e}", entry.name))?;
            cursor = cursor
                .saturating_add(30)
                .saturating_add(name_len as u64)
                .saturating_add(entry.size as u64);
        }

        let cd_offset =
            u32::try_from(cursor).map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;
        let mut cd_size: u64 = 0;

        for entry in &self.entries {
            let name_bytes = entry.name.as_bytes();
            let name_len = name_bytes.len() as u16;
            write_central_header(
                &mut out,
                name_len,
                entry.crc,
                entry.size,
                entry.local_offset,
                name_bytes,
            )
            .map_err(|e| format!("could not write central directory for {}: {e}", entry.name))?;
            cd_size = cd_size.saturating_add(46).saturating_add(name_len as u64);
        }

        let cd_size_u32 =
            u32::try_from(cd_size).map_err(|_| "ZIP central directory exceeds limit".to_string())?;
        let entry_count = u16::try_from(self.entries.len())
            .map_err(|_| "ZIP archive contains too many entries".to_string())?;
        write_eocd(&mut out, entry_count, cd_size_u32, cd_offset)
            .and_then(|()| out.flush())
            .map_err(|e| format!("could not finalize ZIP archive: {e}"))?;

        Ok(cursor.saturating_add(cd_size).saturating_add(22))
    }
}

fn write_local_header(
    out: &mut impl Write,
    name_len: u16,
    crc: u32,
    size: u32,
    name: &[u8],
) -> std::io::Result<()> {
    out.write_all(&LOCAL_FILE_HEADER_SIG.to_le_bytes())?;
    out.write_all(&VERSION_NEEDED.to_le_bytes())?;
    out.write_all(&UTF8_FLAG.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?; // compression method = 0 (stored)
    out.write_all(&0u16.to_le_bytes())?; // mod time
    out.write_all(&0x5421u16.to_le_bytes())?; // mod date (2022-01-01)
    out.write_all(&crc.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?; // compressed size
    out.write_all(&size.to_le_bytes())?; // uncompressed size
    out.write_all(&name_len.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?; // extra field length
    out.write_all(name)
}

fn write_central_header(
    out: &mut impl Write,
    name_len: u16,
    crc: u32,
    size: u32,
    local_offset: u32,
    name: &[u8],
) -> std::io::Result<()> {
    out.write_all(&CENTRAL_DIR_HEADER_SIG.to_le_bytes())?;
    out.write_all(&VERSION_MADE_BY.to_le_bytes())?;
    out.write_all(&VERSION_NEEDED.to_le_bytes())?;
    out.write_all(&UTF8_FLAG.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?; // compression method = 0 (stored)
    out.write_all(&0u16.to_le_bytes())?; // mod time
    out.write_all(&0x5421u16.to_le_bytes())?; // mod date
    out.write_all(&crc.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(&name_len.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?; // extra field len
    out.write_all(&0u16.to_le_bytes())?; // comment len
    out.write_all(&0u16.to_le_bytes())?; // disk number start
    out.write_all(&0u16.to_le_bytes())?; // internal attrs
    out.write_all(&0u32.to_le_bytes())?; // external attrs
    out.write_all(&local_offset.to_le_bytes())?;
    out.write_all(name)
}

fn write_eocd(
    out: &mut impl Write,
    entry_count: u16,
    cd_size: u32,
    cd_offset: u32,
) -> std::io::Result<()> {
    out.write_all(&EOCD_SIG.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?; // disk number
    out.write_all(&0u16.to_le_bytes())?; // start disk
    out.write_all(&entry_count.to_le_bytes())?;
    out.write_all(&entry_count.to_le_bytes())?;
    out.write_all(&cd_size.to_le_bytes())?;
    out.write_all(&cd_offset.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes()) // comment len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_check_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn packs_nested_directory_with_valid_zip_structure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("outputs");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello world").unwrap();
        std::fs::write(src.join("nested/data.json"), br#"{"ok":true}"#).unwrap();
        std::fs::write(src.join(".hidden"), b"skip me").unwrap();

        let mut zip = ZipBuilder::new();
        zip.add_directory_recursive(&src, "outputs", 1024 * 1024)
            .unwrap();
        let dest = dir.path().join("archive.zip");
        let written = zip.write_to_file(&dest).unwrap();

        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(bytes.len() as u64, written);
        assert_eq!(&bytes[0..4], &LOCAL_FILE_HEADER_SIG.to_le_bytes());
        let nested_name = b"outputs/nested/data.json";
        assert!(bytes.windows(17).any(|w| w == b"outputs/hello.txt"));
        assert!(bytes
            .windows(nested_name.len())
            .any(|w| w == nested_name));
        assert!(!bytes.windows(7).any(|w| w == b".hidden"));
        // Verify EOCD at tail
        let eocd_start = bytes.len() - 22;
        assert_eq!(&bytes[eocd_start..eocd_start + 4], &EOCD_SIG.to_le_bytes());
        assert_eq!(
            u16::from_le_bytes([bytes[eocd_start + 10], bytes[eocd_start + 11]]),
            2
        );
    }

    #[test]
    fn enforces_max_bytes_cap() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), vec![1u8; 64]).unwrap();

        let mut zip = ZipBuilder::new();
        let err = zip.add_directory_recursive(&src, "", 32).unwrap_err();
        assert!(err.contains("size limit"));
    }
}
