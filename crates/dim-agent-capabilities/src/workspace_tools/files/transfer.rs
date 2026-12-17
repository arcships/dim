use super::{
    Access, FileToolBoundary, FsHost, FsHostError, NotRegular, PathError, Target, TargetError,
    WorkspaceFs, cancelled, env_not_allowed_result, env_offline_result, expand_tilde, failed,
    field, hex, invalid_input, lexical, resolve_path, succeeded, windows_path,
};
use crate::environment::{MountTarget, ResolvedSessionEnv};
use crate::file_storage::{Bytes, CHUNK_LIMIT, FileError, WorkspaceBoundary};
use crate::host::HostError;
use dim_agent_types::{JsonObject, ToolEffect, ToolResult};
use rutis::host::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

pub const TRANSFER_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const TRANSFER_CHUNK_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferIfExists {
    #[default]
    Fail,
    Overwrite,
    Reconcile,
}

impl TransferIfExists {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Overwrite => "overwrite",
            Self::Reconcile => "reconcile",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "fail" => Some(Self::Fail),
            "overwrite" => Some(Self::Overwrite),
            "reconcile" => Some(Self::Reconcile),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferErrorCode {
    InvalidInput,
    NotFound,
    IsDirectory,
    SymlinkNotSupported,
    NotRegularFile,
    OutsideFileRoots,
    TooLarge,
    PermissionDenied,
    SourceModified,
    IntegrityMismatch,
    DestinationExists,
    WriteError,
}

impl TransferErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::IsDirectory => "is_directory",
            Self::SymlinkNotSupported => "symlink_not_supported",
            Self::NotRegularFile => "not_regular_file",
            Self::OutsideFileRoots => "outside_file_roots",
            Self::TooLarge => "too_large",
            Self::PermissionDenied => "permission_denied",
            Self::SourceModified => "source_modified",
            Self::IntegrityMismatch => "integrity_mismatch",
            Self::DestinationExists => "destination_exists",
            Self::WriteError => "write_error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferReadRequest {
    pub cwd: String,
    pub path: String,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<WorkspaceBoundary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransferReadReply {
    Chunk {
        path: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        offset: u64,
        data: Bytes,
        eof: bool,
    },
    Rejected {
        code: TransferErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferWriteRequest {
    pub cwd: String,
    pub path: String,
    pub expected_size: u64,
    pub expected_sha256: String,
    #[serde(default)]
    pub if_exists: TransferIfExists,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<WorkspaceBoundary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TransferWriteReply {
    #[serde(rename_all = "camelCase")]
    Transferred {
        path: String,
        bytes_written: u64,
        sha256: String,
        overwritten: bool,
    },
    Reconciled {
        path: String,
        size: u64,
        sha256: String,
    },
    Rejected {
        code: TransferErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

pub(crate) fn definition() -> Value {
    json!({
        "name": "transfer",
        "description": "Transfer a regular file explicitly between two different allowed execution environments in this session. Source read and destination write are authorized independently. Overwrite behavior is explicit and partial files are never exposed.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "sourceEnv": { "type": "string", "description": "Source execution environment ID (for example `local` or a mounted sandbox/remote ID)." },
                "sourcePath": { "type": "string", "description": "Source file path in sourceEnv (absolute, ~/..., or relative to sourceEnv's cwd)." },
                "destinationEnv": { "type": "string", "description": "Destination execution environment ID (must differ from sourceEnv)." },
                "destinationPath": { "type": "string", "description": "Destination file path in destinationEnv (absolute, ~/..., or relative to destinationEnv's cwd)." },
                "ifExists": {
                    "type": "string",
                    "enum": ["fail", "overwrite", "reconcile"],
                    "description": "Behavior when destinationPath already exists. `fail` (default) refuses to overwrite; `overwrite` atomically replaces an existing regular file; `reconcile` succeeds without writing if the existing file already matches the verified source bytes and fails if its bytes differ."
                },
                "expectedSourceSha256": {
                    "type": "string",
                    "description": "Optional 64-character hex SHA-256 digest to pin the expected source version or safely retry after an unknown outcome."
                }
            },
            "required": ["sourceEnv", "sourcePath", "destinationEnv", "destinationPath"],
        },
        "source": "builtin",
        "risk": "write_filesystem",
    })
}

pub(crate) fn normalize_transfer_input_path(cwd: &str, input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".into());
    }
    if trimmed.contains('\0') {
        return Err("path must not contain NUL bytes".into());
    }
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        return Ok(trimmed.to_owned());
    }
    if cwd.starts_with('/') {
        let joined = if trimmed.starts_with('/') {
            trimmed.to_owned()
        } else {
            format!("{}/{}", cwd.trim_end_matches('/'), trimmed)
        };
        let mut parts: Vec<&str> = Vec::new();
        for segment in joined.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part),
            }
        }
        return Ok(format!("/{}", parts.join("/")));
    }
    let parsed = windows_path(trimmed)?;
    let joined = if parsed.is_absolute() {
        lexical(&parsed)
    } else {
        lexical(&Path::new(cwd).join(parsed))
    };
    joined
        .into_os_string()
        .into_string()
        .map_err(|_| "resolved path is not valid UTF-8".into())
}

fn parse_sha256_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

enum TransferPathError {
    Symlink(PathBuf),
    Refused(PathBuf),
    Invalid(String),
}

fn check_no_symlink_under(root: &Path, target: &Path) -> Result<(), PathBuf> {
    let Ok(relative) = target.strip_prefix(root) else {
        return Ok(());
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        current.push(part);
        if let Ok(meta) = std::fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            return Err(current);
        }
    }
    Ok(())
}

