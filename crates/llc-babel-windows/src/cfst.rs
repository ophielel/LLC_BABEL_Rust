use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString, c_void};
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::core::PCWSTR;

const DEFAULT_TEST_URL: &str = "https://cf.xiu2.xyz/url";
const OUTPUT_FILE_NAME: &str = "result_cf.csv";
const MAX_OUTPUT_MESSAGE_BYTES: usize = 4096;
const MAX_CFST_EXECUTABLE_BYTES: u64 = 64 * 1024 * 1024;
const EXPECTED_CFST_SHA256: [u8; 32] = [
    0xf8, 0xb3, 0x8b, 0xbc, 0x26, 0x5e, 0x89, 0x06, 0xd0, 0xf8, 0x54, 0x9c, 0x84, 0xcc, 0x70, 0x65,
    0x3d, 0x8d, 0x79, 0x83, 0x19, 0xdb, 0x63, 0x79, 0x0f, 0xc5, 0x7d, 0x01, 0x82, 0x16, 0x70, 0x2a,
];

#[derive(Clone, Debug, PartialEq)]
pub struct CfstResult {
    pub ip: String,
    pub average_latency_ms: f64,
    pub download_megabytes_per_second: f64,
    pub loss_rate: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CfstProgress {
    pub current: u32,
    pub total: u32,
    pub message: String,
}

impl CfstProgress {
    #[must_use]
    pub fn percent(&self) -> f64 {
        (f64::from(self.current) * 100.0 / f64::from(self.total)).clamp(0.0, 100.0)
    }
}

#[derive(Debug, Error)]
pub enum CfstError {
    #[error("CFST I/O operation failed")]
    Io(#[from] std::io::Error),
    #[error("CFST process setup failed")]
    Windows(#[from] windows::core::Error),
    #[error("CFST operation was canceled")]
    Canceled,
    #[error("CFST exited unsuccessfully")]
    UnsuccessfulExit,
    #[error("CFST output reader failed")]
    OutputTask,
    #[error("failed to parse CFST CSV")]
    Csv(#[from] csv::Error),
    #[error("CFST returned an invalid public IPv4 result")]
    InvalidResult,
    #[error("bundled CFST executable integrity check failed")]
    Integrity,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CfstEvent {
    Log(String),
    Progress(CfstProgress),
}

#[derive(Clone, Debug)]
pub struct CfstRunner {
    directory: PathBuf,
    executable: PathBuf,
    test_url: String,
}

impl CfstRunner {
    #[must_use]
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        let executable = directory.join("cfst.exe");
        Self {
            directory,
            executable,
            test_url: DEFAULT_TEST_URL.to_owned(),
        }
    }

    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Runs the bundled CFST process without invoking a command shell.
    ///
    /// # Errors
    ///
    /// Returns a typed error when process setup, execution, output collection,
    /// cancellation, or CSV parsing fails.
    pub async fn run_cloudflare(
        &self,
        events: Option<mpsc::Sender<CfstEvent>>,
        cancel: &CancellationToken,
    ) -> Result<Option<CfstResult>, CfstError> {
        if cancel.is_cancelled() {
            return Err(CfstError::Canceled);
        }
        if !self.executable.is_file() {
            return Err(
                std::io::Error::new(std::io::ErrorKind::NotFound, "cfst.exe is missing").into(),
            );
        }
        Box::pin(verify_executable(&self.executable)).await?;

        let output_file = self.directory.join(OUTPUT_FILE_NAME);
        match tokio::fs::remove_file(&output_file).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        emit(
            events.as_ref(),
            CfstEvent::Log("正在执行 CloudflareSpeedTest…".to_owned()),
        );
        let mut command = Command::new(&self.executable);
        command
            .args(build_cloudflare_arguments(
                &self.test_url,
                output_file.as_os_str(),
            ))
            .current_dir(&self.directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let job = KillOnCloseJob::assign(&child)?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"\n").await;
        }
        let stdout_task = child
            .stdout
            .take()
            .map(|stream| tokio::spawn(read_output(stream, events.clone())));
        let stderr_task = child
            .stderr
            .take()
            .map(|stream| tokio::spawn(read_output(stream, events.clone())));

        let status = tokio::select! {
            status = child.wait() => status?,
            () = cancel.cancelled() => {
                drop(job);
                let _ = child.kill().await;
                await_output(stdout_task).await?;
                await_output(stderr_task).await?;
                return Err(CfstError::Canceled);
            }
        };
        drop(job);
        await_output(stdout_task).await?;
        await_output(stderr_task).await?;

        if !status.success() {
            return Err(CfstError::UnsuccessfulExit);
        }
        let file = match tokio::fs::File::open(&output_file).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let bytes = read_limited(file, 1024 * 1024).await?;
        parse_first_result(bytes.as_slice())
    }
}

async fn verify_executable(path: &Path) -> Result<(), CfstError> {
    let metadata = tokio::fs::metadata(path).await?;
    if metadata.len() == 0 || metadata.len() > MAX_CFST_EXECUTABLE_BYTES {
        return Err(CfstError::Integrity);
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let count = file.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        hasher.update(&chunk[..count]);
    }
    if hasher.finalize().as_slice() != EXPECTED_CFST_SHA256 {
        return Err(CfstError::Integrity);
    }
    Ok(())
}

async fn await_output(
    task: Option<JoinHandle<Result<(), std::io::Error>>>,
) -> Result<(), CfstError> {
    let Some(task) = task else {
        return Ok(());
    };
    task.await.map_err(|_| CfstError::OutputTask)??;
    Ok(())
}

async fn read_output(
    mut stream: impl AsyncRead + Unpin,
    events: Option<mpsc::Sender<CfstEvent>>,
) -> Result<(), std::io::Error> {
    let mut chunk = [0_u8; 256];
    let mut message = Vec::new();
    loop {
        let count = stream.read(&mut chunk).await?;
        if count == 0 {
            flush_message(&mut message, events.as_ref());
            return Ok(());
        }
        for byte in &chunk[..count] {
            if matches!(byte, b'\r' | b'\n') {
                flush_message(&mut message, events.as_ref());
            } else if message.len() < MAX_OUTPUT_MESSAGE_BYTES {
                message.push(*byte);
            }
        }
        if let Some(progress) = parse_progress(&String::from_utf8_lossy(&message)) {
            emit(events.as_ref(), CfstEvent::Progress(progress));
        }
    }
}

fn flush_message(message: &mut Vec<u8>, events: Option<&mpsc::Sender<CfstEvent>>) {
    if message.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(message).trim().to_owned();
    message.clear();
    if text.is_empty() {
        return;
    }
    if let Some(progress) = parse_progress(&text) {
        emit(events, CfstEvent::Progress(progress));
    } else {
        emit(events, CfstEvent::Log(text));
    }
}

fn emit(events: Option<&mpsc::Sender<CfstEvent>>, event: CfstEvent) {
    if let Some(events) = events {
        let _ = events.try_send(event);
    }
}

async fn read_limited(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let mut bytes = Vec::new();
    (&mut reader)
        .take(u64::try_from(limit).unwrap_or(u64::MAX) + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "CFST result is too large",
        ));
    }
    Ok(bytes)
}

struct KillOnCloseJob(usize);

impl KillOnCloseJob {
    fn assign(child: &tokio::process::Child) -> Result<Self, CfstError> {
        // SAFETY: all pointers reference initialized values for the duration of
        // each Win32 call. The process handle belongs to the live child and is
        // not closed here. The returned job handle is owned by `Self`.
        unsafe {
            let handle = CreateJobObjectW(None, PCWSTR::null())?;
            let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_result = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const information).cast::<c_void>(),
                u32::try_from(std::mem::size_of_val(&information)).unwrap_or(u32::MAX),
            );
            if let Err(error) = set_result {
                let _ = CloseHandle(handle);
                return Err(error.into());
            }
            let process_handle = HANDLE(
                child
                    .raw_handle()
                    .ok_or_else(|| std::io::Error::other("CFST process handle is unavailable"))?,
            );
            if let Err(error) = AssignProcessToJobObject(handle, process_handle) {
                let _ = CloseHandle(handle);
                return Err(error.into());
            }
            Ok(Self(handle.0 as usize))
        }
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned job handle and this is its only close.
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut c_void));
        }
    }
}

