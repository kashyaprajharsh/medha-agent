//! Workspace-jailed file operations with reversible writes and gated access to
//! external paths.

use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use kernel::HumanGate;
use permissions::PermissionManager;
use sha2::{Digest, Sha256};

pub mod command_resources;
mod container_user;
pub mod environment;
pub mod exec;
mod git_controls;
#[cfg(target_os = "linux")]
mod git_namespace;
mod git_snapshot;
#[cfg(unix)]
mod git_snapshot_unix;
/// Kernel-level network-denial detection. Linux only: it is built on seccomp's
/// user-notification mechanism, which has no counterpart elsewhere.
#[cfg(target_os = "linux")]
pub(crate) mod netnotify;
mod protected_commands;
pub mod scratch;
#[cfg(not(unix))]
mod snapshot_paths;
#[cfg(target_os = "linux")]
pub(crate) mod socket_filter;
pub use exec::{
    BackendKind, BoundedCommandOutput, ExecBackend, ExecError, ExecOutput, ExecRequest, HomeScope,
    HostBackend, NetPolicy, SandboxConfig, ShellOutcome, StateAccess, native_backend_available,
    native_sandbox_supported, network_denial_signature, program_in_dir, program_on_path,
    run_command_bounded, run_command_bounded_with_input, run_shell_bounded, run_shell_bounded_with,
    select_backend,
};
pub use permissions::{
    ApprovedRoots, CREDENTIAL_RELATIVE, NetworkGrant, is_protected, protected_paths,
};
pub use scratch::Scratch;

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("path escapes the workspace jail: {0}")]
    Escape(String),
    #[error(
        "{0} is a web address, not a file: use `web` to fetch it, or `read` with `render: true` to see the page"
    )]
    WebAddress(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("permission system error: {0}")]
    Permission(#[from] permissions::PermissionError),
    #[error("write target changed after approval: {0}")]
    Conflict(String),
    /// A restore that stopped before it wrote any file.
    #[error("{0}")]
    Untouched(String),
    #[error("file was published, but post-write verification failed: {message}")]
    Published {
        snapshot: Option<String>,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardedFileState {
    Missing,
    Present {
        sha256: [u8; 32],
        identity: String,
        len: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardedInspection {
    pub state: GuardedFileState,
    pub bytes: Option<Vec<u8>>,
}

/// What a rewind put back, and what it left because the file's backup had expired.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub expired: Vec<String>,
}

/// Result of a bounded streaming line-range read. `total_lines` is `None` unless
/// the scan reached EOF, keeping a small read independent of file size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineRangeRead {
    pub content: String,
    pub start_line: u64,
    pub end_line: u64,
    pub total_lines: Option<u64>,
    pub has_more: bool,
    pub beyond_eof: bool,
    pub bytes_scanned: u64,
}

/// Capability-based write anchor: the authorized directory is held open and later
/// components use `openat`+`O_NOFOLLOW`, so a symlink swapped in after
/// authorization cannot redirect the write. Unix only.
#[cfg(unix)]
struct UnixWriteCapability {
    anchor: std::fs::File,
    pending_dirs: Vec<OsString>,
    leaf: OsString,
}

/// A directory listing bounded by [`WorkspaceSandbox::list_bounded`]. `total`
/// counts every entry seen, so truncation is reportable without retention.
pub struct DirListing {
    pub entries: Vec<String>,
    pub total: usize,
}

type WriteLockTable = Mutex<HashMap<String, Weak<PathLock>>>;

/// One canonical write lane. The table owns only a `Weak`; every waiter/guard
/// owns this wrapper. When the final user disappears—including cancellation
/// while awaiting the mutex—`Drop` removes the matching weak entry.
struct PathLock {
    mutex: Arc<tokio::sync::Mutex<()>>,
    key: String,
    table: std::sync::Weak<WriteLockTable>,
    self_weak: Weak<PathLock>,
}

impl Drop for PathLock {
    fn drop(&mut self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        let mut table = table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if table
            .get(&self.key)
            .is_some_and(|entry| Weak::ptr_eq(entry, &self.self_weak))
        {
            table.remove(&self.key);
        }
    }
}

/// An authorised write target with its per-target lock held. Retain it across a
/// read-modify-write; the resolved path travels with the guard so execution
/// cannot fall back to the model's raw spelling.
pub struct WritePathGuard {
    resolved: PathBuf,
    #[cfg(unix)]
    capability: UnixWriteCapability,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _lock: Arc<PathLock>,
}

impl WritePathGuard {
    /// Canonical physical target selected and authorised before this lock was
    /// acquired.
    pub fn resolved(&self) -> &Path {
        &self.resolved
    }
}

fn refuse_protected(path: PathBuf) -> Result<PathBuf, SandboxError> {
    if is_protected(&path) {
        return Err(permissions::PermissionError::Protected { path }.into());
    }
    Ok(path)
}

/// Git later runs what its config and hooks name, outside any jail, so no file tool writes them.
/// A web address handed to a file tool is said to be one, rather than looked for as a file named `https:`.
fn refuse_web_address(path: &str) -> Result<(), SandboxError> {
    let lower = path.trim_start().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Err(SandboxError::WebAddress(path.to_string()));
    }
    Ok(())
}

fn refuse_git_control(path: PathBuf) -> Result<PathBuf, SandboxError> {
    let parts: Vec<&std::ffi::OsStr> = path.components().map(|part| part.as_os_str()).collect();
    let named = |part: &std::ffi::OsStr, name: &str| part.eq_ignore_ascii_case(name);
    let control = parts
        .iter()
        .position(|part| named(part, ".git"))
        .map(|git| &parts[git + 1..])
        .is_some_and(|inside| {
            let own = inside.len() == 1 || inside.first().is_some_and(|dir| named(dir, "modules"));
            let redirect = inside
                .last()
                .is_some_and(|leaf| named(leaf, "config") || named(leaf, "commondir"));
            let hook = inside.first().is_some_and(|dir| named(dir, "hooks"))
                || (own && inside.iter().any(|dir| named(dir, "hooks")));
            hook || (own && redirect)
        });
    if control {
        return Err(SandboxError::PermissionDenied(format!(
            "Git runs what {} names, outside the sandbox; change it with a git command the user reviews",
            path.display()
        )));
    }
    Ok(path)
}

/// Turn an authorised, canonical path into its lock-table identity: a canonical
/// existing ancestor plus any normalized missing tail. Case is folded so
/// case-only aliases contend, which over-serializes rather than under-.
fn path_lock_key(path: &Path) -> String {
    let canonical = path.to_string_lossy();
    #[cfg(any(windows, target_os = "macos"))]
    {
        canonical.to_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        canonical.into_owned()
    }
}

#[cfg(unix)]
fn component_cstring(component: &OsStr) -> Result<std::ffi::CString, SandboxError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(component.as_bytes())
        .map_err(|_| SandboxError::Escape("path component contains NUL".into()))
}

#[cfg(unix)]
fn file_from_fd(fd: i32) -> std::fs::File {
    use std::os::fd::FromRawFd;
    // SAFETY: every caller passes a descriptor it just opened and checked non-negative, owned by nothing else.
    unsafe { std::fs::File::from_raw_fd(fd) }
}

#[cfg(unix)]
fn open_root_dir() -> Result<std::fs::File, SandboxError> {
    let root = std::ffi::CString::new("/").expect("static path");
    // SAFETY: `root` is a live NUL-terminated path; open only reads it.
    let fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(SandboxError::Io(
            std::io::Error::last_os_error().to_string(),
        ))
    } else {
        Ok(file_from_fd(fd))
    }
}

#[cfg(unix)]
fn open_dir_at(parent: &std::fs::File, name: &OsStr) -> Result<std::fs::File, std::io::Error> {
    use std::os::fd::AsRawFd;
    let name = component_cstring(name)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    // SAFETY: `parent` is open for the call and `name` is a live NUL-terminated single component.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(file_from_fd(fd))
    }
}

#[cfg(unix)]
fn mkdir_at(parent: &std::fs::File, name: &OsStr) -> Result<(), std::io::Error> {
    use std::os::fd::AsRawFd;
    let name = component_cstring(name)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    // SAFETY: `parent` is open for the call and `name` is a live NUL-terminated single component.
    let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) };
    if result == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(unix)]
fn open_absolute_dir(path: &Path, create: bool) -> Result<Option<std::fs::File>, SandboxError> {
    if !path.is_absolute() {
        return Err(SandboxError::Escape(path.display().to_string()));
    }
    let mut current = open_root_dir()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        match open_dir_at(&current, name) {
            Ok(next) => current = next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
                return Ok(None);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                mkdir_at(&current, name).map_err(|error| SandboxError::Io(error.to_string()))?;
                current = open_dir_at(&current, name)
                    .map_err(|error| SandboxError::Io(error.to_string()))?;
            }
            Err(error) => return Err(SandboxError::Io(error.to_string())),
        }
    }
    Ok(Some(current))
}

#[cfg(unix)]
impl UnixWriteCapability {
    fn open(target: &Path) -> Result<Self, SandboxError> {
        if !target.is_absolute() {
            return Err(SandboxError::Escape(target.display().to_string()));
        }
        let leaf = target
            .file_name()
            .ok_or_else(|| SandboxError::Escape(target.display().to_string()))?
            .to_os_string();
        let parent = target
            .parent()
            .ok_or_else(|| SandboxError::Escape(target.display().to_string()))?;
        let mut anchor = open_root_dir()?;
        let mut pending_dirs = Vec::new();
        let mut missing = false;
        for component in parent.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            if missing {
                pending_dirs.push(name.to_os_string());
                continue;
            }
            match open_dir_at(&anchor, name) {
                Ok(next) => anchor = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing = true;
                    pending_dirs.push(name.to_os_string());
                }
                Err(error) => return Err(SandboxError::Io(error.to_string())),
            }
        }
        Ok(Self {
            anchor,
            pending_dirs,
            leaf,
        })
    }

    fn open_parent(&self, create: bool) -> Result<Option<std::fs::File>, SandboxError> {
        let mut current = self
            .anchor
            .try_clone()
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        for name in &self.pending_dirs {
            match open_dir_at(&current, name) {
                Ok(next) => current = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    mkdir_at(&current, name)
                        .map_err(|error| SandboxError::Io(error.to_string()))?;
                    current = open_dir_at(&current, name)
                        .map_err(|error| SandboxError::Io(error.to_string()))?;
                }
                Err(error) => return Err(SandboxError::Io(error.to_string())),
            }
        }
        Ok(Some(current))
    }

    fn try_clone(&self) -> Result<Self, SandboxError> {
        Ok(Self {
            anchor: self
                .anchor
                .try_clone()
                .map_err(|error| SandboxError::Io(error.to_string()))?,
            pending_dirs: self.pending_dirs.clone(),
            leaf: self.leaf.clone(),
        })
    }
}

#[cfg(unix)]
fn open_regular_file_at(
    parent: &std::fs::File,
    leaf: &OsStr,
) -> Result<Option<std::fs::File>, SandboxError> {
    use std::os::fd::AsRawFd;
    let leaf = component_cstring(leaf)?;
    // SAFETY: `parent` is open for the call and `leaf` is a live NUL-terminated single component.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(SandboxError::Io(error.to_string()));
    }
    let file = file_from_fd(fd);
    let metadata = file
        .metadata()
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    if !metadata.is_file() {
        return Err(SandboxError::Io(
            "write target exists but is not a regular file".into(),
        ));
    }
    Ok(Some(file))
}

fn inspect_open_file(mut file: std::fs::File) -> Result<GuardedInspection, SandboxError> {
    inspect_open_file_bounded(&mut file, usize::MAX)
}

fn inspect_open_file_bounded(
    file: &mut std::fs::File,
    limit: usize,
) -> Result<GuardedInspection, SandboxError> {
    use std::io::Read;
    let metadata = file
        .metadata()
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    let mut bytes = Vec::new();
    if metadata.len() > limit as u64 {
        return Err(SandboxError::Io(
            "checkpoint exceeds its byte allowance".into(),
        ));
    }
    (&mut *file)
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    if bytes.len() > limit {
        return Err(SandboxError::Io(
            "checkpoint source grew past its byte allowance".into(),
        ));
    }
    let sha256: [u8; 32] = Sha256::digest(&bytes).into();
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let identity = {
        // `Metadata::volume_serial_number`/`file_index` are still unstable, so
        // ask the OS directly: volume + file index is Windows' equivalent of
        // dev+ino, and it must come from the open handle rather than a path so
        // a swapped target cannot answer for the file we actually inspected.
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        // SAFETY: BY_HANDLE_FILE_INFORMATION is plain C data; all-zero is a valid value to be filled.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the file is open (borrowed) and `info` is live and writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return Err(SandboxError::Io(format!(
                "cannot inspect file identity: {}",
                std::io::Error::last_os_error()
            )));
        }
        format!(
            "{}:{}:{}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
        )
    };
    #[cfg(not(any(unix, windows)))]
    let identity = format!("{}:{:?}", metadata.len(), metadata.modified().ok());
    Ok(GuardedInspection {
        state: GuardedFileState::Present {
            sha256,
            identity,
            len: metadata.len(),
        },
        bytes: Some(bytes),
    })
}

#[cfg(unix)]
fn inspect_capability(capability: &UnixWriteCapability) -> Result<GuardedInspection, SandboxError> {
    inspect_capability_bounded(capability, usize::MAX)
}

#[cfg(unix)]
fn inspect_capability_bounded(
    capability: &UnixWriteCapability,
    limit: usize,
) -> Result<GuardedInspection, SandboxError> {
    let Some(parent) = capability.open_parent(false)? else {
        return Ok(GuardedInspection {
            state: GuardedFileState::Missing,
            bytes: None,
        });
    };
    match open_regular_file_at(&parent, &capability.leaf)? {
        Some(mut file) => inspect_open_file_bounded(&mut file, limit),
        None => Ok(GuardedInspection {
            state: GuardedFileState::Missing,
            bytes: None,
        }),
    }
}

#[cfg(unix)]
fn create_file_at(
    parent: &std::fs::File,
    leaf: &OsStr,
    mode: libc::mode_t,
) -> Result<std::fs::File, SandboxError> {
    use std::os::fd::AsRawFd;
    let leaf = component_cstring(leaf)?;
    // SAFETY: `parent` is open for the call and `leaf` is a live NUL-terminated single component;
    // O_CREAT's mode is passed as the variadic third argument openat expects.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(SandboxError::Io(
            std::io::Error::last_os_error().to_string(),
        ))
    } else {
        Ok(file_from_fd(fd))
    }
}

#[cfg(unix)]
fn unlink_file_at(parent: &std::fs::File, leaf: &OsStr) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    let leaf = component_cstring(leaf)?;
    // SAFETY: `parent` is open for the call and `leaf` is a live NUL-terminated single component.
    let result = unsafe { libc::unlinkat(parent.as_raw_fd(), leaf.as_ptr(), 0) };
    if result == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(SandboxError::Io(error.to_string()))
        }
    }
}

#[cfg(unix)]
fn rename_file_at(parent: &std::fs::File, from: &OsStr, to: &OsStr) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    let from = component_cstring(from)?;
    let to = component_cstring(to)?;
    // SAFETY: `parent` is open for the call and both names are live NUL-terminated single components.
    let result = unsafe {
        libc::renameat(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(
            std::io::Error::last_os_error().to_string(),
        ))
    }
}