fn resolve_transfer_path(
    cwd: &Path,
    home: &Path,
    boundary: Option<&FileToolBoundary>,
    access: Access,
    input: &str,
) -> Result<PathBuf, TransferPathError> {
    if input.is_empty() || input.contains('\0') {
        return Err(TransferPathError::Invalid(
            "transfer path must be non-empty and must not contain NUL bytes".into(),
        ));
    }
    let expanded = match expand_tilde(input, home) {
        Some(path) => path,
        None => windows_path(input).map_err(TransferPathError::Invalid)?,
    };
    let lexical_target = lexical(&cwd.join(expanded));
    if let Ok(meta) = std::fs::symlink_metadata(&lexical_target)
        && meta.file_type().is_symlink()
    {
        return Err(TransferPathError::Symlink(lexical_target));
    }
    if let Ok(canonical_cwd) = std::fs::canonicalize(cwd) {
        check_no_symlink_under(cwd, &lexical_target).map_err(TransferPathError::Symlink)?;
        check_no_symlink_under(&canonical_cwd, &lexical_target)
            .map_err(TransferPathError::Symlink)?;
    }
    if let Some(boundary) = boundary {
        for root in boundary
            .write_space()
            .chain(std::iter::once(&boundary.home))
            .chain(boundary.read_only_roots.iter())
        {
            check_no_symlink_under(root, &lexical_target).map_err(TransferPathError::Symlink)?;
        }
    }
    let resolved =
        resolve_path(cwd, home, boundary, access, input).map_err(|error| match error {
            PathError::Refused(path) => TransferPathError::Refused(path),
            PathError::Message(message) => TransferPathError::Invalid(message),
        })?;
    if let Ok(meta) = std::fs::symlink_metadata(&resolved)
        && meta.file_type().is_symlink()
    {
        return Err(TransferPathError::Symlink(resolved));
    }
    Ok(resolved)
}

fn hash_file(
    file: &mut std::fs::File,
    expected_size: u64,
    cancel: &CancellationToken,
) -> Result<Result<String, TransferErrorCode>, std::io::Error> {
    let mut hasher = Sha256::new();
    let mut remaining = expected_size;
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        if cancel.is_cancelled() {
            return Err(std::io::Error::new(ErrorKind::Interrupted, "cancelled"));
        }
        let wanted = (remaining as usize).min(buffer.len());
        let read = file.read(&mut buffer[..wanted])?;
        if read == 0 {
            return Ok(Err(TransferErrorCode::SourceModified));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0u8; 1];
    let trailing = file.read(&mut extra)?;
    if trailing != 0 || file.metadata()?.len() != expected_size {
        return Ok(Err(TransferErrorCode::SourceModified));
    }
    Ok(Ok(hex(&hasher.finalize())))
}

pub(crate) async fn op_read(
    fs: &WorkspaceFs,
    request: TransferReadRequest,
    cancel: CancellationToken,
) -> Result<TransferReadReply, FileError> {
    let max_bytes = request
        .max_bytes
        .unwrap_or(TRANSFER_MAX_BYTES)
        .min(TRANSFER_MAX_BYTES);
    let expected_sha256 = match request.expected_sha256.as_deref() {
        Some(raw) => match parse_sha256_hex(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::InvalidInput,
                    message: "expectedSourceSha256 must be a 64-character hex SHA-256 digest"
                        .into(),
                    path: None,
                });
            }
        },
        None => None,
    };
    if request.offset > 0 && request.expected_size.is_none() {
        return Err(FileError::invalid(
            "transferRead with offset > 0 requires expectedSize",
        ));
    }
    let cwd = PathBuf::from(&request.cwd);
    let home = fs.home().to_owned();
    let boundary = fs.boundary().cloned();
    let bounded = boundary.is_some();
    let requested_path = request.path.clone();
    let offset = request.offset;
    let expected_size = request.expected_size;
    let token = cancel.clone();

    let result = tokio::task::spawn_blocking(move || {
        if token.is_cancelled() {
            return Err(FileError::cancelled());
        }
        let resolved = match resolve_transfer_path(
            &cwd,
            &home,
            boundary.as_ref(),
            Access::Read,
            &requested_path,
        ) {
            Ok(path) => path,
            Err(TransferPathError::Symlink(path)) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SymlinkNotSupported,
                    message: format!("Transfer does not follow symlinks: {}", path.display()),
                    path: Some(path.to_string_lossy().into_owned()),
                });
            }
            Err(TransferPathError::Refused(path)) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::OutsideFileRoots,
                    message: format!(
                        "Path is outside the configured file roots: {}",
                        path.display()
                    ),
                    path: Some(path.to_string_lossy().into_owned()),
                });
            }
            Err(TransferPathError::Invalid(message)) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::InvalidInput,
                    message,
                    path: None,
                });
            }
        };
        let display = match resolved.clone().into_os_string().into_string() {
            Ok(path) => path,
            Err(_) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::InvalidInput,
                    message: "The resolved source path is not valid UTF-8".into(),
                    path: None,
                });
            }
        };
        let target = match Target::for_read(&resolved, bounded) {
            Ok(target) => target,
            Err(TargetError::Refused) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SymlinkNotSupported,
                    message: format!("Transfer does not follow symlinks: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::NotFound,
                    message: format!("Source file not found: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::PermissionDenied,
                    message: format!("Permission denied reading source file: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) => return Err(FileError::from(error)),
        };
        match target.stat() {
            Ok(None) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::NotFound,
                    message: format!("Source file not found: {display}"),
                    path: Some(display),
                });
            }
            Ok(Some(stat)) if stat.directory => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::IsDirectory,
                    message: format!(
                        "Cannot transfer a directory; transfer accepts a single regular file: {display}"
                    ),
                    path: Some(display),
                });
            }
            Ok(Some(_)) => {}
            Err(TargetError::Refused) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SymlinkNotSupported,
                    message: format!("Transfer does not follow symlinks: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::PermissionDenied,
                    message: format!("Permission denied inspecting source file: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) => return Err(FileError::from(error)),
        }
        let mut file = match target.open_regular() {
            Ok(Ok(file)) => file,
            Ok(Err(NotRegular)) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::NotRegularFile,
                    message: format!("Source is not a regular file: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Refused) => {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SymlinkNotSupported,
                    message: format!("Transfer does not follow symlinks: {display}"),
                    path: Some(display),
                });
            }
            Err(TargetError::Io(error)) => {
                return Ok(map_read_open_error(error, &display));
            }
        };
        let size = file.metadata()?.len();
        if size > max_bytes {
            return Ok(TransferReadReply::Rejected {
                code: TransferErrorCode::TooLarge,
                message: format!(
                    "Source file `{display}` is {size} bytes, exceeding the {max_bytes}-byte transfer limit"
                ),
                path: Some(display),
            });
        }
        if let Some(expected) = expected_size
            && size != expected
        {
            return Ok(TransferReadReply::Rejected {
                code: TransferErrorCode::SourceModified,
                message: format!(
                    "Source file `{display}` changed during transfer (size {size} != expected {expected})"
                ),
                path: Some(display),
            });
        }
        if offset > size {
            return Ok(TransferReadReply::Rejected {
                code: TransferErrorCode::SourceModified,
                message: format!(
                    "Source file `{display}` shrank during transfer (offset {offset} > size {size})"
                ),
                path: Some(display),
            });
        }

        if offset == 0 {
            let first_len = size.min(TRANSFER_CHUNK_BYTES) as usize;
            let mut chunk = vec![0u8; first_len];
            if first_len > 0
                && let Err(error) = file.read_exact(&mut chunk)
            {
                if error.kind() == ErrorKind::UnexpectedEof {
                    return Ok(TransferReadReply::Rejected {
                        code: TransferErrorCode::SourceModified,
                        message: format!("Source file `{display}` shrank while reading"),
                        path: Some(display),
                    });
                }
                return Err(FileError::from(error));
            }
            let mut hasher = Sha256::new();
            hasher.update(&chunk);
            let mut remaining = size - first_len as u64;
            let mut scratch = [0u8; 64 * 1024];
            while remaining > 0 {
                if token.is_cancelled() {
                    return Err(FileError::cancelled());
                }
                let wanted = (remaining as usize).min(scratch.len());
                let read = file.read(&mut scratch[..wanted])?;
                if read == 0 {
                    return Ok(TransferReadReply::Rejected {
                        code: TransferErrorCode::SourceModified,
                        message: format!("Source file `{display}` shrank while hashing"),
                        path: Some(display),
                    });
                }
                hasher.update(&scratch[..read]);
                remaining -= read as u64;
            }
            let mut extra = [0u8; 1];
            let trailing = file.read(&mut extra)?;
            if trailing != 0 || file.metadata()?.len() != size {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message: format!("Source file `{display}` changed while reading"),
                    path: Some(display),
                });
            }
            let digest = hex(&hasher.finalize());
            if let Some(expected) = expected_sha256
                && digest != expected
            {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message: format!(
                        "Source file `{display}` does not match expected SHA-256 `{expected}` (got `{digest}`)"
                    ),
                    path: Some(display),
                });
            }
            return Ok(TransferReadReply::Chunk {
                path: display,
                size,
                sha256: Some(digest),
                offset: 0,
                data: Bytes::new(chunk),
                eof: first_len as u64 == size,
            });
        }

        let remaining = size - offset;
        let len = remaining.min(TRANSFER_CHUNK_BYTES) as usize;
        file.seek(SeekFrom::Start(offset))?;
        let mut chunk = vec![0u8; len];
        if len > 0
            && let Err(error) = file.read_exact(&mut chunk)
        {
            if error.kind() == ErrorKind::UnexpectedEof {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message: format!("Source file `{display}` shrank during transfer"),
                    path: Some(display),
                });
            }
            return Err(FileError::from(error));
        }
        let eof = offset + len as u64 == size;
        if eof {
            let mut extra = [0u8; 1];
            let trailing = file.read(&mut extra)?;
            if trailing != 0 || file.metadata()?.len() != size {
                return Ok(TransferReadReply::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message: format!("Source file `{display}` grew during transfer"),
                    path: Some(display),
                });
            }
        }
        Ok(TransferReadReply::Chunk {
            path: display,
            size,
            sha256: None,
            offset,
            data: Bytes::new(chunk),
            eof,
        })
    })
    .await??;

    Ok(result)
}