#[must_use]
pub fn build_cloudflare_arguments(test_url: &str, output_file: &OsStr) -> Vec<OsString> {
    [
        OsString::from("-f"),
        OsString::from("ip.txt"),
        OsString::from("-url"),
        OsString::from(test_url),
        OsString::from("-t"),
        OsString::from("2"),
        OsString::from("-dn"),
        OsString::from("25"),
        OsString::from("-dt"),
        OsString::from("5"),
        OsString::from("-p"),
        OsString::from("0"),
        OsString::from("-o"),
        output_file.to_os_string(),
    ]
    .into()
}

#[must_use]
pub fn parse_progress(message: &str) -> Option<CfstProgress> {
    let bytes = message.as_bytes();
    let mut parsed = None;
    for slash in bytes
        .iter()
        .enumerate()
        .filter_map(|(index, byte)| (*byte == b'/').then_some(index))
    {
        let mut left_end = slash;
        while left_end > 0 && bytes[left_end - 1].is_ascii_whitespace() {
            left_end -= 1;
        }
        let mut left_start = left_end;
        while left_start > 0 && bytes[left_start - 1].is_ascii_digit() {
            left_start -= 1;
        }
        let mut right_start = slash + 1;
        while right_start < bytes.len() && bytes[right_start].is_ascii_whitespace() {
            right_start += 1;
        }
        let mut right_end = right_start;
        while right_end < bytes.len() && bytes[right_end].is_ascii_digit() {
            right_end += 1;
        }
        if left_start == left_end || right_start == right_end {
            continue;
        }
        let current = message[left_start..left_end].parse::<u32>().ok()?;
        let total = message[right_start..right_end].parse::<u32>().ok()?;
        if total == 0 {
            continue;
        }
        parsed = Some(CfstProgress {
            current,
            total,
            message: message.to_owned(),
        });
    }
    parsed
}