/// Publish a newly created file without replacing an intervening entry — only an
/// exclusive rename closes the final syscall-sized race. macOS and Linux use
/// no-replace renames; other Unix uses hard-link publication then unlink.
#[cfg(unix)]
fn publish_new_file_at(
    parent: &std::fs::File,
    from: &OsStr,
    to: &OsStr,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    let from = component_cstring(from)?;
    let to_c = component_cstring(to)?;

    // SAFETY: `parent` is open for the call and both names are live NUL-terminated single components.
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to_c.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    // SAFETY: `parent` is open for the call and both names are live NUL-terminated single components.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    let result = unsafe {
        libc::linkat(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to_c.as_ptr(),
            0,
        )
    };

    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(SandboxError::Conflict(to.to_string_lossy().into_owned()));
        }
        return Err(SandboxError::Io(error.to_string()));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    {
        // The destination link is already durable content if this cleanup
        // fails, so report the failure rather than trying to overwrite it.
        let unlink_result = unsafe { libc::unlinkat(parent.as_raw_fd(), from.as_ptr(), 0) };
        if unlink_result != 0 {
            return Err(SandboxError::Io(
                std::io::Error::last_os_error().to_string(),
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn publish_windows_file(
    temporary: &Path,
    target: &Path,
    target_exists: bool,
    unchanged: impl Fn() -> Result<(), SandboxError>,
) -> Result<(), SandboxError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
        ERROR_UNABLE_TO_MOVE_REPLACEMENT, ERROR_UNABLE_TO_REMOVE_REPLACED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW,
    };

    // Keep the `Path` arguments intact: the error paths below report the
    // human-readable target, which a shadowing UTF-16 buffer cannot supply.
    let temporary_wide: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
    let target_wide: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    // ReplaceFileW atomically merges the replaced file's ACL, attributes,
    // encryption/compression state, object id, and named streams into the
    // replacement. MoveFileExW without REPLACE_EXISTING is the no-clobber
    // publication primitive for a target approved as missing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let error = loop {
        // SAFETY: both paths are NUL-terminated UTF-16 that live through the call; the optional
        // backup name and reserved arguments are null, which both APIs allow.
        let result = unsafe {
            if target_exists {
                ReplaceFileW(
                    target_wide.as_ptr(),
                    temporary_wide.as_ptr(),
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            } else {
                MoveFileExW(
                    temporary_wide.as_ptr(),
                    target_wide.as_ptr(),
                    MOVEFILE_WRITE_THROUGH,
                )
            }
        };
        if result != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        // An editor or virus scanner can hold the target a moment; each retry first re-checks it is unchanged.
        let held = error.raw_os_error().is_some_and(|code| {
            [
                ERROR_ACCESS_DENIED,
                ERROR_SHARING_VIOLATION,
                ERROR_LOCK_VIOLATION,
                ERROR_UNABLE_TO_REMOVE_REPLACED,
                ERROR_UNABLE_TO_MOVE_REPLACEMENT,
            ]
            .contains(&(code as u32))
        });
        if !held || std::time::Instant::now() >= deadline {
            break error;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        unchanged()?;
    };
    if !target_exists && error.kind() == std::io::ErrorKind::AlreadyExists {
        Err(SandboxError::Conflict(target.display().to_string()))
    } else {
        Err(SandboxError::Io(format!(
            "atomic metadata-preserving replacement failed: {error}"
        )))
    }
}

#[cfg(unix)]
fn set_file_mode(file: &std::fs::File, mode: u32) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` is borrowed for the call, so its fd is open; fchmod takes integers.
    let result = unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) };
    if result == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(
            std::io::Error::last_os_error().to_string(),
        ))
    }
}

/// A lost group is best effort (only root may chgrp into it); a lost owner is not.
#[cfg(unix)]
fn restore_failure_is_fatal(source_uid: u32, destination_uid: u32) -> bool {
    source_uid != destination_uid
}

#[cfg(unix)]
fn copy_file_owner_and_mode(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    let source_metadata = source
        .metadata()
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    let destination_metadata = destination
        .metadata()
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    if source_metadata.uid() != destination_metadata.uid()
        || source_metadata.gid() != destination_metadata.gid()
    {
        // SAFETY: `destination` is borrowed for the call, so its fd is open; fchown takes integers.
        let result = unsafe {
            libc::fchown(
                destination.as_raw_fd(),
                source_metadata.uid(),
                source_metadata.gid(),
            )
        };
        if result != 0
            && restore_failure_is_fatal(source_metadata.uid(), destination_metadata.uid())
        {
            return Err(SandboxError::Io(format!(
                "cannot preserve file ownership: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    // chown may clear setuid/setgid, so mode is deliberately restored after it.
    set_file_mode(destination, source_metadata.mode() & 0o7777)
}

#[cfg(target_os = "macos")]
fn copy_acl_and_xattrs(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    let flags = libc::COPYFILE_ACL | libc::COPYFILE_XATTR;
    // SAFETY: both files are borrowed for the call, so their fds are open; the state argument is null, which fcopyfile allows.
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            destination.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(format!(
            "cannot preserve ACLs and extended attributes: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn linux_xattr_unsupported(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOTSUP) || error.raw_os_error() == Some(libc::EOPNOTSUPP)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_linux_xattrs(
    file: &std::fs::File,
) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>, SandboxError> {
    use std::os::fd::AsRawFd;

    const MAX_NAME_LIST: usize = 1024 * 1024;
    const MAX_VALUE: usize = 16 * 1024 * 1024;
    const MAX_TOTAL: usize = 64 * 1024 * 1024;
    let fd = file.as_raw_fd();
    // SAFETY: a null buffer of size 0 asks only for the length; nothing is written.
    let list_len = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0) };
    if list_len < 0 {
        let error = std::io::Error::last_os_error();
        if linux_xattr_unsupported(&error) {
            return Ok(std::collections::BTreeMap::new());
        }
        return Err(SandboxError::Io(format!(
            "cannot enumerate extended attributes: {error}"
        )));
    }
    let list_len = usize::try_from(list_len)
        .map_err(|_| SandboxError::Io("extended-attribute list is too large".into()))?;
    if list_len > MAX_NAME_LIST {
        return Err(SandboxError::Io(format!(
            "extended-attribute name list exceeds {MAX_NAME_LIST} bytes"
        )));
    }
    let mut names = vec![0u8; list_len];
    if list_len != 0 {
        // SAFETY: the pointer and length describe `names`; a list grown meanwhile fails with ERANGE, not an overrun.
        let got = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len()) };
        if got < 0 {
            return Err(SandboxError::Io(format!(
                "cannot read extended-attribute names: {}",
                std::io::Error::last_os_error()
            )));
        }
        names.truncate(usize::try_from(got).unwrap_or(0).min(names.len()));
    }

    let mut attributes = std::collections::BTreeMap::new();
    let mut total = 0usize;
    for raw_name in names.split_inclusive(|byte| *byte == 0) {
        if raw_name.is_empty() {
            continue;
        }
        if raw_name.last() != Some(&0) || raw_name.len() == 1 {
            return Err(SandboxError::Io(
                "filesystem returned a malformed extended-attribute name list".into(),
            ));
        }
        let name = std::ffi::CString::from_vec_with_nul(raw_name.to_vec())
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        // SAFETY: `name` is NUL-terminated; a null buffer of size 0 asks only for the length.
        let value_len = unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) };
        if value_len < 0 {
            return Err(SandboxError::Io(format!(
                "cannot size extended attribute {:?}: {}",
                name,
                std::io::Error::last_os_error()
            )));
        }
        let value_len = usize::try_from(value_len)
            .map_err(|_| SandboxError::Io("extended-attribute value is too large".into()))?;
        if value_len > MAX_VALUE {
            return Err(SandboxError::Io(format!(
                "extended attribute {:?} exceeds {MAX_VALUE} bytes",
                name
            )));
        }
        total = total
            .checked_add(value_len)
            .ok_or_else(|| SandboxError::Io("extended-attribute aggregate size overflow".into()))?;
        if total > MAX_TOTAL {
            return Err(SandboxError::Io(format!(
                "extended attributes exceed the {MAX_TOTAL}-byte aggregate ceiling"
            )));
        }
        let mut value = vec![0u8; value_len];
        if value_len != 0 {
            // SAFETY: the pointer and length describe `value`; a value grown meanwhile fails with ERANGE.
            let got = unsafe {
                libc::fgetxattr(fd, name.as_ptr(), value.as_mut_ptr().cast(), value.len())
            };
            if got < 0 {
                return Err(SandboxError::Io(format!(
                    "cannot read extended attribute {:?}: {}",
                    name,
                    std::io::Error::last_os_error()
                )));
            }
            value.truncate(usize::try_from(got).unwrap_or(0).min(value.len()));
        }
        attributes.insert(name.to_bytes().to_vec(), value);
    }
    Ok(attributes)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_acl_and_xattrs(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;

    let source_attributes = read_linux_xattrs(source)?;
    let destination_attributes = read_linux_xattrs(destination)?;
    for name in destination_attributes
        .keys()
        .filter(|name| !source_attributes.contains_key(*name))
    {
        let name = std::ffi::CString::new(name.as_slice())
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        // SAFETY: `destination` is open (borrowed) and `name` is NUL-terminated.
        let result = unsafe { libc::fremovexattr(destination.as_raw_fd(), name.as_ptr()) };
        if result != 0 {
            return Err(SandboxError::Io(format!(
                "cannot remove destination-only extended attribute {:?}: {}",
                name,
                std::io::Error::last_os_error()
            )));
        }
    }
    for (name, value) in source_attributes {
        if destination_attributes.get(&name) == Some(&value) {
            continue;
        }
        let name =
            std::ffi::CString::new(name).map_err(|error| SandboxError::Io(error.to_string()))?;
        let value_ptr = if value.is_empty() {
            std::ptr::null()
        } else {
            value.as_ptr().cast()
        };
        // SAFETY: `destination` is open, `name` is NUL-terminated, and `value_ptr` is null only
        // for an empty value, otherwise `value`'s live bytes of the length passed.
        let result = unsafe {
            libc::fsetxattr(
                destination.as_raw_fd(),
                name.as_ptr(),
                value_ptr,
                value.len(),
                0,
            )
        };
        if result != 0 {
            return Err(SandboxError::Io(format!(
                "cannot preserve extended attribute {:?}: {}",
                name,
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
fn copy_acl_and_xattrs(
    _source: &std::fs::File,
    _destination: &std::fs::File,
) -> Result<(), SandboxError> {
    Err(SandboxError::Io(
        "metadata-preserving replacement is unavailable on this Unix platform; refusing to drop ACLs or extended attributes"
            .into(),
    ))
}

#[cfg(target_os = "macos")]
fn copy_file_flags(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;
    // SAFETY: stat is plain C data; all-zero is a valid value for fstat to fill.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `source` is borrowed, so its fd is open; `status` is a live, writable stat.
    if unsafe { libc::fstat(source.as_raw_fd(), &mut status) } != 0 {
        return Err(SandboxError::Io(format!(
            "cannot inspect file flags: {}",
            std::io::Error::last_os_error()
        )));
    }
    let flags = status.st_flags;
    let write_blocking =
        libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
    if flags & write_blocking != 0 {
        return Err(SandboxError::Io(
            "file has immutable/append-only flags; refusing an atomic replacement that cannot preserve them safely"
                .into(),
        ));
    }
    // SAFETY: `destination` is borrowed, so its fd is open; fchflags takes integers.
    if unsafe { libc::fchflags(destination.as_raw_fd(), flags) } == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(format!(
            "cannot preserve file flags: {}",
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_file_flags(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    use std::os::fd::AsRawFd;

    const FS_IMMUTABLE_FL: libc::c_long = 0x0000_0010;
    const FS_APPEND_FL: libc::c_long = 0x0000_0020;
    const FS_FL_USER_MODIFIABLE: libc::c_long = 0x0003_80ff;
    let mut flags: libc::c_long = 0;
    // SAFETY: `source` is open (borrowed) and `flags` is a live, writable long, as FS_IOC_GETFLAGS expects.
    if unsafe { libc::ioctl(source.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error().is_some_and(|code| {
            code == libc::ENOTTY || code == libc::EOPNOTSUPP || code == libc::ENOSYS
        }) {
            return Ok(());
        }
        return Err(SandboxError::Io(format!(
            "cannot inspect file flags: {error}"
        )));
    }
    let flags = flags & FS_FL_USER_MODIFIABLE;
    if flags & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 {
        return Err(SandboxError::Io(
            "file has immutable/append-only flags; refusing an atomic replacement that cannot preserve them safely"
                .into(),
        ));
    }
    let mut flags_to_set = flags;
    // SAFETY: `destination` is open (borrowed) and `flags_to_set` is a live long, as FS_IOC_SETFLAGS expects.
    if unsafe {
        libc::ioctl(
            destination.as_raw_fd(),
            libc::FS_IOC_SETFLAGS,
            &mut flags_to_set,
        )
    } == 0
    {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // A filesystem can answer GETFLAGS yet refuse SETFLAGS (tmpfs does). With
    // zero flags to carry over the refusal loses nothing; only a real flag set
    // that cannot be copied makes the atomic replacement unsafe.
    let unsupported = error.raw_os_error().is_some_and(|code| {
        code == libc::ENOTTY || code == libc::EOPNOTSUPP || code == libc::ENOSYS
    });
    if unsupported && flags == 0 {
        Ok(())
    } else {
        Err(SandboxError::Io(format!(
            "cannot preserve file flags: {error}"
        )))
    }
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
fn copy_file_flags(
    _source: &std::fs::File,
    _destination: &std::fs::File,
) -> Result<(), SandboxError> {
    Ok(())
}

#[cfg(unix)]
fn copy_required_metadata(
    source: &std::fs::File,
    destination: &std::fs::File,
) -> Result<(), SandboxError> {
    copy_acl_and_xattrs(source, destination)?;
    copy_file_owner_and_mode(source, destination)?;
    copy_file_flags(source, destination)
}

/// The owner's own state folder, through any links on its way: snapshots open it refusing links,
/// so a linked home would otherwise lose every backup. Windows keeps its plain form.
fn without_links(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        return path;
    }
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    while !existing.exists() {
        let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
            return path;
        };
        missing.push(name.to_owned());
        existing = parent;
    }
    let Ok(mut real) = existing.canonicalize() else {
        return path;
    };
    real.extend(missing.into_iter().rev());
    real
}

#[cfg(unix)]
/// `sealed: false` defers the device flush to one `seal_command_snapshots` call.
fn write_snapshot_capability(
    snapshots: &Path,
    source: &std::fs::File,
    bytes: &[u8],
    sealed: bool,
) -> Result<String, SandboxError> {
    use std::io::Write;
    let directory = open_absolute_dir(snapshots, true)?
        .ok_or_else(|| SandboxError::Io("snapshot directory is unavailable".into()))?;
    let id = ulid::Ulid::new().to_string();
    let leaf = OsString::from(&id);
    let mut file = create_file_at(&directory, &leaf, 0o600)?;
    if let Err(error) = (|| {
        file.write_all(bytes)
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        copy_required_metadata(source, &file)?;
        if !sealed {
            // Off Linux the data reaches the drive here and the seal flushes its cache;
            // Linux's seal writes the whole filesystem with one syncfs.
            #[cfg(not(target_os = "linux"))]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: `file` is borrowed, so its fd is open; fsync takes an integer.
                if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
                    return Err(SandboxError::Io(
                        std::io::Error::last_os_error().to_string(),
                    ));
                }
            }
            return Ok(());
        }
        file.sync_all()
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        directory
            .sync_all()
            .map_err(|error| SandboxError::Io(error.to_string()))
    })() {
        let _ = unlink_file_at(&directory, &leaf);
        return Err(error);
    }
    Ok(id)
}

#[cfg(unix)]
fn remove_snapshot_capability(snapshots: &Path, id: &str) {
    if let Ok(Some(directory)) = open_absolute_dir(snapshots, false) {
        let _ = unlink_file_at(&directory, OsStr::new(id));
    }
}

#[cfg(unix)]
fn write_through_capability(
    capability: &UnixWriteCapability,
    snapshots: &Path,
    contents: &[u8],
    expected: Option<&GuardedFileState>,
) -> Result<Option<String>, SandboxError> {
    use std::io::Write;

    let parent = capability
        .open_parent(true)?
        .ok_or_else(|| SandboxError::Io("write parent is unavailable".into()))?;
    let existing = open_regular_file_at(&parent, &capability.leaf)?;
    let (initial, original_file) = match existing {
        Some(file) => {
            let metadata_source = file
                .try_clone()
                .map_err(|error| SandboxError::Io(error.to_string()))?;
            (inspect_open_file(file)?, Some(metadata_source))
        }
        None => (
            GuardedInspection {
                state: GuardedFileState::Missing,
                bytes: None,
            },
            None,
        ),
    };
    if expected.is_some_and(|expected| expected != &initial.state) {
        return Err(SandboxError::Conflict(
            capability.leaf.to_string_lossy().into_owned(),
        ));
    }

    let snapshot_id = match (&initial.bytes, &original_file) {
        (Some(bytes), Some(source)) => {
            Some(write_snapshot_capability(snapshots, source, bytes, true)?)
        }
        _ => None,
    };
    let mut temporary = capability.leaf.clone();
    temporary.push(format!(".medha-tmp-{}", ulid::Ulid::new()));
    let mut temp_file = match create_file_at(&parent, &temporary, 0o666) {
        Ok(file) => file,
        Err(error) => {
            if let Some(id) = &snapshot_id {
                remove_snapshot_capability(snapshots, id);
            }
            return Err(error);
        }
    };
    let prepare = (|| {
        temp_file
            .write_all(contents)
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        if let Some(source) = &original_file {
            copy_required_metadata(source, &temp_file)?;
        }
        temp_file
            .sync_all()
            .map_err(|error| SandboxError::Io(error.to_string()))
    })();
    if let Err(error) = prepare {
        let _ = unlink_file_at(&parent, &temporary);
        if let Some(id) = &snapshot_id {
            remove_snapshot_capability(snapshots, id);
        }
        return Err(error);
    }

    // Re-open through the held parent handle immediately before replacement.
    // This detects create/delete/replace/content changes by other processes,
    // including same-content inode replacement.
    let current = match open_regular_file_at(&parent, &capability.leaf)? {
        Some(file) => inspect_open_file(file)?,
        None => GuardedInspection {
            state: GuardedFileState::Missing,
            bytes: None,
        },
    };
    if current.state != initial.state {
        let _ = unlink_file_at(&parent, &temporary);
        if let Some(id) = &snapshot_id {
            remove_snapshot_capability(snapshots, id);
        }
        return Err(SandboxError::Conflict(
            capability.leaf.to_string_lossy().into_owned(),
        ));
    }

    let publish = if initial.state == GuardedFileState::Missing {
        publish_new_file_at(&parent, &temporary, &capability.leaf)
    } else {
        rename_file_at(&parent, &temporary, &capability.leaf)
    };
    if let Err(error) = publish {
        let _ = unlink_file_at(&parent, &temporary);
        if let Some(id) = &snapshot_id {
            remove_snapshot_capability(snapshots, id);
        }
        return Err(error);
    }
    let published = (|| {
        parent
            .sync_all()
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        let file = open_regular_file_at(&parent, &capability.leaf)?
            .ok_or_else(|| SandboxError::Io("published file disappeared".into()))?;
        inspect_open_file(file)
    })();
    verify_publication(published, contents, snapshot_id)
}

fn verify_publication(
    inspection: Result<GuardedInspection, SandboxError>,
    intended: &[u8],
    snapshot: Option<String>,
) -> Result<Option<String>, SandboxError> {
    match inspection {
        Ok(actual) if actual.bytes.as_deref() == Some(intended) => Ok(snapshot),
        result => Err(SandboxError::Published {
            snapshot,
            message: match result {
                Ok(_) => "published content differs from the intended bytes; no automatic rollback was attempted".into(),
                Err(error) => error.to_string(),
            },
        }),
    }
}

#[cfg(unix)]
fn restore_through_capability(
    capability: &UnixWriteCapability,
    snapshots: &Path,
    snapshot: Option<&str>,
) -> Result<(), SandboxError> {
    use std::io::Write;

    let Some(id) = snapshot else {
        if let Some(parent) = capability.open_parent(false)? {
            unlink_file_at(&parent, &capability.leaf)?;
            parent
                .sync_all()
                .map_err(|error| SandboxError::Io(error.to_string()))?;
        }
        return Ok(());
    };

    let snapshot_dir = open_absolute_dir(snapshots, false)?
        .ok_or_else(|| SandboxError::Io("snapshot directory is unavailable".into()))?;
    let snapshot_file = open_regular_file_at(&snapshot_dir, OsStr::new(id))?
        .ok_or_else(|| SandboxError::Io(format!("snapshot {id} does not exist")))?;
    let metadata_source = snapshot_file
        .try_clone()
        .map_err(|error| SandboxError::Io(error.to_string()))?;
    let inspection = inspect_open_file(snapshot_file)?;
    let bytes = inspection
        .bytes
        .ok_or_else(|| SandboxError::Io(format!("snapshot {id} is empty or unavailable")))?;

    let parent = capability
        .open_parent(true)?
        .ok_or_else(|| SandboxError::Io("restore parent is unavailable".into()))?;
    let mut temporary = capability.leaf.clone();
    temporary.push(format!(".medha-restore-{}", ulid::Ulid::new()));
    let mut temp_file = create_file_at(&parent, &temporary, 0o600)?;
    let prepared = (|| {
        temp_file
            .write_all(&bytes)
            .map_err(|error| SandboxError::Io(error.to_string()))?;
        copy_required_metadata(&metadata_source, &temp_file)?;
        temp_file
            .sync_all()
            .map_err(|error| SandboxError::Io(error.to_string()))
    })();
    if let Err(error) = prepared {
        let _ = unlink_file_at(&parent, &temporary);
        return Err(error);
    }
    if let Err(error) = rename_file_at(&parent, &temporary, &capability.leaf) {
        let _ = unlink_file_at(&parent, &temporary);
        return Err(error);
    }
    parent
        .sync_all()
        .map_err(|error| SandboxError::Io(error.to_string()))
}

fn read_line_range_bounded<R: std::io::Read>(
    reader: R,
    file_len: u64,
    start_line: u64,
    limit: Option<u64>,
    max_input_bytes: u64,
    max_output_bytes: usize,
) -> Result<LineRangeRead, SandboxError> {
    use std::io::BufRead;

    if max_input_bytes == 0 {
        return Err(SandboxError::Io(
            "line-range input byte ceiling must be greater than zero".into(),
        ));
    }
    let limited = reader.take(max_input_bytes);
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, limited);
    let mut content = Vec::with_capacity(max_output_bytes.min(64 * 1024));
    let mut bytes_scanned = 0u64;
    let mut line = 1u64;
    let mut newline_count = 0u64;
    let mut last_was_newline = false;
    let mut saw_input = false;
    let mut returned_lines = 0u64;
    let mut last_selected_line = None;
    let mut stopped_at_limit = limit == Some(0);

    while !stopped_at_limit {
        let (consumed, stop) = {
            let available = reader
                .fill_buf()
                .map_err(|error| SandboxError::Io(error.to_string()))?;
            if available.is_empty() {
                break;
            }
            let mut consumed = 0usize;
            let mut stop = false;
            while consumed < available.len() {
                let rest = &available[consumed..];
                let segment_len = rest
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(rest.len(), |newline| newline + 1);
                let segment = &rest[..segment_len];
                let selected = line >= start_line;
                if selected {
                    let new_len = content.len().checked_add(segment.len()).ok_or_else(|| {
                        SandboxError::Io("line-range output size overflow".into())
                    })?;
                    if new_len > max_output_bytes {
                        return Err(SandboxError::Io(format!(
                            "requested line range exceeds the {max_output_bytes}-byte output ceiling; use a smaller offset/limit or grep"
                        )));
                    }
                    content.extend_from_slice(segment);
                    last_selected_line = Some(line);
                }
                consumed += segment_len;
                bytes_scanned = bytes_scanned.saturating_add(segment_len as u64);
                saw_input = true;
                last_was_newline = segment.last() == Some(&b'\n');
                if last_was_newline {
                    newline_count = newline_count.saturating_add(1);
                    if selected {
                        returned_lines = returned_lines.saturating_add(1);
                    }
                    line = line.saturating_add(1);
                    if limit.is_some_and(|limit| returned_lines >= limit) {
                        stop = true;
                        break;
                    }
                }
            }
            (consumed, stop)
        };
        reader.consume(consumed);
        stopped_at_limit = stop;
    }

    let reached_eof = bytes_scanned >= file_len;
    if !stopped_at_limit && !reached_eof {
        return Err(SandboxError::Io(format!(
            "requested line range requires scanning more than the {max_input_bytes}-byte input ceiling; use grep or a nearer offset"
        )));
    }

    let total_lines = reached_eof.then(|| {
        if !saw_input {
            0
        } else {
            newline_count + u64::from(!last_was_newline)
        }
    });
    let effective_start = total_lines
        .map(|total| start_line.saturating_sub(1).min(total).saturating_add(1))
        .unwrap_or(start_line);
    let end_line = last_selected_line.unwrap_or_else(|| effective_start.saturating_sub(1));
    let beyond_eof =
        total_lines.is_some_and(|total| total > 0 && start_line.saturating_sub(1) >= total);

    let content = String::from_utf8(content)
        .map_err(|error| SandboxError::Io(format!("file is not valid UTF-8: {error}")))?;
    Ok(LineRangeRead {
        content,
        start_line: effective_start,
        end_line,
        total_lines,
        has_more: !reached_eof,
        beyond_eof,
        bytes_scanned,
    })
}

/// A workspace sandbox with permission management for out-of-workspace access.
pub struct WorkspaceSandbox {
    root: PathBuf,
    snapshots: PathBuf,
    command_snapshots: Option<PathBuf>,
    permission_manager: Arc<PermissionManager>,
    /// Backend that runs shell/build/VCS commands (host or OS-native jail).
    exec: Arc<dyn ExecBackend>,
    /// Serializes read-modify-write operations by resolved physical target.
    write_locks: Arc<WriteLockTable>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecIntent {
    /// The command has no filesystem mutation mode. A repeated denial must not
    /// turn `rg`, `grep`, or another reader into a write-capable process.
    ReadOnly,
    /// The denied root is an explicit mutation target.
    Write,
    /// Start with least-privilege read access, but allow a second, separately
    /// approved write prompt if that read-only retry proves insufficient.
    Unknown,
}

/// Eight cards cover four unknown roots that each need Read then Write.
const MAX_EXEC_ESCALATION_PROMPTS: usize = 8;

fn command_name(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
}

fn resolve_prospective(path: &Path) -> Option<PathBuf> {
    let mut ancestor = path;
    let mut missing = Vec::new();
    while !ancestor.exists() {
        missing.push(ancestor.file_name()?.to_os_string());
        ancestor = ancestor.parent()?;
    }
    let mut resolved = ancestor.canonicalize().ok()?;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Some(resolved)
}

fn operand_root(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = raw.trim_matches(['\'', '"']);
    if raw.is_empty() || raw.contains(['$', '`']) {
        return None;
    }
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let root = if path.is_dir() {
        path
    } else {
        path.parent()?.to_path_buf()
    };
    resolve_prospective(&root)
}

fn operand_names(args: &[String]) -> Vec<&str> {
    let mut after_options = false;
    args.iter()
        .filter_map(|arg| {
            if !after_options && arg == "--" {
                after_options = true;
                return None;
            }
            (after_options || !arg.starts_with('-')).then_some(arg.as_str())
        })
        .collect()
}

fn target_directory_arg(args: &[String]) -> Option<&str> {
    args.windows(2)
        .find_map(|pair| {
            matches!(pair[0].as_str(), "-t" | "--target-directory").then_some(pair[1].as_str())
        })
        .or_else(|| {
            args.iter()
                .find_map(|arg| arg.strip_prefix("--target-directory="))
        })
}

fn candidate_matches_operand(candidate: &Path, operand: &str, cwd: &Path) -> bool {
    operand_root(operand, cwd).is_some_and(|root| candidate == root || candidate.starts_with(root))
}

/// Classify the denied root, not the executable: `cp` reads its source and writes
/// its destination, so a program-name grant would turn a read into an overwrite.
fn command_intent(command: &str, args: &[String], cwd: &Path, candidate: &Path) -> ExecIntent {
    if shell_reader::program_reads_only(command, args) {
        return ExecIntent::ReadOnly;
    }
    let operands = operand_names(args);
    let matches = |operand: &&str| candidate_matches_operand(candidate, operand, cwd);
    match command {
        // Rename mutates both parents: the source entry is removed and the
        // destination entry is created/replaced.
        "mv" => operands.iter().any(matches).then_some(ExecIntent::Write),
        // Copy/install/link sources are read-only; only their destination is a
        // write target. Target-directory flags take precedence over the final
        // positional operand.
        "cp" | "install" | "ln" => {
            let destinations: Vec<&str> = if command == "install"
                && args.iter().any(|arg| arg == "-d" || arg == "--directory")
            {
                operands.clone()
            } else if let Some(target) = target_directory_arg(args) {
                vec![target]
            } else if operands.len() >= 2 {
                operands.last().copied().into_iter().collect()
            } else {
                Vec::new()
            };
            if destinations.iter().any(matches) {
                Some(ExecIntent::Write)
            } else if operands.iter().any(matches) {
                Some(ExecIntent::ReadOnly)
            } else {
                None
            }
        }
        "dd" => {
            let output = args.iter().find_map(|arg| arg.strip_prefix("of="));
            let input = args.iter().find_map(|arg| arg.strip_prefix("if="));
            if output.is_some_and(|path| candidate_matches_operand(candidate, path, cwd)) {
                Some(ExecIntent::Write)
            } else if input.is_some_and(|path| candidate_matches_operand(candidate, path, cwd)) {
                Some(ExecIntent::ReadOnly)
            } else {
                None
            }
        }
        "rm" | "touch" | "mkdir" | "rmdir" | "tee" | "truncate" | "chmod" | "chown" | "chgrp" => {
            operands.iter().any(matches).then_some(ExecIntent::Write)
        }
        "sed" if args.iter().any(|arg| arg == "-i" || arg.starts_with("-i")) => {
            operands.iter().any(matches).then_some(ExecIntent::Write)
        }
        "find"
            if args
                .iter()
                .any(|arg| matches!(arg.as_str(), "-delete" | "-exec" | "-execdir")) =>
        {
            operands.iter().any(matches).then_some(ExecIntent::Write)
        }
        _ => None,
    }
    .unwrap_or(ExecIntent::Unknown)
}

fn shell_command(req: &ExecRequest) -> Option<&str> {
    matches!(command_name(&req.program), "sh" | "bash" | "zsh" | "dash")
        .then(|| {
            req.args
                .windows(2)
                .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
        })
        .flatten()
}

/// Where a written redirect lands: the target's folder, so the grant covers only the output.
fn redirection_root(target: &str, cwd: &Path) -> Option<PathBuf> {
    let path = cwd.join(target);
    let root = if path.is_dir() {
        path
    } else {
        path.parent()?.to_path_buf()
    };
    resolve_prospective(&root)
}

fn exec_denial_intent(req: &ExecRequest, candidate: &Path) -> ExecIntent {
    let Some(shell) = shell_command(req) else {
        return command_intent(command_name(&req.program), &req.args, &req.cwd, candidate);
    };
    let reading = shell_reader::read(shell);
    let redirected = reading
        .commands
        .iter()
        .flat_map(|command| &command.redirects)
        .any(|redirect| {
            redirect.writes()
                && redirect
                    .target
                    .literal_text()
                    .and_then(|target| redirection_root(target, &req.cwd))
                    .is_some_and(|root| root == candidate)
        });
    if redirected {
        return ExecIntent::Write;
    }
    let intents: Vec<ExecIntent> = reading
        .commands
        .iter()
        .map(|command| match command.program() {
            Some(program) => {
                let args: Vec<String> = program.args.iter().map(|arg| arg.text.clone()).collect();
                command_intent(&program.name, &args, &req.cwd, candidate)
            }
            None => ExecIntent::Unknown,
        })
        .collect();
    if intents.contains(&ExecIntent::Write) {
        ExecIntent::Write
    } else if reading.complete
        && !intents.is_empty()
        && intents.iter().all(|intent| *intent == ExecIntent::ReadOnly)
    {
        ExecIntent::ReadOnly
    } else {
        ExecIntent::Unknown
    }
}

/// Add one request-local grant while retaining every earlier Once approval
/// needed by the same command. Broader roots subsume narrower roots, and Write
/// also subsumes Read over the same subtree.
fn add_request_grant(
    req: &mut ExecRequest,
    root: PathBuf,
    permission: permissions::PermissionType,
) {
    let covered_by = |granted: &PathBuf| root.starts_with(granted);
    match permission {
        permissions::PermissionType::Read => {
            if req.read_roots.iter().any(covered_by) || req.write_roots.iter().any(covered_by) {
                return;
            }
            req.read_roots.retain(|granted| !granted.starts_with(&root));
            req.read_roots.push(root);
        }
        permissions::PermissionType::Write => {
            if req.write_roots.iter().any(covered_by) {
                return;
            }
            req.write_roots
                .retain(|granted| !granted.starts_with(&root));
            req.read_roots.retain(|granted| !granted.starts_with(&root));
            req.write_roots.push(root);
        }
    }
}

/// Whether a shell command changes its own folder (`cd`, `pushd`), so a relative path in it is not under its workdir.
pub fn changes_folder(command: &str) -> bool {
    command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '{' | '}'))
        .any(|word| word == "cd" || word == "pushd")
}