fn map_read_open_error(error: std::io::Error, display: &str) -> TransferReadReply {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return TransferReadReply::Rejected {
            code: TransferErrorCode::SymlinkNotSupported,
            message: format!("Transfer does not follow symlinks: {display}"),
            path: Some(display.to_owned()),
        };
    }
    match error.kind() {
        ErrorKind::NotFound => TransferReadReply::Rejected {
            code: TransferErrorCode::NotFound,
            message: format!("Source file not found: {display}"),
            path: Some(display.to_owned()),
        },
        ErrorKind::PermissionDenied => TransferReadReply::Rejected {
            code: TransferErrorCode::PermissionDenied,
            message: format!("Permission denied reading source file: {display}"),
            path: Some(display.to_owned()),
        },
        _ => TransferReadReply::Rejected {
            code: TransferErrorCode::NotRegularFile,
            message: format!("Failed to open source file `{display}`: {error}"),
            path: Some(display.to_owned()),
        },
    }
}

struct PreparedTransfer {
    target: Target,
    original: Option<std::fs::File>,
    staged_name: OsString,
    staged_file: std::fs::File,
}

struct StagedGuard {
    target: Target,
    name: OsString,
    file: Option<std::fs::File>,
}

impl Drop for StagedGuard {
    fn drop(&mut self) {
        let owned = self
            .file
            .as_ref()
            .is_some_and(|file| self.target.staged_owned(&self.name, file));
        if !owned {
            return;
        }
        #[cfg(windows)]
        if let Some(file) = self.file.as_ref()
            && let Ok(metadata) = file.metadata()
        {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = file.set_permissions(permissions);
        }
        drop(self.file.take());
        self.target.remove_staged(&self.name);
    }
}

