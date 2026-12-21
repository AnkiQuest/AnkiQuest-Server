//! The media-free package emitted by Core's campaign exporter.
//! Never use a member name as a path or parse the legacy dummy as data.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use zip::{CompressionMethod, ZipArchive};
use zstd::stream::read::Decoder;

use crate::sqlite::STAGE;
use crate::{StagedUpload, StorageError, UploadPlan};

const MEMBERS: [&str; 4] = ["meta", "collection.anki21b", "collection.anki2", "media"];
// PackageMetadata.version (field one), VERSION_LATEST.
const LATEST: [u8; 2] = [8, 3];
const ZSTD: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const MAX_WINDOW_LOG: u32 = 23;
pub(crate) const MAX_ARCHIVE: u64 = 150 * 1024 * 1024;
const MAX_DIRECTORY: u64 = 4096;
const MAX_DUMMY: u64 = 2 * 1024 * 1024;
const MAX_MEDIA: u64 = 1024;
const END_SIZE: usize = 22;
const LOCAL_SIZE: usize = 30;
const LOCATOR_SIZE: usize = 20;

/// Logical byte reservations made by the caller before entering the worker.
/// The compressed upload, extracted snapshot and new file coexist until staged.
#[derive(Clone, Copy)]
pub struct UploadBudget {
    pub archive: u64,
    pub snapshot: u64,
    pub output: u64,
}

fn invalid<T>(_: T) -> StorageError {
    StorageError::InvalidExport
}

// Check the ordinary, single-disk end record before the ZIP reader allocates
// the central directory. Core writes four files, no comment and no ZIP64.
fn directory(file: &mut File, limit: u64) -> Result<u64, StorageError> {
    let len = file.metadata()?.len();
    if len > MAX_ARCHIVE || len > limit {
        return Err(StorageError::InsufficientSpace);
    }
    let mut tail = [0; END_SIZE + LOCATOR_SIZE];
    let from_end = -(tail.len() as i64);
    file.seek(SeekFrom::End(from_end)).map_err(invalid)?;
    file.read_exact(&mut tail).map_err(invalid)?;
    let end = &tail[LOCATOR_SIZE..];
    let size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as u64;
    let start = u32::from_le_bytes(end[16..20].try_into().unwrap()) as u64;
    if tail.starts_with(b"PK\x06\x07")
        || !end.starts_with(b"PK\x05\x06\0\0\0\0\x04\0\x04\0")
        || end[20..] != [0, 0]
        || size > MAX_DIRECTORY
        || start + size + END_SIZE as u64 != len
    {
        return Err(StorageError::InvalidExport);
    }
    Ok(start)
}

fn decode(mut source: impl Read, mut output: impl Write, limit: u64) -> Result<u64, StorageError> {
    let mut magic = [0; ZSTD.len()];
    source.read_exact(&mut magic).map_err(invalid)?;
    if magic != ZSTD {
        return Err(StorageError::InvalidExport);
    }
    let input = magic.as_slice().chain(source);
    let mut decoder = Decoder::new(input).map_err(invalid)?.single_frame();
    decoder.window_log_max(MAX_WINDOW_LOG).map_err(invalid)?;

    // Never write a probe byte beyond the reserved space. The EOF read also
    // verifies the ZIP checksum and rejects appended or concatenated frames.
    let mut bytes = 0;
    let mut chunk = [0; 16 * 1024];
    while bytes < limit {
        let n = (limit - bytes).min(chunk.len() as u64) as usize;
        let read = decoder.read(&mut chunk[..n]).map_err(invalid)?;
        if read == 0 {
            break;
        }
        output.write_all(&chunk[..read])?;
        bytes += read as u64;
    }
    if decoder.read(&mut [0]).map_err(invalid)? != 0 {
        return Err(StorageError::InsufficientSpace);
    }
    decoder.finish_frame().map_err(invalid)?;
    if decoder.into_inner().read(&mut [0]).map_err(invalid)? != 0 {
        return Err(StorageError::InvalidExport);
    }
    Ok(bytes)
}

