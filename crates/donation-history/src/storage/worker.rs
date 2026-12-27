//! Only the child opens an upload as ZIP, zstd or SQLite. Its host access is
//! limited to the inputs and a bounded output, via mounts or a local socket.

#[cfg(target_os = "linux")]
mod socket;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use super::{StagedUpload, StorageError, UploadPlan};
use crate::archive::{MAX_ARCHIVE, unpack};
use crate::sqlite::{STAGE, stage_campaign};
use crate::{HistorySource, MergeError, SqliteHistoryError, UploadBudget};

const INVALID: u8 = 20;
const FULL: u8 = 21;
const OVERSIZE: u8 = 22;
/// A worker's limits. At the size limits, about 5 million reviews, merging an
/// upload into the stored history took 7.4 seconds on a Ryzen 3 8300GE and 24
/// seconds on a slower machine; these leave room beyond both. Keep the NixOS
/// worker unit's limits in step.
const WORKER_WALL_SECONDS: u64 = 90;
const WORKER_CPU_SECONDS: u64 = 60;
const WALL: Duration = Duration::from_secs(WORKER_WALL_SECONDS);
const MAX_FILE: u64 = 1 << 30;
const ID_BYTES: usize = 36;

/// Supply the absolute path of a static ankiquest-donation-worker installed
/// alongside prlimit and bwrap. The directory must be trusted, immutable and
/// separate from the store. No fallback to in-process parsing.
pub struct ArchiveWorker {
    executable: PathBuf,
}

impl ArchiveWorker {
    pub fn new(executable: PathBuf) -> Self {
        Self { executable }
    }

    fn command(
        &self,
        archive: &Path,
        output: &Path,
        previous: Option<&Path>,
        budget: UploadBudget,
    ) -> Command {
        let mut command = Command::new(self.executable.with_file_name("prlimit"));
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .args([
                "--as=536870912",
                format!("--cpu={WORKER_CPU_SECONDS}").as_str(),
                "--nofile=64",
                "--nproc=64",
                "--core=0",
            ])
            .arg(format!("--fsize={}", budget.snapshot.max(budget.output)))
            .arg("--")
            .arg(self.executable.with_file_name("bwrap"))
            .args([
                "--unshare-user",
                "--unshare-ipc",
                "--unshare-pid",
                "--unshare-net",
                "--unshare-uts",
                "--disable-userns",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
                "--ro-bind",
            ])
            .arg(&self.executable)
            .args(["/worker", "--ro-bind"])
            .arg(archive)
            .args(["/archive", "--bind"])
            .arg(output)
            .args(["/result", "--size"])
            .arg(budget.snapshot.to_string())
            .args(["--tmpfs", "/scratch"]);
        if let Some(path) = previous {
            command.arg("--ro-bind").arg(path).arg("/previous");
        }
        command
            .args(["--remount-ro", "/", "--chdir", "/", "--", "/worker"])
            .arg(budget.archive.to_string())
            .arg(budget.snapshot.to_string())
            .arg(budget.output.to_string());
        command
    }
}