fn inspect_existing_destination(
    target: &Target,
    display: &str,
    if_exists: TransferIfExists,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &CancellationToken,
) -> Result<Result<Option<std::fs::File>, TransferWriteReply>, FileError> {
    if let Target::Path(path) = target
        && let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Ok(Err(TransferWriteReply::Rejected {
            code: TransferErrorCode::SymlinkNotSupported,
            message: format!("Transfer does not overwrite symlinks: {display}"),
            path: Some(display.to_owned()),
        }));
    }
    let exists = match target.stat() {
        Ok(None) => false,
        Ok(Some(stat)) if stat.directory => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::IsDirectory,
                message: format!("Cannot write transferred file to directory: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Ok(Some(_)) => true,
        Err(TargetError::Refused) => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::SymlinkNotSupported,
                message: format!("Transfer does not follow symlinks: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::PermissionDenied,
                message: format!("Permission denied inspecting destination: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Err(TargetError::Io(error)) => return Err(FileError::from(error)),
    };
    if !exists {
        return Ok(Ok(None));
    }
    let mut existing_file = match target.open_regular() {
        Ok(Ok(file)) => file,
        Ok(Err(NotRegular)) => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::NotRegularFile,
                message: format!("Destination is not a regular file: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Err(TargetError::Refused) => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::SymlinkNotSupported,
                message: format!("Transfer does not overwrite symlinks: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
            return Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::PermissionDenied,
                message: format!("Permission denied accessing destination: {display}"),
                path: Some(display.to_owned()),
            }));
        }
        Err(TargetError::Io(error)) => {
            #[cfg(unix)]
            if error.raw_os_error() == Some(libc::ELOOP) {
                return Ok(Err(TransferWriteReply::Rejected {
                    code: TransferErrorCode::SymlinkNotSupported,
                    message: format!("Transfer does not overwrite symlinks: {display}"),
                    path: Some(display.to_owned()),
                }));
            }
            return Err(FileError::from(error));
        }
    };
    match if_exists {
        TransferIfExists::Fail => Ok(Err(TransferWriteReply::Rejected {
            code: TransferErrorCode::DestinationExists,
            message: format!(
                "Destination file already exists: {display}. Pass `ifExists: \"overwrite\"` to replace it or `ifExists: \"reconcile\"` to verify an exact match."
            ),
            path: Some(display.to_owned()),
        })),
        TransferIfExists::Reconcile => {
            let existing_size = existing_file.metadata()?.len();
            if existing_size == expected_size {
                match hash_file(&mut existing_file, existing_size, cancel) {
                    Ok(Ok(digest)) if digest == expected_sha256 => {
                        return Ok(Err(TransferWriteReply::Reconciled {
                            path: display.to_owned(),
                            size: existing_size,
                            sha256: digest,
                        }));
                    }
                    Ok(Ok(digest)) => {
                        return Ok(Err(TransferWriteReply::Rejected {
                            code: TransferErrorCode::DestinationExists,
                            message: format!(
                                "Destination file already exists with different bytes at `{display}` (sha256 `{digest}` != expected `{expected_sha256}`)."
                            ),
                            path: Some(display.to_owned()),
                        }));
                    }
                    Ok(Err(_)) => {
                        return Ok(Err(TransferWriteReply::Rejected {
                            code: TransferErrorCode::DestinationExists,
                            message: format!(
                                "Destination file at `{display}` changed during reconciliation."
                            ),
                            path: Some(display.to_owned()),
                        }));
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {
                        return Err(FileError::cancelled());
                    }
                    Err(error) => return Err(FileError::from(error)),
                }
            }
            Ok(Err(TransferWriteReply::Rejected {
                code: TransferErrorCode::DestinationExists,
                message: format!(
                    "Destination file already exists with different size at `{display}` ({existing_size} bytes != expected {expected_size} bytes)."
                ),
                path: Some(display.to_owned()),
            }))
        }
        TransferIfExists::Overwrite => Ok(Ok(Some(existing_file))),
    }
}

pub(crate) async fn op_write<F>(
    fs: &WorkspaceFs,
    request: TransferWriteRequest,
    cancel: CancellationToken,
    mut source: F,
) -> Result<TransferWriteReply, FileError>
where
    F: FnMut() -> BoxFuture<'static, Result<Option<Bytes>, FileError>>,
{
    if request.expected_size > TRANSFER_MAX_BYTES {
        return Ok(TransferWriteReply::Rejected {
            code: TransferErrorCode::TooLarge,
            message: format!(
                "Transfer size {} exceeds the {TRANSFER_MAX_BYTES}-byte limit",
                request.expected_size
            ),
            path: None,
        });
    }
    let Some(expected_sha256) = parse_sha256_hex(&request.expected_sha256) else {
        return Ok(TransferWriteReply::Rejected {
            code: TransferErrorCode::InvalidInput,
            message: "expectedSha256 must be a 64-character hex SHA-256 digest".into(),
            path: None,
        });
    };
    let cwd = PathBuf::from(&request.cwd);
    let home = fs.home().to_owned();
    let boundary = fs.boundary().cloned();
    let bounded = boundary.is_some();
    let requested_path = request.path.clone();
    let resolved = tokio::task::spawn_blocking({
        let cwd = cwd.clone();
        let home = home.clone();
        let boundary = boundary.clone();
        move || {
            resolve_transfer_path(
                &cwd,
                &home,
                boundary.as_ref(),
                Access::Write,
                &requested_path,
            )
        }
    })
    .await?;
    let resolved = match resolved {
        Ok(path) => path,
        Err(TransferPathError::Symlink(path)) => {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::SymlinkNotSupported,
                message: format!("Transfer does not follow symlinks: {}", path.display()),
                path: Some(path.to_string_lossy().into_owned()),
            });
        }
        Err(TransferPathError::Refused(path)) => {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::OutsideFileRoots,
                message: format!(
                    "Path is outside the configured file roots: {}",
                    path.display()
                ),
                path: Some(path.to_string_lossy().into_owned()),
            });
        }
        Err(TransferPathError::Invalid(message)) => {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::InvalidInput,
                message,
                path: None,
            });
        }
    };
    let display = match resolved.clone().into_os_string().into_string() {
        Ok(path) => path,
        Err(_) => {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::InvalidInput,
                message: "The resolved destination path is not valid UTF-8".into(),
                path: None,
            });
        }
    };

    let _lock = fs
        .locks
        .lock(&resolved, &cancel)
        .await
        .map_err(|error| match error {
            HostError::Cancelled(_) => FileError::cancelled(),
            HostError::Failed { message, .. } => FileError::Io { message },
        })?;

    let expected_size = request.expected_size;
    let if_exists = request.if_exists;
    let setup = tokio::task::spawn_blocking({
        let resolved = resolved.clone();
        let display = display.clone();
        let expected_sha256 = expected_sha256.clone();
        let token = cancel.clone();
        move || -> Result<Result<PreparedTransfer, TransferWriteReply>, FileError> {
            if token.is_cancelled() {
                return Err(FileError::cancelled());
            }
            if !bounded
                && let Some(parent) = resolved.parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent)?;
            }
            let target = match Target::for_mutation(&resolved, bounded, true) {
                Ok(target) => target,
                Err(TargetError::Refused) => {
                    return Ok(Err(TransferWriteReply::Rejected {
                        code: TransferErrorCode::SymlinkNotSupported,
                        message: format!("Transfer does not follow symlinks: {display}"),
                        path: Some(display),
                    }));
                }
                Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
                    return Ok(Err(TransferWriteReply::Rejected {
                        code: TransferErrorCode::PermissionDenied,
                        message: format!(
                            "Permission denied preparing destination directory: {display}"
                        ),
                        path: Some(display),
                    }));
                }
                Err(TargetError::Io(error)) => return Err(FileError::from(error)),
            };
            let existing_file = match inspect_existing_destination(
                &target,
                &display,
                if_exists,
                expected_size,
                &expected_sha256,
                &token,
            )? {
                Ok(existing) => existing,
                Err(reply) => return Ok(Err(reply)),
            };
            let staged_name = OsString::from(format!(".dim-transfer-{}", uuid::Uuid::new_v4()));
            let staged_file = match target.create_staged(&staged_name) {
                Ok(file) => file,
                Err(TargetError::Refused) => {
                    return Ok(Err(TransferWriteReply::Rejected {
                        code: TransferErrorCode::SymlinkNotSupported,
                        message: format!("Transfer does not follow symlinks: {display}"),
                        path: Some(display),
                    }));
                }
                Err(TargetError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {
                    return Ok(Err(TransferWriteReply::Rejected {
                        code: TransferErrorCode::PermissionDenied,
                        message: format!("Permission denied staging transfer file: {display}"),
                        path: Some(display),
                    }));
                }
                Err(TargetError::Io(error)) => return Err(FileError::from(error)),
            };
            Ok(Ok(PreparedTransfer {
                target,
                original: existing_file,
                staged_name,
                staged_file,
            }))
        }
    })
    .await??;

    let PreparedTransfer {
        target,
        original,
        staged_name,
        staged_file,
    } = match setup {
        Ok(prepared) => prepared,
        Err(reply) => return Ok(reply),
    };
    let guard = StagedGuard {
        target,
        name: staged_name,
        file: Some(staged_file),
    };

    let mut hasher = Sha256::new();
    let mut written = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(FileError::cancelled());
        }
        let next = match source().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(FileError::Rejected { reason, message }) if reason == "source_modified" => {
                return Ok(TransferWriteReply::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message,
                    path: Some(display),
                });
            }
            Err(error) => return Err(error),
        };
        let bytes = next.decode()?;
        if bytes.len() as u64 > CHUNK_LIMIT {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::TooLarge,
                message: "Transfer chunk exceeds 8 MiB".into(),
                path: Some(display),
            });
        }
        written = written.saturating_add(bytes.len() as u64);
        if written > expected_size || written > TRANSFER_MAX_BYTES {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::IntegrityMismatch,
                message: format!(
                    "Transferred stream exceeded expected size ({written} > {expected_size})"
                ),
                path: Some(display),
            });
        }
        hasher.update(&bytes);
        if !bytes.is_empty() {
            let mut handle = guard
                .file
                .as_ref()
                .expect("staged file is open")
                .try_clone()?;
            tokio::task::spawn_blocking(move || handle.write_all(&bytes)).await??;
        }
    }

    let actual_sha256 = hex(&hasher.finalize());
    if written != expected_size || actual_sha256 != expected_sha256 {
        return Ok(TransferWriteReply::Rejected {
            code: TransferErrorCode::IntegrityMismatch,
            message: format!(
                "Transferred bytes failed integrity verification (size {written}/{expected_size}, sha256 `{actual_sha256}` != `{expected_sha256}`)"
            ),
            path: Some(display),
        });
    }

    let commit_handle = guard
        .file
        .as_ref()
        .expect("staged file is open")
        .try_clone()?;
    let commit_staged = guard.name.clone();
    let commit_target = guard.target.try_clone()?;
    let commit_display = display.clone();
    let commit_sha = expected_sha256.clone();
    let commit_token = cancel.clone();
    let commit_result = tokio::task::spawn_blocking(move || -> Result<_, FileError> {
        if commit_token.is_cancelled() {
            return Err(FileError::cancelled());
        }
        if let Some(original_file) = &original {
            commit_handle.set_permissions(original_file.metadata()?.permissions())?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let umask = {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        super::creation_umask().unwrap_or(0o022)
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    {
                        0o022
                    }
                };
                let mode = 0o666 & !umask;
                commit_handle.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
        }
        commit_handle.sync_all()?;
        if !commit_target.staged_owned(&commit_staged, &commit_handle) {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::WriteError,
                message: format!("Staged transfer file was replaced before commit: {commit_display}"),
                path: Some(commit_display),
            });
        }
        let overwritten = if original.is_some() {
            if !commit_target.final_regular() {
                return Ok(TransferWriteReply::Rejected {
                    code: TransferErrorCode::NotRegularFile,
                    message: format!(
                        "Destination was replaced by a non-regular entry before commit: {commit_display}"
                    ),
                    path: Some(commit_display),
                });
            }
            match commit_target.install(&commit_staged, &commit_handle, true) {
                Ok(()) => true,
                Err(TargetError::Refused) => {
                    return Ok(TransferWriteReply::Rejected {
                        code: TransferErrorCode::SymlinkNotSupported,
                        message: format!("Transfer does not overwrite symlinks: {commit_display}"),
                        path: Some(commit_display),
                    });
                }
                Err(TargetError::Io(error)) => {
                    return Ok(TransferWriteReply::Rejected {
                        code: TransferErrorCode::WriteError,
                        message: format!("Failed to commit transfer to `{commit_display}`: {error}"),
                        path: Some(commit_display),
                    });
                }
            }
        } else {
            match commit_target.install(&commit_staged, &commit_handle, false) {
                Ok(()) => false,
                Err(TargetError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                    match if_exists {
                        TransferIfExists::Overwrite => {
                            if !commit_target.final_regular() {
                                return Ok(TransferWriteReply::Rejected {
                                    code: TransferErrorCode::NotRegularFile,
                                    message: format!(
                                        "Destination is not a regular file: {commit_display}"
                                    ),
                                    path: Some(commit_display),
                                });
                            }
                            match commit_target.install(&commit_staged, &commit_handle, true) {
                                Ok(()) => true,
                                Err(TargetError::Refused) => {
                                    return Ok(TransferWriteReply::Rejected {
                                        code: TransferErrorCode::SymlinkNotSupported,
                                        message: format!(
                                            "Transfer does not overwrite symlinks: {commit_display}"
                                        ),
                                        path: Some(commit_display),
                                    });
                                }
                                Err(TargetError::Io(io_err)) => {
                                    return Ok(TransferWriteReply::Rejected {
                                        code: TransferErrorCode::WriteError,
                                        message: format!(
                                            "Failed to replace `{commit_display}`: {io_err}"
                                        ),
                                        path: Some(commit_display),
                                    });
                                }
                            }
                        }
                        TransferIfExists::Reconcile => {
                            match inspect_existing_destination(
                                &commit_target,
                                &commit_display,
                                TransferIfExists::Reconcile,
                                expected_size,
                                &commit_sha,
                                &commit_token,
                            )? {
                                Err(reply) => return Ok(reply),
                                Ok(_) => {
                                    return Ok(TransferWriteReply::Rejected {
                                        code: TransferErrorCode::DestinationExists,
                                        message: format!(
                                            "Destination file already exists: {commit_display}"
                                        ),
                                        path: Some(commit_display),
                                    });
                                }
                            }
                        }
                        TransferIfExists::Fail => {
                            return Ok(TransferWriteReply::Rejected {
                                code: TransferErrorCode::DestinationExists,
                                message: format!(
                                    "Destination file already exists: {commit_display}"
                                ),
                                path: Some(commit_display),
                            });
                        }
                    }
                }
                Err(TargetError::Refused) => {
                    return Ok(TransferWriteReply::Rejected {
                        code: TransferErrorCode::SymlinkNotSupported,
                        message: format!("Transfer does not follow symlinks: {commit_display}"),
                        path: Some(commit_display),
                    });
                }
                Err(TargetError::Io(error)) => {
                    return Ok(TransferWriteReply::Rejected {
                        code: TransferErrorCode::WriteError,
                        message: format!("Failed to commit transfer to `{commit_display}`: {error}"),
                        path: Some(commit_display),
                    });
                }
            }
        };
        if !overwritten && commit_target.staged_owned(&commit_staged, &commit_handle) {
            commit_target.remove_staged(&commit_staged);
        }
        #[cfg(unix)]
        if let Err(error) = commit_target.sync_parent() {
            return Ok(TransferWriteReply::Rejected {
                code: TransferErrorCode::WriteError,
                message: format!(
                    "Transferred file committed to `{commit_display}`, but syncing parent directory failed: {}",
                    match error {
                        TargetError::Refused => "refused".to_owned(),
                        TargetError::Io(io_err) => io_err.to_string(),
                    }
                ),
                path: Some(commit_display),
            });
        }
        Ok(TransferWriteReply::Transferred {
            path: commit_display,
            bytes_written: written,
            sha256: commit_sha,
            overwritten,
        })
    })
    .await??;

    drop(guard);
    Ok(commit_result)
}