/// Invocation-local admission shared by fixed-program and owned shell runners.
/// Call `approve_retry` only after the previous process has fully settled.
pub struct ExecInvocation<'a> {
    sandbox: &'a WorkspaceSandbox,
    request: ExecRequest,
    working_dir: Option<PathBuf>,
    prompted: Vec<(PathBuf, permissions::PermissionType)>,
    /// The user approved this one run outside the jail.
    outside_sandbox: bool,
    /// A process the command leaves running with its output redirected lives on.
    keep_detached: bool,
}

impl<'a> ExecInvocation<'a> {
    fn new(sandbox: &'a WorkspaceSandbox, mut request: ExecRequest) -> Self {
        let access = kernel::execution_access();
        request.read_roots.extend(access.read_paths);
        request.write_roots.extend(access.write_paths);
        Self {
            sandbox,
            request,
            working_dir: None,
            prompted: Vec::new(),
            outside_sandbox: access.outside_sandbox,
            keep_detached: false,
        }
    }

    /// Let what the command leaves running with its output redirected live on, as a shell does.
    pub fn keeping_detached(mut self) -> Self {
        self.keep_detached = true;
        self
    }

    /// Inside the OS jail, a failure may be a policy denial rather than the command's own.
    pub fn jailed(&self) -> bool {
        self.backend().label() == "native"
    }

    fn backend(&self) -> &dyn ExecBackend {
        if self.outside_sandbox {
            &HostBackend
        } else {
            self.sandbox.exec.as_ref()
        }
    }

    pub fn spawn_background(&self) -> Result<crate::exec::BgProc, ExecError> {
        self.spawn_limited(exec::CaptureLimits::standard())
    }

    /// `spawn_background` with a pseudo-terminal for the command, on the same sandboxed command.
    pub fn spawn_with_terminal(&self) -> Result<crate::exec::BgProc, ExecError> {
        self.spawn_limited(exec::CaptureLimits::standard().with_terminal())
    }

    /// `spawn_background` with its output kept in files, on the same sandboxed command.
    pub fn spawn_with_output(
        &self,
        output: exec::OutputFiles,
    ) -> Result<crate::exec::BgProc, ExecError> {
        self.spawn_limited(exec::CaptureLimits::standard().with_output(output))
    }

    fn spawn_limited(&self, limits: exec::CaptureLimits) -> Result<crate::exec::BgProc, ExecError> {
        if self.outside_sandbox && self.sandbox.exec.requires_strict_cleanup() {
            return Err(ExecError::Unavailable(
                "strict cleanup cannot run a command outside its container".into(),
            ));
        }
        // A backend that promises strict cleanup leaves nothing running behind a command.
        let limits = if self.keep_detached && !self.backend().requires_strict_cleanup() {
            limits.keeping_detached()
        } else {
            limits
        };
        self.backend()
            .spawn_owned(&self.request, self.working_dir.as_deref(), limits)
    }

    pub fn with_working_dir(mut self, dir: PathBuf) -> Self {
        self.working_dir = Some(dir);
        self
    }

    /// Permission evidence only; arbitrary shell commands must not be replayed.
    pub fn denied_paths(&self, output: &ExecOutput) -> Vec<PathBuf> {
        if !self.jailed() {
            return Vec::new();
        }
        exec::escalation_candidates(
            output,
            &self.sandbox.root,
            &self.sandbox.permission_manager.approved_roots(),
            permissions::PermissionType::Write,
            self.refused_in(),
        )
    }

    /// Where a refusal naming no full path happened: the command's folder, unless the command changes folder itself.
    fn refused_in(&self) -> Option<&Path> {
        let moves = self.request.args.iter().any(|arg| changes_folder(arg));
        self.working_dir.as_deref().filter(|_| !moves)
    }

    /// Ask for the minimum missing path capability supported by a native-jail
    /// denial. Host/container failures cannot be repaired by local path grants.
    pub async fn approve_retry(&mut self, output: &ExecOutput) -> bool {
        // Pipelines and trailing commands can mask the failing exit code.
        if !self.jailed() || self.prompted.len() >= MAX_EXEC_ESCALATION_PROMPTS {
            return false;
        }
        let approved = self.sandbox.permission_manager.approved_roots();
        // Discover candidates against both capabilities. A root already
        // approved for Read must still be visible here if the read-only
        // retry proves that this unknown command genuinely needs Write.
        let mut candidates = exec::escalation_candidates(
            output,
            &self.sandbox.root,
            &approved,
            permissions::PermissionType::Read,
            self.refused_in(),
        );
        for candidate in exec::escalation_candidates(
            output,
            &self.sandbox.root,
            &approved,
            permissions::PermissionType::Write,
            self.refused_in(),
        ) {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        let next = candidates.into_iter().find_map(|candidate| {
            let intent = exec_denial_intent(&self.request, &candidate);
            let permissions: &[permissions::PermissionType] = match intent {
                ExecIntent::ReadOnly => &[permissions::PermissionType::Read],
                ExecIntent::Write => &[permissions::PermissionType::Write],
                ExecIntent::Unknown => &[
                    permissions::PermissionType::Read,
                    permissions::PermissionType::Write,
                ],
            };
            permissions.iter().copied().find_map(|permission| {
                let key = (candidate.clone(), permission);
                (!self.prompted.contains(&key) && !approved.is_allowed(&candidate, permission))
                    .then_some(key)
            })
        });
        let Some((candidate, permission)) = next else {
            return false;
        };
        self.prompted.push((candidate.clone(), permission));
        let shown = match self.request.args.as_slice() {
            [flag, command] if flag == "-c" => command.clone(),
            _ => format!("{} {}", self.request.program, self.request.args.join(" ")),
        };
        let detail =
            format!("Allow access to the displayed path and retry this command:\n  {shown}");
        let Ok(resolved) = self
            .sandbox
            .permission_manager
            .request_permission_with_detail(&candidate, permission, Some(&detail))
            .await
        else {
            return false;
        };
        let once = !approved.is_allowed(&resolved, permission);
        if once {
            add_request_grant(&mut self.request, resolved, permission);
        }
        true
    }
}

impl WorkspaceSandbox {
    /// Create a new sandbox with permission management. `trust_path` must be a
    /// machine-local file outside the workspace — repository files such as
    /// `medha.lock` are rejected as trust sources.
    pub fn new(
        root: impl Into<PathBuf>,
        trust_path: impl Into<PathBuf>,
        audit_path: impl Into<PathBuf>,
        human_gate: Option<Arc<dyn HumanGate>>,
    ) -> Result<Self, SandboxError> {
        Self::new_with_roots(
            root,
            trust_path,
            audit_path,
            human_gate,
            ApprovedRoots::default(),
        )
    }

