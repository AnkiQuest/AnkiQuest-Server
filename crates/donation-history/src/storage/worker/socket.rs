//! One job per accepted connection. Only bounded bytes cross the boundary.
//! The service manager gives the worker a fresh, size-limited /work.
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

use super::*;

const VERSION: &[u8; 4] = b"AQ01";
const LIMIT: u64 = MAX_ARCHIVE;
const BUDGET: UploadBudget = UploadBudget {
    archive: LIMIT,
    snapshot: LIMIT,
    output: LIMIT,
};

fn number(input: &mut impl Read) -> Result<u64, StorageError> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn transfer(input: &mut impl Read, output: &mut impl Write, size: u64) -> Result<(), StorageError> {
    if size == 0 || size > LIMIT || io::copy(&mut input.take(size), output)? != size {
        return Err(StorageError::Storage);
    }
    Ok(())
}

fn end(input: &mut impl Read) -> Result<(), StorageError> {
    if input.read(&mut [0])? != 0 {
        return Err(StorageError::Storage);
    }
    Ok(())
}

fn receive(input: &mut impl Read, file: &mut impl Write) -> Result<i64, StorageError> {
    let mut status = [0];
    input.read_exact(&mut status)?;
    match status[0] {
        0 => {}
        INVALID => return Err(StorageError::InvalidExport),
        FULL => return Err(StorageError::InsufficientSpace),
        OVERSIZE => return Err(StorageError::PayloadTooLarge),
        _ => return Err(StorageError::Storage),
    }
    let count = number(input)?;
    let size = number(input)?;
    if count > size {
        return Err(StorageError::Storage);
    }
    transfer(input, file, size)?;
    end(input)?;
    Ok(count as i64)
}

impl UploadPlan {
    /// The socket lives in an administrator-owned directory. A missing or
    /// failed service must never select another parser or launcher.
    pub fn stage_socket(
        self,
        dir: &Path,
        archive: &Path,
        socket: &Path,
    ) -> Result<StagedUpload, StorageError> {
        // Bound memory use and avoid queueing behind a full listen backlog.
        static ACTIVE: Mutex<()> = Mutex::new(());
        let _active = ACTIVE
            .try_lock()
            .map_err(|_| StorageError::InsufficientSpace)?;
        if !socket.is_absolute()
            || !dir.is_absolute()
            || !archive.is_absolute()
            || self.collection.len() != ID_BYTES
        {
            return Err(StorageError::Storage);
        }
        let info = fs::symlink_metadata(archive)?;
        if !info.is_file() {
            return Err(StorageError::Storage);
        }
        if info.len() > LIMIT {
            return Err(StorageError::PayloadTooLarge);
        }
        if info.len() == 0 {
            return Err(StorageError::InvalidExport);
        }
        let prior = self.previous_path(dir)?;
        let (size, count) = self
            .previous
            .as_ref()
            .map_or((0, 0), |p| (p.bytes, p.reviews));
        if prior.is_some() && (!(1..=LIMIT).contains(&size) || count > size) {
            return Err(StorageError::Storage);
        }
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(WALL))?;
        stream.set_write_timeout(Some(WALL))?;
        stream.write_all(VERSION)?;
        stream.write_all(self.collection.as_bytes())?;
        stream.write_all(&info.len().to_le_bytes())?;
        stream.write_all(&size.to_le_bytes())?;
        stream.write_all(&count.to_le_bytes())?;
        transfer(&mut File::open(archive)?, &mut stream, info.len())?;
        if let Some(path) = prior {
            transfer(&mut File::open(path)?, &mut stream, size)?;
        }
        stream.shutdown(Shutdown::Write)?;
        let mut file = tempfile::Builder::new()
            .prefix(STAGE)
            .tempfile_in(dir)?;
        let reviews = receive(&mut stream, file.as_file_mut())?;
        file.as_file().sync_all()?;
        Ok(StagedUpload {
            plan: self,
            dir: dir.to_owned(),
            file,
            reviews,
        })
    }
}

fn job(input: &mut impl Read) -> Result<i64, StorageError> {
    let mut version = [0; 4];
    input.read_exact(&mut version)?;
    if &version != VERSION {
        return Err(StorageError::Storage);
    }
    let mut id = [0; ID_BYTES];
    input.read_exact(&mut id)?;
    let id = std::str::from_utf8(&id).map_err(|_| StorageError::Storage)?;
    let archive = number(input)?;
    let previous = number(input)?;
    let reviews = number(input)?;
    if reviews > previous || previous > LIMIT || archive > LIMIT {
        return Err(StorageError::Storage);
    }
    transfer(input, &mut File::create_new("archive")?, archive)?;
    if previous != 0 {
        transfer(input, &mut File::create_new("previous")?, previous)?;
    }
    end(input)?;
    fs::create_dir("scratch")?;
    File::create_new("result")?;
    process_input(BUDGET, (previous != 0).then_some(reviews), id)
}

fn respond(output: &mut impl Write) -> Result<(), StorageError> {
    let count = match job(&mut io::stdin().lock()) {
        Ok(count) => count,
        Err(error) => {
            let code = match error {
                StorageError::InvalidExport => INVALID,
                StorageError::InsufficientSpace => FULL,
                StorageError::PayloadTooLarge => OVERSIZE,
                _ => 1,
            };
            output.write_all(&[code])?;
            return Ok(());
        }
    };
    let mut file = File::open("result")?;
    let size = file.metadata()?.len();
    output.write_all(&[0])?;
    output.write_all(&count.to_le_bytes())?;
    output.write_all(&size.to_le_bytes())?;
    transfer(&mut file, output, size)
}

pub(super) fn run() -> ExitCode {
    let mut output = io::BufWriter::new(io::stdout().lock());
    if respond(&mut output).is_ok() && output.flush().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(count: u64, size: u64, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0];
        bytes.extend(count.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend(data);
        bytes
    }

    #[test]
    fn accept_only_a_single_complete_bounded_result() {
        let mut file = Vec::new();
        assert_eq!(receive(&mut &frame(2, 3, b"abc")[..], &mut file), Ok(2));
        assert_eq!(file.as_slice(), b"abc");
        for bad in [
            vec![],
            vec![99],
            frame(0, 0, b""),
            frame(0, LIMIT + 1, b"x"),
            frame(4, 3, b"abc"),
            frame(1, 3, b"ab"),
            frame(1, 3, b"abcd"),
        ] {
            assert_eq!(
                receive(&mut bad.as_slice(), &mut Vec::new()),
                Err(StorageError::Storage)
            );
        }
    }

    #[test]
    fn errors_and_invalid_requests_never_stage_a_file() {
        for (code, error) in [
            (INVALID, StorageError::InvalidExport),
            (OVERSIZE, StorageError::PayloadTooLarge),
            (FULL, StorageError::InsufficientSpace),
        ] {
            let mut output = Vec::new();
            assert_eq!(receive(&mut &[code][..], &mut output), Err(error));
            assert!(output.is_empty());
        }
        assert_eq!(job(&mut &b"AQ00"[..]), Err(StorageError::Storage));
        let mut request = VERSION.to_vec();
        request.extend([b'0'; ID_BYTES]);
        request.extend((LIMIT + 1).to_le_bytes());
        request.extend([0; 16]);
        assert_eq!(job(&mut request.as_slice()), Err(StorageError::Storage));
    }
}