#[derive(Clone)]
pub(crate) enum TransferHost {
    Host(FsHost),
    Direct(Arc<WorkspaceFs>),
}

impl TransferHost {
    async fn transfer_read(
        &self,
        request: TransferReadRequest,
        cancel: CancellationToken,
    ) -> Result<TransferReadReply, FsHostError> {
        match self {
            Self::Host(host) => host.transfer_read(request, cancel).await,
            Self::Direct(fs) => fs
                .transfer_read(request, cancel)
                .await
                .map_err(|error| FsHostError::Host(super::file_host_error(error))),
        }
    }

    async fn transfer_write(
        &self,
        request: TransferWriteRequest,
        source: Arc<dyn Fn() -> BoxFuture<'static, Result<Option<Bytes>, FileError>> + Send + Sync>,
        cancel: CancellationToken,
    ) -> Result<TransferWriteReply, FsHostError> {
        match self {
            Self::Host(host) => host.transfer_write(request, source, cancel).await,
            Self::Direct(fs) => fs
                .transfer_write(request, cancel, move || source())
                .await
                .map_err(|error| FsHostError::Host(super::file_host_error(error))),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TransferEndpoint {
    pub(crate) env: ResolvedSessionEnv,
    pub(crate) host: TransferHost,
    pub(crate) boundary: Option<WorkspaceBoundary>,
}

enum StreamAbort {
    Offline(MountTarget),
    Rejected {
        code: TransferErrorCode,
        message: String,
        path: Option<String>,
    },
    Failed(HostError),
}

struct PullState {
    source: TransferEndpoint,
    resolved_source_path: String,
    expected_size: u64,
    expected_sha256: String,
    buffered_first: Option<Bytes>,
    next_offset: u64,
    source_eof: bool,
    eof_delivered: bool,
    hasher: Sha256,
    streamed_bytes: u64,
    cancel: CancellationToken,
    abort: Option<StreamAbort>,
}

impl PullState {
    async fn next_chunk(state: Arc<tokio::sync::Mutex<Self>>) -> Result<Option<Bytes>, FileError> {
        let mut guard = state.lock().await;
        if guard.cancel.is_cancelled() {
            return Err(FileError::cancelled());
        }
        if let Some(first) = guard.buffered_first.take() {
            return Ok(Some(first));
        }
        if guard.source_eof {
            let final_sha = hex(&guard.hasher.clone().finalize());
            if guard.streamed_bytes != guard.expected_size || final_sha != guard.expected_sha256 {
                let message = format!(
                    "Source file `{}` changed during transfer (verified {}/{} bytes, sha256 `{final_sha}` != `{}`)",
                    guard.resolved_source_path,
                    guard.streamed_bytes,
                    guard.expected_size,
                    guard.expected_sha256
                );
                guard.abort = Some(StreamAbort::Rejected {
                    code: TransferErrorCode::SourceModified,
                    message: message.clone(),
                    path: Some(guard.resolved_source_path.clone()),
                });
                return Err(FileError::rejected("source_modified", message));
            }
            guard.eof_delivered = true;
            return Ok(None);
        }

        let request = TransferReadRequest {
            cwd: guard.source.env.cwd.clone(),
            path: guard.resolved_source_path.clone(),
            offset: guard.next_offset,
            max_bytes: Some(TRANSFER_MAX_BYTES),
            expected_size: Some(guard.expected_size),
            expected_sha256: None,
            boundary: guard.source.boundary.clone(),
        };
        let host = guard.source.host.clone();
        let cancel = guard.cancel.clone();
        drop(guard);

        let reply = host.transfer_read(request, cancel).await;
        let mut guard = state.lock().await;
        match reply {
            Ok(TransferReadReply::Chunk {
                data, eof, offset, ..
            }) => {
                if offset != guard.next_offset {
                    let message = format!(
                        "Source file `{}` returned unexpected chunk offset {offset} (expected {})",
                        guard.resolved_source_path, guard.next_offset
                    );
                    guard.abort = Some(StreamAbort::Rejected {
                        code: TransferErrorCode::SourceModified,
                        message: message.clone(),
                        path: Some(guard.resolved_source_path.clone()),
                    });
                    return Err(FileError::rejected("source_modified", message));
                }
                let decoded = data.decode().inspect_err(|error| {
                    guard.abort = Some(StreamAbort::Failed(HostError::failed(error.to_string())));
                })?;
                guard.hasher.update(&decoded);
                guard.streamed_bytes = guard.streamed_bytes.saturating_add(decoded.len() as u64);
                guard.next_offset = guard.next_offset.saturating_add(decoded.len() as u64);
                guard.source_eof = eof;
                if guard.streamed_bytes > guard.expected_size {
                    let message = format!(
                        "Source file `{}` grew during transfer ({} > {})",
                        guard.resolved_source_path, guard.streamed_bytes, guard.expected_size
                    );
                    guard.abort = Some(StreamAbort::Rejected {
                        code: TransferErrorCode::SourceModified,
                        message: message.clone(),
                        path: Some(guard.resolved_source_path.clone()),
                    });
                    return Err(FileError::rejected("source_modified", message));
                }
                if eof {
                    let final_sha = hex(&guard.hasher.clone().finalize());
                    if guard.streamed_bytes != guard.expected_size
                        || final_sha != guard.expected_sha256
                    {
                        let message = format!(
                            "Source file `{}` changed during transfer (verified {}/{} bytes, sha256 `{final_sha}` != `{}`)",
                            guard.resolved_source_path,
                            guard.streamed_bytes,
                            guard.expected_size,
                            guard.expected_sha256
                        );
                        guard.abort = Some(StreamAbort::Rejected {
                            code: TransferErrorCode::SourceModified,
                            message: message.clone(),
                            path: Some(guard.resolved_source_path.clone()),
                        });
                        return Err(FileError::rejected("source_modified", message));
                    }
                }
                Ok(Some(data))
            }
            Ok(TransferReadReply::Rejected {
                code,
                message,
                path,
            }) => {
                guard.abort = Some(StreamAbort::Rejected {
                    code,
                    message: message.clone(),
                    path,
                });
                Err(FileError::rejected(code.as_str(), message))
            }
            Err(FsHostError::Offline(target)) => {
                let message = format!("Environment `{target}` went offline during transfer");
                guard.abort = Some(StreamAbort::Offline(target));
                Err(FileError::rejected("source_offline", message))
            }
            Err(FsHostError::Host(error)) => {
                let is_cancelled = matches!(error, HostError::Cancelled(_));
                let message = error.to_string();
                guard.abort = Some(StreamAbort::Failed(error));
                if is_cancelled {
                    Err(FileError::cancelled())
                } else {
                    Err(FileError::Io { message })
                }
            }
        }
    }
}

pub(crate) async fn run_transfer(
    input: &JsonObject,
    source: TransferEndpoint,
    destination: TransferEndpoint,
    cancel: CancellationToken,
) -> Result<ToolResult, HostError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    if source.env.target == destination.env.target {
        return Ok(invalid_input(
            "transfer requires two different execution environments (sourceEnv and destinationEnv must differ).",
        ));
    }
    let Some(Value::String(source_path)) = field(input, "sourcePath")
        .filter(|value| value.as_str().is_some_and(|s| !s.trim().is_empty()))
    else {
        return Ok(invalid_input(
            "transfer requires a non-empty string sourcePath.",
        ));
    };
    let Some(Value::String(destination_path)) = field(input, "destinationPath")
        .filter(|value| value.as_str().is_some_and(|s| !s.trim().is_empty()))
    else {
        return Ok(invalid_input(
            "transfer requires a non-empty string destinationPath.",
        ));
    };
    let if_exists = match field(input, "ifExists") {
        None => TransferIfExists::Fail,
        Some(Value::String(raw)) => match TransferIfExists::parse(raw) {
            Some(mode) => mode,
            None => {
                return Ok(invalid_input(format!(
                    "Invalid ifExists value `{raw}`; expected `fail`, `overwrite`, or `reconcile`."
                )));
            }
        },
        Some(_) => {
            return Ok(invalid_input(
                "ifExists must be one of `fail`, `overwrite`, or `reconcile`.",
            ));
        }
    };
    let expected_source_sha256 = match field(input, "expectedSourceSha256") {
        None => None,
        Some(Value::String(raw)) => match parse_sha256_hex(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return Ok(invalid_input(
                    "expectedSourceSha256 must be a 64-character hex SHA-256 digest.",
                ));
            }
        },
        Some(_) => {
            return Ok(invalid_input(
                "expectedSourceSha256 must be a 64-character hex SHA-256 string.",
            ));
        }
    };

    let first_reply = match source
        .host
        .transfer_read(
            TransferReadRequest {
                cwd: source.env.cwd.clone(),
                path: source_path.clone(),
                offset: 0,
                max_bytes: Some(TRANSFER_MAX_BYTES),
                expected_size: None,
                expected_sha256: expected_source_sha256,
                boundary: source.boundary.clone(),
            },
            cancel.clone(),
        )
        .await
    {
        Ok(reply) => reply,
        Err(FsHostError::Offline(target)) => return Ok(env_offline_result(&target)),
        Err(FsHostError::Host(error)) => return Err(error),
    };

    let (resolved_source, size, sha256, first_chunk, first_eof) = match first_reply {
        TransferReadReply::Chunk {
            path,
            size,
            sha256,
            data,
            eof,
            ..
        } => {
            let Some(sha256) = sha256 else {
                return Err(HostError::failed(
                    "source fsHost did not return initial SHA-256 digest",
                ));
            };
            (path, size, sha256, data, eof)
        }
        TransferReadReply::Rejected {
            code,
            message,
            path,
        } => {
            return Ok(failed(
                message,
                json!({
                    "code": code.as_str(),
                    "operation": "transfer",
                    "side": "source",
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": path.unwrap_or_else(|| source_path.clone()),
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": destination_path,
                }),
            ));
        }
    };

    let first_bytes = first_chunk
        .decode()
        .map_err(|error| HostError::failed(error.to_string()))?;
    let mut initial_hasher = Sha256::new();
    initial_hasher.update(&first_bytes);
    let first_len = first_bytes.len() as u64;
    if first_eof {
        let verified = hex(&initial_hasher.clone().finalize());
        if first_len != size || verified != sha256 {
            return Ok(failed(
                format!(
                    "Source file `{}:{resolved_source}` failed snapshot verification before transfer",
                    source.env.target
                ),
                json!({
                    "code": TransferErrorCode::SourceModified.as_str(),
                    "operation": "transfer",
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": resolved_source,
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": destination_path,
                }),
            ));
        }
    }

    let pull_state = Arc::new(tokio::sync::Mutex::new(PullState {
        source: source.clone(),
        resolved_source_path: resolved_source.clone(),
        expected_size: size,
        expected_sha256: sha256.clone(),
        buffered_first: Some(first_chunk),
        next_offset: first_len,
        source_eof: first_eof,
        eof_delivered: false,
        hasher: initial_hasher,
        streamed_bytes: first_len,
        cancel: cancel.clone(),
        abort: None,
    }));

    let write_request = TransferWriteRequest {
        cwd: destination.env.cwd.clone(),
        path: destination_path.clone(),
        expected_size: size,
        expected_sha256: sha256.clone(),
        if_exists,
        boundary: destination.boundary.clone(),
    };
    let pull_for_write = pull_state.clone();
    let write_outcome = destination
        .host
        .transfer_write(
            write_request,
            Arc::new(move || {
                let state = pull_for_write.clone();
                Box::pin(async move { PullState::next_chunk(state).await })
            }),
            cancel.clone(),
        )
        .await;

    let (source_abort, eof_delivered) = {
        let mut state = pull_state.lock().await;
        (state.abort.take(), state.eof_delivered)
    };
    if let Some(abort) = source_abort {
        return match abort {
            StreamAbort::Offline(target) => Ok(env_offline_result(&target)),
            StreamAbort::Rejected {
                code,
                message,
                path,
            } => Ok(failed(
                message,
                json!({
                    "code": code.as_str(),
                    "operation": "transfer",
                    "side": "source",
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": path.unwrap_or(resolved_source),
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": destination_path,
                }),
            )),
            StreamAbort::Failed(error) => Err(error),
        };
    }

    match write_outcome {
        Ok(TransferWriteReply::Transferred {
            path: resolved_destination,
            bytes_written,
            sha256,
            overwritten,
        }) => {
            let source_ref = format!("{}:{resolved_source}", source.env.target);
            let dest_ref = format!("{}:{resolved_destination}", destination.env.target);
            let mut result = succeeded(
                format!(
                    "Transferred {source_ref} -> {dest_ref} ({bytes_written} bytes, sha256: {sha256}, overwritten: {overwritten})"
                ),
                json!({
                    "operation": "transfer",
                    "outcome": "transferred",
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": resolved_source,
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": resolved_destination,
                    "bytesWritten": bytes_written,
                    "size": bytes_written,
                    "sha256": sha256,
                    "ifExists": if_exists.as_str(),
                    "overwritten": overwritten,
                    "alreadyMatched": false,
                }),
            );
            result.effects = Some(vec![ToolEffect::FileWritten { path: dest_ref }]);
            Ok(result)
        }
        Ok(TransferWriteReply::Reconciled {
            path: resolved_destination,
            size,
            sha256,
        }) => {
            let source_ref = format!("{}:{resolved_source}", source.env.target);
            let dest_ref = format!("{}:{resolved_destination}", destination.env.target);
            Ok(succeeded(
                format!(
                    "Reconciled {source_ref} -> {dest_ref} (destination already matches verified source: {size} bytes, sha256: {sha256})"
                ),
                json!({
                    "operation": "transfer",
                    "outcome": "reconciled",
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": resolved_source,
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": resolved_destination,
                    "bytesWritten": 0,
                    "size": size,
                    "sha256": sha256,
                    "ifExists": if_exists.as_str(),
                    "overwritten": false,
                    "alreadyMatched": true,
                }),
            ))
        }
        Ok(TransferWriteReply::Rejected {
            code,
            message,
            path,
        }) => Ok(failed(
            message,
            json!({
                "code": code.as_str(),
                "operation": "transfer",
                "side": "destination",
                "sourceEnv": source.env.target.as_str(),
                "sourcePath": resolved_source,
                "destinationEnv": destination.env.target.as_str(),
                "destinationPath": path.unwrap_or_else(|| destination_path.clone()),
                "sourceSha256": sha256,
                "sourceSize": size,
            }),
        )),
        Err(FsHostError::Offline(target)) if eof_delivered => {
            let source_ref = format!("{}:{resolved_source}", source.env.target);
            let dest_ref = format!("{}:{destination_path}", destination.env.target);
            Ok(failed(
                format!(
                    "Connection to `{target}` was lost after transfer bytes were delivered; whether {dest_ref} committed is unknown. Reconnect `{target}` and retry `transfer` from {source_ref} to {dest_ref} with `ifExists: \"reconcile\"` and `expectedSourceSha256: \"{sha256}\"`."
                ),
                json!({
                    "code": "transfer_outcome_unknown",
                    "operation": "transfer",
                    "outcome": "unknown",
                    "env": target.as_str(),
                    "sourceEnv": source.env.target.as_str(),
                    "sourcePath": resolved_source,
                    "destinationEnv": destination.env.target.as_str(),
                    "destinationPath": destination_path,
                    "sourceSha256": sha256,
                    "sourceSize": size,
                }),
            ))
        }
        Err(FsHostError::Offline(target)) => Ok(env_offline_result(&target)),
        Err(FsHostError::Host(error)) => Err(error),
    }
}

pub(crate) fn missing_env_result(field_name: &str) -> ToolResult {
    invalid_input(format!(
        "transfer requires a non-empty string `{field_name}`."
    ))
}

pub(crate) fn resolve_transfer_env_error(error: crate::environment::SessionEnvError) -> ToolResult {
    match error {
        crate::environment::SessionEnvError::NotAllowed { target } => {
            env_not_allowed_result(&target)
        }
        crate::environment::SessionEnvError::Offline { target } => {
            if let Ok(parsed) = MountTarget::parse(&target) {
                env_offline_result(&parsed)
            } else {
                env_not_allowed_result(&target)
            }
        }
        other => ToolResult::error(other.to_string()),
    }
}