// The central names and data bounds alone do not authenticate the local
// headers. Refuse a different local name, extra field, method or checksum.
fn check_local(
    file: &mut File,
    offset: u64,
    name: &str,
    crc: u32,
    size: u32,
) -> Result<(), StorageError> {
    let mut header = [0; LOCAL_SIZE];
    let mut local = vec![0; name.len()];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut header).map_err(invalid)?;
    file.read_exact(&mut local).map_err(invalid)?;
    if !header.starts_with(b"PK\x03\x04")
        || !matches!(&header[6..10], [0, 0 | 8, 0, 0])
        || header[14..18] != crc.to_le_bytes()
        || header[18..22] != size.to_le_bytes()
        || header[22..26] != size.to_le_bytes()
        || header[26..28] != (name.len() as u16).to_le_bytes()
        || header[28..] != [0, 0]
        || local != name.as_bytes()
    {
        return Err(StorageError::InvalidExport);
    }
    Ok(())
}

pub(crate) fn unpack(
    mut file: File,
    snapshot: &mut File,
    budget: UploadBudget,
) -> Result<(), StorageError> {
    let start = directory(&mut file, budget.archive)?;
    let mut zip = ZipArchive::new(file).map_err(invalid)?;
    if zip.len() != MEMBERS.len() || zip.offset() != 0 || zip.central_directory_start() != start {
        return Err(StorageError::InvalidExport);
    }
    let mut headers = Vec::with_capacity(MEMBERS.len());
    let mut offset = 0;
    for (index, name) in MEMBERS.iter().enumerate() {
        let mut part = zip.by_index(index).map_err(invalid)?;
        if part.name_raw() != name.as_bytes()
            || !part.is_file()
            || part.encrypted()
            || part.compression() != CompressionMethod::Stored
            || part.compressed_size() != part.size()
            || part.header_start() != offset
            || part.data_start() != offset + (LOCAL_SIZE + name.len()) as u64
            || part.size() > start.saturating_sub(part.data_start())
        {
            return Err(StorageError::InvalidExport);
        }
        headers.push((offset, *name, part.crc32(), part.size() as u32));
        offset = part.data_start() + part.size();
        match *name {
            "meta" if part.size() == LATEST.len() as u64 => {
                let mut meta = Vec::new();
                part.read_to_end(&mut meta).map_err(invalid)?;
                if meta != LATEST {
                    return Err(StorageError::InvalidExport);
                }
            }
            "collection.anki21b" => {
                if decode(part, &mut *snapshot, budget.snapshot)? == 0 {
                    return Err(StorageError::InvalidExport);
                }
            }
            "collection.anki2" if part.size() > 0 && part.size() <= MAX_DUMMY => {
                io::copy(&mut part, &mut io::sink()).map_err(invalid)?;
            }
            "media" if part.size() <= MAX_MEDIA => {
                // Empty protobuf MediaEntries encodes to zero bytes.
                decode(part, io::sink(), 0).map_err(invalid)?;
            }
            _ => return Err(StorageError::InvalidExport),
        }
    }
    if offset != start {
        return Err(StorageError::InvalidExport);
    }
    let mut file = zip.into_inner();
    for (offset, name, crc, size) in headers {
        check_local(&mut file, offset, name, crc, size)?;
    }
    Ok(())
}

impl UploadPlan {
    /// Run only inside a resource-limited worker. This verifies the container,
    /// not consent to individual text fields or the contents of protobufs.
    /// The caller must validate those on the extracted private snapshot.
    pub fn stage_archive(
        self,
        dir: &Path,
        archive: &Path,
        budget: UploadBudget,
        validate: impl FnOnce(&Path) -> Result<(), StorageError>,
    ) -> Result<StagedUpload, StorageError> {
        if !fs::symlink_metadata(dir)?.is_dir() || !fs::symlink_metadata(archive)?.is_file() {
            return Err(StorageError::Storage);
        }
        let mut snapshot = tempfile::Builder::new()
            .prefix(STAGE)
            .tempfile_in(dir)?;
        unpack(File::open(archive)?, snapshot.as_file_mut(), budget)?;
        snapshot.as_file_mut().flush()?;
        validate(snapshot.path())?;
        self.stage(dir, snapshot.path(), budget.output)
    }
}
