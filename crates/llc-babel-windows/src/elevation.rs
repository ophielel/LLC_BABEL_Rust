use crate::atomic_hosts::{
    AtomicHostsError, AtomicHostsWriter, HostsWriteOutcome, default_hosts_path,
};
use llc_babel_core::domain::{HostMapping, ManagedTarget, MappingError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, c_void};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, WaitForSingleObject};
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::core::{PCWSTR, w};

const HELPER_COMMAND: &str = "--llc-babel-write-hosts";
const SCHEMA_VERSION: u8 = 1;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESULT_BYTES: usize = 64 * 1024;
const INFINITE: u32 = u32::MAX;
const ERROR_CANCELLED_HRESULT: i32 = 0x8007_04c7_u32.cast_signed();
const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostsOperation {
    Update,
    Restore,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedHostsRequest {
    pub operation: HostsOperation,
    pub mappings: Vec<HostMapping>,
}

#[derive(Debug, thiserror::Error)]
pub enum ElevationError {
    #[error("elevated hosts I/O failed")]
    Io(#[from] io::Error),
    #[error("elevated hosts JSON is invalid")]
    Json(#[from] serde_json::Error),
    #[error("elevated hosts mapping is invalid")]
    Mapping(#[from] MappingError),
    #[error("elevated hosts request is invalid")]
    InvalidRequest,
    #[error("elevated hosts request digest does not match")]
    DigestMismatch,
    #[error("administrator authorization was canceled")]
    AuthorizationCanceled,
    #[error("administrator helper failed")]
    HelperFailed,
    #[error("Windows elevation API failed")]
    Windows(#[from] windows::core::Error),
    #[error("atomic hosts operation failed")]
    Hosts(#[from] AtomicHostsError),
    #[error("background elevation waiter failed")]
    WaitTask,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HostsEntry {
    tag: String,
    domain: String,
    ip: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RequestPayload {
    schema_version: u8,
    operation: HostsOperation,
    mappings: Vec<HostsEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RequestEnvelope {
    payload: RequestPayload,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HelperResult {
    success: bool,
    changed: bool,
    backup_path: Option<PathBuf>,
    error: Option<String>,
}

/// Produces a versioned, digest-bound helper request from validated mappings.
///
/// # Errors
///
/// Returns an error if the request shape is inconsistent or cannot be encoded.
pub fn create_request_json(
    operation: HostsOperation,
    mappings: &[HostMapping],
) -> Result<String, ElevationError> {
    if mappings.len() > 5
        || (operation == HostsOperation::Restore && !mappings.is_empty())
        || mappings
            .iter()
            .any(|mapping| !mapping_has_public_ipv4(mapping))
    {
        return Err(ElevationError::InvalidRequest);
    }
    let payload = RequestPayload {
        schema_version: SCHEMA_VERSION,
        operation,
        mappings: mappings
            .iter()
            .map(|mapping| HostsEntry {
                tag: mapping.target().tag().to_owned(),
                domain: mapping.domain_name().to_owned(),
                ip: mapping.ip().to_string(),
            })
            .collect(),
    };
    let digest = digest_payload(&payload)?;
    serde_json::to_string(&RequestEnvelope {
        payload,
        sha256: digest,
    })
    .map_err(Into::into)
}

/// Validates request size, digest, schema, operation shape, and every mapping.
///
/// # Errors
///
/// Returns a typed validation error for all untrusted helper input failures.
pub fn validate_request_json(bytes: &[u8]) -> Result<ValidatedHostsRequest, ElevationError> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(ElevationError::InvalidRequest);
    }
    let envelope: RequestEnvelope = serde_json::from_slice(bytes)?;
    let expected = digest_payload(&envelope.payload)?;
    if !constant_time_eq(expected.as_bytes(), envelope.sha256.as_bytes()) {
        return Err(ElevationError::DigestMismatch);
    }
    if envelope.payload.schema_version != SCHEMA_VERSION
        || envelope.payload.mappings.len() > 5
        || (envelope.payload.operation == HostsOperation::Restore
            && !envelope.payload.mappings.is_empty())
    {
        return Err(ElevationError::InvalidRequest);
    }

    let mappings = envelope
        .payload
        .mappings
        .into_iter()
        .map(|entry| {
            let target = ManagedTarget::from_tag(&entry.tag)?;
            HostMapping::parse(target, &entry.domain, &entry.ip)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if mappings
        .iter()
        .any(|mapping| !mapping_has_public_ipv4(mapping))
    {
        return Err(ElevationError::InvalidRequest);
    }
    Ok(ValidatedHostsRequest {
        operation: envelope.payload.operation,
        mappings,
    })
}

#[must_use]
pub fn is_helper_invocation(args: &[String]) -> bool {
    args.len() == 2 && args[0] == HELPER_COMMAND
}

/// Executes one validated helper request against only the default system hosts.
///
/// # Errors
///
/// Returns an error when the invocation or request path is invalid, the request
/// cannot be verified, or the atomic system hosts operation fails.
pub fn run_helper(args: &[String]) -> Result<(), ElevationError> {
    if !is_helper_invocation(args) {
        return Err(ElevationError::InvalidRequest);
    }
    let request_path = validate_helper_path(Path::new(&args[1]))?;
    let bytes = read_bounded(&request_path, MAX_REQUEST_BYTES)?;
    let request = validate_request_json(&bytes)?;
    let hosts_path = default_hosts_path().ok_or(ElevationError::InvalidRequest)?;
    let writer = AtomicHostsWriter::new(hosts_path);
    if !writer.is_default_system_hosts() {
        return Err(ElevationError::InvalidRequest);
    }
    let outcome = match request.operation {
        HostsOperation::Update => writer.update(&request.mappings)?,
        HostsOperation::Restore => HostsWriteOutcome {
            changed: true,
            backup_path: Some(writer.restore_backup()?),
        },
    };
    write_helper_result(
        &result_path(&request_path),
        &HelperResult {
            success: true,
            changed: outcome.changed,
            backup_path: outcome.backup_path,
            error: None,
        },
    )
}

/// Runs helper mode and writes a bounded failure result for legitimate request
/// paths so the non-elevated UI can report a safe summary.
#[must_use]
pub fn helper_exit_code(args: &[String]) -> i32 {
    if !is_helper_invocation(args) {
        return 2;
    }
    if run_helper(args).is_ok() {
        return 0;
    }
    if let Ok(path) = validate_helper_path(Path::new(&args[1])) {
        let _ = write_helper_result(
            &result_path(&path),
            &HelperResult {
                success: false,
                changed: false,
                backup_path: None,
                error: Some("管理员 hosts 操作失败。".to_owned()),
            },
        );
    }
    1
}

#[derive(Clone, Debug)]
pub struct ElevatedHostsWriter {
    writer: AtomicHostsWriter,
}

impl ElevatedHostsWriter {
    #[must_use]
    pub fn new(writer: AtomicHostsWriter) -> Self {
        Self { writer }
    }

    /// Applies mappings directly for test paths, or through UAC for system hosts.
    ///
    /// # Errors
    ///
    /// Returns a typed direct-write, request, UAC, helper, or result error.
    pub async fn update(
        &self,
        mappings: &[HostMapping],
    ) -> Result<HostsWriteOutcome, ElevationError> {
        if self.writer.is_default_system_hosts() && !current_process_is_elevated()? {
            run_elevated(HostsOperation::Update, mappings).await
        } else {
            self.writer.update(mappings).map_err(Into::into)
        }
    }

    /// Restores directly for test paths, or through UAC for system hosts.
    ///
    /// # Errors
    ///
    /// Returns a typed direct-write, request, UAC, helper, or result error.
    pub async fn restore(&self) -> Result<HostsWriteOutcome, ElevationError> {
        if self.writer.is_default_system_hosts() && !current_process_is_elevated()? {
            run_elevated(HostsOperation::Restore, &[]).await
        } else {
            Ok(HostsWriteOutcome {
                changed: true,
                backup_path: Some(self.writer.restore_backup()?),
            })
        }
    }
}

async fn run_elevated(
    operation: HostsOperation,
    mappings: &[HostMapping],
) -> Result<HostsWriteOutcome, ElevationError> {
    let directory = request_directory();
    fs::create_dir_all(&directory)?;
    let request_path = unique_request_path(&directory)?;
    let result_path = result_path(&request_path);
    let json = create_request_json(operation, mappings)?;
    write_new_synced(&request_path, json.as_bytes())?;

    let result = async {
        let process_handle = start_elevated_helper(&request_path)?;
        wait_for_process(process_handle).await?;
        let result_bytes = read_bounded(&result_path, MAX_RESULT_BYTES)?;
        let helper_result: HelperResult = serde_json::from_slice(&result_bytes)?;
        if !helper_result.success {
            return Err(ElevationError::HelperFailed);
        }
        Ok(HostsWriteOutcome {
            changed: helper_result.changed,
            backup_path: helper_result.backup_path,
        })
    }
    .await;
    let _ = fs::remove_file(&request_path);
    let _ = fs::remove_file(&result_path);
    result
}

fn start_elevated_helper(request_path: &Path) -> Result<usize, ElevationError> {
    let executable = std::env::current_exe()?;
    let directory = executable.parent().ok_or(ElevationError::InvalidRequest)?;
    let parameters = format!(
        "{} {}",
        quote_windows_argument(HELPER_COMMAND),
        quote_windows_argument(&request_path.as_os_str().to_string_lossy())
    );
    let executable = wide(executable.as_os_str())?;
    let directory = wide(directory.as_os_str())?;
    let parameters = wide(OsStr::new(&parameters))?;
    let mut information = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).unwrap_or(u32::MAX),
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(executable.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        nShow: 0,
        ..Default::default()
    };
    // SAFETY: all string buffers are NUL terminated and live through the call;
    // the initialized structure size matches this architecture. On success the
    // returned process handle is owned and closed by `wait_for_process`.
    unsafe {
        ShellExecuteExW(&raw mut information).map_err(|error| {
            if error.code().0 == ERROR_CANCELLED_HRESULT {
                ElevationError::AuthorizationCanceled
            } else {
                ElevationError::Windows(error)
            }
        })?;
    }
    if information.hProcess.is_invalid() {
        return Err(ElevationError::HelperFailed);
    }
    Ok(information.hProcess.0 as usize)
}

async fn wait_for_process(raw: usize) -> Result<(), ElevationError> {
    tokio::task::spawn_blocking(move || {
        let handle = HANDLE(raw as *mut c_void);
        // SAFETY: the handle came from ShellExecuteExW with
        // SEE_MASK_NOCLOSEPROCESS and this closure is its sole owner.
        let wait = unsafe { WaitForSingleObject(handle, INFINITE) };
        // SAFETY: this is the single close for the owned process handle.
        unsafe {
            let _ = CloseHandle(handle);
        }
        if wait == WAIT_FAILED {
            Err(ElevationError::HelperFailed)
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|_| ElevationError::WaitTask)?
}

fn current_process_is_elevated() -> Result<bool, ElevationError> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a valid output location; on success it becomes an
    // owned handle and is closed exactly once below.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token)?;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0_u32;
    // SAFETY: the token is live and the output buffer matches TOKEN_ELEVATION.
    let query = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast::<c_void>()),
            u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(u32::MAX),
            &raw mut returned,
        )
    };
    // SAFETY: `token` is the owned handle returned by OpenProcessToken.
    unsafe {
        let _ = CloseHandle(token);
    }
    query?;
    Ok(elevation.TokenIsElevated != 0)
}

fn digest_payload(payload: &RequestPayload) -> Result<String, serde_json::Error> {
    let bytes = serde_json::to_vec(payload)?;
    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(encoded)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

fn mapping_has_public_ipv4(mapping: &HostMapping) -> bool {
    matches!(mapping.ip(), IpAddr::V4(ip) if llc_babel_core::dns::is_public_ipv4(ip))
}

fn request_directory() -> PathBuf {
    std::env::temp_dir()
        .join("LLC_BABEL")
        .join("hosts-write-requests")
}

fn unique_request_path(directory: &Path) -> Result<PathBuf, io::Error> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let mut name = String::with_capacity(32 + 5);
    for byte in random {
        name.push(char::from(HEX[usize::from(byte >> 4)]));
        name.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    name.push_str(".json");
    Ok(directory.join(name))
}

fn validate_helper_path(path: &Path) -> Result<PathBuf, ElevationError> {
    let expected_directory = fs::canonicalize(request_directory())?;
    let canonical = fs::canonicalize(path)?;
    if canonical.parent() != Some(expected_directory.as_path())
        || canonical.extension() != Some(OsStr::new("json"))
    {
        return Err(ElevationError::InvalidRequest);
    }
    Ok(canonical)
}

fn result_path(request_path: &Path) -> PathBuf {
    let mut value = request_path.as_os_str().to_os_string();
    value.push(".result.json");
    PathBuf::from(value)
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, ElevationError> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > u64::try_from(limit).unwrap_or(u64::MAX) {
        return Err(ElevationError::InvalidRequest);
    }
    let bytes = fs::read(path)?;
    if bytes.len() > limit {
        return Err(ElevationError::InvalidRequest);
    }
    Ok(bytes)
}

fn write_helper_result(path: &Path, result: &HelperResult) -> Result<(), ElevationError> {
    let bytes = serde_json::to_vec(result)?;
    if bytes.len() > MAX_RESULT_BYTES {
        return Err(ElevationError::InvalidRequest);
    }
    write_new_synced(path, &bytes).map_err(Into::into)
}

fn write_new_synced(path: &Path, bytes: &[u8]) -> Result<(), io::Error> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()
}

fn wide(value: &OsStr) -> Result<Vec<u16>, io::Error> {
    let mut wide = value.encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows string contains an embedded NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn quote_windows_argument(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut slashes = 0;
    for character in value.chars() {
        if character == '\\' {
            slashes += 1;
        } else if character == '"' {
            quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
            quoted.push('"');
            slashes = 0;
        } else {
            quoted.extend(std::iter::repeat_n('\\', slashes));
            quoted.push(character);
            slashes = 0;
        }
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}