    /// Like [`new`](Self::new), but grants publish into `approved` — the live
    /// handle the exec backend snapshots per command, so one approval opens both
    /// enforcement paths. Trust-file grants land there at construction.
    pub fn new_with_roots(
        root: impl Into<PathBuf>,
        trust_path: impl Into<PathBuf>,
        audit_path: impl Into<PathBuf>,
        human_gate: Option<Arc<dyn HumanGate>>,
        approved: ApprovedRoots,
    ) -> Result<Self, SandboxError> {
        Self::build(root, trust_path, audit_path, human_gate, approved, None)
    }

    /// Like [`new_with_roots`](Self::new_with_roots), but a trust file under
    /// `state_root` (`$MEDHA_HOME`) is accepted even when the workspace is its
    /// ancestor, since no checked-out repository can populate that directory.
    pub fn new_with_state_root(
        root: impl Into<PathBuf>,
        trust_path: impl Into<PathBuf>,
        audit_path: impl Into<PathBuf>,
        human_gate: Option<Arc<dyn HumanGate>>,
        approved: ApprovedRoots,
        state_root: impl Into<PathBuf>,
    ) -> Result<Self, SandboxError> {
        Self::build(
            root,
            trust_path,
            audit_path,
            human_gate,
            approved,
            Some(state_root.into()),
        )
    }

    fn build(
        root: impl Into<PathBuf>,
        trust_path: impl Into<PathBuf>,
        audit_path: impl Into<PathBuf>,
        human_gate: Option<Arc<dyn HumanGate>>,
        approved: ApprovedRoots,
        state_root: Option<PathBuf>,
    ) -> Result<Self, SandboxError> {
        let root = root.into();
        let root = root.canonicalize().unwrap_or(root);
        let snapshots = root.join(".medha").join("snapshots");

        let mut permission_manager = match state_root {
            Some(state_root) => PermissionManager::new_with_state_root(
                &root, trust_path, audit_path, approved, state_root,
            )?,
            None => PermissionManager::new_with_roots(&root, trust_path, audit_path, approved)?,
        };
        if let Some(gate) = human_gate {
            permission_manager.set_human_gate(gate);
        }

        Ok(Self {
            root,
            snapshots,
            command_snapshots: None,
            permission_manager: Arc::new(permission_manager),
            exec: Arc::new(HostBackend),
            write_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Create a hard jail with no out-of-workspace access.
    pub fn new_jailed(root: impl Into<PathBuf>) -> Result<Self, SandboxError> {
        let root = root.into();
        let root = root.canonicalize().unwrap_or(root);
        let snapshots = root.join(".medha").join("snapshots");

        // No trust file and no human gate: repository content can never open
        // an out-of-workspace path in this hard-jail mode.
        let permission_manager =
            PermissionManager::new_jailed(&root, root.join("medha_audit.log"))?;

        Ok(Self {
            root,
            snapshots,
            command_snapshots: None,
            permission_manager: Arc::new(permission_manager),
            exec: Arc::new(HostBackend),
            write_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Resolve and authorise `path`, then lock its canonical physical target.
    /// Hold the guard across a read-modify-write. Resolution precedes lock
    /// selection because `x`, `./x`, an absolute path and a symlink are one file.
    pub async fn path_guard(&self, path: &str) -> Result<WritePathGuard, SandboxError> {
        let resolved = self.resolve_for_write(path).await?;
        self.guard_resolved(resolved).await
    }

    async fn guard_resolved(&self, resolved: PathBuf) -> Result<WritePathGuard, SandboxError> {
        let lock = self.path_lock(&resolved);
        let guard = lock.mutex.clone().lock_owned().await;
        #[cfg(unix)]
        let capability = {
            let target = resolved.clone();
            match tokio::task::spawn_blocking(move || UnixWriteCapability::open(&target)).await {
                Ok(Ok(capability)) => capability,
                Ok(Err(error)) => return Err(error),
                Err(error) => return Err(SandboxError::Io(error.to_string())),
            }
        };
        Ok(WritePathGuard {
            resolved,
            #[cfg(unix)]
            capability,
            _guard: guard,
            _lock: lock,
        })
    }

    fn path_lock(&self, resolved: &Path) -> Arc<PathLock> {
        let key = path_lock_key(resolved);
        let mut locks = self
            .write_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let table = Arc::downgrade(&self.write_locks);
                let lock = Arc::new_cyclic(|self_weak| PathLock {
                    mutex: Arc::new(tokio::sync::Mutex::new(())),
                    key: key.clone(),
                    table,
                    self_weak: self_weak.clone(),
                });
                locks.insert(key.clone(), Arc::downgrade(&lock));
                lock
            }
        }
    }

    /// Install the execution backend used by shell/build/VCS tools. Defaults to
    /// [`HostBackend`]; the CLI swaps in the OS-native jail per `medha.lock`.
    pub fn with_exec_backend(mut self, backend: Arc<dyn ExecBackend>) -> Self {
        // What a command writes to its temp folder, the file tools can read back unasked.
        if let Some(temp) = backend.private_temp() {
            let temp = temp.canonicalize().unwrap_or(temp);
            self.permission_manager.approved_roots().allow_owned(temp);
        }
        self.exec = backend;
        self
    }

    /// Adopt the shared network grant so the permission manager flips and persists
    /// the same flag the exec backend enforces. Install before the sandbox is
    /// shared — the permission manager is still uniquely owned at that point.
    pub fn with_network_grant(mut self, net_grant: NetworkGrant) -> Result<Self, SandboxError> {
        Arc::get_mut(&mut self.permission_manager)
            .ok_or_else(|| {
                SandboxError::Io(
                    "network grant must be installed before the sandbox is shared".into(),
                )
            })?
            .set_network_grant(net_grant)?;
        Ok(self)
    }

    /// Prompt to grant the sandbox network access and retry the command.
    pub async fn request_network(
        &self,
        detail: Option<&str>,
        escalated: bool,
    ) -> kernel::NetworkDecision {
        self.permission_manager
            .request_network(detail, escalated)
            .await
    }

    /// Whether the active backend is configured to deny network — the gate for
    /// reading a resolver/socket failure as a policy denial rather than an outage.
    pub fn denies_network(&self) -> bool {
        self.exec.denies_network(&ExecRequest {
            program: String::new(),
            args: Vec::new(),
            cwd: self.root.clone(),
            env: Vec::new(),
            clear_env: false,
            read_roots: Vec::new(),
            write_roots: Vec::new(),
        })
    }

    /// Resolve explicit shell capabilities before displaying the approval card.
    pub fn missing_execution_access(
        &self,
        requested: &kernel::ExecutionAccess,
    ) -> Result<kernel::ExecutionAccess, String> {
        if requested.outside_sandbox && self.exec.requires_strict_cleanup() {
            return Err(
                "strict cleanup requires this command to remain inside its container".into(),
            );
        }
        let mut missing = kernel::ExecutionAccess {
            network: requested.network && self.denies_network(),
            outside_sandbox: requested.outside_sandbox
                && self.exec.label() != "host"
                && !kernel::execution_access().outside_sandbox,
            ..Default::default()
        };
        let approved = self.permission_manager.approved_roots();
        let once = kernel::execution_access();
        for (paths, write) in [
            (&requested.write_paths, true),
            (&requested.read_paths, false),
        ] {
            for path in paths {
                let resolved = exec::resolve_native_policy_path(path)
                    .filter(|path| path.is_dir())
                    .ok_or_else(|| {
                        format!(
                            "expected an existing absolute directory: {}",
                            path.display()
                        )
                    })?;
                if matches!(self.exec.label(), "host") {
                    continue;
                }
                if self.exec.label() != "native" {
                    return Err(
                        "explicit directory access is supported by native and host execution only"
                            .into(),
                    );
                }
                let permitted = resolved.starts_with(&self.root)
                    || approved.is_allowed(&resolved, permissions::PermissionType::Write)
                    || once
                        .write_paths
                        .iter()
                        .any(|root| resolved.starts_with(root))
                    || (!write
                        && (approved.is_allowed(&resolved, permissions::PermissionType::Read)
                            || once
                                .read_paths
                                .iter()
                                .any(|root| resolved.starts_with(root))));
                if permitted {
                    continue;
                }
                if !exec::path_grant_is_safe(&resolved) {
                    return Err(format!(
                        "{} overlaps protected credential/state paths",
                        resolved.display()
                    ));
                }
                if write {
                    missing.write_paths.push(resolved);
                } else {
                    missing.read_paths.push(resolved);
                }
            }
        }
        for paths in [&mut missing.read_paths, &mut missing.write_paths] {
            paths.sort();
            paths.dedup();
            let roots = paths.clone();
            paths.retain(|path| {
                !roots
                    .iter()
                    .any(|root| root != path && path.starts_with(root))
            });
        }
        missing.read_paths.retain(|path| {
            !requested
                .write_paths
                .iter()
                .any(|root| path.starts_with(root))
        });
        Ok(missing)
    }

    /// Prompt-free read access to harness-owned directories outside the workspace,
    /// such as the skills root whose reference files are read on demand.
    /// In-memory only; writes stay gated.
    pub fn with_readable_roots(self, roots: &[PathBuf]) -> Self {
        for root in roots {
            self.permission_manager.allow_read_dir(root);
        }
        self
    }

    /// Opens Medha's own throwaway folder to commands and file tools alike, with no prompt.
    pub fn with_scratch(self, scratch: &Path) -> Self {
        let resolved = scratch
            .canonicalize()
            .unwrap_or_else(|_| scratch.to_path_buf());
        self.permission_manager
            .approved_roots()
            .allow_owned(resolved);
        self
    }

    /// Relocate the undo-snapshot directory out of the workspace. By default
    /// snapshots live at `<root>/.medha/snapshots`; the CLI points this at the
    /// per-workspace state dir (`~/.medha/projects/<enc>/snapshots`) so runtime
    /// state never lands in the working tree. The jail `root` is unchanged.
    pub fn with_snapshots_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.snapshots = without_links(dir.into());
        self
    }

    pub fn snapshots_dir(&self) -> &Path {
        &self.snapshots
    }

    pub fn with_command_snapshots_dir(mut self, directory: PathBuf) -> Self {
        self.command_snapshots = Some(without_links(directory));
        self
    }
    pub fn command_snapshots_dir(&self) -> &Path {
        self.command_snapshots.as_deref().unwrap_or(&self.snapshots)
    }
    /// One device flush for every checkpoint file written since the last seal.
    pub fn seal_command_snapshots(&self) -> Result<(), SandboxError> {
        #[cfg(unix)]
        {
            let directory = std::fs::File::open(self.command_snapshots_dir())
                .map_err(|e| SandboxError::Io(e.to_string()))?;
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: `directory` is open (borrowed); syncfs takes an integer.
                if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
                    return Err(SandboxError::Io(
                        std::io::Error::last_os_error().to_string(),
                    ));
                }
            }
            directory
                .sync_all()
                .map_err(|e| SandboxError::Io(e.to_string()))?;
        }
        Ok(())
    }
    pub fn discard_snapshot(&self, id: &str) -> Result<(), SandboxError> {
        match std::fs::remove_file(self.snapshot_path(id)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SandboxError::Io(error.to_string())),
        }
    }

    /// Reuse the file writer's metadata-preserving snapshot without publishing
    /// a write. The held capability and revision comparison pin the backup.
    pub async fn checkpoint_file(
        &self,
        path: &str,
        remaining: usize,
    ) -> Result<(String, String, usize), SandboxError> {
        let path = Path::new(path);
        if path.strip_prefix(&self.root).map_or(true, |relative| {
            relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        }) {
            return Err(SandboxError::Escape(
                "checkpoint path is outside its workspace".into(),
            ));
        }
        refuse_protected(path.to_owned())?;
        // No permission UI and no canonicalization through attacker-controlled
        // links. UnixWriteCapability anchors every component with O_NOFOLLOW.
        let guard = self.guard_resolved(path.to_owned()).await?;
        #[cfg(unix)]
        let inspection = inspect_capability_bounded(&guard.capability, remaining)?;
        #[cfg(not(unix))]
        let inspection = inspect_open_file_bounded(
            &mut std::fs::File::open(guard.resolved())
                .map_err(|e| SandboxError::Io(e.to_string()))?,
            remaining,
        )?;
        let bytes = inspection
            .bytes
            .ok_or_else(|| SandboxError::Io("checkpoint source disappeared".into()))?;
        if bytes.len() > remaining {
            return Err(SandboxError::Io(
                "checkpoint exceeds its byte allowance".into(),
            ));
        }
        let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
        #[cfg(unix)]
        let id = {
            let parent = guard
                .capability
                .open_parent(false)?
                .ok_or_else(|| SandboxError::Io("checkpoint source disappeared".into()))?;
            let source = open_regular_file_at(&parent, &guard.capability.leaf)?
                .ok_or_else(|| SandboxError::Io("checkpoint source disappeared".into()))?;
            if inspect_open_file(
                source
                    .try_clone()
                    .map_err(|e| SandboxError::Io(e.to_string()))?,
            )?
            .state
                != inspection.state
            {
                return Err(SandboxError::Io(
                    "checkpoint source changed during backup".into(),
                ));
            }
            write_snapshot_capability(self.command_snapshots_dir(), &source, &bytes, false)?
        };
        #[cfg(not(unix))]
        let id = Self::snapshot_if_exists_at(self.command_snapshots_dir(), guard.resolved())?
            .ok_or_else(|| SandboxError::Io("checkpoint source disappeared".into()))?;
        if self.inspect_guarded(&guard).await?.state != inspection.state {
            let _ = std::fs::remove_file(self.command_snapshots_dir().join(&id));
            return Err(SandboxError::Io(
                "checkpoint source changed during backup".into(),
            ));
        }
        let id = if self.command_snapshots.is_some() {
            format!("command:{id}")
        } else {
            id
        };
        Ok((id, digest, bytes.len()))
    }

    /// A command checkpoint never overwrites a subsequent human edit.
    pub async fn restore_revision(
        &self,
        file: &kernel::events::FileRollback,
    ) -> Result<(), SandboxError> {
        let guard = self.path_guard(&file.path).await?;
        self.check_revision(&guard, file).await?;
        self.restore_guarded(&guard, file.snapshot.as_deref()).await
    }

    /// Whether a planned file still holds what its command left, so restoring it overwrites no later edit.
    async fn check_revision(
        &self,
        guard: &WritePathGuard,
        file: &kernel::events::FileRollback,
    ) -> Result<(), SandboxError> {
        let Some(expected) = &file.expected else {
            return Ok(());
        };
        if guard.resolved() != self.root.join(&file.path) {
            return Err(SandboxError::Untouched(format!(
                "{} now leads somewhere else through a link",
                file.path
            )));
        }
        let shown = guard
            .resolved()
            .strip_prefix(&self.root)
            .unwrap_or(guard.resolved());
        let inspection = self.inspect_guarded(guard).await?;
        let actual = inspection
            .bytes
            .as_ref()
            .map(|bytes| format!("{:x}", sha2::Sha256::digest(bytes)));
        if expected == "unknown" || actual.as_deref().unwrap_or("missing") != expected {
            return Err(SandboxError::Untouched(format!(
                "{} changed after Medha's change, and putting it back would overwrite that",
                shown.display()
            )));
        }
        Ok(())
    }

    /// Restores all the files it can, or none of them: every one is checked before any is written. A file whose
    /// backup has expired is left as it is and named, so it cannot hold back the rest.
    pub async fn restore_plan(
        &self,
        files: &[kernel::events::FileRollback],
    ) -> Result<RestoreReport, SandboxError> {
        let mut report = RestoreReport::default();
        let mut ready = Vec::new();
        for file in files {
            match &file.snapshot {
                Some(id) if !self.snapshot_path(id)?.is_file() => {
                    report.expired.push(file.path.clone());
                }
                _ => ready.push(file),
            }
        }
        for file in &ready {
            let checked = match self.path_guard(&file.path).await {
                Ok(guard) => self.check_revision(&guard, file).await,
                Err(error) => Err(error),
            };
            checked.map_err(|error| match error {
                SandboxError::Untouched(_) => error,
                other => SandboxError::Untouched(other.to_string()),
            })?;
        }
        for file in ready {
            self.restore_revision(file).await?;
            report.restored.push(file.path.clone());
        }
        Ok(report)
    }

    pub fn exec_backend_label(&self) -> &str {
        self.exec.label()
    }

    /// Confinement strength used by trust-flow escalation.
    pub fn containment(&self) -> kernel::Containment {
        self.exec.containment()
    }

    /// Runs a workspace-rooted command; `clear_env` removes the inherited environment.
    ///
    /// Jail denials may retry with approval. One-time grants remain invocation-local;
    /// persistent grants are shared by the permission manager.
    pub async fn exec(
        &self,
        program: &str,
        args: &[String],
        env: Vec<(String, String)>,
        clear_env: bool,
    ) -> Result<ExecOutput, ExecError> {
        let req = ExecRequest {
            program: program.to_string(),
            args: args.to_vec(),
            cwd: self.root.clone(),
            env,
            clear_env,
            read_roots: Vec::new(),
            write_roots: Vec::new(),
        };
        let mut invocation = ExecInvocation::new(self, req);
        let mut output = self.exec.run(invocation.request.clone()).await?;
        while invocation.approve_retry(&output).await {
            output = self.exec.run(invocation.request.clone()).await?;
        }
        Ok(output)
    }

    /// Create one shell invocation. Extra path grants belong only to this
    /// invocation and survive its approved retries, never another command.
    pub fn shell_invocation(
        &self,
        command: &str,
        env: Vec<(String, String)>,
        clear_env: bool,
    ) -> ExecInvocation<'_> {
        let (program, args) = crate::exec::shell_argv(self.backend_label(), command);
        ExecInvocation::new(
            self,
            ExecRequest {
                program,
                args,
                cwd: self.root.clone(),
                env,
                clear_env,
                read_roots: Vec::new(),
                write_roots: Vec::new(),
            },
        )
    }