/// Parses the first data row from a CFST result file.
///
/// # Errors
///
/// Returns [`CfstError::Csv`] when the CSV stream is malformed.
pub fn parse_first_result(reader: impl Read) -> Result<Option<CfstResult>, CfstError> {
    let mut csv = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(reader);
    let Some(record) = csv.records().next() else {
        return Ok(None);
    };
    let record = record?;
    if record.len() < 6 {
        return Ok(None);
    }
    let ip = record[0]
        .trim()
        .parse::<Ipv4Addr>()
        .map_err(|_| CfstError::InvalidResult)?;
    if !llc_babel_core::dns::is_public_ipv4(ip) {
        return Err(CfstError::InvalidResult);
    }
    Ok(Some(CfstResult {
        ip: ip.to_string(),
        loss_rate: parse_number(&record[3]),
        average_latency_ms: parse_number(&record[4]),
        download_megabytes_per_second: parse_number(&record[5]),
    }))
}

fn parse_number(value: &str) -> f64 {
    value.trim().parse().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::KillOnCloseJob;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::process::Command;

    #[tokio::test]
    async fn closing_the_job_terminates_the_running_process() {
        let mut child = Command::new("ping.exe")
            .args(["127.0.0.1", "-n", "30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let job = KillOnCloseJob::assign(&child).unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(child.try_wait().unwrap().is_none());

        drop(job);
        tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .expect("job close should terminate its process")
            .unwrap();
    }
}