impl UploadPlan {
    /// Stage off-lock. Use private, absolute server paths and keep the upload
    /// immutable until return. The caller owns its removal and reserves the
    /// upload, tmpfs snapshot and staged output before launching a worker.
    pub fn stage_isolated(
        self,
        dir: &Path,
        archive: &Path,
        budget: UploadBudget,
        worker: &ArchiveWorker,
    ) -> Result<StagedUpload, StorageError> {
        if !cfg!(target_os = "linux")
            || !worker.executable.is_absolute()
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
        if info.len() > budget.archive.min(MAX_ARCHIVE) || budget.snapshot == 0 {
            return Err(StorageError::PayloadTooLarge);
        }
        if budget.snapshot > MAX_FILE || !(1..=MAX_FILE).contains(&budget.output) {
            return Err(StorageError::InsufficientSpace);
        }
        let previous = self.previous_path(dir)?;
        let file = tempfile::Builder::new().prefix(STAGE).tempfile_in(dir)?;
        let mut command = worker.command(archive, file.path(), previous.as_deref(), budget);
        let count = self
            .previous
            .as_ref()
            .map_or_else(|| "-".to_owned(), |old| old.reviews.to_string());
        let mut child = command.arg(count).spawn()?;
        let reviews = match supervise(&mut child, &self.collection) {
            Ok(reviews) => reviews,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let size = file.as_file().metadata()?.len();
        if size == 0 || size > budget.output || reviews < 0 || reviews as u64 > size {
            return Err(StorageError::Storage);
        }
        file.as_file().sync_all()?;
        Ok(StagedUpload {
            plan: self,
            dir: dir.to_owned(),
            file,
            reviews,
        })
    }
}

fn supervise(child: &mut Child, id: &str) -> Result<i64, StorageError> {
    let start = Instant::now();
    // The fixed-size ID fits in an empty pipe. Keep it out of process lists.
    child
        .stdin
        .take()
        .ok_or(StorageError::Storage)?
        .write_all(id.as_bytes())?;
    loop {
        if start.elapsed() >= WALL {
            return Err(StorageError::Storage);
        }
        if let Some(status) = child.try_wait()? {
            match status.code() {
                Some(0) => break,
                Some(code) if code == i32::from(INVALID) => {
                    return Err(StorageError::InvalidExport);
                }
                Some(code) if code == i32::from(OVERSIZE) => {
                    return Err(StorageError::PayloadTooLarge);
                }
                Some(code) if code == i32::from(FULL) => {
                    return Err(StorageError::InsufficientSpace);
                }
                _ => return Err(StorageError::Storage),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // A worker that floods the pipe times out above. Never collect its logs.
    let mut pipe = child.stdout.take().ok_or(StorageError::Storage)?;
    let mut count = [0; 8];
    pipe.read_exact(&mut count)?;
    if pipe.read(&mut [0])? != 0 {
        return Err(StorageError::Storage);
    }
    Ok(i64::from_le_bytes(count))
}

fn process_archive() -> Result<i64, StorageError> {
    let mut args = std::env::args().skip(1);
    let mut limit = || {
        args.next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(StorageError::Storage)
    };
    let budget = UploadBudget {
        archive: limit()?,
        snapshot: limit()?,
        output: limit()?,
    };
    let prior = args.next().ok_or(StorageError::Storage)?;
    let previous = match prior.as_str() {
        "-" => None,
        value => Some(value.parse::<u64>().map_err(|_| StorageError::Storage)?),
    };
    let mut id = [0; ID_BYTES];
    io::stdin().read_exact(&mut id)?;
    let id = std::str::from_utf8(&id).map_err(|_| StorageError::Storage)?;
    process_input(budget, previous, id)
}

fn process_input(
    budget: UploadBudget,
    previous: Option<u64>,
    id: &str,
) -> Result<i64, StorageError> {
    let mut snapshot = tempfile::Builder::new().tempfile_in("scratch")?;
    unpack(File::open("archive")?, snapshot.as_file_mut(), budget)?;
    snapshot.as_file_mut().flush()?;
    let summary = stage_campaign(
        previous.map(|_| Path::new("previous")),
        snapshot.path(),
        id,
        Path::new("result"),
        budget.output,
    )
    .map_err(|error| match error {
        SqliteHistoryError::Merge(MergeError::Read {
            source: HistorySource::Incoming,
            ..
        })
        | SqliteHistoryError::Sql(_) => StorageError::InvalidExport,
        other => other.into(),
    })?;
    let carried = summary.previous_only + summary.shared;
    if carried != previous.unwrap_or_default() {
        return Err(StorageError::Storage);
    }
    i64::try_from(carried + summary.incoming_only).map_err(|_| StorageError::Storage)
}

/// Entry point for the sandbox executable. The supervisor never opens the
/// staged database. The socket mode also streams the result back.
#[doc(hidden)]
pub fn run_worker() -> ExitCode {
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("--socket") {
        return socket::run();
    }
    match process_archive() {
        Ok(reviews) if io::stdout().write_all(&reviews.to_le_bytes()).is_ok() => ExitCode::SUCCESS,
        Err(StorageError::InvalidExport) => ExitCode::from(INVALID),
        Err(StorageError::InsufficientSpace) => ExitCode::from(FULL),
        Err(StorageError::PayloadTooLarge) => ExitCode::from(OVERSIZE),
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_limits_and_mounts() {
        let worker = ArchiveWorker::new("/trusted/worker".into());
        let budget = UploadBudget {
            archive: 500,
            snapshot: 4000,
            output: 3000,
        };
        let command = worker.command(
            Path::new("/private/input"),
            Path::new("/private/output"),
            Some(Path::new("/private/1")),
            budget,
        );
        let launcher = Path::new(command.get_program());
        assert_eq!(launcher, Path::new("/trusted/prlimit"));
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let cpu = format!("--cpu={WORKER_CPU_SECONDS}");
        for required in [
            cpu.as_str(),
            "--as=536870912",
            "--core=0",
            "--nofile=64",
            "--nproc=64",
            "--fsize=4000",
            "--unshare-user",
            "--unshare-net",
            "--unshare-pid",
            "--disable-userns",
            "--die-with-parent",
        ] {
            assert!(args.contains(&required));
        }
        let mounts: Vec<_> = args
            .windows(3)
            .filter(|s| matches!(s[0], "--bind" | "--ro-bind"))
            .map(|s| [s[0], s[1], s[2]])
            .collect();
        assert_eq!(
            mounts,
            [
                ["--ro-bind", "/trusted/worker", "/worker"],
                ["--ro-bind", "/private/input", "/archive"],
                ["--bind", "/private/output", "/result"],
                ["--ro-bind", "/private/1", "/previous"],
            ]
        );
        assert!(
            args.windows(4)
                .any(|w| w == ["--size", "4000", "--tmpfs", "/scratch"])
        );
    }
}