    /// Spawn an owned task without detaching it. For filesystem approval and
    /// retry, retain a shell invocation and use its `approve_retry` method.
    pub fn exec_background(
        &self,
        program: &str,
        args: &[String],
        env: Vec<(String, String)>,
        clear_env: bool,
    ) -> Result<crate::exec::BgProc, ExecError> {
        ExecInvocation::new(
            self,
            ExecRequest {
                program: program.into(),
                args: args.to_vec(),
                cwd: self.root.clone(),
                env,
                clear_env,
                read_roots: Vec::new(),
                write_roots: Vec::new(),
            },
        )
        .spawn_background()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn backend_label(&self) -> &str {
        self.exec.label()
    }

    pub fn shell_background(
        &self,
        command: &str,
        env: Vec<(String, String)>,
        clear_env: bool,
    ) -> Result<crate::exec::BgProc, ExecError> {
        self.shell_invocation(command, env, clear_env)
            .spawn_background()
    }

    pub fn permission_manager(&self) -> Arc<PermissionManager> {
        self.permission_manager.clone()
    }

    /// Canonicalize a candidate path built under the jail and confirm it still
    /// lives under the (already-canonical) root *after symlink resolution*.
    ///
    /// The textual `starts_with` check alone is not enough: a symlink inside the
    /// workspace (e.g. `escape -> /`) makes a "simple relative" path like
    /// `escape/etc/passwd` textually in-jail while the OS follows it straight
    /// out. To handle not-yet-existing write targets, we canonicalize the
    /// nearest existing ancestor (which resolves any symlinked directory in the
    /// path) and re-append the missing tail components verbatim — a `..`-free
    /// tail appended to an in-jail canonical dir cannot escape.
    fn canonicalize_within_root(
        &self,
        candidate: &Path,
        requested: &str,
    ) -> Result<PathBuf, SandboxError> {
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut current: &Path = candidate;
        loop {
            if current.exists() {
                let canonical = current
                    .canonicalize()
                    .map_err(|e| SandboxError::Io(e.to_string()))?;
                if !canonical.starts_with(&self.root) {
                    return Err(SandboxError::Escape(requested.to_string()));
                }
                let mut out = canonical;
                for comp in tail.iter().rev() {
                    out.push(comp);
                }
                return Ok(out);
            }
            match current.file_name() {
                Some(name) => tail.push(name.to_os_string()),
                None => break,
            }
            match current.parent() {
                Some(parent) => current = parent,
                None => break,
            }
        }
        // The jail root always exists, so the loop should have returned above.
        // If we get here nothing along the path existed — fail closed.
        Err(SandboxError::Escape(requested.to_string()))
    }

    pub async fn resolve(&self, path: &str) -> Result<PathBuf, SandboxError> {
        refuse_protected(self.resolve_any(path).await?)
    }

    pub async fn resolve_for_write(&self, path: &str) -> Result<PathBuf, SandboxError> {
        let path = refuse_protected(self.resolve_any_for_write(path).await?)?;
        if let Some(refused) = permissions::refusal(&path, permissions::PermissionType::Write) {
            return Err(refused.into());
        }
        refuse_git_control(path)
    }

    async fn resolve_any(&self, path: &str) -> Result<PathBuf, SandboxError> {
        refuse_web_address(path)?;
        let path = Path::new(path);

        let is_simple_relative = path.is_relative()
            && !path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            });

        if is_simple_relative {
            let mut out = self.root.clone();
            for comp in path.components() {
                match comp {
                    Component::Normal(c) => out.push(c),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !out.pop() || !out.starts_with(&self.root) {
                            return Err(SandboxError::Escape(path.display().to_string()));
                        }
                    }
                    _ => return Err(SandboxError::Escape(path.display().to_string())),
                }
            }
            // Resolve symlinks and re-check under the canonical root: a textual
            // prefix check alone lets an in-workspace symlink escape the jail.
            match self.canonicalize_within_root(&out, &path.display().to_string()) {
                Err(SandboxError::Escape(_)) => {
                    // A linked folder may be outside the workspace but already
                    // approved. Resolve and gate its canonical target normally.
                    Ok(self.permission_manager.request_read(&out).await?)
                }
                result => result,
            }
        } else {
            Ok(self
                .permission_manager
                .request_read(path)
                .await
                .map_err(SandboxError::Permission)?)
        }
    }

    async fn resolve_any_for_write(&self, path: &str) -> Result<PathBuf, SandboxError> {
        refuse_web_address(path)?;
        let path = Path::new(path);

        let is_simple_relative = path.is_relative()
            && !path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            });

        if is_simple_relative {
            let mut out = self.root.clone();
            for comp in path.components() {
                match comp {
                    Component::Normal(c) => out.push(c),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !out.pop() || !out.starts_with(&self.root) {
                            return Err(SandboxError::Escape(path.display().to_string()));
                        }
                    }
                    _ => return Err(SandboxError::Escape(path.display().to_string())),
                }
            }
            // Resolve symlinks and re-check under the canonical root (see
            // `canonicalize_within_root`): handles new files under the jail too.
            match self.canonicalize_within_root(&out, &path.display().to_string()) {
                Err(SandboxError::Escape(_)) => {
                    // A linked folder may be outside the workspace but already
                    // approved. Resolve and gate its canonical target normally.
                    Ok(self.permission_manager.request_write(&out).await?)
                }
                result => result,
            }
        } else {
            Ok(self
                .permission_manager
                .request_write(path)
                .await
                .map_err(SandboxError::Permission)?)
        }
    }

    pub async fn read(&self, path: &str) -> Result<String, SandboxError> {
        let resolved = self.resolve(path).await?;
        self.read_resolved(&resolved).await
    }

    /// Resolve for reading only if the path is *already* permitted — never
    /// prompts, returning `None` where [`resolve`](Self::resolve) would ask.
    ///
    /// For previews, which run *before* the approval card and so must not put a
    /// permission dialog in front of a user who has not yet been told what the
    /// operation is — and would then be asked again when it runs.
    pub async fn resolve_if_permitted(&self, path: &str) -> Option<PathBuf> {
        self.permission_manager
            .resolve_if_permitted(Path::new(path), permissions::PermissionType::Read)
    }

    /// Read a file only if it is already permitted, never prompting.
    pub async fn read_if_permitted(&self, path: &str) -> Option<String> {
        let resolved = self.resolve_if_permitted(path).await?;
        self.read_resolved(&resolved).await.ok()
    }

    /// Read a path [`resolve`](Self::resolve) has already authorised.
    ///
    /// Resolving is what asks the user, so a caller that needs the path for
    /// more than one step — a directory check, a size guard, then the read —
    /// must resolve once and reuse it. Calling `resolve` per step prompts per
    /// step, which is one approval dialog per step for the same file.
    pub async fn read_resolved(&self, resolved: &Path) -> Result<String, SandboxError> {
        let resolved = resolved.to_path_buf();
        tokio::task::spawn_blocking(move || {
            std::fs::read_to_string(&resolved).map_err(|e| SandboxError::Io(e.to_string()))
        })
        .await
        .map_err(|e| SandboxError::Io(e.to_string()))?
    }

    /// Bounded binary read of an already authorised canonical path. Anchored
    /// non-following opens prevent a later symlink swap; nonblocking opens
    /// reject pipes/devices without occupying a worker indefinitely.
    pub async fn read_bytes_resolved(
        &self,
        resolved: &Path,
        limit: usize,
    ) -> Result<Vec<u8>, SandboxError> {
        let resolved = resolved.to_path_buf();
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            #[cfg(unix)]
            let file = {
                let capability = UnixWriteCapability::open(&resolved)?;
                let parent = capability
                    .open_parent(false)?
                    .ok_or_else(|| SandboxError::Io("file not found".into()))?;
                open_regular_file_at(&parent, &capability.leaf)?
                    .ok_or_else(|| SandboxError::Io("file not found".into()))?
            };
            #[cfg(not(unix))]
            let file = {
                let metadata = std::fs::symlink_metadata(&resolved)
                    .map_err(|e| SandboxError::Io(e.to_string()))?;
                if !metadata.is_file() {
                    return Err(SandboxError::Io("not a regular file".into()));
                }
                let mut options = std::fs::OpenOptions::new();
                options.read(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    options.custom_flags(0x00200000);
                }
                let file = options
                    .open(&resolved)
                    .map_err(|e| SandboxError::Io(e.to_string()))?;
                #[cfg(windows)]
                {
                    use std::os::windows::{ffi::OsStringExt, fs::MetadataExt, io::AsRawHandle};
                    #[link(name = "kernel32")]
                    unsafe extern "system" {
                        fn GetFinalPathNameByHandleW(
                            file: *mut std::ffi::c_void,
                            buffer: *mut u16,
                            length: u32,
                            flags: u32,
                        ) -> u32;
                    }
                    let mut name = vec![0u16; 32768];
                    // SAFETY: the file is open and the pointer and length describe `name`; the
                    // result is used only when it fits inside it.
                    let len = unsafe {
                        GetFinalPathNameByHandleW(
                            file.as_raw_handle(),
                            name.as_mut_ptr(),
                            name.len() as u32,
                            0,
                        )
                    } as usize;
                    let actual = if len > 0 && len < name.len() {
                        PathBuf::from(std::ffi::OsString::from_wide(&name[..len]))
                    } else {
                        return Err(SandboxError::Io("could not verify the opened path".into()));
                    };
                    if actual != resolved
                        || file
                            .metadata()
                            .map_err(|e| SandboxError::Io(e.to_string()))?
                            .file_attributes()
                            & 0x400
                            != 0
                    {
                        return Err(SandboxError::Io(
                            "the authorised file changed during opening".into(),
                        ));
                    }
                }
                file
            };
            let metadata = file
                .metadata()
                .map_err(|e| SandboxError::Io(e.to_string()))?;
            if !metadata.is_file() || metadata.len() > limit as u64 {
                return Err(SandboxError::Io(
                    "not a regular file or exceeds the preview limit".into(),
                ));
            }
            let mut bytes = Vec::new();
            file.take(limit.saturating_add(1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| SandboxError::Io(e.to_string()))?;
            if bytes.len() > limit {
                return Err(SandboxError::Io("file grew past the preview limit".into()));
            }
            Ok(bytes)
        })
        .await
        .map_err(|e| SandboxError::Io(e.to_string()))?
    }

    /// Read a 1-based line range without materializing or splitting the whole
    /// file. Both I/O scanned before the requested range and retained output
    /// have hard byte ceilings.
    pub async fn read_line_range_resolved(
        &self,
        resolved: &Path,
        start_line: u64,
        limit: Option<u64>,
        max_input_bytes: u64,
        max_output_bytes: usize,
    ) -> Result<LineRangeRead, SandboxError> {
        let resolved = resolved.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&resolved)
                .map_err(|error| SandboxError::Io(error.to_string()))?;
            let file_len = file
                .metadata()
                .map_err(|error| SandboxError::Io(error.to_string()))?
                .len();
            read_line_range_bounded(
                file,
                file_len,
                start_line.max(1),
                limit,
                max_input_bytes,
                max_output_bytes,
            )
        })
        .await
        .map_err(|error| SandboxError::Io(error.to_string()))?
    }

    /// Inspect the exact file selected by a held write capability. The returned
    /// state combines a SHA-256 content digest and file identity, so an approval
    /// pin detects create/delete/content changes and same-content replacement.
    pub async fn inspect_guarded(
        &self,
        guard: &WritePathGuard,
    ) -> Result<GuardedInspection, SandboxError> {
        #[cfg(unix)]
        {
            let capability = guard.capability.try_clone()?;
            tokio::task::spawn_blocking(move || inspect_capability(&capability))
                .await
                .map_err(|error| SandboxError::Io(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            let path = guard.resolved.clone();
            tokio::task::spawn_blocking(move || match std::fs::File::open(&path) {
                Ok(file) => inspect_open_file(file),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(GuardedInspection {
                        state: GuardedFileState::Missing,
                        bytes: None,
                    })
                }
                Err(error) => Err(SandboxError::Io(error.to_string())),
            })
            .await
            .map_err(|error| SandboxError::Io(error.to_string()))?
        }
    }

    /// Inspect a preview target only when it is already readable, without
    /// opening a permission prompt ahead of the approval card.
    pub async fn inspect_if_permitted(
        &self,
        path: &str,
    ) -> Result<Option<GuardedInspection>, SandboxError> {
        let Some(resolved) = self.resolve_if_permitted(path).await else {
            return Ok(None);
        };
        #[cfg(unix)]
        {
            let capability = UnixWriteCapability::open(&resolved)?;
            let inspection = tokio::task::spawn_blocking(move || inspect_capability(&capability))
                .await
                .map_err(|error| SandboxError::Io(error.to_string()))??;
            Ok(Some(inspection))
        }
        #[cfg(not(unix))]
        {
            tokio::task::spawn_blocking(move || match std::fs::File::open(&resolved) {
                Ok(file) => inspect_open_file(file).map(Some),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(Some(GuardedInspection {
                        state: GuardedFileState::Missing,
                        bytes: None,
                    }))
                }
                Err(error) => Err(SandboxError::Io(error.to_string())),
            })
            .await
            .map_err(|error| SandboxError::Io(error.to_string()))?
        }
    }

    pub async fn write(&self, path: &str, contents: &str) -> Result<Option<String>, SandboxError> {
        let guard = self.path_guard(path).await?;
        self.write_guarded(&guard, contents).await
    }

    /// [`write`](Self::write) for bytes that are not text, such as a picture, through the same guard.
    pub async fn write_bytes(
        &self,
        path: &str,
        contents: &[u8],
    ) -> Result<Option<String>, SandboxError> {
        let guard = self.path_guard(path).await?;
        self.write_guarded_checked(&guard, contents, None).await
    }

    /// Write through a previously authorised canonical target while its
    /// per-target lock is held. Read-modify-write tools use this instead of
    /// resolving the raw path again after acquiring [`WritePathGuard`].
    pub async fn write_guarded(
        &self,
        guard: &WritePathGuard,
        contents: &str,
    ) -> Result<Option<String>, SandboxError> {
        self.write_guarded_checked(guard, contents.as_bytes(), None)
            .await
    }

    /// Write through a held capability, optionally requiring the target to
    /// match an approval/read revision. The comparison and replacement happen
    /// under the same parent directory handle.
    pub async fn write_guarded_checked(
        &self,
        guard: &WritePathGuard,
        contents: &[u8],
        expected: Option<&GuardedFileState>,
    ) -> Result<Option<String>, SandboxError> {
        #[cfg(unix)]
        {
            let capability = guard.capability.try_clone()?;
            let snapshots = self.snapshots.clone();
            let contents = contents.to_vec();
            let expected = expected.cloned();
            tokio::task::spawn_blocking(move || {
                write_through_capability(&capability, &snapshots, &contents, expected.as_ref())
            })
            .await
            .map_err(|error| SandboxError::Io(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            use std::io::Write;

            let resolved = guard.resolved.clone();
            let snapshots = self.snapshots.clone();
            let contents = contents.to_vec();
            let expected = expected.cloned();
            tokio::task::spawn_blocking(move || {
                let current = match std::fs::File::open(&resolved) {
                    Ok(file) => inspect_open_file(file)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        GuardedInspection {
                            state: GuardedFileState::Missing,
                            bytes: None,
                        }
                    }
                    Err(error) => return Err(SandboxError::Io(error.to_string())),
                };
                if expected.is_some_and(|expected| expected != current.state) {
                    return Err(SandboxError::Conflict(resolved.display().to_string()));
                }
                let target_existed = current.state != GuardedFileState::Missing;
                #[cfg(not(windows))]
                if target_existed {
                    return Err(SandboxError::Io(
                        "metadata-preserving atomic replacement is unavailable on this platform; refusing to replace an existing file"
                            .into(),
                    ));
                }
                let snapshot_id = Self::snapshot_if_exists_at(&snapshots, &resolved)?;
                if let Some(parent) = resolved.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| SandboxError::Io(e.to_string()))?;
                }
                let tmp = resolved.with_extension(format!("medha-tmp-{}", ulid::Ulid::new()));
                let mut temp_file = std::fs::File::create(&tmp)
                    .map_err(|error| SandboxError::Io(error.to_string()))?;
                let prepared = temp_file
                    .write_all(&contents)
                    .and_then(|_| temp_file.sync_all())
                    .map_err(|error| SandboxError::Io(error.to_string()));
                if let Err(error) = prepared {
                    drop(temp_file);
                    let _ = std::fs::remove_file(&tmp);
                    if let Some(id) = &snapshot_id {
                        let _ = std::fs::remove_file(snapshots.join(id));
                    }
                    return Err(error);
                }
                // Windows cannot replace an open source file.
                drop(temp_file);

                // Revalidate immediately before the atomic OS publication.
                let unchanged = || -> Result<bool, SandboxError> {
                    let latest = match std::fs::File::open(&resolved) {
                        Ok(file) => inspect_open_file(file)?,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            GuardedInspection {
                                state: GuardedFileState::Missing,
                                bytes: None,
                            }
                        }
                        Err(error) => return Err(SandboxError::Io(error.to_string())),
                    };
                    Ok(latest.state == current.state)
                };
                if !unchanged()? {
                    let _ = std::fs::remove_file(&tmp);
                    if let Some(id) = &snapshot_id {
                        let _ = std::fs::remove_file(snapshots.join(id));
                    }
                    return Err(SandboxError::Conflict(resolved.display().to_string()));
                }

                #[cfg(windows)]
                let publish = publish_windows_file(&tmp, &resolved, target_existed, || {
                    match unchanged()? {
                        true => Ok(()),
                        false => Err(SandboxError::Conflict(resolved.display().to_string())),
                    }
                });
                #[cfg(not(windows))]
                let publish = std::fs::rename(&tmp, &resolved)
                    .map_err(|error| SandboxError::Io(error.to_string()));
                if let Err(error) = publish {
                    let _ = std::fs::remove_file(&tmp);
                    if let Some(id) = &snapshot_id {
                        let _ = std::fs::remove_file(snapshots.join(id));
                    }
                    return Err(error);
                }
                let published = std::fs::File::open(&resolved)
                    .map_err(|error| SandboxError::Io(error.to_string()))
                    .and_then(inspect_open_file);
                verify_publication(published, &contents, snapshot_id)
            })
            .await
            .map_err(|e| SandboxError::Io(e.to_string()))?
        }
    }

    pub async fn list(&self, path: &str) -> Result<Vec<String>, SandboxError> {
        Ok(self.list_bounded(path, usize::MAX).await?.entries)
    }

    /// Like [`list`](Self::list), retaining at most `max` entries while still
    /// counting the rest — a million-entry directory costs a bounded
    /// allocation, and the caller can report exactly how much was left out.
    pub async fn list_bounded(&self, path: &str, max: usize) -> Result<DirListing, SandboxError> {
        let resolved = self.resolve(path).await?;
        tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            let mut total: usize = 0;
            for entry in
                std::fs::read_dir(&resolved).map_err(|e| SandboxError::Io(e.to_string()))?
            {
                let entry = entry.map_err(|e| SandboxError::Io(e.to_string()))?;
                total += 1;
                if entries.len() < max {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let suffix = if entry.path().is_dir() { "/" } else { "" };
                    entries.push(format!("{name}{suffix}"));
                }
            }
            entries.sort();
            Ok(DirListing { entries, total })
        })
        .await
        .map_err(|e| SandboxError::Io(e.to_string()))?
    }

    #[cfg(not(unix))]
    fn snapshot_if_exists_at(
        snapshots: &Path,
        path: &Path,
    ) -> Result<Option<String>, SandboxError> {
        if !path.exists() {
            return Ok(None);
        }
        std::fs::create_dir_all(snapshots).map_err(|e| SandboxError::Io(e.to_string()))?;
        let id = ulid::Ulid::new().to_string();
        let dest = snapshots.join(&id);
        std::fs::copy(path, &dest).map_err(|e| SandboxError::Io(e.to_string()))?;
        Ok(Some(id))
    }

    /// Restores a snapshot, or removes a file created by the reverted write.
    /// Target resolution stays jailed and snapshot IDs must be bare ULIDs.
    pub async fn restore(&self, path: &str, snapshot: Option<&str>) -> Result<(), SandboxError> {
        let guard = self.path_guard(path).await?;
        self.restore_guarded(&guard, snapshot).await
    }

    /// Restore through a previously authorised canonical target while its
    /// per-target lock is held.
    async fn restore_guarded(
        &self,
        guard: &WritePathGuard,
        snapshot: Option<&str>,
    ) -> Result<(), SandboxError> {
        if let Some(id) = snapshot {
            self.snapshot_path(id)?;
        }
        #[cfg(unix)]
        {
            let capability = guard.capability.try_clone()?;
            let snapshots = if snapshot.is_some_and(|id| id.starts_with("command:")) {
                self.command_snapshots_dir().to_owned()
            } else {
                self.snapshots.clone()
            };
            let snapshot = snapshot.map(|id| id.strip_prefix("command:").unwrap_or(id).to_owned());
            tokio::task::spawn_blocking(move || {
                restore_through_capability(&capability, &snapshots, snapshot.as_deref())
            })
            .await
            .map_err(|error| SandboxError::Io(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            let resolved = guard.resolved();
            match snapshot {
                Some(id) => {
                    let src = self.snapshot_path(id)?;
                    if let Some(parent) = resolved.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| SandboxError::Io(e.to_string()))?;
                    }
                    #[cfg(not(windows))]
                    if resolved.exists() {
                        return Err(SandboxError::Io(
                            "metadata-preserving atomic restore is unavailable on this platform; refusing to replace an existing file"
                                .into(),
                        ));
                    }
                    let temporary =
                        resolved.with_extension(format!("medha-restore-{}", ulid::Ulid::new()));
                    std::fs::copy(&src, &temporary)
                        .map_err(|error| SandboxError::Io(error.to_string()))?;
                    // Windows' FlushFileBuffers (used by `sync_all`) requires
                    // a writable handle; a read-only `File::open` succeeds
                    // but its flush returns ERROR_ACCESS_DENIED. The staged
                    // copy is private, so opening it read/write preserves the
                    // durability barrier without weakening publication.
                    let temp_file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&temporary)
                        .map_err(|error| SandboxError::Io(error.to_string()))?;
                    if let Err(error) = temp_file.sync_all() {
                        drop(temp_file);
                        let _ = std::fs::remove_file(&temporary);
                        return Err(SandboxError::Io(error.to_string()));
                    }
                    // `ReplaceFileW`/`MoveFileExW` reject an open source
                    // handle with ERROR_SHARING_VIOLATION. Close the staged
                    // snapshot before publishing it over the target.
                    drop(temp_file);
                    #[cfg(windows)]
                    let publish =
                        publish_windows_file(&temporary, resolved, resolved.exists(), || Ok(()));
                    #[cfg(not(windows))]
                    let publish = std::fs::rename(&temporary, resolved)
                        .map_err(|error| SandboxError::Io(error.to_string()));
                    if let Err(error) = publish {
                        let _ = std::fs::remove_file(&temporary);
                        return Err(error);
                    }
                }
                None => {
                    // Undo a creation: remove the file if it's still there.
                    if resolved.exists() {
                        std::fs::remove_file(resolved)
                            .map_err(|e| SandboxError::Io(e.to_string()))?;
                    }
                }
            }
            Ok(())
        }
    }

    /// Whether the copy a snapshot id names is still kept.
    pub fn snapshot_exists(&self, id: &str) -> bool {
        self.snapshot_path(id).is_ok_and(|path| path.is_file())
    }

    /// The size on disk of the copy a validated snapshot id names.
    pub fn snapshot_size(&self, id: &str) -> Result<u64, SandboxError> {
        std::fs::metadata(self.snapshot_path(id)?)
            .map(|metadata| metadata.len())
            .map_err(|error| SandboxError::Io(error.to_string()))
    }

    /// Snapshot ids are ULIDs (Crockford base32); reject anything else so a
    /// restore can never read a path outside the snapshots directory.
    fn snapshot_path(&self, id: &str) -> Result<PathBuf, SandboxError> {
        let (directory, id) = match id.strip_prefix("command:") {
            Some(id) => (self.command_snapshots_dir(), id),
            None => (self.snapshots.as_path(), id),
        };
        if id.len() != 26 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(SandboxError::Escape(format!("invalid snapshot id: {id}")));
        }
        Ok(directory.join(id))
    }
}

#[async_trait::async_trait]
impl kernel::ProgressiveContextPathAuthorizer for WorkspaceSandbox {
    async fn authorize_context_path(&self, path: &Path) -> Option<kernel::AuthorizedContextPath> {
        // Discovery is secondary to an already-completed tool operation. It
        // must never open a new permission prompt: only workspace paths and
        // machine-local roots the user previously approved are eligible.
        let requested = path.to_string_lossy();
        let resolved = self.resolve_if_permitted(&requested).await?;
        let trust = if resolved.starts_with(&self.root) {
            kernel::TrustLabel::Workspace
        } else {
            // An approved external path is local tool input, not repository
            // context. Never upgrade it to Workspace merely because discovery
            // found an AGENTS/MEDHA/CLAUDE file beside the touched target.
            kernel::TrustLabel::Tool
        };
        Some(kernel::AuthorizedContextPath {
            path: resolved,
            trust,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::AutoDeny;

    /// A file in a `wheel`-owned directory has a gid the user is not in, and only
    /// root may chgrp into it. Treating that as fatal blocked every edit there.
    #[cfg(unix)]
    #[test]
    fn an_unreachable_group_does_not_fail_a_write_the_owner_may_make() {
        assert!(
            !restore_failure_is_fatal(501, 501),
            "same owner, only the group could not be restored — the write must still land"
        );
        assert!(
            restore_failure_is_fatal(0, 501),
            "a changed owner is a real transfer and must still refuse"
        );
    }

    /// Fixtures for the filesystem-escalation tests, which are unix-only for the
    /// reason recorded on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    /// Gated alongside them so Windows does not compile fixtures nothing uses.
    #[cfg(unix)]
    struct SequenceGate {
        decisions: Mutex<std::collections::VecDeque<kernel::Approval>>,
        actions: Mutex<Vec<String>>,
    }

    #[cfg(unix)]
    impl SequenceGate {
        fn new(decisions: impl IntoIterator<Item = kernel::Approval>) -> Arc<Self> {
            Arc::new(Self {
                decisions: Mutex::new(decisions.into_iter().collect()),
                actions: Mutex::new(Vec::new()),
            })
        }

        fn actions(&self) -> Vec<String> {
            self.actions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl HumanGate for SequenceGate {
        async fn confirm(
            &self,
            action: &str,
            _detail: Option<&str>,
            _escalated: bool,
        ) -> kernel::Approval {
            self.actions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(action.to_string());
            self.decisions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or(kernel::Approval::Deny)
        }
    }

    #[cfg(unix)]
    struct CapabilityBackend {
        requirements: Vec<(PathBuf, permissions::PermissionType)>,
        persistent: Option<ApprovedRoots>,
        requests: Mutex<Vec<ExecRequest>>,
    }

    #[cfg(unix)]
    impl CapabilityBackend {
        fn new(denied_path: PathBuf, required: permissions::PermissionType) -> Arc<Self> {
            Arc::new(Self {
                requirements: vec![(denied_path, required)],
                persistent: None,
                requests: Mutex::new(Vec::new()),
            })
        }

        fn new_many(
            denied_paths: Vec<PathBuf>,
            required: permissions::PermissionType,
        ) -> Arc<Self> {
            Arc::new(Self {
                requirements: denied_paths
                    .into_iter()
                    .map(|path| (path, required))
                    .collect(),
                persistent: None,
                requests: Mutex::new(Vec::new()),
            })
        }

        fn new_staged(requirements: Vec<(PathBuf, permissions::PermissionType)>) -> Arc<Self> {
            Arc::new(Self {
                requirements,
                persistent: None,
                requests: Mutex::new(Vec::new()),
            })
        }

        fn new_staged_with_persistent(
            requirements: Vec<(PathBuf, permissions::PermissionType)>,
            persistent: ApprovedRoots,
        ) -> Arc<Self> {
            Arc::new(Self {
                requirements,
                persistent: Some(persistent),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<ExecRequest> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl ExecBackend for CapabilityBackend {
        fn build_command(&self, _req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
            Err(ExecError::Unavailable(
                "scripted backend does not spawn".into(),
            ))
        }

        async fn run(&self, req: ExecRequest) -> Result<ExecOutput, ExecError> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(req.clone());
            let denied = self.requirements.iter().find(|(path, required)| {
                let root = path
                    .parent()
                    .expect("fixture path has a parent")
                    .canonicalize()
                    .expect("fixture root canonicalizes");
                match required {
                    permissions::PermissionType::Read => {
                        !req.read_roots.contains(&root)
                            && !req.write_roots.contains(&root)
                            && !self.persistent.as_ref().is_some_and(|approved| {
                                approved.is_allowed(&root, permissions::PermissionType::Read)
                                    || approved
                                        .is_allowed(&root, permissions::PermissionType::Write)
                            })
                    }
                    permissions::PermissionType::Write => {
                        !req.write_roots.contains(&root)
                            && !self.persistent.as_ref().is_some_and(|approved| {
                                approved.is_allowed(&root, permissions::PermissionType::Write)
                            })
                    }
                }
            });
            Ok(match denied {
                None => ExecOutput {
                    status: Some(0),
                    stdout: b"ok".to_vec(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
                Some((path, _)) => ExecOutput {
                    status: Some(1),
                    stdout: Vec::new(),
                    stderr: format!("tool: {}: Operation not permitted", path.display())
                        .into_bytes(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
            })
        }

        fn label(&self) -> &str {
            "native"
        }
    }

    #[cfg(unix)]
    fn scripted_escalation_sandbox(
        tag: &str,
        gate: Arc<dyn HumanGate>,
        backend: Arc<dyn ExecBackend>,
    ) -> (PathBuf, WorkspaceSandbox, ApprovedRoots) {
        scripted_escalation_sandbox_with_roots(tag, gate, backend, ApprovedRoots::default())
    }

    #[cfg(unix)]
    fn scripted_escalation_sandbox_with_roots(
        tag: &str,
        gate: Arc<dyn HumanGate>,
        backend: Arc<dyn ExecBackend>,
        approved: ApprovedRoots,
    ) -> (PathBuf, WorkspaceSandbox, ApprovedRoots) {
        let base =
            std::env::temp_dir().join(format!("medha-scripted-escal-{tag}-{}", ulid::Ulid::new()));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let sandbox = WorkspaceSandbox::new_with_roots(
            &workspace,
            base.join("state/trust.lock"),
            base.join("state/audit.log"),
            Some(gate),
            approved.clone(),
        )
        .unwrap()
        .with_exec_backend(backend);
        (base, sandbox, approved)
    }

    /// Filesystem escalation is a unix-only path, so its tests are too.
    ///
    /// A candidate root is recovered by reading absolute paths out of the jail's
    /// denial text, and that reader takes only `/`-rooted tokens — it also splits
    /// on `:`, which halves a `C:\…` path before the filter ever sees it. Windows
    /// has no jail to be denied by either: `select_backend` hands it `HostBackend`
    /// whatever the configuration asks for. So on Windows nothing denies, nothing
    /// is extracted, no card is raised, and the scripted backend goes on reporting
    /// the denial it was told to report.
    ///
    /// `escalation_candidates`' own tests in `exec.rs` are already `#[cfg(unix)]`
    /// for the same reason; these arrived later and missed it, which only showed
    /// once they first ran on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn unknown_exec_escalates_read_then_write_for_the_same_root() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-unknown-outside-{}",
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        let denied = outside.join("artifact");
        let backend = CapabilityBackend::new(denied, permissions::PermissionType::Write);
        let gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Once]);
        let (base, sandbox, approved) =
            scripted_escalation_sandbox("unknown", gate.clone(), backend.clone());

        let output = sandbox
            .exec("mystery", &[], Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        let actions = gate.actions();
        assert_eq!(actions.len(), 2);
        assert!(actions[0].starts_with("Read access"));
        assert!(actions[1].starts_with("Write access"));
        assert!(
            backend
                .requests()
                .iter()
                .any(|request| !request.write_roots.is_empty()),
            "the successful retry carried its write root on the request"
        );
        assert!(approved.read_roots().is_empty());
        assert!(approved.write_roots().is_empty());
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn once_grants_accumulate_across_distinct_roots_for_one_exec() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-multi-root-outside-{}",
            ulid::Ulid::new()
        ));
        let first_root = outside.join("first");
        let second_root = outside.join("second");
        std::fs::create_dir_all(&first_root).unwrap();
        std::fs::create_dir_all(&second_root).unwrap();
        let first = first_root.join("one.txt");
        let second = second_root.join("two.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();
        let backend = CapabilityBackend::new_many(
            vec![first.clone(), second.clone()],
            permissions::PermissionType::Read,
        );
        let gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Once]);
        let (base, sandbox, approved) =
            scripted_escalation_sandbox("multi-root", gate.clone(), backend.clone());

        let output = sandbox
            .exec(
                "cat",
                &[first.display().to_string(), second.display().to_string()],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        assert_eq!(gate.actions().len(), 2);
        let requests = backend.requests();
        assert_eq!(
            requests.len(),
            3,
            "initial attempt plus two approved retries"
        );
        let final_request = requests.last().unwrap();
        assert_eq!(final_request.read_roots.len(), 2);
        assert!(
            final_request
                .read_roots
                .contains(&first_root.canonicalize().unwrap())
        );
        assert!(
            final_request
                .read_roots
                .contains(&second_root.canonicalize().unwrap())
        );
        assert!(approved.read_roots().is_empty());
        assert!(approved.write_roots().is_empty());
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn once_grants_accumulate_from_copy_source_read_to_destination_write() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-copy-once-outside-{}",
            ulid::Ulid::new()
        ));
        let source_root = outside.join("source");
        let destination_root = outside.join("destination");
        std::fs::create_dir_all(&source_root).unwrap();
        std::fs::create_dir_all(&destination_root).unwrap();
        let source = source_root.join("input.txt");
        let destination = destination_root.join("output.txt");
        std::fs::write(&source, "input").unwrap();
        let backend = CapabilityBackend::new_staged(vec![
            (source.clone(), permissions::PermissionType::Read),
            (destination.clone(), permissions::PermissionType::Write),
        ]);
        let gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Once]);
        let (base, sandbox, approved) =
            scripted_escalation_sandbox("copy-once", gate.clone(), backend.clone());

        let output = sandbox
            .exec(
                "cp",
                &[
                    source.display().to_string(),
                    destination.display().to_string(),
                ],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        let actions = gate.actions();
        assert_eq!(actions.len(), 2);
        assert!(actions[0].starts_with("Read access"));
        assert!(actions[1].starts_with("Write access"));
        let requests = backend.requests();
        assert_eq!(requests.len(), 3);
        let final_request = requests.last().unwrap();
        assert_eq!(
            final_request.read_roots,
            vec![source_root.canonicalize().unwrap()]
        );
        assert_eq!(
            final_request.write_roots,
            vec![destination_root.canonicalize().unwrap()]
        );
        assert!(approved.read_roots().is_empty());
        assert!(approved.write_roots().is_empty());
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_bound_allows_two_unknown_roots_to_escalate_read_then_write() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-two-unknown-outside-{}",
            ulid::Ulid::new()
        ));
        let first_root = outside.join("first");
        let second_root = outside.join("second");
        std::fs::create_dir_all(&first_root).unwrap();
        std::fs::create_dir_all(&second_root).unwrap();
        let first = first_root.join("artifact");
        let second = second_root.join("artifact");
        let backend =
            CapabilityBackend::new_many(vec![first, second], permissions::PermissionType::Write);
        let gate = SequenceGate::new([
            kernel::Approval::Once,
            kernel::Approval::Once,
            kernel::Approval::Once,
            kernel::Approval::Once,
        ]);
        let (base, sandbox, _) =
            scripted_escalation_sandbox("two-unknown", gate.clone(), backend.clone());

        let output = sandbox
            .exec("mystery", &[], Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        let actions = gate.actions();
        assert_eq!(actions.len(), 4);
        assert!(actions[0].starts_with("Read access"));
        assert!(actions[1].starts_with("Write access"));
        assert!(actions[2].starts_with("Read access"));
        assert!(actions[3].starts_with("Write access"));
        assert_eq!(backend.requests().len(), 5);
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn once_and_always_grants_compose_across_distinct_roots() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-mixed-grants-outside-{}",
            ulid::Ulid::new()
        ));
        let once_root = outside.join("once");
        let always_root = outside.join("always");
        std::fs::create_dir_all(&once_root).unwrap();
        std::fs::create_dir_all(&always_root).unwrap();
        let once_file = once_root.join("one.txt");
        let always_file = always_root.join("two.txt");
        std::fs::write(&once_file, "one").unwrap();
        std::fs::write(&always_file, "two").unwrap();
        let approved = ApprovedRoots::default();
        let backend = CapabilityBackend::new_staged_with_persistent(
            vec![
                (once_file.clone(), permissions::PermissionType::Read),
                (always_file.clone(), permissions::PermissionType::Read),
            ],
            approved.clone(),
        );
        let gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Always]);
        let (base, sandbox, shared) = scripted_escalation_sandbox_with_roots(
            "mixed-grants",
            gate.clone(),
            backend.clone(),
            approved,
        );

        let output = sandbox
            .exec(
                "cat",
                &[
                    once_file.display().to_string(),
                    always_file.display().to_string(),
                ],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        assert_eq!(gate.actions().len(), 2);
        let final_request = backend.requests().last().cloned().unwrap();
        assert_eq!(
            final_request.read_roots,
            vec![once_root.canonicalize().unwrap()]
        );
        assert!(!shared.is_allowed(
            &once_root.canonicalize().unwrap(),
            permissions::PermissionType::Read
        ));
        assert!(shared.is_allowed(
            &always_root.canonicalize().unwrap(),
            permissions::PermissionType::Read
        ));
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    #[test]
    fn request_grants_dedupe_and_write_subsumes_read() {
        let base = PathBuf::from("/tmp/medha-request-grants");
        let child = base.join("child");
        let mut request = ExecRequest {
            program: "tool".into(),
            args: Vec::new(),
            cwd: PathBuf::from("/tmp"),
            env: Vec::new(),
            clear_env: true,
            read_roots: Vec::new(),
            write_roots: Vec::new(),
        };
        add_request_grant(
            &mut request,
            child.clone(),
            permissions::PermissionType::Read,
        );
        add_request_grant(
            &mut request,
            base.clone(),
            permissions::PermissionType::Read,
        );
        assert_eq!(request.read_roots, vec![base.clone()]);
        add_request_grant(
            &mut request,
            child.clone(),
            permissions::PermissionType::Write,
        );
        assert_eq!(request.read_roots, vec![base.clone()]);
        assert_eq!(request.write_roots, vec![child]);
        add_request_grant(
            &mut request,
            base.clone(),
            permissions::PermissionType::Write,
        );
        assert!(request.read_roots.is_empty());
        assert_eq!(request.write_roots, vec![base]);
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_exec_never_upgrades_a_repeated_denial_to_write() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-reader-outside-{}",
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        let denied = outside.join("notes.txt");
        std::fs::write(&denied, "needle").unwrap();
        let backend = CapabilityBackend::new(denied, permissions::PermissionType::Write);
        let gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Once]);
        let (base, sandbox, _) =
            scripted_escalation_sandbox("reader", gate.clone(), backend.clone());

        let output = sandbox
            .exec(
                "rg",
                &["needle".into(), outside.display().to_string()],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_ne!(output.status, Some(0));
        assert_eq!(gate.actions().len(), 1);
        assert!(gate.actions()[0].starts_with("Read access"));
        assert!(
            backend
                .requests()
                .iter()
                .all(|request| request.write_roots.is_empty()),
            "a read-only executable must never receive a write root"
        );
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_source_gets_read_only_while_copy_destination_gets_write() {
        let outside =
            std::env::temp_dir().join(format!("medha-scripted-copy-outside-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&outside).unwrap();
        let source = outside.join("source.txt");
        std::fs::write(&source, "source").unwrap();

        let source_backend =
            CapabilityBackend::new(source.clone(), permissions::PermissionType::Read);
        let source_gate = SequenceGate::new([kernel::Approval::Once, kernel::Approval::Once]);
        let (source_base, source_sandbox, _) =
            scripted_escalation_sandbox("copy-source", source_gate.clone(), source_backend.clone());
        let output = source_sandbox
            .exec(
                "cp",
                &[source.display().to_string(), "copy.txt".into()],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        assert_eq!(source_gate.actions().len(), 1);
        assert!(source_gate.actions()[0].starts_with("Read access"));
        assert!(
            source_backend
                .requests()
                .iter()
                .all(|request| request.write_roots.is_empty()),
            "reading a cp source must not grant write access to its parent"
        );
        let invalid_single_operand = ExecRequest {
            program: "cp".into(),
            args: vec![source.display().to_string()],
            cwd: source_sandbox.root().to_path_buf(),
            env: Vec::new(),
            clear_env: true,
            read_roots: Vec::new(),
            write_roots: Vec::new(),
        };
        assert_eq!(
            exec_denial_intent(&invalid_single_operand, &outside.canonicalize().unwrap()),
            ExecIntent::ReadOnly,
            "an invalid one-operand cp still names a source, never a destination"
        );

        let destination = outside.join("destination.txt");
        let destination_backend =
            CapabilityBackend::new(destination.clone(), permissions::PermissionType::Write);
        let destination_gate = SequenceGate::new([kernel::Approval::Once]);
        let (destination_base, destination_sandbox, _) = scripted_escalation_sandbox(
            "copy-destination",
            destination_gate.clone(),
            destination_backend,
        );
        let output = destination_sandbox
            .exec(
                "cp",
                &[
                    "workspace-source.txt".into(),
                    destination.display().to_string(),
                ],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        assert_eq!(destination_gate.actions().len(), 1);
        assert!(destination_gate.actions()[0].starts_with("Write access"));

        std::fs::remove_dir_all(source_base).ok();
        std::fs::remove_dir_all(destination_base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    // Unix-only for the reason on `unknown_exec_escalates_read_then_write_for_the_same_root`.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_redirection_requests_write_on_its_output_root() {
        let outside = std::env::temp_dir().join(format!(
            "medha-scripted-redirect-outside-{}",
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        let denied = outside.join("report.txt");
        let backend = CapabilityBackend::new(denied.clone(), permissions::PermissionType::Write);
        let gate = SequenceGate::new([kernel::Approval::Once]);
        let (base, sandbox, _) = scripted_escalation_sandbox("redirect", gate.clone(), backend);
        let command = format!("printf report > {}", denied.display());

        let output = sandbox
            .exec("/bin/sh", &["-c".into(), command], Vec::new(), true)
            .await
            .unwrap();
        assert_eq!(output.status, Some(0));
        assert_eq!(gate.actions().len(), 1);
        assert!(gate.actions()[0].starts_with("Write access"));
        std::fs::remove_dir_all(base).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    /// Gate that answers every prompt with one fixed decision and counts asks.
    /// Only the macOS escalation tests construct it; a Linux CI build with
    /// `-D warnings` sees it as dead code without the matching gate.
    #[cfg(target_os = "macos")]
    struct CountingGate(kernel::Approval, std::sync::atomic::AtomicUsize);

    #[cfg(target_os = "macos")]
    impl CountingGate {
        fn new(approval: kernel::Approval) -> Arc<Self> {
            Arc::new(Self(approval, std::sync::atomic::AtomicUsize::new(0)))
        }
        fn asked(&self) -> usize {
            self.1.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[cfg(target_os = "macos")]
    #[async_trait::async_trait]
    impl HumanGate for CountingGate {
        async fn confirm(
            &self,
            _action: &str,
            _detail: Option<&str>,
            _escalated: bool,
        ) -> kernel::Approval {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0
        }
    }

    #[cfg(target_os = "macos")]
    fn escalation_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, ApprovedRoots) {
        let base =
            std::env::temp_dir().join(format!("medha-exec-escal-{tag}-{}", ulid::Ulid::new()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("notes.md"), "outside-content").unwrap();
        (base, ws, outside, ApprovedRoots::default())
    }

    #[cfg(target_os = "macos")]
    fn escalation_sandbox(
        base: &Path,
        ws: &Path,
        approved: &ApprovedRoots,
        gate: Arc<dyn HumanGate>,
    ) -> WorkspaceSandbox {
        let backend = exec::select_backend(
            &SandboxConfig {
                backend: BackendKind::Native,
                net: NetPolicy::Allow,
                ..Default::default()
            },
            vec![],
            approved.clone(),
            NetworkGrant::default(),
        );
        WorkspaceSandbox::new_with_roots(
            ws,
            base.join("state").join("trust.lock"),
            base.join("state").join("audit.log"),
            Some(gate),
            approved.clone(),
        )
        .unwrap()
        .with_exec_backend(backend)
    }

    /// The full escalation loop: a jailed command hits an unapproved root, the
    /// approval card is raised, "Always" opens the root, and the automatic
    /// retry succeeds — one prompt, no restart.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exec_escalates_sandbox_denials_and_retries_after_always() {
        if !exec::native_sandbox_supported() {
            return;
        }
        let (base, ws, outside, approved) = escalation_fixture("always");
        let gate = CountingGate::new(kernel::Approval::Always);
        let sbx = escalation_sandbox(&base, &ws, &approved, gate.clone());
        assert_eq!(sbx.backend_label(), "native");

        let cmd = format!("cat {}/notes.md", outside.display());
        let out = sbx
            .exec("/bin/sh", &["-c".into(), cmd], vec![], true)
            .await
            .unwrap();
        assert_eq!(
            out.status,
            Some(0),
            "approval must unblock the retried command; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("outside-content"));
        assert_eq!(gate.asked(), 1, "exactly one card for one root");
        assert!(
            approved.is_allowed(
                &outside.canonicalize().unwrap(),
                permissions::PermissionType::Read
            ),
            "Always must stay live for the session"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exec_escalates_out_of_workspace_writes_as_write_permissions() {
        if !exec::native_sandbox_supported() {
            return;
        }
        let (base, ws, outside, approved) = escalation_fixture("write-always");
        let gate = CountingGate::new(kernel::Approval::Always);
        let sbx = escalation_sandbox(&base, &ws, &approved, gate.clone());
        let target = outside.join("created.txt");
        let cmd = format!("printf written > {}", target.display());

        let out = sbx
            .exec("/bin/sh", &["-c".into(), cmd], vec![], true)
            .await
            .unwrap();
        assert_eq!(
            out.status,
            Some(0),
            "write approval must unblock the retry; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "written");
        assert_eq!(gate.asked(), 1);
        assert!(approved.is_allowed(
            &outside.canonicalize().unwrap(),
            permissions::PermissionType::Write
        ));
        std::fs::remove_dir_all(&base).ok();
    }

    /// "Once" unblocks the single retry, then the grant is withdrawn: the
    /// next identical command must ask again.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exec_escalation_once_is_withdrawn_after_the_retry() {
        if !exec::native_sandbox_supported() {
            return;
        }
        let (base, ws, outside, approved) = escalation_fixture("once");
        let gate = CountingGate::new(kernel::Approval::Once);
        let sbx = escalation_sandbox(&base, &ws, &approved, gate.clone());

        let cmd = format!("cat {}/notes.md", outside.display());
        let out = sbx
            .exec("/bin/sh", &["-c".into(), cmd.clone()], vec![], true)
            .await
            .unwrap();
        assert_eq!(
            out.status,
            Some(0),
            "Once must unblock the retry; asked={} stderr={}",
            gate.asked(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !approved.is_allowed(
                &outside.canonicalize().unwrap(),
                permissions::PermissionType::Read
            ),
            "Once must not outlive the retry"
        );

        let again = sbx
            .exec("/bin/sh", &["-c".into(), cmd], vec![], true)
            .await
            .unwrap();
        assert_eq!(again.status, Some(0));
        assert_eq!(
            gate.asked(),
            2,
            "a Once approval must be re-asked next time"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// A request-scoped Once grant must not become visible to a second command
    /// while the approved retry is still running. Each command receives its
    /// own approval card and its own native profile.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_escalation_once_is_isolated_from_concurrent_commands() {
        if !exec::native_sandbox_supported() {
            return;
        }
        let (base, ws, outside, approved) = escalation_fixture("once-concurrent");
        let gate = CountingGate::new(kernel::Approval::Once);
        let sbx = Arc::new(escalation_sandbox(&base, &ws, &approved, gate.clone()));
        let marker = ws.join("retry-running");
        let outside_file = outside.join("notes.md");
        let command = format!(
            "if cat {} >/dev/null 2>&1; then printf running > {}; sleep 1; fi; cat {}",
            outside_file.display(),
            marker.display(),
            outside_file.display()
        );
        let first_sandbox = sbx.clone();
        let first = tokio::spawn(async move {
            first_sandbox
                .exec("/bin/sh", &["-c".into(), command], Vec::new(), true)
                .await
        });

        // Two sandboxed launches come first; a busy machine or a process scanner can take seconds for them.
        for _ in 0..1000 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            marker.exists(),
            "the approved retry never entered its wait window"
        );
        let real = outside.canonicalize().unwrap();
        assert!(!approved.is_allowed(&real, permissions::PermissionType::Read));
        assert!(!approved.is_allowed(&real, permissions::PermissionType::Write));

        let second = sbx
            .exec(
                "/bin/cat",
                &[outside_file.display().to_string()],
                Vec::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(second.status, Some(0));
        assert_eq!(
            gate.asked(),
            2,
            "the concurrent command must not inherit the first Once grant"
        );
        assert_eq!(first.await.unwrap().unwrap().status, Some(0));
        assert!(!approved.is_allowed(&real, permissions::PermissionType::Read));
        assert!(!approved.is_allowed(&real, permissions::PermissionType::Write));
        std::fs::remove_dir_all(&base).ok();
    }

    /// A denial answered with "No" stays a denial: one card, no retry storm,
    /// and the command's failure is reported faithfully.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exec_escalation_denial_fails_closed_with_one_prompt() {
        if !exec::native_sandbox_supported() {
            return;
        }
        let (base, ws, outside, approved) = escalation_fixture("deny");
        let gate = CountingGate::new(kernel::Approval::Deny);
        let sbx = escalation_sandbox(&base, &ws, &approved, gate.clone());

        let cmd = format!("cat {}/notes.md", outside.display());
        let out = sbx
            .exec("/bin/sh", &["-c".into(), cmd], vec![], true)
            .await
            .unwrap();
        assert_ne!(out.status, Some(0), "denied means denied");
        assert_eq!(gate.asked(), 1, "no repeat prompting after a No");
        assert!(
            approved.read_roots().is_empty(),
            "a denial must not leave a grant behind"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// A workspace that contains a credential store still cannot open it by a relative path.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn relative_paths_into_protected_stores_are_refused() {
        let Some(library) = std::env::var_os("HOME").map(|home| Path::new(&home).join("Library"))
        else {
            return;
        };
        if !library.join("Cookies").is_dir() {
            return;
        }
        let sbx = WorkspaceSandbox::new_jailed(&library).unwrap();
        for relative in [
            "Cookies",
            "Keychains",
            "Application Support/Google/Chrome/Default/Cookies",
        ] {
            let refused = |result: Result<PathBuf, SandboxError>| {
                matches!(
                    result,
                    Err(SandboxError::Permission(
                        permissions::PermissionError::Protected { .. }
                    ))
                )
            };
            assert!(refused(sbx.resolve(relative).await), "read {relative}");
            assert!(
                refused(sbx.resolve_for_write(relative).await),
                "write {relative}"
            );
        }
    }

    /// File tools run outside the OS jail, so its rule on Git's control files must hold here too.
    #[tokio::test]
    async fn file_tools_cannot_write_what_git_would_later_run() {
        let dir = test_support::scratch("medha-git-control");
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        for path in [
            ".git/config",
            ".git/commondir",
            ".git/hooks/pre-commit",
            ".GIT/Config",
            ".git/modules/sub/config",
            "nested/.git/hooks/post-merge",
        ] {
            assert!(
                matches!(
                    sbx.resolve_for_write(path).await,
                    Err(SandboxError::PermissionDenied(_))
                ),
                "{path} was writable"
            );
        }
        for path in [".git/info/exclude", ".git/refs/heads/config", "src/config"] {
            assert!(sbx.resolve_for_write(path).await.is_ok(), "{path}");
        }
        assert!(
            sbx.resolve(".git/config").await.is_ok(),
            "reading stays open"
        );
    }

    #[tokio::test]
    async fn rejects_escape_jailed() {
        let dir = test_support::scratch("medha-sbx");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        assert!(sbx.resolve("../etc/passwd").await.is_err());
        assert!(sbx.resolve("/etc/passwd").await.is_err());
        assert!(sbx.resolve("sub/ok.txt").await.is_ok());
    }

    #[tokio::test]
    async fn hard_jail_ignores_repository_permission_grants() {
        let base = std::env::temp_dir().join(format!("medha-sbx-repo-{}", ulid::Ulid::new()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        std::fs::write(
            ws.join("medha.lock"),
            "[[permissions.trusted_paths]]\n\
             path = \"/\"\n\
             permission = \"Read\"\n\
             granted_at = 123\n",
        )
        .unwrap();

        let sbx = WorkspaceSandbox::new_jailed(&ws).unwrap();
        assert!(
            sbx.read(secret.to_str().unwrap()).await.is_err(),
            "portable permissions must not weaken a hard jail"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn write_then_read_roundtrips_jailed() {
        let dir = test_support::scratch("medha-sbx");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        // Write a test file
        sbx.write("test.txt", "hello").await.unwrap();
        // Read it back
        let content = sbx.read("test.txt").await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn write_is_atomic_and_leaves_no_temp_files() {
        let dir = test_support::scratch("medha-sbx");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        sbx.write("a.txt", "v1").await.unwrap();
        sbx.write("a.txt", "v2").await.unwrap();
        assert_eq!(sbx.read("a.txt").await.unwrap(), "v2");
        // No sibling temp files survive a successful write.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("medha-tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn restore_rolls_a_file_back_and_deletes_created_files() {
        let dir = test_support::scratch("medha-sbx");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();

        // v1 exists, then a second write snapshots v1 and stores v2.
        sbx.write("f.txt", "v1").await.unwrap();
        let snap = sbx
            .write("f.txt", "v2")
            .await
            .unwrap()
            .expect("snapshot of v1");
        assert_eq!(sbx.read("f.txt").await.unwrap(), "v2");

        // Restoring the snapshot rolls the file back to v1.
        sbx.restore("f.txt", Some(&snap)).await.unwrap();
        assert_eq!(sbx.read("f.txt").await.unwrap(), "v1");

        // A newly-created file (no prior snapshot) is removed on rewind.
        sbx.write("new.txt", "born").await.unwrap();
        sbx.restore("new.txt", None).await.unwrap();
        assert!(sbx.read("new.txt").await.is_err(), "created file removed");

        // A bogus (non-ULID) snapshot id can't escape the snapshots dir.
        assert!(
            sbx.restore("f.txt", Some("../../etc/passwd"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn allows_workspace_relative_paths() {
        let dir = test_support::scratch("medha-sbx");
        let gate = Arc::new(AutoDeny);
        let trust =
            std::env::temp_dir().join(format!("medha-sbx-trust-{}.lock", ulid::Ulid::new()));
        let sbx =
            WorkspaceSandbox::new(&dir, trust, dir.join("medha_audit.log"), Some(gate)).unwrap();

        // Write a test file
        sbx.write("test.txt", "hello").await.unwrap();
        // Read it back
        let content = sbx.read("test.txt").await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn denies_outside_workspace_without_permission() {
        let dir = test_support::scratch("medha-sbx");
        let gate = Arc::new(AutoDeny); // AutoDeny always returns false
        let trust =
            std::env::temp_dir().join(format!("medha-sbx-trust-{}.lock", ulid::Ulid::new()));
        let sbx =
            WorkspaceSandbox::new(&dir, trust, dir.join("medha_audit.log"), Some(gate)).unwrap();

        // Try to read /etc/passwd - should be denied
        let result = sbx.read("/etc/passwd").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), SandboxError::Permission(_)));
    }

    /// A readable root (e.g. the user skills dir) reads without any gate —
    /// bundled skill files must not raise a permission card per read. Writes
    /// under the same root remain gated.
    #[tokio::test]
    async fn readable_roots_read_without_prompt_but_writes_stay_gated() {
        let base = std::env::temp_dir().join(format!("medha-sbx-skills-{}", ulid::Ulid::new()));
        let ws = base.join("ws");
        let skills = base.join("home-skills");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(skills.join("pdf")).unwrap();
        std::fs::write(skills.join("pdf").join("reference.md"), "details").unwrap();

        let gate = Arc::new(AutoDeny); // would deny any prompt — proves no prompt happens
        let sbx = WorkspaceSandbox::new(
            &ws,
            base.join("trust.lock"),
            ws.join("medha_audit.log"),
            Some(gate),
        )
        .unwrap()
        .with_readable_roots(std::slice::from_ref(&skills));

        let text = sbx
            .read(skills.join("pdf").join("reference.md").to_str().unwrap())
            .await
            .expect("bundled skill file reads prompt-free");
        assert_eq!(text, "details");
        let authorized = kernel::ProgressiveContextPathAuthorizer::authorize_context_path(
            &sbx,
            &skills.join("pdf").join("reference.md"),
        )
        .await
        .expect("the progressive loader sees the same approved read root");
        assert_eq!(authorized.trust, kernel::TrustLabel::Tool);
        assert_eq!(
            authorized.path,
            skills
                .join("pdf")
                .join("reference.md")
                .canonicalize()
                .unwrap()
        );

        // Writing into the readable root still requires permission (denied here).
        let write = sbx
            .write(skills.join("pdf").join("evil.md").to_str().unwrap(), "x")
            .await;
        assert!(write.is_err(), "readable roots must not grant writes");
        std::fs::remove_dir_all(&base).ok();
    }

    /// An in-workspace symlink must not redirect a relative path outside.
    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlink_escape_simple_relative() {
        let base = test_support::scratch("medha-sbx-sym");
        let root = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();

        // workspace/escape -> outside
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&root).unwrap();

        // Reading an existing file through the symlink is refused as an escape.
        let read = sbx.resolve("escape/secret.txt").await;
        assert!(
            matches!(read, Err(SandboxError::Permission(_))),
            "symlink read escape not blocked: {read:?}"
        );

        // Writing a *new* file through the symlink is also refused (the symlinked
        // ancestor resolves outside root).
        let write = sbx.resolve_for_write("escape/planted.txt").await;
        assert!(
            matches!(write, Err(SandboxError::Permission(_))),
            "symlink write escape not blocked: {write:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approved_symlink_target_is_accessible_without_granting_writes() {
        let base =
            std::env::temp_dir().join(format!("medha-sbx-approved-link-{}", ulid::Ulid::new()));
        let root = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("data.txt"), "linked content").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&root)
            .unwrap()
            .with_readable_roots(std::slice::from_ref(&outside));
        assert_eq!(sbx.read("linked/data.txt").await.unwrap(), "linked content");
        assert!(sbx.resolve_if_permitted("linked/data.txt").await.is_some());
        assert!(sbx.write("linked/new.txt", "denied").await.is_err());
        assert!(!outside.join("new.txt").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Creating a brand-new file under not-yet-existing nested dirs must still
    /// work (the canonicalization guard must not require the target to exist).
    #[tokio::test]
    async fn allows_new_nested_file_within_jail() {
        let dir = test_support::scratch("medha-sbx-nest");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();

        sbx.write("a/b/c/new.txt", "hi").await.unwrap();
        assert_eq!(sbx.read("a/b/c/new.txt").await.unwrap(), "hi");
    }

    #[tokio::test]
    async fn relative_dot_and_absolute_aliases_share_one_write_lock() {
        let dir = std::env::temp_dir().join(format!("medha-sbx-lock-alias-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.txt"), "x").unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());

        let held = sbx.path_guard("x.txt").await.unwrap();
        let absolute = dir.join("x.txt").to_string_lossy().into_owned();
        for alias in ["./x.txt", absolute.as_str()] {
            let result =
                tokio::time::timeout(std::time::Duration::from_millis(50), sbx.path_guard(alias))
                    .await;
            assert!(
                result.is_err(),
                "{alias:?} acquired a different lock for the same target"
            );
        }
        drop(held);

        // Dropping the canonical guard releases every spelling's waiter lane.
        tokio::time::timeout(std::time::Duration::from_secs(1), sbx.path_guard(&absolute))
            .await
            .expect("absolute alias remained blocked")
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_leaf_aliases_share_the_physical_targets_write_lock() {
        let dir =
            std::env::temp_dir().join(format!("medha-sbx-lock-symlink-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("target.txt"), "x").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.join("alias.txt")).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());

        let held = sbx.path_guard("target.txt").await.unwrap();
        let absolute_alias = dir.join("alias.txt").to_string_lossy().into_owned();
        for alias in ["alias.txt", absolute_alias.as_str()] {
            let result =
                tokio::time::timeout(std::time::Duration::from_millis(50), sbx.path_guard(alias))
                    .await;
            assert!(
                result.is_err(),
                "{alias:?} acquired a different lock from its symlink target"
            );
        }
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Windows and the usual macOS filesystems treat case-only spellings as one
    /// prospective directory entry. The target does not exist yet, so this
    /// specifically exercises key normalization rather than whole-file
    /// canonicalization.
    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn prospective_case_aliases_share_one_write_lock() {
        let dir = std::env::temp_dir().join(format!("medha-sbx-lock-case-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());

        let held = sbx.path_guard("BrandNew.txt").await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            sbx.path_guard("brandnew.txt"),
        )
        .await;
        assert!(
            result.is_err(),
            "case-only prospective aliases acquired different locks"
        );
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Prospective aliases retain one lock identity after creation.
    #[tokio::test]
    async fn concurrent_new_file_read_modify_write_serializes_across_aliases() {
        let dir = std::env::temp_dir().join(format!("medha-sbx-lock-new-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let first = sbx.path_guard("new/./state.txt").await.unwrap();

        let absolute = dir.join("new/state.txt").to_string_lossy().into_owned();
        let contender_sbx = sbx.clone();
        let mut contender = tokio::spawn(async move {
            let guard = contender_sbx.path_guard(&absolute).await.unwrap();
            let mut current = std::fs::read_to_string(guard.resolved()).unwrap_or_default();
            current.push('B');
            contender_sbx.write_guarded(&guard, &current).await.unwrap();
        });

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut contender)
                .await
                .is_err(),
            "absolute alias entered the new-file critical section concurrently"
        );
        sbx.write_guarded(&first, "A").await.unwrap();
        drop(first);
        contender.await.unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("new/state.txt")).unwrap(),
            "AB",
            "the second RMW must observe the first committed create"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_component_swaps_cannot_redirect_write_snapshot_or_restore() {
        let base = std::env::temp_dir().join(format!("medha-cap-swap-{}", ulid::Ulid::new()));
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("parent")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("parent/file.txt"), "v1").unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&root).unwrap();

        // Produce a real snapshot, then pin the target's parent directory by
        // descriptor before the attacker replaces its workspace entry.
        let snapshot = sbx
            .write("parent/file.txt", "v2")
            .await
            .unwrap()
            .expect("snapshot");
        let guard = sbx.path_guard("parent/file.txt").await.unwrap();
        let held_parent = root.join("parent-held");
        std::fs::rename(root.join("parent"), &held_parent).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("parent")).unwrap();

        sbx.write_guarded(&guard, "v3").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(held_parent.join("file.txt")).unwrap(),
            "v3"
        );
        assert!(
            !outside.join("file.txt").exists(),
            "write followed a swapped parent symlink"
        );

        sbx.restore_guarded(&guard, Some(&snapshot)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(held_parent.join("file.txt")).unwrap(),
            "v1"
        );
        assert!(
            !outside.join("file.txt").exists(),
            "restore followed a swapped parent symlink"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_parent_symlink_swap_fails_closed() {
        let base = std::env::temp_dir().join(format!("medha-cap-missing-{}", ulid::Ulid::new()));
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&root).unwrap();

        let guard = sbx.path_guard("new-parent/file.txt").await.unwrap();
        std::os::unix::fs::symlink(&outside, root.join("new-parent")).unwrap();
        assert!(
            sbx.write_guarded(&guard, "blocked").await.is_err(),
            "a pending parent replaced by a symlink must fail closed"
        );
        assert!(!outside.join("file.txt").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn write_lock_table_returns_to_steady_state() {
        let dir = std::env::temp_dir().join(format!("medha-lock-gc-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();

        // Model cancellation between lane insertion and guard construction.
        for n in 0..20_000 {
            drop(sbx.path_lock(&dir.join(format!("cancelled-{n}.txt"))));
        }
        for n in 0..2_000 {
            drop(sbx.path_guard(&format!("unique-{n}.txt")).await.unwrap());
        }
        assert!(
            sbx.write_locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "dead per-path mutexes accumulated for the process lifetime"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_replacement_preserves_executable_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("medha-mode-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("script.sh");
        std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        sbx.write("script.sh", "#!/bin/sh\nexit 1\n").await.unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o755);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_replacement_preserves_read_only_mode_and_new_files_are_not_executable() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("medha-mode-ro-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("read-only.txt");
        std::fs::write(&target, "v1").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();

        sbx.write("read-only.txt", "v2").await.unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o444);

        sbx.write("new.txt", "new").await.unwrap();
        let new_mode = std::fs::metadata(dir.join("new.txt")).unwrap().mode() & 0o7777;
        assert_eq!(
            new_mode & 0o111,
            0,
            "new files follow 0666-and-umask semantics and are never executable"
        );
        assert_ne!(new_mode & 0o600, 0, "the owner must retain file access");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn atomic_replacement_and_restore_preserve_extended_attributes() {
        use std::os::fd::AsRawFd;

        fn set_xattr(file: &std::fs::File, name: &std::ffi::CStr, value: &[u8]) -> bool {
            // SAFETY: the fd is open (borrowed), `name` is NUL-terminated, and the pointer and length describe `value`.
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                ) == 0
            }
        }
        fn get_xattr(file: &std::fs::File, name: &std::ffi::CStr) -> Vec<u8> {
            // SAFETY: a null buffer of size 0 asks only for the length; nothing is written.
            let length = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            };
            assert!(
                length >= 0,
                "fgetxattr: {}",
                std::io::Error::last_os_error()
            );
            let mut value = vec![0u8; length as usize];
            // SAFETY: the pointer and length describe `value`, which is alive and writable for the call.
            let read = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            };
            assert!(read >= 0, "fgetxattr: {}", std::io::Error::last_os_error());
            value.truncate(read as usize);
            value
        }

        let dir = std::env::temp_dir().join(format!("medha-xattr-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("file.txt");
        std::fs::write(&target, "v1").unwrap();
        let name = std::ffi::CString::new("com.medha.audit-test").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        if !set_xattr(&file, &name, b"original") {
            let error = std::io::Error::last_os_error();
            if error
                .raw_os_error()
                .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
            {
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
            panic!("fsetxattr: {error}");
        }
        drop(file);

        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        let snapshot = sbx.write("file.txt", "v2").await.unwrap().unwrap();
        let file = std::fs::File::open(&target).unwrap();
        assert_eq!(get_xattr(&file, &name), b"original");
        drop(file);

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        assert!(set_xattr(&file, &name, b"changed-after-write"));
        drop(file);
        sbx.restore("file.txt", Some(&snapshot)).await.unwrap();
        let restored = std::fs::File::open(&target).unwrap();
        assert_eq!(get_xattr(&restored, &name), b"original");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn atomic_replacement_preserves_extended_acl_entries() {
        use std::os::fd::AsRawFd;

        fn acl_text(file: &std::fs::File) -> Option<String> {
            type Acl = *mut libc::c_void;
            unsafe extern "C" {
                fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> Acl;
                fn acl_to_text(acl: Acl, len: *mut libc::ssize_t) -> *mut libc::c_char;
                fn acl_free(value: *mut libc::c_void) -> libc::c_int;
            }
            const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
            // SAFETY: the fd is open (borrowed); a null result is checked just below.
            let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
            if acl.is_null() {
                return None;
            }
            let mut length = 0;
            // SAFETY: `acl` is a non-null ACL from acl_get_fd_np and `length` is a live integer to fill.
            let text = unsafe { acl_to_text(acl, &mut length) };
            let value = (!text.is_null()).then(|| {
                // SAFETY: acl_to_text returned non-null text of `length` bytes, freed only after this copy.
                String::from_utf8_lossy(unsafe {
                    std::slice::from_raw_parts(text.cast::<u8>(), length.max(0) as usize)
                })
                .into_owned()
            });
            // SAFETY: both came from the ACL library above, are no longer read, and are freed once each.
            unsafe {
                if !text.is_null() {
                    acl_free(text.cast());
                }
                acl_free(acl);
            }
            value
        }

        let dir = std::env::temp_dir().join(format!("medha-acl-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("file.txt");
        std::fs::write(&target, "v1").unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .arg("+a")
            .arg("everyone allow read")
            .arg(&target)
            .status()
            .unwrap();
        if !status.success() {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let before = acl_text(&std::fs::File::open(&target).unwrap())
            .expect("filesystem accepted an ACL but could not return it");
        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        let snapshot = sbx.write("file.txt", "v2").await.unwrap().unwrap();
        let after =
            acl_text(&std::fs::File::open(&target).unwrap()).expect("replacement dropped the ACL");
        assert_eq!(after, before);

        assert!(
            std::process::Command::new("/bin/chmod")
                .arg("-N")
                .arg(&target)
                .status()
                .unwrap()
                .success()
        );
        sbx.restore("file.txt", Some(&snapshot)).await.unwrap();
        let restored = acl_text(&std::fs::File::open(&target).unwrap())
            .expect("restore dropped the snapshotted ACL");
        assert_eq!(restored, before);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn atomic_replacement_and_restore_preserve_user_file_flags() {
        use std::os::fd::AsRawFd;

        fn flags(file: &std::fs::File) -> libc::c_uint {
            // SAFETY: stat is plain C data; all-zero is a valid value for fstat to fill.
            let mut status: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: the fd is open (borrowed) and `status` is a live, writable stat.
            assert_eq!(unsafe { libc::fstat(file.as_raw_fd(), &mut status) }, 0);
            status.st_flags
        }

        let dir = std::env::temp_dir().join(format!("medha-flags-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("file.txt");
        std::fs::write(&target, "v1").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        let expected = libc::UF_HIDDEN | libc::UF_NODUMP;
        // SAFETY: the fd is open for the call; fchflags takes integers.
        if unsafe { libc::fchflags(file.as_raw_fd(), expected) } != 0 {
            let error = std::io::Error::last_os_error();
            if error
                .raw_os_error()
                .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
            {
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
            panic!("fchflags: {error}");
        }
        drop(file);

        let sbx = WorkspaceSandbox::new_jailed(&dir).unwrap();
        let snapshot = sbx.write("file.txt", "v2").await.unwrap().unwrap();
        assert_eq!(
            flags(&std::fs::File::open(&target).unwrap()) & expected,
            expected
        );

        let file = std::fs::File::open(&target).unwrap();
        // SAFETY: the fd is open for the call; fchflags takes integers.
        assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), 0) }, 0);
        drop(file);
        sbx.restore("file.txt", Some(&snapshot)).await.unwrap();
        assert_eq!(
            flags(&std::fs::File::open(&target).unwrap()) & expected,
            expected
        );
        let file = std::fs::File::open(&target).unwrap();
        // SAFETY: the fd is open for the call; fchflags takes integers.
        unsafe {
            libc::fchflags(file.as_raw_fd(), 0);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn new_file_publication_never_clobbers_an_intervening_create() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("medha-create-cas-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical_dir = dir.canonicalize().unwrap();
        let parent = open_absolute_dir(&canonical_dir, false).unwrap().unwrap();
        let temporary = OsStr::new(".private-temp");
        let target = OsStr::new("target.txt");
        let mut temp_file = create_file_at(&parent, temporary, 0o600).unwrap();
        temp_file.write_all(b"medha").unwrap();
        temp_file.sync_all().unwrap();

        // Simulate a concurrent create immediately before publication.
        std::fs::write(dir.join(target), "other process").unwrap();
        assert!(matches!(
            publish_new_file_at(&parent, temporary, target),
            Err(SandboxError::Conflict(_))
        ));
        assert_eq!(
            std::fs::read_to_string(dir.join(target)).unwrap(),
            "other process"
        );

        unlink_file_at(&parent, temporary).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn line_range_reader_stops_after_requested_lines_of_a_huge_input() {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SyntheticHuge {
            position: u64,
            supplied: Arc<AtomicUsize>,
        }
        impl Read for SyntheticHuge {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if buffer.is_empty() {
                    return Ok(0);
                }
                for byte in buffer.iter_mut() {
                    let position = self.position as usize;
                    *byte = if position < 50 {
                        b"line\n"[position % 5]
                    } else {
                        b'x'
                    };
                    self.position += 1;
                }
                self.supplied.fetch_add(buffer.len(), Ordering::Relaxed);
                Ok(buffer.len())
            }
        }

        let supplied = Arc::new(AtomicUsize::new(0));
        let result = read_line_range_bounded(
            SyntheticHuge {
                position: 0,
                supplied: supplied.clone(),
            },
            5 * 1024 * 1024 * 1024,
            1,
            Some(10),
            64 * 1024 * 1024,
            2_000_000,
        )
        .unwrap();

        assert_eq!(result.content, "line\n".repeat(10));
        assert_eq!(result.bytes_scanned, 50);
        assert!(result.has_more);
        assert_eq!(result.total_lines, None);
        assert!(
            supplied.load(Ordering::Relaxed) <= 64 * 1024,
            "the streaming reader consumed more than one fixed-size buffer"
        );
    }

    #[test]
    fn line_range_reader_preserves_terminators_and_reports_known_eof() {
        let bytes = b"one\r\ntwo\nlast";
        let result = read_line_range_bounded(
            std::io::Cursor::new(bytes),
            bytes.len() as u64,
            2,
            Some(u64::MAX),
            1024,
            1024,
        )
        .unwrap();
        assert_eq!(result.content, "two\nlast");
        assert_eq!(result.start_line, 2);
        assert_eq!(result.end_line, 3);
        assert_eq!(result.total_lines, Some(3));
        assert!(!result.has_more);
    }

    #[test]
    fn line_range_reader_enforces_input_and_output_byte_ceilings() {
        let input = vec![b'x'; 100];
        let scan_error =
            read_line_range_bounded(std::io::Cursor::new(&input), 100, 2, Some(1), 32, 100)
                .unwrap_err();
        assert!(scan_error.to_string().contains("input ceiling"));

        let output_error =
            read_line_range_bounded(std::io::Cursor::new(b"abcdefgh\n"), 9, 1, Some(1), 100, 4)
                .unwrap_err();
        assert!(output_error.to_string().contains("output ceiling"));
    }
}
