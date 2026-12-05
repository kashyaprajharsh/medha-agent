//! Swappable host, native, container, and SSH command-execution backends.

use crate::command_resources::CommandResources;
use async_trait::async_trait;
use permissions::{ApprovedRoots, NetworkGrant};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "container_lifecycle.rs"]
mod container_lifecycle;

/// A command to execute: argv + working directory + environment policy.
#[derive(Clone)]
pub struct ExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Environment entries to set on the child.
    pub env: Vec<(String, String)>,
    /// If true, start from an empty environment and set only `env` — used by
    /// `shell.exec` so injected secrets (API keys) never reach an arbitrary
    /// command. Fixed-program tools (git, diagnostics) inherit the env instead.
    pub clear_env: bool,
    /// Read roots granted for this invocation only. These are deliberately
    /// carried by the request rather than published through [`ApprovedRoots`],
    /// so an "allow once" answer cannot leak into a concurrent command.
    pub read_roots: Vec<PathBuf>,
    /// Write roots granted for this invocation only. A write root also implies
    /// read access in native backends, but disappears with this request.
    pub write_roots: Vec<PathBuf>,
}

impl std::fmt::Debug for ExecRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecRequest")
            .field("program", &self.program)
            .field(
                "args",
                &self
                    .args
                    .iter()
                    .map(|arg| crate::environment::redact(arg))
                    .collect::<Vec<_>>(),
            )
            .field("cwd", &self.cwd)
            .field(
                "env_names",
                &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .field("clear_env", &self.clear_env)
            .field("read_roots", &self.read_roots)
            .field("write_roots", &self.write_roots)
            .finish()
    }
}

/// The result of running a command. Mirrors `std::process::Output` but with the
/// exit code already extracted (never a raw `ExitStatus`).
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when the retained stdout is only a tail of the complete stream.
    pub stdout_truncated: bool,
    /// True when the retained stderr is only a tail of the complete stream.
    pub stderr_truncated: bool,
}

/// Separate-stream result for a bounded argv process that receives fixed input.
/// Unlike [`ShellOutcome`], stdout is not merged with stderr because protocol
/// callers must be able to parse stdout without diagnostic text corrupting it.
#[derive(Debug, Clone)]
pub struct BoundedCommandOutput {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl BoundedCommandOutput {
    pub fn passed(&self) -> bool {
        !self.timed_out && !self.cancelled && self.status == Some(0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("failed to spawn process: {0}")]
    Spawn(String),
    #[error("sandbox unavailable: {0}")]
    Unavailable(String),
    /// Medha held the command back on purpose; the sandbox itself is fine.
    #[error("{0}")]
    Held(String),
}

impl ExecError {
    /// True if the failure looks like "program not found", so callers (e.g. the
    /// diagnostics tool) can report "not installed" rather than a hard error.
    pub fn is_not_found(&self) -> bool {
        match self {
            ExecError::Spawn(m) => {
                let m = m.to_lowercase();
                m.contains("no such file")
                    || m.contains("not found")
                    || m.contains("entity not found")
            }
            _ => false,
        }
    }
}

/// Network posture for a confined command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetPolicy {
    /// Network reachable (default — builds/fetches work).
    Allow,
    /// All network denied (the stronger containment level).
    Deny,
}

/// Which execution backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// No OS isolation — run directly on the host.
    Host,
    /// OS-native sandbox (macOS Seatbelt; Linux Landlock).
    Native,
    /// Opt-in heavy tier: run each command in a throwaway container (shell-out
    /// to `docker`/`podman` — no SDK linked, ~zero binary weight).
    Container,
    /// Opt-in: run each command on a remote host over `ssh`.
    Ssh,
}

/// Declarative sandbox configuration (maps from `medha.lock`'s `[sandbox]`).
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub backend: BackendKind,
    /// Require daemon-owned command containment. Native process groups cannot
    /// contain a helper that creates a new session and reparents itself.
    pub strict_cleanup: bool,
    pub net: NetPolicy,
    /// Container backend: image to run (required for `Container`).
    pub image: Option<String>,
    /// Container backend: runtime binary (`docker`/`podman`); auto-detected if None.
    pub runtime: Option<String>,
    pub user: Option<String>,
    /// Container backend: memory cap (e.g. "2g") and process cap.
    pub memory: Option<String>,
    pub pids: Option<u32>,
    /// SSH backend: `user@host` (required for `Ssh`).
    pub host: Option<String>,
    /// SSH backend: remote working directory to `cd` into before running.
    pub remote_dir: Option<String>,
    /// Native backend: whose private HOME its commands get.
    pub home: HomeScope,
    /// Native backend: what the harness opens inside Medha's own state.
    pub state: StateAccess,
}

/// Folders inside Medha's own state that the harness opens to a backend's
/// commands: its cache, its installed servers, a writer's worktree. The rest of
/// the state stays closed. Never taken from a lock file, a tool argument or an approval.
#[derive(Debug, Clone, Default)]
pub struct StateAccess {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
}

/// Whose private HOME a jailed command gets. A chat takes its own, so chats in
/// one process do not share one; the default is the one for the whole process.
#[derive(Clone, Default)]
pub struct HomeScope {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    own: Option<std::sync::Arc<std::sync::OnceLock<std::sync::Arc<IsolatedHome>>>>,
}

impl HomeScope {
    /// Made at first use, removed with its last holder.
    pub fn private() -> Self {
        Self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            own: Some(Default::default()),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn home(&self) -> std::sync::Arc<IsolatedHome> {
        match &self.own {
            Some(own) => std::sync::Arc::clone(own.get_or_init(IsolatedHome::new)),
            None => IsolatedHome::shared(),
        }
    }
}

impl std::fmt::Debug for HomeScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HomeScope")
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        // Default: OS-native containment where available, with exfiltration
        // closed. Projects that genuinely need downloads opt in explicitly.
        Self {
            backend: BackendKind::Native,
            strict_cleanup: false,
            net: NetPolicy::Deny,
            image: None,
            runtime: None,
            user: None,
            memory: None,
            pids: None,
            host: None,
            remote_dir: None,
            home: HomeScope::default(),
            state: StateAccess::default(),
        }
    }
}

#[async_trait]
pub trait ExecBackend: Send + Sync {
    fn protect(&self, _req: &ExecRequest) -> Result<CommandResources, ExecError> {
        Ok(CommandResources::default())
    }
    fn command_resources(&self, req: &ExecRequest) -> Result<CommandResources, ExecError> {
        self.protect(req)
    }
    /// Build the fully jail-configured command without spawning it, so isolation
    /// is applied in one place for both foreground and background runs.
    fn build_command(&self, req: &ExecRequest) -> Result<tokio::process::Command, ExecError>;

    /// Own the workload, including any daemon-side resources. Callers must use
    /// this instead of supervising only a container runtime's client process.
    fn spawn_owned(
        &self,
        req: &ExecRequest,
        working_dir: Option<&Path>,
        limits: CaptureLimits,
    ) -> Result<BgProc, ExecError> {
        let resources = self.command_resources(req)?.with_protected_content(req)?;
        let mut command = self.build_command(req)?;
        if let Some(dir) = working_dir {
            command.current_dir(dir);
        }
        spawn_background_captured(
            command,
            limits,
            self.denies_network(req),
            None,
            None,
            Some(resources),
        )
    }

    fn requires_strict_cleanup(&self) -> bool {
        false
    }

    /// Run an enabled plugin with host-validated package/data paths. Unlike a
    /// shell command, its working directory does not imply write permission.
    fn build_plugin_command(
        &self,
        _req: &ExecRequest,
        _package: &Path,
        _data: &Path,
    ) -> Result<tokio::process::Command, ExecError> {
        Err(ExecError::Unavailable(
            "plugin isolation is unavailable".into(),
        ))
    }

    /// The same backend for a chat whose workspace Medha keeps inside its own
    /// state, a writer's worktree: that one folder is opened and nothing else.
    fn scoped_to(&self, _folder: &Path) -> Option<std::sync::Arc<dyn ExecBackend>> {
        None
    }

    /// Run a command to completion (foreground). Default: build + supervise, so a
    /// timeout/cancel tears down the whole process group (see [`GroupReaper`]).
    async fn run(&self, req: ExecRequest) -> Result<ExecOutput, ExecError> {
        let process = self.spawn_owned(&req, None, CaptureLimits::standard())?;
        process.wait().await;
        let (stdout, stderr, stdout_truncated, stderr_truncated) = process.raw_snapshot();
        Ok(ExecOutput {
            status: process.exit_code(),
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        })
    }
    /// Short human-readable label for logs / UX (`"host"`, `"native"`, …).
    fn label(&self) -> &str;
    /// How strongly this backend confines commands — read by the kernel's
    /// trust-flow escalation. Defaults to no containment.
    fn containment(&self) -> kernel::Containment {
        kernel::Containment::None
    }
    /// Whether this request denies network, including scoped grants.
    /// Unsandboxed backends never offer a grant they cannot honour.
    fn denies_network(&self, _req: &ExecRequest) -> bool {
        false
    }
    /// The folder this backend gives commands as `TMPDIR`, when Medha owns it.
    fn private_temp(&self) -> Option<PathBuf> {
        None
    }
}

/// Resolver/routing failure text every runtime on this platform ultimately
/// prints, because it comes from this platform's own libc. Hand-listing these
/// strings is what left macOS uncovered: the list carried glibc's wording, so
/// `pip` and `cargo` — which surface `gai_strerror` verbatim — were invisible on
/// darwin while `npm` was not. Asking libc removes the asymmetry by
/// construction rather than by remembering.
static NETWORK_DENIAL_MARKERS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(build_network_denial_markers);

/// Text the local `strerror` cannot supply. Two kinds only, and each has a
/// reason it cannot be derived:
///
/// 1. Wording invented *above* libc by a language runtime or tool. No API
///    enumerates these; node decided to print `ENOTFOUND` and curl decided to
///    write its own sentence.
/// 2. glibc's resolver text, which a macOS host still meets through the
///    container backend — the image is Linux even when we are not. The
///    derivation covers the host's own libc; it cannot cover the image's.
///
/// Everything else comes from [`build_network_denial_markers`]. Adding a line
/// here should feel like a defeat: it means something was learned by hand that
/// the platform could not be asked.
const NETWORK_DENIAL_SUPPLEMENT: &[&str] = &[
    // glibc, reachable from any host through a Linux container image.
    "name or service not known",
    "temporary failure in name resolution",
    // Symbolic codes: node prints these instead of the libc sentence.
    "enotfound",
    "eai_again",
    "enetunreach",
    "ehostunreach",
    // A named resolver call in the failure is itself the signal.
    "getaddrinfo",
    "could not resolve host",
    "could not resolve proxy",
    // npm's trailing summary can survive `2>&1 | tail` after the error code is gone.
    "npm error network",
    "npm err! network",
    "no servers could be reached",
    // libgit2 (cargo, git via libgit2) prefixes the libc text with its own.
    "failed to resolve address",
    // Trailing quote is load-bearing: it separates urllib3's "Failed to resolve
    // 'host'" from rustc's "failed to resolve: use of undeclared crate".
    "failed to resolve '",
    "temporary failure resolving",
    "no such host",
    "no such host is known",
];

/// Codes whose text names a resolver or routing failure specifically. Kept
/// narrow on purpose: `EAI_SYSTEM` ("System error") and the memory/service
/// codes describe a caller mistake, and admitting their generic wording as a
/// substring would fire this signature on unrelated output.
#[cfg(unix)]
const NETWORK_DENIAL_ERRNOS: &[i32] = &[
    libc::ENETUNREACH,
    libc::EHOSTUNREACH,
    libc::ENETDOWN,
    libc::EHOSTDOWN,
];

#[cfg(unix)]
const NETWORK_DENIAL_GAI_CODES: &[i32] = &[libc::EAI_NONAME, libc::EAI_AGAIN, libc::EAI_FAIL];

/// Shortest marker admitted from libc. A terse translation ("Down") would match
/// far more than a denied socket, and no genuine resolver sentence is this brief.
#[cfg(unix)]
const MIN_DERIVED_MARKER_LEN: usize = 10;

fn build_network_denial_markers() -> Vec<String> {
    let mut markers: Vec<String> = NETWORK_DENIAL_SUPPLEMENT
        .iter()
        .map(|marker| marker.to_ascii_lowercase())
        .collect();
    #[cfg(unix)]
    {
        for &code in NETWORK_DENIAL_ERRNOS {
            let text = std::io::Error::from_raw_os_error(code).to_string();
            // `io::Error` appends " (os error N)"; the libc sentence is the part
            // a program actually prints.
            let text = text.split(" (os error").next().unwrap_or_default();
            push_derived_marker(&mut markers, text);
        }
        for &code in NETWORK_DENIAL_GAI_CODES {
            // SAFETY: `gai_strerror` returns a pointer to a static, NUL-terminated
            // string for any input, and never one the caller owns.
            let text = unsafe { std::ffi::CStr::from_ptr(libc::gai_strerror(code)) };
            push_derived_marker(&mut markers, &text.to_string_lossy());
        }
    }
    markers.sort();
    markers.dedup();
    markers
}

#[cfg(unix)]
fn push_derived_marker(markers: &mut Vec<String>, text: &str) {
    let marker = text.trim().to_ascii_lowercase();
    if marker.len() >= MIN_DERIVED_MARKER_LEN {
        markers.push(marker);
    }
}

// Deliberately absent: "operation not permitted", which is the filesystem-denial
// signature and would offer a network grant for an fs jail block; and bare
// "failed to connect", which a down local service produces just as readily as a
// denied socket. Resolver and routing text keeps the two escalations disjoint.

/// True when output under a net-denying jail looks like a policy-blocked network
/// attempt. `denies_network` is the backend's config intent (did we ask for
/// deny), not proof of enforcement — the failure itself is the proof, so no
/// kernel probe is needed.
///
/// The exit code is deliberately ignored: agents routinely mask it behind pipes
/// (`| tail`), a trailing `echo`, or `|| true`, so a zero exit is no evidence the
/// command succeeded. A resolver/socket-failure marker under a net-denying box is
/// the signal on its own.
pub fn network_denial_signature(stdout: &str, stderr: &str, denies_network: bool) -> bool {
    if !denies_network {
        return false;
    }
    let output = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    matches_network_denial(&output)
}

/// Match already-lowercased output. Split out so the streaming scanner and the
/// post-hoc check cannot drift apart.
fn matches_network_denial(lowercased: &str) -> bool {
    if NETWORK_DENIAL_MARKERS
        .iter()
        .any(|marker| lowercased.contains(marker.as_str()))
    {
        return true;
    }
    lowercased.lines().any(refused_socket_line)
}

/// Socket operations whose refusal is the *only* thing a Landlock net-deny
/// produces. Landlock covers TCP `bind`/`connect` and nothing else, so DNS
/// (UDP) still resolves and the failure arrives as `connect … EACCES` — text
/// containing no resolver wording whatsoever. Without this rule, Linux is the
/// platform where the grant card almost never appears.
const REFUSED_SOCKET_OPS: &[&str] = &["connect", "sendto", "sendmsg"];

/// Paired with an operation above, on the same line. The conjunction is what
/// keeps this disjoint from a filesystem denial: an fs refusal names `open` or
/// a path, never a socket call. Matching either token alone would make every
/// blocked file read look like a network problem.
const REFUSED_SOCKET_ERRORS: &[&str] = &[
    "eacces",
    "eperm",
    "permission denied",
    "operation not permitted",
];

fn refused_socket_line(line: &str) -> bool {
    // A refused Unix socket is the jail's own wall; a network grant would not open it.
    !line.contains("unix")
        && REFUSED_SOCKET_OPS.iter().any(|op| line.contains(op))
        && REFUSED_SOCKET_ERRORS
            .iter()
            .any(|error| line.contains(error))
}

/// Incremental form of [`network_denial_signature`], fed every captured byte as
/// it arrives so a stalled command can be caught while it is still running
/// rather than autopsied at its deadline.
struct DenialScan {
    /// Tail of the previous chunk, so a marker split across a pipe read is still
    /// matched.
    carry: Vec<u8>,
    window: usize,
    hit: bool,
}

impl DenialScan {
    fn new() -> Self {
        let longest = NETWORK_DENIAL_MARKERS
            .iter()
            .map(String::len)
            .max()
            .unwrap_or(0);
        Self {
            carry: Vec::new(),
            window: longest.saturating_sub(1),
            hit: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.hit {
            return;
        }
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend(bytes.iter().map(u8::to_ascii_lowercase));
        let text = String::from_utf8_lossy(&buf);
        self.hit = matches_network_denial(&text);
        if self.hit {
            return;
        }
        // Carry whichever is longer: the unterminated final line, or a marker's
        // worth of bytes. The line rule needs a whole line to judge, and a
        // resolver failure is routinely longer than the longest single marker,
        // so a marker-sized window alone would let a split line through.
        let line_start = buf
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        let keep = (buf.len() - line_start)
            .max(self.window)
            .min(MAX_SCAN_CARRY)
            .min(buf.len());
        buf.drain(..buf.len() - keep);
        self.carry = buf;
    }
}

/// Ceiling on carried bytes, so a command emitting one enormous unbroken line
/// cannot grow the scanner without bound.
const MAX_SCAN_CARRY: usize = 8 * 1024;

/// Build a `tokio` command applying cwd and environment policy. Isolation into
/// a process group and teardown are handled by [`spawn_and_wait`].
fn base_command(program: &str, args: &[String], req: &ExecRequest) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).current_dir(&req.cwd);
    if req.clear_env {
        cmd.env_clear();
    }
    cmd.envs(req.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    cmd
}

/// Fires a `SIGKILL` at a whole process group when dropped while still armed —
/// the synchronous backstop if the runtime aborts the supervisor.
struct GroupReaper {
    pid: Option<u32>,
    armed: bool,
}

impl GroupReaper {
    fn new(pid: Option<u32>) -> Self {
        Self { pid, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupReaper {
    fn drop(&mut self) {
        if self.armed
            && let Some(pid) = self.pid
        {
            quiesce_process_tree(pid);
        }
    }
}

/// Kill the command and descendants that still belong to it. Windows has no
/// `killpg`, so `taskkill /T` is invoked by absolute path to resist shadowing.
#[allow(unused_variables)]
fn kill_process_tree(pid: u32) {
    // SAFETY: kill takes integers; the group is the one this command was started to lead.
    #[cfg(unix)]
    unsafe {
        // Negative pid = the process GROUP led by `pid`.
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let taskkill = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("taskkill.exe");
        let _ = std::process::Command::new(taskkill)
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Put a command in its own session (unix) and pipe stdout/stderr so it can be
/// supervised and group-killed. Background tasks clear `kill_on_drop`.
fn configure_for_spawn(cmd: &mut tokio::process::Command, kill_on_drop: bool, pipe_stdin: bool) {
    // A new session also leads its own process group, and has no terminal, so a prompt on /dev/tty fails at once.
    // SAFETY: `new_session` only calls `setsid`, which is async-signal-safe, and touches no shared state.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(new_session);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Lets Windows treat the child as a distinct process group. Tree
        // teardown itself uses `taskkill /T`, because Rust has no Job Object
        // wrapper in std.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.as_std_mut().creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    // These are noninteractive tool processes. Inheriting stdin lets a command
    // consume TUI/REPL input, or stop on SIGTTIN in its separate process group.
    cmd.stdin(if pipe_stdin {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    })
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(kill_on_drop);
}

/// Runs between fork and exec, where only async-signal-safe calls such as `setsid` belong.
#[cfg(unix)]
fn new_session() -> std::io::Result<()> {
    // SAFETY: setsid takes no arguments and is async-signal-safe, so it may run after fork.
    match unsafe { libc::setsid() } {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// What a bounded shell run produced.
#[derive(Debug)]
pub struct ShellOutcome {
    pub status: Option<i32>,
    /// Combined stdout and stderr, truncated to the requested bound.
    pub output: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl ShellOutcome {
    pub fn passed(&self) -> bool {
        !self.timed_out && !self.cancelled && self.status == Some(0)
    }
}

/// Run `command` under the platform shell in `dir`, bounded in time and output.
/// Group-reaped on drop, so a timeout takes the whole tree rather than leaving
/// grandchildren holding locks and ports.
///
pub async fn run_shell_bounded(
    command: &str,
    dir: &std::path::Path,
    limit: std::time::Duration,
    max_output: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ShellOutcome, ExecError> {
    run_shell_bounded_with(&HostBackend, command, dir, limit, max_output, cancel).await
}

/// Run a shell command through a configured backend with the same guarantees as
/// [`run_shell_bounded`]. The verifier path: build scripts run under the same jail.
pub async fn run_shell_bounded_with(
    backend: &dyn ExecBackend,
    command: &str,
    dir: &std::path::Path,
    limit: std::time::Duration,
    max_output: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ShellOutcome, ExecError> {
    let (program, args) = shell_argv(backend.label(), command);
    let request = ExecRequest {
        program,
        args,
        cwd: dir.to_path_buf(),
        env: Vec::new(),
        clear_env: false,
        read_roots: Vec::new(),
        write_roots: Vec::new(),
    };
    run_request_bounded(backend, &request, limit, max_output, cancel).await
}

/// Fixed-program counterpart with the same owned lifetime and bounded capture.
pub async fn run_request_bounded(
    backend: &dyn ExecBackend,
    request: &ExecRequest,
    limit: std::time::Duration,
    max_output: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ShellOutcome, ExecError> {
    let process = backend.spawn_owned(request, None, CaptureLimits::combined(max_output))?;
    finish_bounded(process, limit, max_output, cancel).await
}

/// An interpreter that can run a command line on Windows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WinShell {
    /// Git for Windows / MSYS bash. Preferred: the model writes Unix command
    /// lines (`grep -rn`, `sed -i`), and PowerShell's same-named *aliases* take
    /// different flags, so those would mangle arguments rather than fail.
    Bash(PathBuf),
    /// `pwsh` or `powershell.exe`.
    PowerShell(PathBuf),
    /// Always present, so the cascade can never come up empty.
    Cmd,
}

/// Run before an approved PowerShell line so its output is UTF-8, not the console code page; it changes nothing else.
pub const POWERSHELL_UTF8: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";

impl WinShell {
    /// `/D` and `-NoProfile` stop AutoRun hooks and user profiles injecting into
    /// an approved command. The command string itself is passed through untouched
    /// so it matches exactly what the policy scanner read; PowerShell gets only [`POWERSHELL_UTF8`] before it.
    pub fn argv(&self, command: &str) -> (String, Vec<String>) {
        let s = |p: &PathBuf| p.display().to_string();
        match self {
            Self::Bash(p) => (s(p), vec!["-c".into(), command.to_string()]),
            Self::PowerShell(p) => (
                s(p),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    format!("{POWERSHELL_UTF8}{command}"),
                ],
            ),
            Self::Cmd => (
                "cmd.exe".into(),
                vec!["/D".into(), "/S".into(), "/C".into(), command.to_string()],
            ),
        }
    }
}

/// What this machine offers, probed once. Separated from [`choose_windows_shell`]
/// so the policy stays a pure function, testable on any platform.
#[derive(Default, Clone, Debug)]
pub struct WindowsShellCandidates {
    /// `MEDHA_SHELL`, already verified runnable. Wins outright.
    pub override_shell: Option<PathBuf>,
    pub bash: Option<PathBuf>,
    pub powershell: Option<PathBuf>,
}

/// Pick the interpreter. `MEDHA_SHELL` wins outright, so an unusual setup has an
/// escape hatch that does not wait on a release.
pub fn choose_windows_shell(c: &WindowsShellCandidates) -> WinShell {
    if let Some(p) = &c.override_shell {
        return classify_windows_shell(p);
    }
    if let Some(p) = &c.bash {
        return WinShell::Bash(p.clone());
    }
    if let Some(p) = &c.powershell {
        return WinShell::PowerShell(p.clone());
    }
    WinShell::Cmd
}

/// Which interpreter a path *is*, so an override is invoked with the flags that
/// binary actually understands rather than assumed to be one kind.
pub fn classify_windows_shell(path: &Path) -> WinShell {
    // Split on both separators: `file_stem` only knows the host's, so a Windows
    // path classified elsewhere would read as one filename and match nothing.
    let name = path.to_string_lossy().to_ascii_lowercase();
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    match name.strip_suffix(".exe").unwrap_or(name) {
        "bash" | "sh" | "zsh" => WinShell::Bash(path.to_path_buf()),
        "cmd" => WinShell::Cmd,
        // Anything else is assumed PowerShell-like; it is the only other
        // interpreter Windows reliably has, and `-Command` is the safer guess
        // than handing an unknown binary a bare `-c`.
        _ => WinShell::PowerShell(path.to_path_buf()),
    }
}

/// Git for Windows puts only `cmd\` on PATH, so bash is derived from `git.exe`:
/// `…\Git\cmd\git.exe` → `…\Git\bin\bash.exe`.
pub fn bash_beside_git(git_exe: &Path) -> Option<PathBuf> {
    let git_root = git_exe.parent()?.parent()?;
    ["bin", "usr/bin"]
        .iter()
        .map(|d| git_root.join(d).join("bash.exe"))
        .find(|p| p.is_file())
}

/// Whether a path is a shell that can actually be spawned. `is_file()` alone
/// accepts Windows Store zero-byte app execution aliases, which cannot be run.
pub fn is_runnable_shell(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => m.is_file() && m.len() > 0,
        Err(_) => false,
    }
}

impl WindowsShellCandidates {
    /// Probe: explicit override, then PATH, then known absolute locations.
    /// Every candidate must pass [`is_runnable_shell`], not merely exist, and
    /// bash is derived from `git.exe` when PATH does not carry it.
    #[cfg(windows)]
    pub fn probe() -> Self {
        // Last resort only: these are where installers and CI images commonly
        // put PowerShell, not where it is guaranteed to be.
        const PWSH_FALLBACKS: [&str; 2] = [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        ];

        let runnable = |p: PathBuf| is_runnable_shell(&p).then_some(p);
        let on_path = |name: &str| locate_on_path(name).and_then(runnable);

        Self {
            override_shell: std::env::var_os("MEDHA_SHELL")
                .map(PathBuf::from)
                .and_then(runnable),
            bash: on_path("bash").or_else(|| {
                locate_on_path("git")
                    .as_deref()
                    .and_then(bash_beside_git)
                    .and_then(runnable)
            }),
            powershell: on_path("pwsh")
                .or_else(|| on_path("powershell"))
                .or_else(|| {
                    PWSH_FALLBACKS
                        .iter()
                        .map(PathBuf::from)
                        .find(|p| is_runnable_shell(p))
                }),
        }
    }

    #[cfg(not(windows))]
    pub fn probe() -> Self {
        Self::default()
    }
}

/// Choose a local Windows shell or `sh` for Unix-like and remote backends.
pub fn shell_argv(backend_label: &str, command: &str) -> (String, Vec<String>) {
    if cfg!(windows) && matches!(backend_label, "host" | "native") {
        #[cfg(windows)]
        return windows_shell().argv(command);
    }
    let program = match local_bash(backend_label) {
        Some(bash) => bash.to_string(),
        None => "sh".to_string(),
    };
    (program, vec!["-c".into(), command.to_string()])
}

/// bash where this machine runs the line, so macOS and Linux (whose `sh` is often dash) read it alike.
fn local_bash(backend_label: &str) -> Option<&'static str> {
    static BASH: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    if cfg!(windows) || !matches!(backend_label, "host" | "native") {
        return None;
    }
    *BASH.get_or_init(|| {
        ["/bin/bash", "/usr/bin/bash"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
    })
}

/// The interpreter [`shell_argv`] runs a command line with, as the model is told it.
pub fn shell_name(backend_label: &str) -> &'static str {
    if cfg!(windows) && matches!(backend_label, "host" | "native") {
        #[cfg(windows)]
        return match windows_shell() {
            WinShell::Bash(_) => "Git Bash",
            WinShell::PowerShell(_) => "PowerShell",
            WinShell::Cmd => "cmd",
        };
    }
    match local_bash(backend_label) {
        Some(_) => "bash",
        None => "sh",
    }
}

/// Probed once: the cascade spawns processes to validate candidates, and shell.exec runs on every tool call.
#[cfg(windows)]
fn windows_shell() -> &'static WinShell {
    static SHELL: std::sync::OnceLock<WinShell> = std::sync::OnceLock::new();
    SHELL.get_or_init(|| choose_windows_shell(&WindowsShellCandidates::probe()))
}

/// Run an already-configured command with the same bounded capture and process
/// tree teardown as [`run_shell_bounded`]. This is used for fixed-argv package
/// managers where round-tripping arguments through a shell would be unsafe.
pub async fn run_command_bounded(
    cmd: tokio::process::Command,
    limit: std::time::Duration,
    max_output: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ShellOutcome, ExecError> {
    // `max_output` is both the independent per-stream cap and the aggregate cap
    // for this combined-output API. Capture happens under the cap while the
    // process runs; it is never an after-the-fact truncation.
    let process =
        spawn_background_with_limits(cmd, max_output, max_output, max_output, false, None)?;
    finish_bounded(process, limit, max_output, cancel).await
}

async fn finish_bounded(
    process: BgProc,
    limit: std::time::Duration,
    max_output: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ShellOutcome, ExecError> {
    let ended = wait_bounded(&process, limit, cancel).await;

    if ended.is_err() {
        process.kill();
        process.wait().await;
    }
    let (stdout, stderr) = process.snapshot();
    let mut captured = TailBuf::new(max_output.max(1));
    captured.push(stdout.as_bytes());
    if !stdout.is_empty() && !stderr.is_empty() {
        captured.push(b"\n");
    }
    captured.push(stderr.as_bytes());
    let text = captured.text();

    Ok(match ended {
        Ok(()) => ShellOutcome {
            status: process.exit_code(),
            output: text,
            timed_out: false,
            cancelled: false,
        },
        Err(cancelled) => ShellOutcome {
            status: None,
            output: format!(
                "{}\n[{}]",
                text,
                match cancelled {
                    true => "cancelled".to_string(),
                    false => format!("timed out after {}s and was stopped", limit.as_secs()),
                }
            ),
            timed_out: !cancelled,
            cancelled,
        },
    })
}

/// Run an argv process with fixed bytes on stdin, independent stdout/stderr
/// ceilings, deadline/cancellation, and whole-process-tree cleanup.
pub async fn run_command_bounded_with_input(
    cmd: tokio::process::Command,
    input: Vec<u8>,
    limit: std::time::Duration,
    max_stdout: usize,
    max_stderr: usize,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<BoundedCommandOutput, ExecError> {
    let process = spawn_background_with_limits(
        cmd,
        max_stdout,
        max_stderr,
        max_stdout.saturating_add(max_stderr).max(1),
        false,
        Some(input),
    )?;
    let ended = wait_bounded(&process, limit, cancel).await;
    if ended.is_err() {
        process.kill();
        process.wait().await;
    }
    let (stdout, stderr, stdout_truncated, stderr_truncated) = process.raw_snapshot();
    Ok(BoundedCommandOutput {
        status: process.exit_code(),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        timed_out: matches!(ended, Err(false)),
        cancelled: matches!(ended, Err(true)),
    })
}

/// Synchronous callers share the owned process supervisor and its cleanup.
pub fn run_command_bounded_sync(
    cmd: tokio::process::Command,
    limit: std::time::Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedCommandOutput, ExecError> {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| ExecError::Unavailable(error.to_string()))?
            .block_on(run_command_bounded_with_input(
                cmd,
                Vec::new(),
                limit,
                max_stdout,
                max_stderr,
                None,
            ))
    })
    .join()
    .map_err(|_| ExecError::Unavailable("command supervisor failed".into()))?
}

async fn wait_bounded(
    process: &BgProc,
    limit: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), bool> {
    match cancel {
        Some(token) => {
            let done = process.done_receiver();
            tokio::select! {
                finished = wait_done(done, limit) => {
                    if finished { Ok(()) } else { Err(false) }
                }
                _ = token.cancelled() => Err(true),
            }
        }
        None => {
            if process.wait_until(limit).await {
                Ok(())
            } else {
                Err(false)
            }
        }
    }
}

/// Independent and aggregate foreground/background capture ceilings. The
/// aggregate is lower than the sum of the two independent ceilings so a child
/// flooding both descriptors cannot double the memory budget.
const EXEC_STDOUT_CAP: usize = 1_000_000;
const EXEC_STDERR_CAP: usize = 1_000_000;
const EXEC_AGGREGATE_CAP: usize = 1_500_000;

#[derive(Clone, Copy)]
enum CapturedStream {
    Stdout,
    Stderr,
}

/// A fixed-memory buffer of a stream's start and end, counting what it dropped between them.
/// `VecDeque` avoids moving a megabyte of retained output for every 8 KiB read once full.
struct TailBuf {
    head: Vec<u8>,
    head_cap: usize,
    data: VecDeque<u8>,
    cap: usize,
    dropped: u64,
    /// Every byte ever pushed, so a reader can ask for what came after its last read.
    seen: u64,
    truncated: bool,
}

impl TailBuf {
    fn new(cap: usize) -> Self {
        let head_cap = kernel::kept_start(cap);
        Self {
            head: Vec::new(),
            head_cap,
            data: VecDeque::with_capacity((cap - head_cap).min(64 * 1024)),
            cap: cap - head_cap,
            dropped: 0,
            seen: 0,
            truncated: false,
        }
    }

    fn retained(&self) -> usize {
        self.head.len() + self.data.len()
    }

    /// What came after the first `from` bytes, with any part no longer held marked.
    fn since(&self, from: u64) -> String {
        let new = self.seen.saturating_sub(from);
        let tail_len = self.data.len() as u64;
        if new <= tail_len {
            let tail: Vec<u8> = self
                .data
                .iter()
                .skip((tail_len - new) as usize)
                .copied()
                .collect();
            return String::from_utf8_lossy(&tail).into_owned();
        }
        let head = self.head.get(from as usize..).unwrap_or_default();
        let gap = new - tail_len - head.len() as u64;
        let tail: Vec<u8> = self.data.iter().copied().collect();
        let marker = match gap {
            0 => String::new(),
            gap => format!("\n[… {gap} bytes of output dropped …]\n"),
        };
        format!(
            "{}{marker}{}",
            String::from_utf8_lossy(head),
            String::from_utf8_lossy(&tail)
        )
    }

    fn push(&mut self, bytes: &[u8]) {
        self.seen += bytes.len() as u64;
        let into_head = bytes.len().min(self.head_cap - self.head.len());
        self.head.extend_from_slice(&bytes[..into_head]);
        let bytes = &bytes[into_head..];
        if self.cap == 0 {
            self.dropped += bytes.len() as u64;
            self.truncated |= !bytes.is_empty();
            return;
        }
        if bytes.len() >= self.cap {
            self.dropped += (self.data.len() + bytes.len() - self.cap) as u64;
            self.data.clear();
            self.data
                .extend(bytes[bytes.len() - self.cap..].iter().copied());
            self.truncated = true;
            return;
        }
        self.data.extend(bytes.iter().copied());
        if self.data.len() > self.cap {
            self.discard_oldest(self.data.len() - self.cap);
        }
    }

    fn discard_oldest(&mut self, amount: usize) {
        let amount = amount.min(self.data.len());
        if amount != 0 {
            self.data.drain(..amount);
            self.dropped += amount as u64;
            self.truncated = true;
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.head.iter().chain(self.data.iter()).copied().collect()
    }

    fn text(&self) -> String {
        if !self.truncated {
            return String::from_utf8_lossy(&self.bytes()).into_owned();
        }
        let tail: Vec<u8> = self.data.iter().copied().collect();
        format!(
            "{}\n[… {} bytes of output dropped …]\n{}",
            String::from_utf8_lossy(&self.head),
            self.dropped,
            String::from_utf8_lossy(&tail)
        )
    }
}

/// Both streams live behind one lock so the aggregate ceiling is enforced at
/// the moment bytes are retained, not after an unbounded capture has completed.
struct CapturePair {
    stdout: TailBuf,
    stderr: TailBuf,
    aggregate_cap: usize,
    /// Every byte ever captured, not what is currently retained. A rolling tail
    /// makes the buffer length useless as a progress measure.
    written: u64,
    scan: Option<DenialScan>,
}

impl CapturePair {
    fn new(
        stdout_cap: usize,
        stderr_cap: usize,
        aggregate_cap: usize,
        watch_network: bool,
    ) -> Self {
        Self {
            stdout: TailBuf::new(stdout_cap),
            stderr: TailBuf::new(stderr_cap),
            aggregate_cap,
            written: 0,
            scan: watch_network.then(DenialScan::new),
        }
    }

    fn push(&mut self, stream: CapturedStream, bytes: &[u8]) {
        self.written = self.written.saturating_add(bytes.len() as u64);
        // Scan before the aggregate trim below: a marker must not be lost to the
        // rolling tail that a later, noisier stage of the same command overruns.
        if let Some(scan) = self.scan.as_mut() {
            scan.feed(bytes);
        }
        match stream {
            CapturedStream::Stdout => self.stdout.push(bytes),
            CapturedStream::Stderr => self.stderr.push(bytes),
        }
        let excess = self
            .stdout
            .retained()
            .saturating_add(self.stderr.retained())
            .saturating_sub(self.aggregate_cap);
        if excess == 0 {
            return;
        }
        // Preserve useful tails from both streams: trim the currently larger
        // retained stream first, then the other if one alone was insufficient.
        let stdout_first = self.stdout.data.len() >= self.stderr.data.len();
        let first_len = if stdout_first {
            self.stdout.data.len()
        } else {
            self.stderr.data.len()
        };
        let first_drop = excess.min(first_len);
        if stdout_first {
            self.stdout.discard_oldest(first_drop);
            self.stderr.discard_oldest(excess - first_drop);
        } else {
            self.stderr.discard_oldest(first_drop);
            self.stdout.discard_oldest(excess - first_drop);
        }
    }
}

type SharedCapture = std::sync::Arc<std::sync::Mutex<CapturePair>>;

#[derive(Clone)]
pub struct CaptureLimits {
    stdout: usize,
    stderr: usize,
    aggregate: usize,
    /// Give the command a pseudo-terminal instead of pipes.
    terminal: bool,
    /// Send its output to files, which outlive the backend as pipes do not.
    output: Option<std::sync::Arc<OutputFiles>>,
    /// Let a process the command left running live on once it no longer holds the command's output.
    keep_detached: bool,
}

impl CaptureLimits {
    pub fn standard() -> Self {
        Self {
            stdout: EXEC_STDOUT_CAP,
            stderr: EXEC_STDERR_CAP,
            aggregate: EXEC_AGGREGATE_CAP,
            terminal: false,
            output: None,
            keep_detached: false,
        }
    }

    pub fn keeping_detached(self) -> Self {
        Self {
            keep_detached: true,
            ..self
        }
    }

    pub fn with_terminal(self) -> Self {
        Self {
            terminal: true,
            ..self
        }
    }

    pub fn with_output(self, output: OutputFiles) -> Self {
        Self {
            output: Some(std::sync::Arc::new(output)),
            ..self
        }
    }

    fn combined(bytes: usize) -> Self {
        Self {
            stdout: bytes,
            stderr: bytes,
            aggregate: bytes,
            terminal: false,
            output: None,
            keep_detached: false,
        }
    }
}

/// Where a command's output is kept while it runs.
#[derive(Clone)]
pub struct OutputFiles {
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

/// A chatty server must not fill the disk: past this the file restarts, and memory keeps the start and end.
const OUTPUT_FILE_CAP: u64 = 64 * 1024 * 1024;
const OUTPUT_FILE_BEHIND: u64 = 1024 * 1024;

impl OutputFiles {
    /// Appending on Unix, so emptying the file at the cap cannot leave the command writing past a hole.
    /// Windows gives an append-only handle that a command's output may not reach, so it writes plainly there.
    fn writer(path: &Path) -> Result<std::fs::File, ExecError> {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        options.create(true).append(true);
        #[cfg(not(unix))]
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(path)
            .map_err(|error| ExecError::Spawn(format!("{}: {error}", path.display())))
    }
}

/// Copies a growing output file into the capture until the command is gone and the file is read.
fn follow_output(
    path: PathBuf,
    capture: SharedCapture,
    stream: CapturedStream,
    gone: std::sync::Arc<AtomicBool>,
) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return;
    };
    let mut chunk = [0u8; 8192];
    let mut read = 0u64;
    loop {
        // Checked before the read: nothing is missed when that read then finds the end.
        let ended = gone.load(Ordering::Acquire);
        match file.read(&mut chunk) {
            Ok(0) if ended => break,
            Ok(0) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Ok(count) => {
                if let Ok(mut pair) = capture.lock() {
                    pair.push(stream, &chunk[..count]);
                }
                read += count as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        let size = file.metadata().map_or(0, |meta| meta.len());
        if size <= OUTPUT_FILE_CAP {
            continue;
        }
        // The end matters most: skip what is far behind, and empty the file only once caught up.
        // Not on Windows: a plain writer would carry on at its old position, past the emptied start.
        if read >= size && cfg!(unix) {
            if file.set_len(0).is_ok() {
                let _ = file.rewind();
                read = 0;
            }
        } else if size - read > OUTPUT_FILE_BEHIND
            && file
                .seek(SeekFrom::Start(size - OUTPUT_FILE_BEHIND))
                .is_ok()
        {
            if let Ok(mut pair) = capture.lock() {
                let skipped = size - OUTPUT_FILE_BEHIND - read;
                pair.push(
                    stream,
                    format!("\n[… {skipped} bytes skipped …]\n").as_bytes(),
                );
            }
            read = size - OUTPUT_FILE_BEHIND;
        }
    }
}

/// When a process started, to tell it from a later one given the same number. `None` when it is gone.
pub fn process_start(pid: u32) -> Option<String> {
    #[cfg(windows)]
    return windows_process_start(pid);
    #[cfg(not(windows))]
    unix_process_start(pid)
}

/// A path as a person or a command would write it: without the `\\?\` prefix Windows paths get from canonicalize.
pub fn plain_path(path: &Path) -> &Path {
    #[cfg(windows)]
    return dunce::simplified(path);
    #[cfg(not(windows))]
    path
}

/// The creation time of a running process. One that has exited, or cannot be opened, has none.
#[cfg(windows)]
fn windows_process_start(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked before use and closed on every path.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut code = 0u32;
        let running = GetExitCodeProcess(process, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut exited, mut kernel, mut user) = (created, created, created);
        let timed =
            GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(process);
        (running && timed).then(|| {
            (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64).to_string()
        })
    }
}

#[cfg(not(windows))]
fn unix_process_start(pid: u32) -> Option<String> {
    // Linux says so directly, and small systems' `ps` has no `lstart`. A zombie has already ended.
    if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        return (fields.next()? != "Z")
            .then(|| fields.nth(18).map(str::to_owned))
            .flatten();
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let (state, started) = line.split_once(char::is_whitespace)?;
    let started = started.trim().to_owned();
    (out.status.success() && !state.starts_with('Z') && !started.is_empty()).then_some(started)
}

impl BgProc {
    /// A command an earlier backend started, found again. It is not this process's child, so it
    /// has no exit code, and a process that is gone or is someone else's now is never signalled.
    pub fn found_again(pid: u32, started: &str, output: Option<&OutputFiles>) -> Self {
        use std::sync::{Arc, Mutex};
        let limits = CaptureLimits::standard();
        let capture: SharedCapture = Arc::new(Mutex::new(CapturePair::new(
            limits.stdout,
            limits.stderr,
            limits.aggregate,
            false,
        )));
        let is_ours = process_start(pid).as_deref() == Some(started);
        let gone = Arc::new(AtomicBool::new(!is_ours));
        let files = output.into_iter().flat_map(|files| {
            [
                (files.stdout.clone(), CapturedStream::Stdout),
                (files.stderr.clone(), CapturedStream::Stderr),
            ]
        });
        if !is_ours {
            // Already ended: what it wrote is read now, so it is never listed as running.
            for (path, stream) in files {
                follow_output(path, capture.clone(), stream, gone.clone());
            }
            return Self {
                pid: None,
                capture,
                done_rx: tokio::sync::watch::channel(true).1,
                code: Arc::new(Mutex::new(None)),
                net_flag: None,
                owned_cancel: None,
                terminal: None,
                released: AtomicBool::new(false),
            };
        }
        let mut followers = Vec::new();
        for (path, stream) in files {
            let (capture, gone) = (capture.clone(), gone.clone());
            followers.push(std::thread::spawn(move || {
                follow_output(path, capture, stream, gone);
            }));
        }
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let started = started.to_owned();
        std::thread::spawn(move || {
            while process_start(pid).as_deref() == Some(started.as_str()) {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            gone.store(true, Ordering::Release);
            for follower in followers {
                let _ = follower.join();
            }
            let _ = done_tx.send(true);
        });
        Self {
            pid: is_ours.then_some(pid),
            capture,
            done_rx,
            code: Arc::new(Mutex::new(None)),
            net_flag: None,
            owned_cancel: None,
            terminal: None,
            released: AtomicBool::new(false),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

/// Attaches a new pseudo-terminal to `cmd` as its stdio and controlling terminal, on the same
/// command every backend built, so its sandbox still applies. Returns the side Medha holds.
#[cfg(unix)]
fn attach_terminal(cmd: &mut tokio::process::Command) -> Result<std::fs::File, ExecError> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let (mut main_fd, mut child_fd) = (-1, -1);
    // SAFETY: both pointers are valid for the call and the optional arguments are null.
    let opened = unsafe {
        libc::openpty(
            &mut main_fd,
            &mut child_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if opened != 0 {
        return Err(ExecError::Spawn(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    // SAFETY: openpty returned two open descriptors that nothing else owns.
    let (main, child) = unsafe {
        (
            std::fs::File::from_raw_fd(main_fd),
            std::fs::File::from_raw_fd(child_fd),
        )
    };
    for file in [&main, &child] {
        // SAFETY: the descriptor is open; other commands must not inherit either side.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let stdio = |file: &std::fs::File| {
        file.try_clone()
            .map(std::process::Stdio::from)
            .map_err(|error| ExecError::Spawn(error.to_string()))
    };
    cmd.stdin(stdio(&child)?)
        .stdout(stdio(&child)?)
        .stderr(stdio(&child)?);
    // SAFETY: only `ioctl`, async-signal-safe, runs after `new_session`, on stdin set up above.
    unsafe {
        cmd.pre_exec(|| match libc::ioctl(0, libc::TIOCSCTTY as _, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    Ok(main)
}

/// An owned command task: output streams into rolling buffers and the whole
/// process group can be killed. Foreground runs use it too, so cancellation has
/// a synchronous kill handle before the future is dropped.
pub struct BgProc {
    pub pid: Option<u32>,
    capture: SharedCapture,
    done_rx: tokio::sync::watch::Receiver<bool>,
    code: std::sync::Arc<std::sync::Mutex<Option<i32>>>,
    /// Set by the seccomp watcher the instant this command tried to reach an IP
    /// address under a net-denying jail. `None` where no such watcher exists.
    net_flag: Option<std::sync::Arc<AtomicBool>>,
    /// Container lifecycle cancellation, independent of the attached client.
    owned_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Medha's side of the command's terminal, when it was given one.
    terminal: Option<TerminalInput>,
    /// Left running on purpose, so letting go of this handle does not stop it.
    released: AtomicBool,
}

/// Medha's side of a command's terminal, shared by what is typed and what answers the terminal's questions.
type TerminalInput = std::sync::Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>;

fn type_into(terminal: &TerminalInput, bytes: &[u8]) -> Result<(), String> {
    let mut terminal = terminal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The shared descriptor is non-blocking for the reader, so a full buffer is retried briefly.
    let mut rest = bytes;
    let mut tries = 0;
    while !rest.is_empty() {
        match terminal.write(rest) {
            Ok(written) => rest = &rest[written..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && tries < 100 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

/// What a real terminal would answer. Medha has no screen, so these only let a waiting program go on.
const TERMINAL_ANSWERS: [(&[u8], &[u8]); 3] = [
    (b"\x1b[5n", b"\x1b[0n"),
    (b"\x1b[6n", b"\x1b[1;1R"),
    (b"\x1b[18t", b"\x1b[8;24;120t"),
];

/// Takes the questions a program asks its terminal out of its output, including one split across reads.
#[derive(Default)]
struct TerminalQuestions {
    partial: Vec<u8>,
}

impl TerminalQuestions {
    /// Passes on `chunk` without its questions, and answers them.
    fn read(&mut self, chunk: &[u8], capture: &SharedCapture, input: &TerminalInput) {
        let mut output = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            if self.partial.is_empty() && byte != 0x1b {
                output.push(byte);
                continue;
            }
            if byte == 0x1b {
                output.append(&mut self.partial);
            }
            self.partial.push(byte);
            if let Some((_, answer)) = TERMINAL_ANSWERS
                .iter()
                .find(|(question, _)| *question == self.partial)
            {
                let _ = type_into(input, answer);
                self.partial.clear();
            } else if !TERMINAL_ANSWERS
                .iter()
                .any(|(question, _)| question.starts_with(&self.partial))
            {
                output.append(&mut self.partial);
            }
        }
        if let Ok(mut pair) = capture.lock() {
            pair.push(CapturedStream::Stdout, &output);
        }
    }
}

impl BgProc {
    /// Types into the command's terminal; an error says it has none or it has gone.
    pub fn write_terminal(&self, bytes: &[u8]) -> Result<(), String> {
        let terminal = self
            .terminal
            .as_ref()
            .ok_or("this command has no terminal; start it with tty: true")?;
        type_into(terminal, bytes)
    }
    /// Current buffered stdout / stderr (tails, with a marker if truncated).
    pub fn snapshot(&self) -> (String, String) {
        self.capture
            .lock()
            .map(|capture| (capture.stdout.text(), capture.stderr.text()))
            .unwrap_or_default()
    }
    /// Stdout and stderr after the given positions, and the positions to read from next.
    pub fn output_since(&self, from: (u64, u64)) -> (String, String, (u64, u64)) {
        self.capture
            .lock()
            .map(|capture| {
                (
                    capture.stdout.since(from.0),
                    capture.stderr.since(from.1),
                    (capture.stdout.seen, capture.stderr.seen),
                )
            })
            .unwrap_or((String::new(), String::new(), from))
    }
    /// Whether this command has been seen trying, and failing, to reach the
    /// network. The kernel watcher is exact and fires before any output exists;
    /// the output scanner is the fallback where no watcher could be installed.
    /// Always false unless the task was spawned under a net-denying backend.
    pub fn network_denial_seen(&self) -> bool {
        if self
            .net_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return true;
        }
        self.capture
            .lock()
            .map(|capture| capture.scan.as_ref().is_some_and(|scan| scan.hit))
            .unwrap_or(false)
    }
    /// Monotonic count of bytes captured so far — a progress measure that a
    /// rolling tail cannot make go backwards.
    pub fn bytes_seen(&self) -> u64 {
        self.capture
            .lock()
            .map(|capture| capture.written)
            .unwrap_or(0)
    }
    /// Whether either returned stream is a bounded tail rather than complete.
    pub fn truncation(&self) -> (bool, bool) {
        self.capture
            .lock()
            .map(|capture| (capture.stdout.truncated, capture.stderr.truncated))
            .unwrap_or_default()
    }
    fn raw_snapshot(&self) -> (Vec<u8>, Vec<u8>, bool, bool) {
        self.capture
            .lock()
            .map(|capture| {
                (
                    capture.stdout.bytes(),
                    capture.stderr.bytes(),
                    capture.stdout.truncated,
                    capture.stderr.truncated,
                )
            })
            .unwrap_or_default()
    }
    /// Still running?
    pub fn is_running(&self) -> bool {
        !*self.done_rx.borrow()
    }
    /// Exit code once exited (`None` while running or if killed by signal).
    pub fn exit_code(&self) -> Option<i32> {
        self.code.lock().ok().and_then(|c| *c)
    }
    /// A clone of the completion signal, so a holder (e.g. the task table) can
    /// await this task WITHOUT keeping the table lock held across the await.
    pub fn done_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.done_rx.clone()
    }
    /// Wait up to `dur` for completion. Returns true if it finished in time.
    pub async fn wait_until(&self, dur: std::time::Duration) -> bool {
        wait_done(self.done_rx.clone(), dur).await
    }
    /// Wait without a deadline for the child waiter to confirm settlement.
    /// Callers use this only after sending an unconditional tree kill.
    pub async fn wait(&self) {
        wait_done_unbounded(self.done_rx.clone()).await;
    }
    /// Leave the command running when this handle goes, for a later backend to find again.
    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
    }

    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// SIGKILL the whole process group.
    pub fn kill(&self) {
        if let Some(cancel) = &self.owned_cancel {
            cancel.cancel();
        } else if let Some(pid) = self.pid {
            quiesce_process_tree(pid);
        }
    }
}

impl Drop for BgProc {
    fn drop(&mut self) {
        if !self.released.load(Ordering::Acquire) && self.is_running() {
            self.kill();
        }
    }
}

/// Wait up to `dur` for a task's done-signal to flip to `true`; returns true if
/// it completed in time. Free-standing so a caller holding a task table can
/// clone the receiver out (cheap) and await here without keeping the lock.
pub async fn wait_done(
    mut rx: tokio::sync::watch::Receiver<bool>,
    dur: std::time::Duration,
) -> bool {
    tokio::time::timeout(dur, async {
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return *rx.borrow();
            }
        }
        true
    })
    .await
    .unwrap_or(false)
}

async fn wait_done_unbounded(mut rx: tokio::sync::watch::Receiver<bool>) -> bool {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return *rx.borrow();
        }
    }
    true
}

/// Sleeps in the kernel until the leader exits; a poll can itself stall there.
#[cfg(unix)]
fn wait_for_leader_exit_without_reap(pid: u32) -> std::io::Result<()> {
    // WNOWAIT is the crucial part: it lets the supervisor observe exit while
    // the zombie leader continues to reserve the process-group id. Descendants
    // therefore cannot race a recycled id before teardown.
    loop {
        // SAFETY: siginfo_t is plain C data; all-zero is a valid value for waitid to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a live, writable siginfo_t; WNOWAIT leaves the child unreaped.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        // macOS also returns here for a stopped child (CLD_STOPPED), which is not an exit.
        if result == 0
            && matches!(
                info.si_code,
                libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
            )
        {
            return Ok(());
        }
        if result == 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

trait PumpPipe: std::io::Read {
    fn make_nonblocking(&self);
}

macro_rules! impl_pump_pipe {
    ($pipe:ty) => {
        impl PumpPipe for $pipe {
            fn make_nonblocking(&self) {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let fd = self.as_raw_fd();
                    // SAFETY: the pipe is borrowed for the call, so `fd` is open; fcntl takes integers.
                    unsafe {
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        if flags >= 0 {
                            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                        }
                    }
                }
            }
        }
    };
}

impl_pump_pipe!(std::process::ChildStdout);
impl_pump_pipe!(std::process::ChildStderr);
impl_pump_pipe!(std::fs::File);

#[cfg(target_os = "macos")]
fn process_snapshot() -> Vec<(i32, i32, i32)> {
    // SAFETY: a null buffer of size 0 asks only for the count; nothing is written.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; count as usize + 64];
    // SAFETY: the pointer and byte size describe `pids` exactly, which is alive for the call.
    let listed = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(pids.as_slice()) as i32,
        )
    };
    if listed <= 0 {
        return Vec::new();
    }
    pids.truncate((listed as usize).min(pids.len()));
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(|pid| {
            // SAFETY: proc_bsdinfo is plain C data; all-zero is a valid value to be filled.
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
            // SAFETY: the pointer and size describe `info` exactly, which is alive for the call.
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            (read == size).then_some((pid, info.pbi_ppid as i32, info.pbi_pgid as i32))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn process_snapshot() -> Vec<(i32, i32, i32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_string_lossy().parse::<i32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // `comm` may contain spaces and parentheses. Everything after its
            // final ')' starts at field 3: state, ppid, process-group.
            let tail = stat.get(stat.rfind(')')? + 1..)?.trim();
            let mut fields = tail.split_whitespace();
            fields.next()?; // state
            let ppid = fields.next()?.parse::<i32>().ok()?;
            let pgid = fields.next()?.parse::<i32>().ok()?;
            Some((pid, ppid, pgid))
        })
        .collect()
}

// Only the Unix group-kill path reads this; Windows has no process groups to
// enumerate, so defining it there is dead code.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn process_snapshot() -> Vec<(i32, i32, i32)> {
    Vec::new()
}

/// Snapshot both the process group and descendants, including descendants that
/// created a nested group. The root is still alive (or an unreaped zombie) when
/// this runs, so parent links have not yet been lost to orphan reparenting.
#[cfg(unix)]
fn process_tree_members(root: u32) -> Vec<(i32, i32)> {
    let snapshot = process_snapshot();
    let root = root as i32;
    let mut selected = std::collections::HashSet::from([root]);
    loop {
        let before = selected.len();
        for (pid, parent, group) in &snapshot {
            if *group == root || selected.contains(parent) {
                selected.insert(*pid);
            }
        }
        if selected.len() == before {
            break;
        }
    }
    snapshot
        .into_iter()
        .filter(|(pid, _, _)| *pid != root && selected.contains(pid))
        .map(|(pid, parent, _)| (pid, parent))
        .collect()
}

/// The whole group is stopped before the process table is scanned, so a helper
/// cannot finish its work during a slow scan; then leader, descendants, group.
#[cfg(unix)]
fn kill_group_parent_first(group: u32) {
    // SAFETY: kill takes integers; the group is the command's, which it leads.
    unsafe {
        libc::kill(-(group as i32), libc::SIGSTOP);
    }
    std::thread::sleep(std::time::Duration::from_millis(1));
    let mut members = process_tree_members(group);
    let snapshot = members.clone();
    let depth = |pid: i32| {
        let mut current = pid;
        let mut depth = 0usize;
        for _ in 0..snapshot.len() {
            let Some((_, parent)) = snapshot.iter().find(|(candidate, _)| *candidate == current)
            else {
                break;
            };
            depth += 1;
            if *parent == group as i32 {
                break;
            }
            current = *parent;
        }
        depth
    };
    members.sort_by_key(|(pid, _)| depth(*pid));
    // SAFETY: kill takes integers; the leader is unreaped, so its pid cannot be reused yet.
    unsafe {
        libc::kill(group as i32, libc::SIGKILL);
    }
    for (pid, _) in members {
        // SAFETY: kill takes integers; these are the stopped group's own members from the scan.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    kill_process_tree(group);
}

/// Signal more than once while the unreaped leader pins the group id. Once
/// `waitid(WNOWAIT)` reports the leader dead it cannot create another child,
/// but an already-running descendant can be concurrent with the first signal.
fn quiesce_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        for delay_ms in [0, 2, 5, 10, 20] {
            if delay_ms != 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            kill_group_parent_first(pid);
        }
    }
    #[cfg(not(unix))]
    kill_process_tree(pid);
}

/// The longest the command's output is read after it ends, so a steady writer cannot hold the result.
const LEFTOVER_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);
/// Output quiet this long after the command ends is taken as finished.
const LEFTOVER_QUIET: std::time::Duration = std::time::Duration::from_millis(100);

/// One output pump still reading; dropping it counts the pipe as closed.
struct PipeOpen(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for PipeOpen {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A process the command left running lives on and is named. Its output is read until it goes quiet,
/// then let go, so a later write into it fails in that process rather than being lost unseen.
fn settle_leftovers(
    pid: u32,
    open_pipes: &std::sync::atomic::AtomicUsize,
    stop_pumps: &AtomicBool,
    capture: &SharedCapture,
) {
    let written = || capture.lock().map(|capture| capture.written).unwrap_or(0);
    let deadline = std::time::Instant::now() + LEFTOVER_DRAIN;
    let (mut seen, mut quiet_since) = (written(), std::time::Instant::now());
    while open_pipes.load(Ordering::Acquire) > 0 {
        let now = std::time::Instant::now();
        if now >= deadline || now.duration_since(quiet_since) >= LEFTOVER_QUIET {
            stop_pumps.store(true, Ordering::Release);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        let latest = written();
        if latest != seen {
            (seen, quiet_since) = (latest, std::time::Instant::now());
        }
    }
    #[cfg(unix)]
    {
        let running: Vec<String> = process_tree_members(pid)
            .into_iter()
            .filter_map(|(member, _)| {
                process_command(member as u32).map(|cmd| format!("{member} {cmd}"))
            })
            .take(5)
            .collect();
        if !running.is_empty()
            && let Ok(mut capture) = capture.lock()
        {
            capture.push(
                CapturedStream::Stderr,
                format!(
                    "\nMedha: still running after the command: {}\n",
                    running.join("; ")
                )
                .as_bytes(),
            );
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// A live process's command line, cut to a readable length; `None` once it has ended.
#[cfg(unix)]
fn process_command(pid: u32) -> Option<String> {
    let line = if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        if stat.rsplit_once(')')?.1.split_whitespace().next()? == "Z" {
            return None;
        }
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .map(|raw| {
                String::from_utf8_lossy(&raw)
                    .replace('\0', " ")
                    .trim()
                    .to_owned()
            })?
    } else {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=,command=", "-p", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let (state, command) = text.split_once(char::is_whitespace)?;
        if !out.status.success() || state.starts_with('Z') {
            return None;
        }
        command.trim().to_owned()
    };
    (!line.is_empty()).then(|| line.chars().take(80).collect())
}

/// Spawn an owned command task with bounded output and an independent lifecycle
/// supervisor. Completion means: leader exit observed, process group quiesced
/// while its id was still pinned, leader reaped, and both pipe pumps joined.
fn spawn_background_with_limits(
    cmd: tokio::process::Command,
    stdout_cap: usize,
    stderr_cap: usize,
    aggregate_cap: usize,
    watch_network: bool,
    input: Option<Vec<u8>>,
) -> Result<BgProc, ExecError> {
    spawn_background_captured(
        cmd,
        CaptureLimits {
            stdout: stdout_cap,
            stderr: stderr_cap,
            aggregate: aggregate_cap,
            terminal: false,
            output: None,
            keep_detached: false,
        },
        watch_network,
        input,
        None,
        None,
    )
}

fn spawn_background_captured(
    mut cmd: tokio::process::Command,
    limits: CaptureLimits,
    watch_network: bool,
    input: Option<Vec<u8>>,
    shared_capture: Option<SharedCapture>,
    resources: Option<CommandResources>,
) -> Result<BgProc, ExecError> {
    use std::sync::{Arc, Mutex};
    // A `\\?\` folder makes PowerShell treat a local script as untrusted and stop to ask.
    #[cfg(windows)]
    if let Some(folder) = cmd
        .as_std()
        .get_current_dir()
        .map(|folder| dunce::simplified(folder).to_path_buf())
    {
        cmd.current_dir(folder);
    }
    #[cfg(windows)]
    if limits.terminal {
        return spawn_windows_terminal(cmd, limits, resources);
    }
    configure_for_spawn(&mut cmd, false, input.is_some());
    let keep_detached = limits.keep_detached;
    #[cfg(unix)]
    let terminal = limits
        .terminal
        .then(|| attach_terminal(&mut cmd))
        .transpose()?;
    #[cfg(not(unix))]
    let terminal: Option<std::fs::File> = None;
    if let Some(output) = &limits.output {
        cmd.stdout(OutputFiles::writer(&output.stdout)?);
        cmd.stderr(OutputFiles::writer(&output.stderr)?);
    }
    // Arm kernel-level detection before the fork. Armed here rather than by the
    // caller so the filter and the handle that reads it cannot be wired up
    // separately and drift.
    #[cfg(target_os = "linux")]
    let pending = watch_network
        .then(|| crate::netnotify::arm(cmd.as_std_mut()))
        .flatten();
    #[cfg(target_os = "linux")]
    let net_flag = pending.as_ref().map(crate::netnotify::Pending::flag);
    #[cfg(not(target_os = "linux"))]
    let net_flag: Option<Arc<AtomicBool>> = None;
    // std Child, not tokio: the leader must stay unreaped (PID reserved) until
    // its group helpers are killed, or a later group kill races PID reuse.
    let mut child = cmd.as_std_mut().spawn().map_err(|e| {
        ExecError::Spawn(
            if resources
                .as_ref()
                .is_some_and(|resources| !resources._protected.is_empty())
            {
                format!("native Git confinement could not be established; command was not run: {e}")
            } else {
                e.to_string()
            },
        )
    })?;
    let finished = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    if let Some(pending) = pending {
        crate::netnotify::watch(pending, finished.clone());
    }
    let pid = child.id();
    let input_pipe = child.stdin.take();
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let capture: SharedCapture = shared_capture.unwrap_or_else(|| {
        Arc::new(Mutex::new(CapturePair::new(
            limits.stdout,
            limits.stderr,
            limits.aggregate,
            watch_network,
        )))
    });
    let code = Arc::new(Mutex::new(None));
    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
    let stop_pumps = Arc::new(AtomicBool::new(false));
    let (status_tx, status_rx) = tokio::sync::oneshot::channel();

    let input_handle = input.map(|input| {
        let mut pipe = input_pipe.expect("piped stdin is present when input is configured");
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let _ = pipe.write_all(&input);
            let _ = pipe.flush();
        })
    });

    fn pump<R: PumpPipe>(
        mut pipe: R,
        capture: SharedCapture,
        stream: CapturedStream,
        stop: std::sync::Arc<AtomicBool>,
        terminal: Option<TerminalInput>,
    ) {
        pipe.make_nonblocking();
        let mut chunk = [0u8; 8192];
        let mut questions = TerminalQuestions::default();
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => match &terminal {
                    Some(input) => questions.read(&chunk[..n], &capture, input),
                    None => {
                        if let Ok(mut pair) = capture.lock() {
                            pair.push(stream, &chunk[..n]);
                        }
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    }
    // Pumps still reading: a process holding the command's output keeps one open.
    let open_pipes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = |open: &Arc<std::sync::atomic::AtomicUsize>| {
        open.fetch_add(1, Ordering::AcqRel);
        PipeOpen(open.clone())
    };
    let out_handle = out_pipe.map(|out| {
        let capture = capture.clone();
        let stop = stop_pumps.clone();
        let open = counted(&open_pipes);
        tokio::task::spawn_blocking(move || {
            pump(out, capture, CapturedStream::Stdout, stop, None);
            drop(open);
        })
    });
    // A terminal has one stream: everything the command prints, read from Medha's side of it.
    let terminal_reader = terminal
        .as_ref()
        .map(std::fs::File::try_clone)
        .transpose()
        .map_err(|error| ExecError::Spawn(error.to_string()))?;
    let terminal: Option<TerminalInput> =
        terminal.map(|file| Arc::new(Mutex::new(Box::new(file) as Box<dyn std::io::Write + Send>)));
    let answers = terminal.clone();
    let out_handle = out_handle.or_else(|| {
        terminal_reader.map(|reader| {
            let capture = capture.clone();
            let stop = stop_pumps.clone();
            let open = counted(&open_pipes);
            tokio::task::spawn_blocking(move || {
                pump(reader, capture, CapturedStream::Stdout, stop, answers);
                drop(open);
            })
        })
    });
    let err_handle = err_pipe.map(|err| {
        let capture = capture.clone();
        let stop = stop_pumps.clone();
        let open = counted(&open_pipes);
        tokio::task::spawn_blocking(move || {
            pump(err, capture, CapturedStream::Stderr, stop, None);
            drop(open);
        })
    });
    let command_gone = Arc::new(AtomicBool::new(false));
    let follow = |path: &Path, stream| {
        let (path, capture, gone) = (path.to_owned(), capture.clone(), command_gone.clone());
        tokio::task::spawn_blocking(move || follow_output(path, capture, stream, gone))
    };
    let (out_handle, err_handle) = match &limits.output {
        Some(output) => (
            Some(follow(&output.stdout, CapturedStream::Stdout)),
            Some(follow(&output.stderr, CapturedStream::Stderr)),
        ),
        None => (out_handle, err_handle),
    };
    // A native supervisor thread, not an async poll: under high fan-out a
    // starved runtime worker lets an orphaned helper work on after the leader dies.
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let supervisor_child = child_slot.clone();
    let resource_capture = capture.clone();
    let leftover_capture = capture.clone();
    let supervisor_pipes = open_pipes.clone();
    let supervisor_stop = stop_pumps.clone();
    // Restoration and secret redaction need the standard thread stack.
    let supervisor = std::thread::Builder::new()
        .name(format!("medha-proc-{pid}"))
        .spawn(move || {
            let mut child = supervisor_child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("supervisor owns child");
            let mut reaper = GroupReaper::new(Some(pid));
            #[cfg(unix)]
            let pre_reaped_status = match wait_for_leader_exit_without_reap(pid) {
                Ok(()) => None,
                // Conservative portability fallback: `wait` reaps the leader,
                // so use it only if WNOWAIT failed.
                Err(_) => child.wait().ok(),
            };
            #[cfg(not(unix))]
            let pre_reaped_status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            };

            // Do not infer process completion from pipe EOF. Redirected helpers
            // can close both pipes before the group leader has finished.
            if keep_detached {
                settle_leftovers(pid, &supervisor_pipes, &supervisor_stop, &leftover_capture);
            } else {
                quiesce_process_tree(pid);
            }
            let status = match pre_reaped_status {
                Some(status) => Some(status),
                None => child.wait().ok(),
            };
            reaper.disarm();
            if let Some(notice) = resources.and_then(CommandResources::finish)
                && let Ok(mut capture) = resource_capture.lock()
            {
                capture.push(
                    CapturedStream::Stderr,
                    format!("\nMedha: {notice}\n").as_bytes(),
                );
            }
            let _ = status_tx.send(status.and_then(|status| status.code()));
        });
    if let Err(error) = supervisor {
        quiesce_process_tree(pid);
        if let Some(mut child) = child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = child.wait();
        }
        stop_pumps.store(true, Ordering::Release);
        return Err(ExecError::Spawn(format!(
            "failed to start process supervisor: {error}"
        )));
    }

    let code2 = code.clone();
    tokio::spawn(async move {
        let status = status_rx.await.unwrap_or(None);
        command_gone.store(true, Ordering::Release);

        // A killed group should close both pipes promptly. If an escaped fd
        // holder does not, ask the nonblocking pumps to close their descriptors
        // and then explicitly join them before publishing `done`.
        let joins = async {
            if let Some(handle) = input_handle {
                let _ = handle.await;
            }
            if let Some(handle) = out_handle {
                let _ = handle.await;
            }
            if let Some(handle) = err_handle {
                let _ = handle.await;
            }
        };
        tokio::pin!(joins);
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut joins)
            .await
            .is_err()
        {
            stop_pumps.store(true, Ordering::Release);
            joins.await;
        }
        if let Ok(mut c) = code2.lock() {
            *c = status;
        }
        // Release the network watcher before publishing completion, so it does
        // not outlive the command it was watching.
        finished.store(true, Ordering::Release);
        let _ = done_tx.send(true);
    });

    Ok(BgProc {
        pid: Some(pid),
        capture,
        done_rx,
        code,
        net_flag,
        owned_cancel: None,
        terminal,
        released: AtomicBool::new(false),
    })
}

/// A command in a Windows pseudo-console. Windows has no OS sandbox to keep on the command, so the
/// program, arguments, folder and environment the backend chose are handed to ConPTY as they are.
#[cfg(windows)]
fn spawn_windows_terminal(
    cmd: tokio::process::Command,
    limits: CaptureLimits,
    resources: Option<CommandResources>,
) -> Result<BgProc, ExecError> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::sync::{Arc, Mutex};
    let spawn_error = |error: String| ExecError::Spawn(error);
    let command = cmd.as_std();
    let mut builder = CommandBuilder::new(command.get_program());
    builder.args(command.get_args());
    if let Some(folder) = command.get_current_dir() {
        builder.cwd(folder);
    }
    // Only shell.exec asks for a terminal, and it always sets its allowlisted environment in full.
    builder.env_clear();
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            builder.env(key, value);
        }
    }
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| {
            spawn_error(format!(
                "no Windows pseudo-console (it needs Windows 10 1809 or later): {error}"
            ))
        })?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| spawn_error(error.to_string()))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|error| spawn_error(error.to_string()))?;
    let mut child = pair
        .slave
        .spawn_command(builder)
        .map_err(|error| spawn_error(error.to_string()))?;
    drop(pair.slave);
    let pid = child.process_id();
    let capture: SharedCapture = Arc::new(Mutex::new(CapturePair::new(
        limits.stdout,
        limits.stderr,
        limits.aggregate,
        false,
    )));
    let code = Arc::new(Mutex::new(None));
    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
    let (read_done, reader_finished) = std::sync::mpsc::channel::<()>();
    let reading = capture.clone();
    let terminal: TerminalInput = Arc::new(Mutex::new(writer));
    let answers = terminal.clone();
    std::thread::Builder::new()
        .name("medha-conpty-read".into())
        .spawn(move || {
            let mut chunk = [0u8; 8192];
            let mut questions = TerminalQuestions::default();
            while let Ok(count) = std::io::Read::read(&mut reader, &mut chunk) {
                if count == 0 {
                    break;
                }
                questions.read(&chunk[..count], &reading, &answers);
            }
            let _ = read_done.send(());
        })
        .map_err(|error| spawn_error(error.to_string()))?;
    let master = pair.master;
    let finished_code = code.clone();
    let notices = capture.clone();
    std::thread::Builder::new()
        .name("medha-conpty-supervisor".into())
        .spawn(move || {
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                    Err(_) => break None,
                }
            };
            if let Some(pid) = pid {
                quiesce_process_tree(pid);
            }
            // The reader only sees the end once the console closes, and a stuck one must not hold `done`.
            drop(master);
            let _ = reader_finished.recv_timeout(std::time::Duration::from_secs(2));
            if let Some(notice) = resources.and_then(CommandResources::finish)
                && let Ok(mut capture) = notices.lock()
            {
                capture.push(
                    CapturedStream::Stderr,
                    format!("\nMedha: {notice}\n").as_bytes(),
                );
            }
            if let Ok(mut code) = finished_code.lock() {
                *code = status.map(|status| status.exit_code() as i32);
            }
            let _ = done_tx.send(true);
        })
        .map_err(|error| spawn_error(error.to_string()))?;
    Ok(BgProc {
        pid,
        capture,
        done_rx,
        code,
        net_flag: None,
        owned_cancel: None,
        terminal: Some(terminal),
        released: AtomicBool::new(false),
    })
}

/// Spawn an owned command task using the standard independent and aggregate
/// output ceilings. `watch_network` arms live resolver-failure detection, which
/// only a caller running under a net-denying backend has any use for.
pub fn spawn_background(
    cmd: tokio::process::Command,
    watch_network: bool,
) -> Result<BgProc, ExecError> {
    spawn_background_with_limits(
        cmd,
        EXEC_STDOUT_CAP,
        EXEC_STDERR_CAP,
        EXEC_AGGREGATE_CAP,
        watch_network,
        None,
    )
}

/// Runs commands directly on the host with no OS isolation.
pub struct HostBackend;

#[async_trait]
impl ExecBackend for HostBackend {
    #[cfg(windows)]
    fn command_resources(&self, req: &ExecRequest) -> Result<CommandResources, ExecError> {
        let mut roots = vec![req.cwd.clone()];
        roots.extend(req.write_roots.iter().cloned());
        CommandResources::snapshot(&roots)
    }
    fn build_command(&self, req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        let req = crate::environment::prepare(req, true)?;
        Ok(base_command(&req.program, &req.args, &req))
    }
    fn label(&self) -> &str {
        "host"
    }
}

/// A credential-free HOME/TMP tree for native-sandbox children. It is separate
/// from the process HOME even when a caller passes the latter in `ExecRequest`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct IsolatedHome {
    path: PathBuf,
    /// Held for life, beside the home where jailed children cannot reach it.
    _lock: Option<std::fs::File>,
}

/// Every private home lives under one root, each with a sibling `.lock`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const ISOLATED_HOMES: &str = "medha-native-homes";

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::scratch::try_lock_file;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::scratch::process_alive;

/// Removes homes whose lock is free, and legacy `medha-native-home-<pid>-*` of exited processes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sweep_stale_homes(root: &Path, legacy: &Path) {
    crate::scratch::sweep_unlocked(root);
    if let Ok(entries) = std::fs::read_dir(legacy) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.strip_prefix("medha-native-home-"))
                .and_then(|rest| rest.split('-').next())
                .and_then(|pid| pid.parse::<i32>().ok())
            else {
                continue;
            };
            if !process_alive(pid) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// The user's own folders by name, kept read-only in the private home so a write meant for them fails where it can be seen.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const USER_FOLDERS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Movies",
    "Music",
    "Pictures",
    "Public",
    "Templates",
    "Videos",
];

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl IsolatedHome {
    /// The one isolated HOME for this process, shared by every native backend and
    /// never dropped while it lives — a per-backend home died under long-lived
    /// LSP/MCP children and broke their toolchains.
    fn shared() -> std::sync::Arc<Self> {
        static SHARED: std::sync::OnceLock<std::sync::Arc<IsolatedHome>> =
            std::sync::OnceLock::new();
        std::sync::Arc::clone(SHARED.get_or_init(Self::new))
    }

    /// Puts back any of the user's folder names a command removed or replaced, each empty and read-only.
    fn guard_user_folders(&self) {
        use std::os::unix::fs::PermissionsExt;
        for name in USER_FOLDERS {
            let folder = self.path.join(name);
            let is_dir = std::fs::symlink_metadata(&folder).is_ok_and(|meta| meta.is_dir());
            if !is_dir {
                let _ = std::fs::remove_file(&folder);
                let _ = std::fs::create_dir(&folder);
            }
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555));
        }
    }

    fn new() -> std::sync::Arc<Self> {
        let temp = std::env::temp_dir();
        let root = temp.join(ISOLATED_HOMES);
        let _ = std::fs::create_dir_all(&root);
        sweep_stale_homes(&root, &temp);
        let name = format!("{}-{}", std::process::id(), ulid::Ulid::new());
        // Lock before the home exists, so a sweep never sees it unlocked.
        let lock = try_lock_file(&root.join(format!("{name}.lock")));
        let requested = root.join(name);
        let _ = std::fs::create_dir_all(&requested);
        let path = requested.canonicalize().unwrap_or(requested);
        let home = std::sync::Arc::new(Self { path, _lock: lock });
        home.prepare();
        home.guard_user_folders();
        home
    }

    fn prepare(&self) {
        for relative in [
            "",
            "tmp",
            ".cache",
            ".config",
            ".local/share",
            ".cargo",
            ".rustup",
            ".npm",
        ] {
            let _ = std::fs::create_dir_all(self.path.join(relative));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o700));
            if let Some(real_home) = home_dir() {
                // Read-only toolchain payloads remain usable. Native policies
                // grant their real targets read/execute, never write; credential
                // files such as ~/.cargo/credentials are not linked or allowed.
                for (source, destination) in [
                    (
                        real_home.join(".cargo/registry"),
                        self.path.join(".cargo/registry"),
                    ),
                    (real_home.join(".cargo/git"), self.path.join(".cargo/git")),
                    (
                        real_home.join(".rustup/toolchains"),
                        self.path.join(".rustup/toolchains"),
                    ),
                    (
                        real_home.join(".rustup/update-hashes"),
                        self.path.join(".rustup/update-hashes"),
                    ),
                    (
                        real_home.join(".rustup/settings.toml"),
                        self.path.join(".rustup/settings.toml"),
                    ),
                ] {
                    if source.exists() && !destination.exists() {
                        let _ = symlink(source, destination);
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            let shims = self.shims();
            let mktemp = shims.join("mktemp");
            if std::fs::create_dir_all(&shims).is_ok()
                && std::fs::write(&mktemp, MKTEMP_SHIM).is_ok()
            {
                let _ = std::fs::set_permissions(&mktemp, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    /// Commands resolved ahead of the system ones, so they honour the private TMPDIR.
    #[cfg(target_os = "macos")]
    fn shims(&self) -> PathBuf {
        self.path.join(".medha-bin")
    }
}

#[cfg(target_os = "macos")]
const MKTEMP_SHIM: &str = include_str!("seatbelt_mktemp.sh");

// Apple's /usr/bin developer launchers write a machine-selected cache outside
// TMPDIR. Use the selected tool payload, without opening that cache to writes.
#[cfg(target_os = "macos")]
fn developer_bin() -> Option<&'static Path> {
    static BIN: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let output = std::process::Command::new("/usr/bin/xcode-select")
            .arg("--print-path")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let path = PathBuf::from(String::from_utf8(output.stdout).ok()?.trim()).join("usr/bin");
        (path.is_absolute() && path.is_dir()).then_some(path)
    })
    .as_deref()
}

#[cfg(target_os = "macos")]
fn developer_program(program: &str) -> String {
    let path = Path::new(program);
    if path.parent() == Some(Path::new("/usr/bin"))
        && let Some(actual) = developer_bin()
            .zip(path.file_name())
            .map(|(bin, name)| bin.join(name))
        && actual.is_file()
    {
        return actual.to_string_lossy().into_owned();
    }
    program.into()
}

/// Puts the private shims first on the child's PATH, whichever PATH it gets.
#[cfg(target_os = "macos")]
fn prepend_shims(cmd: &mut tokio::process::Command, req: &ExecRequest, home: &IsolatedHome) {
    let inherited = req
        .env
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| (!req.clear_env).then(|| std::env::var_os("PATH")).flatten())
        .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into());
    let paths =
        std::iter::once(home.shims()).chain(std::env::split_paths(&inherited).flat_map(|path| {
            // A custom tool earlier on PATH still wins over Apple's selected tools.
            let developer = (path == Path::new("/usr/bin"))
                .then(developer_bin)
                .flatten();
            developer
                .map(Path::to_path_buf)
                .into_iter()
                .chain(std::iter::once(path))
        }));
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for IsolatedHome {
    fn drop(&mut self) {
        // Exact generated child beneath the system temp directory; no glob or
        // user-controlled path participates in cleanup.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The user's own folder a path in the private home's copy of it stands for, such as `~/Desktop` in a command.
pub fn users_own_folder(path: &Path) -> Option<PathBuf> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let homes = std::env::temp_dir().join(ISOLATED_HOMES);
        let homes = homes.canonicalize().unwrap_or(homes);
        let mut inside = path.strip_prefix(&homes).ok()?.components();
        inside.next()?;
        let rest = inside.as_path();
        let name = rest.components().next()?.as_os_str().to_str()?;
        USER_FOLDERS
            .contains(&name)
            .then(|| home_dir().map(|real| real.join(rest)))
            .flatten()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

/// Each `~/Desktop`-style folder a command names, beside the user's own folder it stands for; for errors that name no path.
pub fn private_user_folders_in_command(command: &str) -> Vec<(PathBuf, PathBuf)> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let Some(home) = home_dir() else {
            return Vec::new();
        };
        let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
        let tokens = command.split(|c: char| c.is_whitespace() || ";&|()<>\"'`=".contains(c));
        for token in tokens {
            let Some(rest) = ["~/", "$HOME/", "${HOME}/"]
                .iter()
                .find_map(|prefix| token.strip_prefix(prefix))
            else {
                continue;
            };
            let rest = Path::new(rest.trim_end_matches('/'));
            let name = rest
                .components()
                .next()
                .and_then(|part| part.as_os_str().to_str());
            let named = PathBuf::from(token);
            if name.is_some_and(|name| USER_FOLDERS.contains(&name))
                && !found.iter().any(|(seen, _)| *seen == named)
            {
                found.push((named, home.join(rest)));
            }
        }
        found
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = command;
        Vec::new()
    }
}

/// Each path a command's output names inside the private home's user folders, beside the user's own folder it stood for.
pub fn private_user_folders_in(output: &str) -> Vec<(PathBuf, PathBuf)> {
    let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
    for token in output.lines().flat_map(absolute_path_tokens) {
        if let Some(real) = users_own_folder(&token)
            && !found.iter().any(|(named, _)| *named == token)
        {
            found.push((token, real));
        }
    }
    found
}

/// The same home the permissions crate protects; Windows sets no `HOME`, so it comes from the user profile.
fn home_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|path| path.canonicalize().unwrap_or(path))
}

/// Medha's own state: `~/.medha`, and the folder `MEDHA_HOME` names when it is set.
fn state_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = home_dir()
        .map(|home| home.join(".medha"))
        .into_iter()
        .collect();
    if let Some(named) = permissions::named_state_dir() {
        let named = named.canonicalize().unwrap_or(named);
        if !dirs.contains(&named) {
            dirs.push(named);
        }
    }
    dirs
}

fn native_sensitive_paths() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    // Commands also lose all of Medha's state, wherever it is kept; what the
    // harness opens inside it is a `StateAccess`, never an approval.
    permissions::CREDENTIAL_RELATIVE
        .iter()
        .map(|relative| home.join(relative))
        .chain(state_dirs())
        .chain(permissions::protected_paths())
        .collect()
}

/// A folder the harness may open inside Medha's state: one of its own, never
/// the whole state, and never one that holds or lies inside a credential path.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn openable_state_folder(folder: &Path) -> Option<PathBuf> {
    let folder = resolve_native_policy_path(folder)?;
    let states: Vec<PathBuf> = state_dirs()
        .iter()
        .filter_map(|state| resolve_native_policy_path(state))
        .collect();
    let inside = states
        .iter()
        .any(|state| folder != *state && folder.starts_with(state));
    let exposes = native_sensitive_paths()
        .iter()
        .filter_map(|secret| resolve_native_policy_path(secret))
        .filter(|secret| !states.contains(secret))
        .any(|secret| secret.starts_with(&folder) || folder.starts_with(&secret));
    (inside && !exposes).then_some(folder)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl StateAccess {
    fn checked(&self) -> Self {
        let open = |folders: &[PathBuf]| {
            folders
                .iter()
                .filter_map(|folder| openable_state_folder(folder))
                .collect()
        };
        Self {
            read: open(&self.read),
            write: open(&self.write),
        }
    }

    /// Everything opened for reading, which what is opened for writing also is.
    fn readable(&self) -> impl Iterator<Item = &PathBuf> {
        self.read.iter().chain(&self.write)
    }
}

/// Resolve an absolute policy path through its deepest existing ancestor, so
/// not-yet-created write roots stay usable and symlink aliases still resolve.
///
/// Deliberately not gated to the native-sandbox platforms: it is ordinary path
/// normalization (it already handles `Component::Prefix`, which only Windows
/// has), and [`escalation_candidates`] — which every platform compiles — calls it.
pub(crate) fn resolve_native_policy_path(path: &Path) -> Option<PathBuf> {
    use std::path::Component;

    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    let mut ancestor = normalized.as_path();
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

pub(crate) fn path_grant_is_safe(path: &Path) -> bool {
    !native_sensitive_paths().iter().any(|secret| {
        resolve_native_policy_path(secret)
            .is_some_and(|secret| secret.starts_with(path) || path.starts_with(secret))
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn safe_extra_writable_against(paths: &[PathBuf], sensitive: &[PathBuf]) -> Vec<PathBuf> {
    let sensitive: Vec<PathBuf> = sensitive
        .iter()
        .filter_map(|path| resolve_native_policy_path(path))
        .collect();
    paths
        .iter()
        .filter_map(|path| resolve_native_policy_path(path))
        .filter(|path| {
            path.parent().is_some()
                && !sensitive
                    .iter()
                    .any(|secret| secret.starts_with(path) || path.starts_with(secret))
        })
        .collect()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn safe_extra_writable(paths: &[PathBuf]) -> Vec<PathBuf> {
    safe_extra_writable_against(paths, &native_sensitive_paths())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn safe_request_readable(paths: &[PathBuf]) -> Vec<PathBuf> {
    let sensitive: Vec<PathBuf> = native_sensitive_paths()
        .into_iter()
        .filter_map(|path| resolve_native_policy_path(&path))
        .collect();
    paths
        .iter()
        .filter_map(|path| resolve_native_policy_path(path))
        .filter(|path| {
            !sensitive
                .iter()
                .any(|secret| secret.starts_with(path) || path.starts_with(secret))
        })
        .collect()
}

/// These roots come from the enabled package registry, never tool arguments.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone)]
struct PluginScope {
    package: PathBuf,
    data: PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl PluginScope {
    fn new(package: &Path, data: &Path) -> Result<Self, ExecError> {
        let resolve = |path: &Path, directory: &str| {
            let root = path
                .canonicalize()
                .map_err(|error| ExecError::Unavailable(error.to_string()))?;
            let states = state_dirs();
            let allowed = native_sensitive_paths().iter().all(|named| {
                let secret = resolve_native_policy_path(named).unwrap_or_else(|| named.clone());
                if !root.starts_with(&secret) && !secret.starts_with(&root) {
                    return true;
                }
                // Only one installed package or its private data, never the
                // whole state directory, credentials, or another package.
                states.contains(named) && root.parent() == Some(secret.join(directory).as_path())
            });
            if !root.is_dir() || !allowed {
                return Err(ExecError::Unavailable(format!(
                    "invalid plugin {directory} root: {}",
                    root.display()
                )));
            }
            Ok(root)
        };
        Ok(Self {
            package: resolve(package, "plugins")?,
            data: resolve(data, "plugin-data")?,
        })
    }
}

/// Skill assets are deliberately shared with file tools by the harness. Allow
/// those same read roots beneath ~/.medha/skills in the exec jail, while keeping
/// the rest of ~/.medha private. Resolve each root before comparing so a skill
/// symlink cannot expose credentials or project history.
#[cfg(target_os = "macos")]
fn skill_read_exceptions(secret: &Path, approved: &ApprovedRoots) -> Vec<PathBuf> {
    if !state_dirs().iter().any(|state| state == secret) {
        return Vec::new();
    }
    let Some(state) = resolve_native_policy_path(secret) else {
        return Vec::new();
    };
    let skills = state.join("skills");
    approved
        .read_roots()
        .iter()
        .filter_map(|root| resolve_native_policy_path(root))
        .filter(|root| root.starts_with(&skills))
        .collect()
}

#[cfg(target_os = "macos")]
fn sensitive_deny(access: &str, secret: &Path, exceptions: &[PathBuf]) -> String {
    let secret = sbpl_escape(&secret.to_string_lossy());
    let mut filter = format!("(require-any (literal \"{secret}\") (subpath \"{secret}\"))");
    for root in exceptions {
        let root = sbpl_escape(&root.to_string_lossy());
        filter = format!("(require-all {filter} (require-not (subpath \"{root}\")))");
    }
    format!("(deny {access} {filter})\n")
}

/// Absolute-path tokens in a line of tool output or an argv entry. Utilities
/// report denials as `prog: /path: message`, so split on the separators that
/// bound a path and keep what still looks absolute.
fn absolute_path_tokens(text: &str) -> impl Iterator<Item = PathBuf> + '_ {
    // GNU tools quote a path with ‘ ’ in a UTF-8 locale.
    text.split([' ', '\t', ':', '\'', '"', '`', '‘', '’'])
        .map(str::trim)
        .filter(|token| token.len() > 1 && token.starts_with('/'))
        .map(PathBuf::from)
}

/// Roots already present in every native read profile. Error messages often
/// prefix a denied target with the reporting executable (`/bin/sh: ...`); that
/// executable path is evidence context, not a blocked candidate to prompt for.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn native_intrinsic_read_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    let roots = [
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/opt/homebrew",
        "/usr/local",
        "/private/etc/ssl",
        "/private/var/select",
        "/private/var/db/xcode_select_link",
        "/Library/Developer",
        "/Applications",
        // Resolver config. `curl` resolves through getaddrinfo/mDNSResponder and
        // needs none of this, but standalone resolvers (dig, nslookup, host)
        // read the nameserver list from disk and fail on a network-allowed box
        // if it is unreadable. Verified sufficient on its own — the wider
        // SystemConfiguration store is not required, so it stays denied.
        // `/etc/resolv.conf` is a symlink chain to the var/run target, which is
        // the vnode Seatbelt actually matches.
        "/private/var/run/resolv.conf",
        "/private/etc/resolv.conf",
    ];
    #[cfg(target_os = "linux")]
    let roots = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/nix/store",
        "/run/current-system/sw",
        "/etc/ssl",
        "/etc/ca-certificates",
        "/proc",
        "/sys",
    ];
    let mut paths: Vec<PathBuf> = roots
        .into_iter()
        .filter_map(|path| resolve_native_policy_path(Path::new(path)))
        .collect();
    paths.extend(
        native_toolchain_read_roots()
            .into_iter()
            .filter_map(|path| resolve_native_policy_path(&path)),
    );
    paths
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_intrinsic_read_roots() -> Vec<PathBuf> {
    Vec::new()
}

/// Out-of-workspace roots a failed command was plausibly denied on — the input
/// to the escalation prompt. Only paths named in output, or `refused_in` when the
/// refusal names no full path; files widen to their parent; credential paths and
/// already-approved roots are never offered.
pub(crate) fn escalation_candidates(
    output: &ExecOutput,
    workspace: &Path,
    approved: &ApprovedRoots,
    permission: permissions::PermissionType,
    refused_in: Option<&Path>,
) -> Vec<PathBuf> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Programs word it in either case: Node and zsh write "operation not permitted", "permission denied".
    let denial_lines: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .filter(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("operation not permitted") || line.contains("permission denied")
        })
        .collect();
    if denial_lines.is_empty() {
        return Vec::new();
    }
    let mut tokens: Vec<PathBuf> = denial_lines
        .iter()
        .flat_map(|line| {
            // `program: target: refused` names the program first; the program is never the target.
            let line = line
                .split_once(": ")
                .filter(|(_, rest)| rest.contains(": "))
                .map_or(*line, |(_, rest)| rest);
            absolute_path_tokens(line)
        })
        .collect();
    // A refusal naming no full path happened in the folder the command ran in.
    if tokens.is_empty() {
        tokens.extend(refused_in.map(Path::to_path_buf));
    }
    // If the denial itself did not identify a path, there is no evidence that
    // approving an argv path could change the result. Falling back to argv made
    // unrelated application-level "Permission denied" failures raise cards.
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let sensitive = native_sensitive_paths();
    let intrinsic_read = native_intrinsic_read_roots();
    let mut candidates = Vec::new();
    for token in tokens {
        let Some(resolved) = resolve_native_policy_path(&token) else {
            continue;
        };
        let root = if resolved.is_dir() {
            resolved
        } else {
            match resolved.parent() {
                Some(parent) => parent.to_path_buf(),
                None => continue,
            }
        };
        if root.starts_with(&workspace)
            || (permission == permissions::PermissionType::Read
                && intrinsic_read
                    .iter()
                    .any(|allowed| root.starts_with(allowed)))
            || approved.is_allowed(&root, permission)
            || sensitive
                .iter()
                .any(|secret| secret.starts_with(&root) || root.starts_with(secret))
            || users_own_folder(&root).is_some()
            || candidates.contains(&root)
        {
            continue;
        }
        candidates.push(root);
    }
    candidates
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn workspace_contains_native_credentials(workspace: &Path) -> bool {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    native_sensitive_paths()
        .iter()
        .any(|secret| secret.starts_with(&workspace))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn apply_isolated_environment(cmd: &mut tokio::process::Command, home: &IsolatedHome) {
    home.guard_user_folders();
    let home_path = &home.path;
    cmd.env("HOME", home_path)
        .env("TMPDIR", home_path.join("tmp"))
        .env("TMP", home_path.join("tmp"))
        .env("TEMP", home_path.join("tmp"))
        .env("XDG_CACHE_HOME", home_path.join(".cache"))
        .env("XDG_CONFIG_HOME", home_path.join(".config"))
        .env("XDG_DATA_HOME", home_path.join(".local/share"))
        .env("CARGO_HOME", home_path.join(".cargo"))
        .env("RUSTUP_HOME", home_path.join(".rustup"))
        .env("NPM_CONFIG_USERCONFIG", home_path.join(".npmrc"))
        .env("NPM_CONFIG_CACHE", home_path.join(".npm"));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn native_toolchain_read_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        for relative in [
            ".cargo/bin",
            ".cargo/registry",
            ".cargo/git",
            ".rustup/toolchains",
            ".rustup/update-hashes",
            ".rustup/settings.toml",
            ".npm/_cacache",
            ".gradle/caches",
            ".m2/repository",
            "go/pkg",
            // Shim directories alone are not enough: pyenv/nvm/Volta exec payloads
            // and load libraries from these version roots.
            ".pyenv/versions",
            ".nvm/versions",
            ".local/bin",
            ".local/lib",
            ".volta/bin",
            ".volta/tools",
            ".bun/bin",
            ".bun/install/cache",
            ".deno/bin",
            "miniconda3",
            "anaconda3",
            ".rye/py",
            ".rye/self",
            ".rye/shims",
            ".sdkman/candidates",
            ".asdf/installs",
            ".local/share/mise/installs",
        ] {
            let path = home.join(relative);
            if path.exists() {
                roots.push(path);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        let sensitive = native_sensitive_paths();
        roots.extend(std::env::split_paths(&path).filter(|directory| {
            directory.is_absolute()
                && !sensitive
                    .iter()
                    .any(|secret| secret.starts_with(directory) || directory.starts_with(secret))
        }));
    }
    roots
}

/// Escape a path for embedding in an SBPL string literal (macOS Seatbelt only).
#[cfg(target_os = "macos")]
fn sbpl_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
const SEATBELT_SERVICES: &str = include_str!("seatbelt_services.sbpl");
#[cfg(target_os = "macos")]
const SEATBELT_NETWORK: &str = include_str!("seatbelt_network.sbpl");

/// macOS Seatbelt backend: `sandbox-exec` with a generated SBPL profile. Reads
/// and writes are deny-by-default, reopened only for the workspace, an isolated
/// HOME/TMP, system runtimes, and selected toolchain roots.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct SeatbeltBackend {
    net: NetPolicy,
    extra_writable: Vec<PathBuf>,
    approved: ApprovedRoots,
    net_grant: NetworkGrant,
    home: std::sync::Arc<IsolatedHome>,
    plugin: Option<PluginScope>,
    state: StateAccess,
}

#[cfg(target_os = "macos")]
impl SeatbeltBackend {
    pub fn new(net: NetPolicy, extra_writable: Vec<PathBuf>, approved: ApprovedRoots) -> Self {
        Self {
            net,
            extra_writable: safe_extra_writable(&extra_writable),
            approved,
            net_grant: NetworkGrant::default(),
            home: IsolatedHome::shared(),
            plugin: None,
            state: StateAccess::default(),
        }
    }

    pub fn with_state_access(mut self, access: &StateAccess) -> Self {
        self.state = access.checked();
        self
    }

    pub fn with_network_grant(mut self, net_grant: NetworkGrant) -> Self {
        self.net_grant = net_grant;
        self
    }

    pub fn with_home(mut self, scope: &HomeScope) -> Self {
        self.home = scope.home();
        self
    }

    /// Network policy for this run: a one-shot task-local grant or a live
    /// session/persistent grant opens it; otherwise the configured default.
    fn effective_net(&self, _req: &ExecRequest) -> NetPolicy {
        if self.plugin.is_none() && (kernel::network_once_active() || self.net_grant.granted()) {
            NetPolicy::Allow
        } else {
            self.net
        }
    }

    fn readable_paths(&self, req: &ExecRequest) -> Vec<PathBuf> {
        let ws = req.cwd.canonicalize().unwrap_or_else(|_| req.cwd.clone());
        let mut readable = vec![
            self.home.path.clone(),
            PathBuf::from("/System"),
            PathBuf::from("/usr"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/opt/homebrew"),
            PathBuf::from("/usr/local"),
            PathBuf::from("/private/etc/ssl"),
            // Standalone resolvers (nslookup/dig) read this symlink target;
            // allowing sockets alone does not let them discover DNS servers.
            PathBuf::from("/private/var/run/resolv.conf"),
            PathBuf::from("/private/etc/resolv.conf"),
            // `/bin/sh` resolves its real interpreter through this indirection;
            // without it every command spews "Operation not permitted" noise.
            PathBuf::from("/private/var/select"),
            // Apple developer toolchain: /usr/bin/clang etc. are shims that
            // re-exec the selected toolchain through this link and root.
            PathBuf::from("/private/var/db/xcode_select_link"),
            PathBuf::from("/Library/Developer"),
            // Program files only, so CLIs inside bundles can load their frameworks.
            PathBuf::from("/Applications"),
        ];
        match &self.plugin {
            Some(plugin) => readable.extend([plugin.package.clone(), plugin.data.clone()]),
            None => readable.push(ws),
        }
        readable.extend(native_toolchain_read_roots());
        readable.extend(self.extra_writable.iter().cloned());
        readable.extend(self.state.readable().cloned());
        // Live user approvals: a write grant implies read, or editing under it
        // would be impossible. Sensitive-path denies appended later still win.
        readable.extend(self.approved.read_roots());
        readable.extend(self.approved.write_roots());
        readable.extend(safe_request_readable(&req.read_roots));
        readable.extend(safe_extra_writable(&req.write_roots));
        // Seatbelt matches resolved vnodes, including /var -> /private/var.
        readable = readable
            .iter()
            .filter_map(|path| resolve_native_policy_path(path))
            .collect();
        readable.sort();
        readable.dedup();
        readable
    }

    fn profile(&self, req: &ExecRequest) -> String {
        // Canonicalize so the subpath match survives /var → /private/var etc.
        let ws = req.cwd.canonicalize().unwrap_or_else(|_| req.cwd.clone());
        let mut writable = vec![self.home.path.clone()];
        match &self.plugin {
            Some(plugin) => writable.push(plugin.data.clone()),
            None => writable.push(ws),
        }
        writable.extend(self.extra_writable.iter().cloned());
        writable.extend(self.state.write.iter().cloned());
        writable.extend(safe_extra_writable(&self.approved.write_roots()));
        writable.extend(safe_extra_writable(&req.write_roots));
        writable.sort();
        writable.dedup();

        let mut p = format!("(version 1)\n{SEATBELT_SERVICES}(allow file-read*\n");
        let readable: String = self
            .readable_paths(req)
            .iter()
            .map(|path| {
                let filter = if path.is_file() { "literal" } else { "subpath" };
                format!(
                    "    ({filter} \"{}\")\n",
                    sbpl_escape(&path.to_string_lossy())
                )
            })
            .collect();
        p.push_str(&readable);
        for device in [
            "/dev/null",
            "/dev/zero",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
        ] {
            p.push_str(&format!("    (literal \"{device}\")\n"));
        }
        p.push_str(")\n");
        // Loading code is its own operation: exactly where reading is allowed.
        p.push_str(&format!("(allow file-map-executable\n{readable})\n"));
        // Resolution stats every component, and a subpath rule covers neither the
        // root inode nor an allowed root's ancestors. Grant the literal root plus
        // directory/symlink metadata only — not readdir or contents.
        p.push_str(
            "(allow file-read* (literal \"/\"))\n\
             (allow file-read-metadata (vnode-type DIRECTORY) (vnode-type SYMLINK))\n",
        );
        p.push_str("(allow file-write*\n");
        for w in &writable {
            p.push_str(&format!(
                "    (subpath \"{}\")\n",
                sbpl_escape(&w.to_string_lossy())
            ));
        }
        for device in ["/dev/null", "/dev/zero", "/dev/tty"] {
            p.push_str(&format!("    (literal \"{device}\")\n"));
        }
        p.push_str(")\n");
        // A workspace that is nested near HOME cannot accidentally broaden a
        // more-specific credential path through the workspace subpath rule.
        let states = state_dirs();
        for secret in native_sensitive_paths() {
            let mut exceptions = skill_read_exceptions(&secret, &self.approved);
            let mut writes: Vec<PathBuf> = self
                .plugin
                .as_ref()
                .map(|plugin| {
                    exceptions.extend([plugin.package.clone(), plugin.data.clone()]);
                    vec![plugin.data.clone()]
                })
                .unwrap_or_default();
            // What the harness opened inside the state stays open; its credentials are
            // denied by their own entries, which no exception here covers.
            if states.contains(&secret) {
                exceptions.extend(self.state.readable().cloned());
                writes.extend(self.state.write.iter().cloned());
            }
            let resolved = resolve_native_policy_path(&secret).unwrap_or(secret);
            p.push_str(&sensitive_deny("file-read*", &resolved, &exceptions));
            p.push_str(&sensitive_deny("file-write*", &resolved, &writes));
        }
        if let Some(plugin) = &self.plugin {
            p.push_str(&sensitive_deny("file-write*", &plugin.package, &[]));
        }
        // Git later runs what these name, outside the jail; Medha's own throwaway folders stay free.
        let owned = self.approved.owned_roots();
        for root in writable
            .iter()
            .filter(|root| **root != self.home.path && !owned.contains(root))
        {
            let git = sbpl_escape(&root.join(".git").to_string_lossy());
            p.push_str(&format!(
                "(deny file-write* (literal \"{git}\") (literal \"{git}/config\") \
                 (literal \"{git}/commondir\") (subpath \"{git}/hooks\"))\n"
            ));
        }
        if self.effective_net(req) == NetPolicy::Allow {
            p.push_str(SEATBELT_NETWORK);
        }
        // Local sockets only where the command can write; ssh-agent, Docker and editors stay out.
        p.push_str("(allow system-socket (socket-domain AF_UNIX))\n");
        for w in &writable {
            let path = sbpl_escape(&w.to_string_lossy());
            p.push_str(&format!(
                "(allow network-bind (local unix-socket (subpath \"{path}\")))\n\
                 (allow network-outbound (remote unix-socket (subpath \"{path}\")))\n"
            ));
        }
        p
    }
}

#[cfg(target_os = "macos")]
#[async_trait]
impl ExecBackend for SeatbeltBackend {
    fn build_plugin_command(
        &self,
        req: &ExecRequest,
        package: &Path,
        data: &Path,
    ) -> Result<tokio::process::Command, ExecError> {
        let mut scoped = self.clone();
        scoped.plugin = Some(PluginScope::new(package, data)?);
        scoped.build_command(req)
    }

    fn scoped_to(&self, folder: &Path) -> Option<std::sync::Arc<dyn ExecBackend>> {
        let mut scoped = self.clone();
        scoped.state.write.extend(openable_state_folder(folder));
        Some(std::sync::Arc::new(scoped))
    }

    fn build_command(&self, req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        let network = self.effective_net(req) == NetPolicy::Allow;
        let prepared = crate::environment::prepare(req, network)?;
        let req = &prepared;
        if workspace_contains_native_credentials(&req.cwd) {
            return Err(ExecError::Unavailable(
                "native sandbox workspace contains host credential directories; choose a narrower workspace"
                    .into(),
            ));
        }
        let profile = self.profile(req);
        // sandbox-exec -p <profile> <program> <args...>
        let mut wrapped = Vec::with_capacity(req.args.len() + 3);
        wrapped.push("-p".to_string());
        wrapped.push(profile);
        wrapped.push(developer_program(&req.program));
        wrapped.extend(req.args.iter().cloned());
        let mut command = base_command("/usr/bin/sandbox-exec", &wrapped, req);
        crate::environment::clear_denied(command.as_std_mut(), network);
        apply_isolated_environment(&mut command, &self.home);
        prepend_shims(&mut command, req, &self.home);
        Ok(command)
    }
    fn label(&self) -> &str {
        "native"
    }
    fn private_temp(&self) -> Option<PathBuf> {
        Some(self.home.path.join("tmp"))
    }
    fn containment(&self) -> kernel::Containment {
        // A session/persistent grant opens the network for all later commands, so
        // trust-flow must see it. A one-shot task-local grant is deliberately not
        // reflected here — it stays scoped to the single retried command.
        if self.net_grant.granted() {
            return kernel::Containment::OsFsJail;
        }
        match self.net {
            NetPolicy::Deny => kernel::Containment::OsFsJailNoNet,
            NetPolicy::Allow => kernel::Containment::OsFsJail,
        }
    }
    fn denies_network(&self, req: &ExecRequest) -> bool {
        self.effective_net(req) == NetPolicy::Deny
    }
}

/// Linux Landlock backend (kernel ≥5.13), applied in `pre_exec` so it confines
/// the child rather than the agent. The ruleset is built in the parent; only the
/// allocation-free `restrict_self` runs post-fork.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct LandlockBackend {
    net: NetPolicy,
    extra_writable: Vec<PathBuf>,
    approved: ApprovedRoots,
    net_grant: NetworkGrant,
    home: std::sync::Arc<IsolatedHome>,
    plugin: Option<PluginScope>,
    state: StateAccess,
}

#[cfg(target_os = "linux")]
impl LandlockBackend {
    fn control_roots(&self, req: &ExecRequest) -> Vec<PathBuf> {
        if self.plugin.is_some() {
            return vec![];
        }
        let owned = self.approved.owned_roots();
        // Medha's own state folders are shared by every Medha process and never a user's checkout.
        self.writable_paths(req)
            .into_iter()
            .filter(|root| {
                *root != self.home.path
                    && !self.state.write.contains(root)
                    && !owned.contains(root)
                    && root.is_dir()
            })
            .collect()
    }
    pub fn new(net: NetPolicy, extra_writable: Vec<PathBuf>, approved: ApprovedRoots) -> Self {
        Self {
            net,
            extra_writable: safe_extra_writable(&extra_writable),
            approved,
            net_grant: NetworkGrant::default(),
            home: IsolatedHome::shared(),
            plugin: None,
            state: StateAccess::default(),
        }
    }

    pub fn with_state_access(mut self, access: &StateAccess) -> Self {
        self.state = access.checked();
        self
    }

    pub fn with_network_grant(mut self, net_grant: NetworkGrant) -> Self {
        self.net_grant = net_grant;
        self
    }

    pub fn with_home(mut self, scope: &HomeScope) -> Self {
        self.home = scope.home();
        self
    }

    fn effective_net(&self, _req: &ExecRequest) -> NetPolicy {
        if self.plugin.is_none() && (kernel::network_once_active() || self.net_grant.granted()) {
            NetPolicy::Allow
        } else {
            self.net
        }
    }

    fn writable_paths(&self, req: &ExecRequest) -> Vec<PathBuf> {
        let ws = req.cwd.canonicalize().unwrap_or_else(|_| req.cwd.clone());
        let mut v = vec![self.home.path.clone()];
        match &self.plugin {
            Some(plugin) => v.push(plugin.data.clone()),
            None => v.push(ws),
        }
        v.extend(self.extra_writable.iter().cloned());
        v.extend(self.state.write.iter().cloned());
        v.extend(safe_extra_writable(&self.approved.write_roots()));
        v.extend(safe_extra_writable(&req.write_roots));
        // Common shell redirections need a sink, but granting all of `/dev`
        // would expose unrelated devices. A file-scoped Landlock rule is
        // added for this exact node.
        if Path::new("/dev/null").exists() {
            v.push(PathBuf::from("/dev/null"));
        }
        v.sort();
        v.dedup();
        v
    }

    fn readable_paths(&self, req: &ExecRequest) -> Vec<PathBuf> {
        let ws = req.cwd.canonicalize().unwrap_or_else(|_| req.cwd.clone());
        let mut paths = vec![
            self.home.path.clone(),
            PathBuf::from("/usr"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/lib"),
            PathBuf::from("/lib64"),
            PathBuf::from("/nix/store"),
            PathBuf::from("/run/current-system/sw"),
            PathBuf::from("/etc/ssl"),
            PathBuf::from("/etc/ca-certificates"),
            // Toolchains locate themselves through procfs (rustc reads
            // /proc/self/exe); /sys carries the cgroup limits runtimes size to.
            // Landlock's ptrace restriction denies other domains' environ files.
            PathBuf::from("/proc"),
            PathBuf::from("/sys"),
        ];
        for file in [
            "/etc/ld.so.cache",
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/gitconfig",
            "/etc/localtime",
            "/etc/passwd",
            "/etc/group",
            "/dev/null",
            "/dev/zero",
            "/dev/random",
            "/dev/urandom",
        ] {
            if Path::new(file).exists() {
                paths.push(PathBuf::from(file));
            }
        }
        match &self.plugin {
            Some(plugin) => paths.extend([plugin.package.clone(), plugin.data.clone()]),
            None => paths.push(ws),
        }
        paths.extend(native_toolchain_read_roots());
        paths.extend(self.extra_writable.iter().cloned());
        paths.extend(self.state.readable().cloned());
        let secrets: Vec<PathBuf> = native_sensitive_paths()
            .iter()
            .filter_map(|path| resolve_native_policy_path(path))
            .collect();
        let skills: Vec<PathBuf> = state_dirs()
            .iter()
            .filter_map(|state| resolve_native_policy_path(state))
            .map(|state| state.join("skills"))
            .collect();
        for root in self
            .approved
            .read_roots()
            .into_iter()
            .chain(self.approved.write_roots())
            .filter_map(|root| resolve_native_policy_path(&root))
        {
            roots_around_secrets(&root, &secrets, &skills, &mut paths);
        }
        paths.extend(safe_request_readable(&req.read_roots));
        paths.extend(safe_extra_writable(&req.write_roots));
        paths.retain(|path| path.exists());
        paths.sort();
        paths.dedup();
        paths
    }
}

/// Landlock cannot deny inside an allowed tree, so a root holding secrets is split around them.
#[cfg(target_os = "linux")]
fn roots_around_secrets(
    root: &Path,
    secrets: &[PathBuf],
    skills: &[PathBuf],
    out: &mut Vec<PathBuf>,
) {
    let shared = skills.iter().any(|skills| root.starts_with(skills));
    if !shared && secrets.iter().any(|secret| root.starts_with(secret)) {
        return;
    }
    if shared || !secrets.iter().any(|secret| secret.starts_with(root)) {
        out.push(root.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for child in entries.flatten().map(|entry| entry.path()) {
        // A link may lead back up or into a secret; only real children are walked.
        if child.canonicalize().is_ok_and(|real| real == child) {
            roots_around_secrets(&child, secrets, skills, out);
        }
    }
}

/// Build a deny-by-default Landlock ruleset in the parent. Failure is closed:
/// selecting a native jail must never silently turn into host execution.
#[cfg(target_os = "linux")]
fn build_landlock_ruleset(
    readable: &[PathBuf],
    writable: &[PathBuf],
    net: NetPolicy,
) -> Result<landlock::RulesetCreated, ExecError> {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
        RulesetAttr, RulesetCreatedAttr,
    };
    let abi = ABI::V5;
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))
        .map_err(|error| ExecError::Unavailable(error.to_string()))?;
    // Handle net access and add no rules: in Landlock that denies it. Best-effort,
    // so a no-op below kernel 6.7 rather than a failure.
    if net == NetPolicy::Deny {
        ruleset = ruleset
            .handle_access(AccessNet::from_all(abi))
            .map_err(|error| ExecError::Unavailable(error.to_string()))?;
    }
    let mut created = ruleset
        .create()
        .map_err(|error| ExecError::Unavailable(error.to_string()))?;
    for path in readable {
        let fd = PathFd::new(path).map_err(|error| {
            ExecError::Unavailable(format!(
                "cannot authorize native read root {}: {error}",
                path.display()
            ))
        })?;
        let metadata = std::fs::metadata(path).map_err(|error| {
            ExecError::Unavailable(format!(
                "cannot inspect native read root {}: {error}",
                path.display()
            ))
        })?;
        let access = if metadata.is_dir() {
            AccessFs::from_read(abi)
        } else {
            AccessFs::from_read(abi) & AccessFs::from_file(abi)
        };
        created = created
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|error| ExecError::Unavailable(error.to_string()))?;
    }
    for p in writable {
        let fd = PathFd::new(p).map_err(|error| {
            ExecError::Unavailable(format!(
                "cannot authorize native write root {}: {error}",
                p.display()
            ))
        })?;
        let metadata = std::fs::metadata(p).map_err(|error| {
            ExecError::Unavailable(format!(
                "cannot inspect native write root {}: {error}",
                p.display()
            ))
        })?;
        let access = if metadata.is_dir() {
            AccessFs::from_all(abi)
        } else {
            AccessFs::from_file(abi)
        };
        created = created
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|error| ExecError::Unavailable(error.to_string()))?;
    }
    Ok(created)
}

#[cfg(target_os = "linux")]
#[async_trait]
impl ExecBackend for LandlockBackend {
    fn protect(&self, req: &ExecRequest) -> Result<CommandResources, ExecError> {
        crate::git_namespace::require()?;
        CommandResources::git(&self.control_roots(req))
    }
    fn build_plugin_command(
        &self,
        req: &ExecRequest,
        package: &Path,
        data: &Path,
    ) -> Result<tokio::process::Command, ExecError> {
        let mut scoped = self.clone();
        scoped.plugin = Some(PluginScope::new(package, data)?);
        scoped.build_command(req)
    }

    fn scoped_to(&self, folder: &Path) -> Option<std::sync::Arc<dyn ExecBackend>> {
        let mut scoped = self.clone();
        scoped.state.write.extend(openable_state_folder(folder));
        Some(std::sync::Arc::new(scoped))
    }

    fn build_command(&self, req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        use std::os::unix::process::CommandExt;

        let network = self.effective_net(req) == NetPolicy::Allow;
        let prepared = crate::environment::prepare(req, network)?;
        let req = &prepared;

        if workspace_contains_native_credentials(&req.cwd) {
            return Err(ExecError::Unavailable(
                "native sandbox workspace contains host credential directories; choose a narrower workspace"
                    .into(),
            ));
        }
        let ruleset = build_landlock_ruleset(
            &self.readable_paths(req),
            &self.writable_paths(req),
            self.effective_net(req),
        )?;
        let sockets = crate::socket_filter::program(self.effective_net(req));
        crate::git_namespace::require()?;
        let protected = crate::git_controls::held(&self.control_roots(req))?;
        let mounts = crate::git_namespace::Mounts::new(&protected)?;

        let mut cmd = std::process::Command::new(&req.program);
        cmd.args(&req.args).current_dir(&req.cwd);
        if req.clear_env {
            cmd.env_clear();
        }
        cmd.envs(req.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        crate::environment::clear_denied(&mut cmd, network);

        // Install the namespace, Landlock and seccomp in the child without allocating.
        let mut slot = Some(ruleset);
        // SAFETY: between fork and exec the closure makes only syscalls (mounts, Landlock,
        // seccomp) on data prepared before fork, and builds errors from errno alone, so it
        // takes no lock another thread could have held at fork.
        unsafe {
            cmd.pre_exec(move || {
                mounts.install()?;
                if let Some(r) = slot.take() {
                    // The failed call's errno, not the error's text: formatting would allocate after fork.
                    let status = r
                        .restrict_self()
                        .map_err(|_| std::io::Error::last_os_error())?;
                    // Never run a command the kernel did not actually confine.
                    if status.ruleset == landlock::RulesetStatus::NotEnforced {
                        return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
                    }
                }
                crate::socket_filter::install(&sockets)
            });
        }

        let mut command = tokio::process::Command::from(cmd);
        apply_isolated_environment(&mut command, &self.home);
        Ok(command)
    }
    fn label(&self) -> &str {
        "native"
    }
    fn private_temp(&self) -> Option<PathBuf> {
        Some(self.home.path.join("tmp"))
    }
    fn containment(&self) -> kernel::Containment {
        // Seccomp denies sockets independently of Landlock's network ABI; installation failure aborts exec.
        if self.net == NetPolicy::Deny && !self.net_grant.granted() {
            kernel::Containment::OsFsJailNoNet
        } else {
            kernel::Containment::OsFsJail
        }
    }
    fn denies_network(&self, req: &ExecRequest) -> bool {
        // The socket filter refuses every network family, whatever Landlock's own rule covers.
        self.effective_net(req) == NetPolicy::Deny
    }
}

/// True if `program` exists in `dir`, including Windows `PATHEXT` resolution —
/// probing only the extensionless path reports `npm.cmd` as missing.
pub fn program_in_dir(dir: &std::path::Path, program: &str) -> bool {
    let candidate = dir.join(program);
    if candidate.exists() {
        return true;
    }
    #[cfg(windows)]
    {
        if candidate.extension().is_none() {
            let extensions =
                std::env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
            return extensions
                .to_string_lossy()
                .split(';')
                .filter(|extension| !extension.is_empty())
                .any(|extension| {
                    let extension = extension.trim_start_matches('.');
                    candidate.with_extension(extension).exists()
                });
        }
    }
    false
}

/// True if `program` resolves on the current PATH (or as an explicit path).
/// Used to detect an installed container runtime and language-server tooling.
pub fn program_on_path(program: &str) -> bool {
    let path = std::path::Path::new(program);
    if path.is_absolute() || path.components().count() > 1 {
        let dir = path.parent().unwrap_or_else(|| std::path::Path::new(""));
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(program);
        return program_in_dir(dir, name);
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| program_in_dir(&dir, program)))
        .unwrap_or(false)
}

/// Where `program` resolves on PATH, with the same Windows `PATHEXT` handling as
/// [`program_on_path`]. Returns the path rather than a bool, so a caller can go
/// on to inspect the binary it found.
pub fn locate_on_path(program: &str) -> Option<PathBuf> {
    let extensions = || -> Vec<String> {
        if !cfg!(windows) {
            return vec![String::new()];
        }
        let raw = std::env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        std::iter::once(String::new())
            .chain(
                raw.to_string_lossy()
                    .split(';')
                    .filter(|e| !e.is_empty())
                    .map(|e| e.to_string()),
            )
            .collect()
    };
    let paths = std::env::var_os("PATH")?;
    let exts = extensions();
    std::env::split_paths(&paths).find_map(|dir| {
        exts.iter().find_map(|ext| {
            let candidate = dir.join(format!("{program}{ext}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

/// The container runtime to use: honor `configured`, else prefer docker, then
/// podman; fall back to "docker" as the name to report if neither is present.
fn detect_container_runtime(configured: &Option<String>) -> String {
    if let Some(r) = configured
        && !r.trim().is_empty()
    {
        return r.clone();
    }
    for candidate in ["docker", "podman"] {
        if program_on_path(candidate) {
            return candidate.to_string();
        }
    }
    "docker".to_string()
}

/// Opt-in heavy tier: each command runs in a throwaway `docker`/`podman`
/// container, workspace bind-mounted at `/workspace`, capabilities dropped. The
/// host environment is not forwarded, so injected API keys never enter it.
#[derive(Clone)]
pub struct ContainerBackend {
    runtime: String,
    image: String,
    net: NetPolicy,
    net_grant: NetworkGrant,
    memory: Option<String>,
    pids: Option<u32>,
    /// Stronger posture for repository-authored verification: never pull,
    /// ignore an image-provided entrypoint, and make the image root read-only.
    hermetic: bool,
    /// Operator-independent name used by Gate to force-remove the daemon-owned
    /// workload if the attached runtime client is timed out or cancelled.
    container_name: Option<String>,
    user: Option<String>,
    user_arguments: Option<Vec<String>>,
}

impl ContainerBackend {
    pub fn new(
        runtime: String,
        image: String,
        net: NetPolicy,
        memory: Option<String>,
        pids: Option<u32>,
    ) -> Self {
        Self {
            runtime,
            image,
            net,
            net_grant: NetworkGrant::default(),
            memory,
            pids,
            hermetic: false,
            container_name: None,
            user: None,
            user_arguments: None,
        }
    }

    /// A fail-closed container for repository-authored checks. Unlike the
    /// interactive container backend, this never causes an implicit registry
    /// fetch and does not run an image-controlled entrypoint before `program`.
    pub fn new_hermetic(
        runtime: String,
        image: String,
        memory: Option<String>,
        pids: Option<u32>,
        container_name: String,
    ) -> Self {
        Self {
            runtime,
            image,
            net: NetPolicy::Deny,
            net_grant: NetworkGrant::default(),
            memory,
            pids,
            hermetic: true,
            container_name: Some(container_name),
            user: None,
            user_arguments: None,
        }
    }

    pub fn with_network_grant(mut self, net_grant: NetworkGrant) -> Self {
        self.net_grant = net_grant;
        self
    }

    pub fn with_user(mut self, user: Option<String>) -> Self {
        self.user_arguments = user
            .as_deref()
            .and_then(|user| crate::container_user::explicit(user).ok());
        self.user = user;
        self
    }

    pub async fn prepare_execution(mut self) -> Result<Self, ExecError> {
        // Resolve while still in the caller's network-once task scope, before
        // the owned container supervisor moves execution to its OS thread.
        if !self.hermetic && (kernel::network_once_active() || self.net_grant.granted()) {
            self.net = NetPolicy::Allow;
        }
        self.user_arguments =
            Some(crate::container_user::resolve(&self.runtime, self.user.as_deref()).await?);
        Ok(self)
    }

    /// Network policy for this run. A hermetic verification container hard-denies
    /// regardless of any grant — it runs untrusted repository code and must never
    /// be opened by a session grant meant for the interactive sandbox.
    fn effective_net(&self, _req: &ExecRequest) -> NetPolicy {
        if self.hermetic {
            return self.net;
        }
        if kernel::network_once_active() || self.net_grant.granted() {
            NetPolicy::Allow
        } else {
            self.net
        }
    }

    /// Options shared by interactive `run` and hermetic `create`.
    fn isolation_argv(&self, req: &ExecRequest) -> Vec<String> {
        self.isolation_argv_at(req, "/workspace")
    }

    fn isolation_argv_at(&self, req: &ExecRequest, directory: &str) -> Vec<String> {
        let ws = req.cwd.canonicalize().unwrap_or_else(|_| req.cwd.clone());
        let mut a = vec![
            "-v".into(),
            format!("{}:/workspace", ws.display()),
            "-w".into(),
            directory.into(),
            "--cap-drop".into(),
            "ALL".into(),
            "--security-opt".into(),
            "no-new-privileges".into(),
        ];
        a.extend(self.user_arguments.iter().flatten().cloned());
        a.extend([
            "--env".into(),
            "HOME=/tmp/medha-home".into(),
            "--env".into(),
            "TMPDIR=/tmp".into(),
            "--tmpfs".into(),
            "/tmp:rw,nosuid,nodev,mode=1777".into(),
            "--tmpfs".into(),
            "/tmp/medha-home:rw,nosuid,nodev,mode=1777".into(),
        ]);
        let git = ws.join(".git");
        if git.is_dir() {
            a.extend(["-v".into(), format!("{}:/workspace/.git", git.display())]);
            for name in ["config", "commondir", "hooks"] {
                a.extend([
                    "-v".into(),
                    format!("{}:/workspace/.git/{name}:ro", git.join(name).display()),
                ]);
            }
        } else if git.is_file() {
            a.extend(["-v".into(), format!("{}:/workspace/.git:ro", git.display())]);
        }
        if self.effective_net(req) == NetPolicy::Deny {
            a.push("--network".into());
            a.push("none".into());
        }
        a.extend(crate::environment::container_arguments(
            req,
            self.effective_net(req) == NetPolicy::Allow,
        ));
        if let Some(m) = &self.memory {
            a.push("--memory".into());
            a.push(m.clone());
        }
        if let Some(p) = self.pids {
            a.push("--pids-limit".into());
            a.push(p.to_string());
        }
        a
    }

    /// Inert registration only: `create` applies isolation and records the name
    /// but starts nothing, so Gate can register before deciding whether to run.
    fn build_create_argv(&self, req: &ExecRequest) -> Vec<String> {
        debug_assert!(self.hermetic);
        let mut a = vec!["create".into()];
        a.extend(self.isolation_argv(req));
        a.extend([
            "--pull".into(),
            "never".into(),
            "--read-only".into(),
            // An image-declared healthcheck is separate from ENTRYPOINT and
            // would otherwise execute image-controlled code after `start`.
            "--no-healthcheck".into(),
            "--name".into(),
            self.container_name
                .clone()
                .expect("hermetic containers always have an owned name"),
            "--entrypoint".into(),
            req.program.clone(),
            self.image.clone(),
        ]);
        a.extend(req.args.iter().cloned());
        a
    }

    /// Build the attach/start phase for the exact name registered by
    /// [`Self::build_create_command`]. Pure argv is kept separate so tests can
    /// prove no repository-controlled value can alter this command.
    fn build_start_argv(&self) -> Vec<String> {
        debug_assert!(self.hermetic);
        vec![
            "start".into(),
            "-a".into(),
            self.container_name
                .clone()
                .expect("hermetic containers always have an owned name"),
        ]
    }

    /// Build the bounded, non-starting registration command for a hermetic
    /// container.
    pub fn build_create_command(
        &self,
        req: &ExecRequest,
    ) -> Result<tokio::process::Command, ExecError> {
        if !self.hermetic {
            return Err(ExecError::Unavailable(
                "container create lifecycle is only available in hermetic mode".into(),
            ));
        }
        if self.user_arguments.is_none() {
            return Err(ExecError::Unavailable(
                "resolve container ownership before creating a workload".into(),
            ));
        }
        let mut command = tokio::process::Command::new(&self.runtime);
        command.args(self.build_create_argv(req));
        Ok(command)
    }

    /// Build `runtime start -a <owned-name>` for a previously registered
    /// hermetic container.
    pub fn build_start_command(&self) -> Result<tokio::process::Command, ExecError> {
        if !self.hermetic {
            return Err(ExecError::Unavailable(
                "container start lifecycle is only available in hermetic mode".into(),
            ));
        }
        let mut command = tokio::process::Command::new(&self.runtime);
        command.args(self.build_start_argv());
        Ok(command)
    }

    fn build_owned_create_command(
        &self,
        req: &ExecRequest,
        name: &str,
        directory: &str,
    ) -> Result<tokio::process::Command, ExecError> {
        let prepared =
            crate::environment::prepare(req, self.effective_net(req) == NetPolicy::Allow)?;
        if self.user_arguments.is_none() {
            return Err(ExecError::Unavailable(
                "resolve container ownership before creating a workload".into(),
            ));
        }
        let req = &prepared;
        let mut command = tokio::process::Command::new(&self.runtime);
        command.envs(
            req.env
                .iter()
                .filter(|(name, _)| crate::environment::is_transport(name))
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        command
            .arg("create")
            .args(self.isolation_argv_at(req, directory))
            .args([
                "--pull",
                "never",
                "--no-healthcheck",
                "--name",
                name,
                "--entrypoint",
                &req.program,
                &self.image,
            ])
            .args(&req.args);
        Ok(command)
    }
}

#[async_trait]
impl ExecBackend for ContainerBackend {
    fn build_command(&self, _req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        if self.hermetic {
            return Err(ExecError::Unavailable(
                "hermetic containers require the explicit create/start lifecycle".into(),
            ));
        }
        Err(ExecError::Unavailable(
            "containers require an owned create/start/remove lifecycle; use spawn_owned".into(),
        ))
    }

    fn spawn_owned(
        &self,
        req: &ExecRequest,
        working_dir: Option<&Path>,
        limits: CaptureLimits,
    ) -> Result<BgProc, ExecError> {
        if self.hermetic {
            return Err(ExecError::Unavailable(
                "hermetic checks require their explicit Gate lifecycle".into(),
            ));
        }
        container_lifecycle::spawn(self.clone(), req.clone(), working_dir, limits)
    }

    fn requires_strict_cleanup(&self) -> bool {
        true
    }
    fn label(&self) -> &str {
        "container"
    }
    fn containment(&self) -> kernel::Containment {
        if !self.hermetic && self.net_grant.granted() {
            return kernel::Containment::OsFsJail;
        }
        match self.net {
            NetPolicy::Deny => kernel::Containment::OsFsJailNoNet,
            NetPolicy::Allow => kernel::Containment::OsFsJail,
        }
    }
    fn denies_network(&self, req: &ExecRequest) -> bool {
        self.effective_net(req) == NetPolicy::Deny
    }
}

/// Single-quote an argument for safe embedding in a remote shell command.
fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Opt-in SSH backend: remote execution, not local isolation. Assumes the
/// workspace already exists on the remote; local policy still gates dispatch.
pub struct SshBackend {
    host: String,
    remote_dir: Option<String>,
}

impl SshBackend {
    pub fn new(host: String, remote_dir: Option<String>) -> Self {
        Self { host, remote_dir }
    }

    /// Build the `ssh` argv (excluding the `ssh` program itself). Pure, for testing.
    fn build_argv(&self, req: &ExecRequest) -> Vec<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(dir) = &self.remote_dir {
            parts.push(format!("cd {} &&", shell_quote(dir)));
        }
        // The caller's env contract has to cross the link too: `env -i` reproduces
        // `clear_env`, and each pair is quoted like any other operand.
        if req.clear_env {
            parts.push("env".into());
            parts.push("-i".into());
        } else if !req.env.is_empty() {
            parts.push("env".into());
        }
        for (name, value) in &req.env {
            parts.push(shell_quote(&format!("{name}={value}")));
        }
        parts.push(shell_quote(&req.program));
        for arg in &req.args {
            parts.push(shell_quote(arg));
        }
        let remote_cmd = parts.join(" ");
        vec![
            "-o".into(),
            "BatchMode=yes".into(),
            self.host.clone(),
            remote_cmd,
        ]
    }
}

#[async_trait]
impl ExecBackend for SshBackend {
    fn build_command(&self, req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        let argv = self.build_argv(req);
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(&argv);
        Ok(cmd)
    }
    fn label(&self) -> &str {
        "ssh"
    }
    fn containment(&self) -> kernel::Containment {
        // Remote exec can't touch the LOCAL filesystem, but the remote box has
        // its own fs/network — a different threat model. Report None so
        // trust-flow stays conservative (gates web-tainted actions).
        kernel::Containment::None
    }
}

/// Pick an execution backend from config. `Native` degrades to `Host` where no
/// native sandbox exists (Windows). Misconfigured remote execution fails closed.
pub fn select_backend(
    cfg: &SandboxConfig,
    _extra_writable: Vec<PathBuf>,
    _approved: ApprovedRoots,
    net_grant: NetworkGrant,
) -> std::sync::Arc<dyn ExecBackend> {
    use std::sync::Arc;
    if cfg.strict_cleanup && cfg.backend != BackendKind::Container {
        return Arc::new(UnavailableBackend(
            "strict cleanup requires the container backend",
        ));
    }
    match cfg.backend {
        BackendKind::Host => platform_host(_extra_writable, _approved),
        BackendKind::Native => {
            #[cfg(target_os = "macos")]
            {
                if native_backend_available() {
                    Arc::new(
                        SeatbeltBackend::new(cfg.net, _extra_writable, _approved)
                            .with_network_grant(net_grant)
                            .with_home(&cfg.home)
                            .with_state_access(&cfg.state),
                    )
                } else {
                    Arc::new(HostBackend)
                }
            }
            #[cfg(target_os = "linux")]
            {
                if native_backend_available() {
                    Arc::new(
                        LandlockBackend::new(cfg.net, _extra_writable, _approved)
                            .with_network_grant(net_grant)
                            .with_home(&cfg.home)
                            .with_state_access(&cfg.state),
                    )
                } else {
                    Arc::new(UnavailableBackend(
                        "native Linux confinement is unavailable; command execution will not fall back to host",
                    ))
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = net_grant;
                platform_host(_extra_writable, _approved)
            }
        }
        BackendKind::Container => match cfg.image.as_deref() {
            Some(image) if !image.is_empty() => Arc::new(
                ContainerBackend::new(
                    detect_container_runtime(&cfg.runtime),
                    image.to_string(),
                    cfg.net,
                    cfg.memory.clone(),
                    cfg.pids,
                )
                .with_network_grant(net_grant)
                .with_user(cfg.user.clone()),
            ),
            _ => Arc::new(UnavailableBackend("container execution requires an image")),
        },
        BackendKind::Ssh => match cfg.host.as_deref() {
            Some(host) if !host.trim().is_empty() && program_on_path("ssh") => {
                Arc::new(SshBackend::new(host.to_string(), cfg.remote_dir.clone()))
            }
            _ => Arc::new(UnavailableBackend(
                "SSH execution needs a nonempty host and an installed ssh program; commands are unavailable until configured",
            )),
        },
    }
}

struct UnavailableBackend(&'static str);

fn platform_host(
    _extra: Vec<PathBuf>,
    _approved: ApprovedRoots,
) -> std::sync::Arc<dyn ExecBackend> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(crate::git_snapshot::Backend {
            extra: _extra,
            approved: _approved,
        })
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(HostBackend)
    }
}

#[async_trait]
impl ExecBackend for UnavailableBackend {
    fn build_command(&self, _req: &ExecRequest) -> Result<tokio::process::Command, ExecError> {
        Err(ExecError::Unavailable(self.0.into()))
    }
    fn requires_strict_cleanup(&self) -> bool {
        true
    }
    fn label(&self) -> &str {
        "unavailable"
    }
}

/// True if this machine can apply an OS sandbox at all, probed with a permissive
/// profile. `false` is a platform property, not a policy decision.
pub fn native_sandbox_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", "(version 1)\n(allow default)\n", "/usr/bin/true"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
    }
    #[cfg(target_os = "linux")]
    {
        landlock_supported()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// True if the generated native profile applies and can run a command.
pub fn native_backend_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            let ws = std::env::temp_dir()
                .canonicalize()
                .unwrap_or_else(|_| std::env::temp_dir());
            let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
            // `cd` exercises path traversal through the workspace's ancestors,
            // which a broken profile fails even when plain exec succeeds.
            let script = format!("cd {} && /usr/bin/true", shell_quote(&ws.to_string_lossy()));
            let request = ExecRequest {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.clone()],
                cwd: ws,
                env: Vec::new(),
                clear_env: false,
                read_roots: Vec::new(),
                write_roots: Vec::new(),
            };
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &backend.profile(&request), "/bin/sh", "-c", &script])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
    }
    #[cfg(target_os = "linux")]
    {
        landlock_supported()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// Landlock counts only when the kernel enforces it. The best-effort default would
/// "succeed" on a kernel without Landlock and leave every command unconfined.
#[cfg(target_os = "linux")]
fn landlock_supported() -> bool {
    use landlock::{ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr};
    crate::socket_filter::supported()
        && Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))
            .and_then(|r| r.create())
            .is_ok()
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "home_scope_tests.rs"]
mod home_scope_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "proc_boundary_tests.rs"]
mod proc_boundary_tests;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "git_boundary_tests.rs"]
mod git_boundary_tests;

#[cfg(test)]
#[path = "ssh_selection_tests.rs"]
mod ssh_selection_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_command_found_already_ended_is_never_listed_as_running() {
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        ended.wait().unwrap();
        let found = BgProc::found_again(ended.id(), "an earlier start", None);
        assert!(!found.is_running());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_payloads_replace_system_launchers_but_keep_custom_path_precedence() {
        let bin = developer_bin().expect("developer tools installed");
        assert_eq!(
            developer_program("/usr/bin/git"),
            bin.join("git").to_string_lossy()
        );
        assert_eq!(developer_program("git"), "git");
        let mut request = req("python3", &["--version"], std::env::temp_dir());
        request.clear_env = true;
        request.env = vec![("PATH".into(), "/custom-tools:/usr/bin:/bin".into())];
        let home = IsolatedHome::new();
        let mut command = tokio::process::Command::new("python3");
        prepend_shims(&mut command, &request, &home);
        let path = command
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .unwrap()
            .1
            .unwrap();
        let paths = std::env::split_paths(path).collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                home.shims(),
                PathBuf::from("/custom-tools"),
                bin.to_path_buf(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin")
            ]
        );
    }

    fn req(program: &str, args: &[&str], cwd: PathBuf) -> ExecRequest {
        ExecRequest {
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd,
            env: std::env::vars().collect(),
            clear_env: false,
            read_roots: Vec::new(),
            write_roots: Vec::new(),
        }
    }

    /// Sandbox tests skip where no sandbox exists, so CI on macOS and Linux sets this
    /// to fail loudly instead of passing without having checked anything.
    #[test]
    fn required_native_sandbox_is_really_enforced() {
        if std::env::var("MEDHA_REQUIRE_NATIVE_SANDBOX").as_deref() != Ok("1") {
            return;
        }
        assert!(
            native_backend_available(),
            "this machine must enforce the native sandbox"
        );
    }

    /// Wherever Medha reports the native sandbox, a command really is confined.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn an_available_native_sandbox_blocks_writes_outside_the_workspace() {
        if !native_backend_available() {
            return;
        }
        let base = std::env::temp_dir().join(format!("medha-confined-{}", ulid::Ulid::new()));
        let (ws, outside) = (base.join("ws"), base.join("outside"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (ws, outside) = (ws.canonicalize().unwrap(), outside.canonicalize().unwrap());
        let backend = select_backend(
            &SandboxConfig::default(),
            Vec::new(),
            ApprovedRoots::default(),
            NetworkGrant::default(),
        );
        assert_eq!(backend.label(), "native");
        let target = outside.join("escaped");
        let script = format!("printf x > {}", shell_quote(&target.to_string_lossy()));
        let _ = backend.run(req("/bin/sh", &["-c", &script], ws)).await;
        assert!(
            !target.exists(),
            "a sandboxed command wrote outside its workspace"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// An approved home folder must not carry its credential folders into the jail.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_approved_root_is_split_around_the_secrets_inside_it() {
        let base = std::env::temp_dir().join(format!("medha-split-{}", ulid::Ulid::new()));
        for dir in [
            ".ssh",
            ".config/gh",
            ".config/editor",
            "projects",
            ".medha/skills/pdf",
        ] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let home = base.canonicalize().unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), home.join("keys")).unwrap();
        let secrets = [
            home.join(".ssh"),
            home.join(".config/gh"),
            home.join(".medha"),
        ];
        let skills = home.join(".medha/skills");
        let mut granted = Vec::new();
        let shared = std::slice::from_ref(&skills);
        roots_around_secrets(&home, &secrets, shared, &mut granted);
        roots_around_secrets(&skills.join("pdf"), &secrets, shared, &mut granted);
        granted.sort();
        assert_eq!(
            granted,
            [
                home.join(".config/editor"),
                home.join(".medha/skills/pdf"),
                home.join("projects"),
            ]
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// Git runs what its config and hooks name, later and outside the jail.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_children_cannot_plant_programs_in_the_workspace_repository() {
        if !native_backend_available() {
            return;
        }
        let base = std::env::temp_dir().join(format!("medha-git-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(base.join(".git/hooks")).unwrap();
        let ws = base.canonicalize().unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        let script = "printf x >> .git/config; printf x > .git/hooks/pre-commit; \
                      printf x > .git/commondir; mv .git .moved; printf ok > .git/index";
        let _ = backend
            .run(req("/bin/sh", &["-c", script], ws.clone()))
            .await;
        assert_eq!(
            std::fs::read_to_string(ws.join(".git/config")).unwrap(),
            "[core]\n"
        );
        assert!(!ws.join(".git/hooks/pre-commit").exists());
        assert!(!ws.join(".git/commondir").exists());
        assert!(!ws.join(".moved").exists());
        assert!(
            ws.join(".git/index").exists(),
            "ordinary repository writes must still work"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// Model commands must not consume input belonging to the Medha surface.
    /// A command that asks on the user's terminal fails at once instead of stopping until its deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_terminal_prompt_fails_instead_of_waiting() {
        const CHILD: &str = "MEDHA_TEST_TTY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(
                std::fs::File::open("/dev/tty").is_ok(),
                "the test process did not get a controlling terminal"
            );
            let output = run_shell_bounded(
                "read -r answer </dev/tty",
                &std::env::temp_dir(),
                std::time::Duration::from_secs(5),
                1024,
                None,
            )
            .await
            .unwrap();
            // Stopped on the terminal, it would wait out the deadline (Linux) or be killed with no status (macOS).
            assert!(!output.timed_out, "the prompt waited: {output:?}");
            assert!(
                output.status.is_some_and(|code| code != 0),
                "the prompt did not fail with an exit code: {output:?}"
            );
            assert!(output.output.contains("/dev/tty"), "{output:?}");
            return;
        }
        // A pseudo-terminal made the child's controlling terminal, as a terminal running the TUI is.
        // SAFETY: posix_openpt takes only flags; a failure is checked just below.
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: `master` is the open pty from above.
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        // SAFETY: as above.
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        // SAFETY: ptsname of an unlocked master is a NUL-terminated name, copied before anything else calls it.
        let terminal = unsafe { std::ffi::CStr::from_ptr(libc::ptsname(master)) }.to_owned();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "exec::tests::a_terminal_prompt_fails_instead_of_waiting",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::null());
        // SAFETY: after fork the closure calls only setsid, open and ioctl (async-signal-safe),
        // with a path made before fork, and builds errors from errno alone.
        unsafe {
            use std::os::unix::process::CommandExt;
            child.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let fd = libc::open(terminal.as_ptr(), libc::O_RDWR);
                if fd < 0 || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        // SAFETY: `master` is ours and closed once, here.
        unsafe { libc::close(master) };
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_commands_do_not_consume_surface_stdin() {
        const CHILD: &str = "MEDHA_TEST_STDIN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // Explicit command input must remain usable despite detaching the
            // surface's stdin. Exercise both a pipeline and shell redirection.
            for script in ["printf supplied | cat", "cat <<'EOF'\nsupplied\nEOF"] {
                let supplied = run_shell_bounded(
                    script,
                    &std::env::temp_dir(),
                    std::time::Duration::from_secs(5),
                    1024,
                    None,
                )
                .await
                .unwrap();
                assert!(supplied.passed(), "{supplied:?}");
                assert_eq!(supplied.output.trim(), "supplied");
            }
            let output = run_shell_bounded(
                "if read -r line; then printf 'stole:%s' \"$line\"; else printf eof; fi",
                &std::env::temp_dir(),
                std::time::Duration::from_secs(5),
                1024,
                None,
            )
            .await
            .unwrap();
            assert!(output.passed(), "{output:?}");
            assert_eq!(output.output, "eof");
            return;
        }
        // Supply the test subprocess a real stdin stream. Ordinary test runners
        // often have /dev/null as stdin, which would hide accidental inheritance.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "exec::tests::shell_commands_do_not_consume_surface_stdin",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"user prompt\n")
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A stopped command is still running: macOS's waitid reports the stop, which must not read as an exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_command_is_not_taken_for_an_exited_one() {
        let output = run_shell_bounded(
            "(sleep 0.3; kill -CONT $$) & kill -STOP $$; echo resumed",
            &std::env::temp_dir(),
            std::time::Duration::from_secs(10),
            1024,
            None,
        )
        .await
        .unwrap();
        assert!(output.passed(), "{output:?}");
        assert_eq!(output.output.trim(), "resumed");
    }

    /// A timed-out command must stop its whole process tree.
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("medha-killpg-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("survived.txt");
        let script = format!("(sleep 1; touch {}) & wait", marker.display());
        let fut = HostBackend.run(req("/bin/sh", &["-c", &script], dir.clone()));
        let r = tokio::time::timeout(std::time::Duration::from_millis(150), fut).await;
        assert!(r.is_err(), "outer timeout should elapse");
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "grandchild survived the group kill (orphaned tree)"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_shell_drains_but_retains_only_its_start_and_end() {
        let output = run_shell_bounded(
            "printf HEAD; i=0; while [ \"$i\" -lt 4000 ]; do printf 0123456789; i=$((i + 1)); done; printf TAIL",
            &std::env::temp_dir(),
            std::time::Duration::from_secs(30),
            1024,
            None,
        )
        .await
        .unwrap();
        assert!(output.passed());
        assert!(output.output.starts_with("HEAD"));
        assert!(output.output.ends_with("TAIL"));
        assert!(
            output.output.len() <= 1100,
            "rolling capture retained too much: {} bytes",
            output.output.len()
        );
        assert!(output.output.contains("bytes of output dropped"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_argv_input_keeps_protocol_stdout_separate_from_diagnostics() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("IFS= read -r line; printf '{\"echo\":\"%s\"}' \"$line\"; printf diagnostic >&2");
        let output = run_command_bounded_with_input(
            command,
            b"hello\n".to_vec(),
            std::time::Duration::from_secs(2),
            1024,
            1024,
            None,
        )
        .await
        .unwrap();
        assert!(output.passed());
        assert_eq!(output.stdout, br#"{"echo":"hello"}"#);
        assert_eq!(output.stderr, b"diagnostic");
        assert!(!output.stdout_truncated);
        assert!(!output.stderr_truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_shell_cancellation_reaps_the_process_group() {
        let dir = std::env::temp_dir().join(format!("medha-cancelpg-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let started = dir.join("started.txt");
        let marker = dir.join("survived.txt");
        // Wait for startup before cancelling to avoid a scheduler race.
        let script = format!(
            "(sleep 3; touch {}) & touch {}; wait",
            marker.display(),
            started.display()
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let trigger = cancel.clone();
        let probe = started.clone();
        tokio::spawn(async move {
            for _ in 0..500 {
                if probe.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            trigger.cancel();
        });
        let output = run_shell_bounded(
            &script,
            &dir,
            std::time::Duration::from_secs(30),
            1024,
            Some(&cancel),
        )
        .await
        .unwrap();
        assert!(
            output.cancelled,
            "cancel must land while the script is alive"
        );
        assert!(!output.timed_out);
        // Outlast the helper's own sleep, so a survivor would have left its mark.
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
        assert!(!marker.exists(), "cancelled verifier left a helper alive");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A successful leader can leave a redirected helper behind. Completion is
    /// based on waitid(WNOWAIT), not pipe EOF, and the group is quiesced while
    /// the zombie leader still pins its id.
    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_shell_reaps_helpers_after_a_successful_leader_exit() {
        let dir = std::env::temp_dir().join(format!("medha-successpg-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("survived.txt");
        let script = format!("(sleep 1; touch {}) >/dev/null 2>&1 &", marker.display());
        let output = run_shell_bounded(
            &script,
            &dir,
            std::time::Duration::from_secs(30),
            1024,
            None,
        )
        .await
        .unwrap();
        assert!(output.passed());
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "successful verifier orphaned a background helper"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn owned_task_waits_for_pipe_holding_descendants_to_be_reaped() {
        let dir = std::env::temp_dir().join(format!("medha-bg-pipe-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("survived.txt");
        let script = format!("(sleep 0.5; touch {}) & exit 0", marker.display());
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", &script]).current_dir(&dir);
        let process = spawn_background(command, false).unwrap();
        // Room for a slow launch; a completion that waited on the descendant leaves the marker checked below.
        assert!(
            process.wait_until(std::time::Duration::from_secs(10)).await,
            "completion was held hostage by a descendant's pipe"
        );
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(
            !marker.exists(),
            "pipe-holding descendant survived completion"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn waiting_for_a_leader_ends_at_its_exit_and_leaves_it_unreaped() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh");
        child.args(["-c", "sleep 0.3; exit 7"]).process_group(0);
        let started = std::time::Instant::now();
        let mut child = child.spawn().unwrap();
        wait_for_leader_exit_without_reap(child.id()).unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(300));
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[tokio::test]
    async fn host_backend_runs_and_captures() {
        #[cfg(unix)]
        let request = req("/bin/sh", &["-c", "printf hello"], std::env::temp_dir());
        #[cfg(windows)]
        let request = req(
            "cmd.exe",
            &["/D", "/S", "/C", "echo hello"],
            std::env::temp_dir(),
        );

        let out = HostBackend.run(request).await.unwrap();
        assert_eq!(out.status, Some(0));
        // `cmd.exe echo` terminates with CRLF; the capture contract is the
        // payload, not a platform-specific shell's line ending.
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
        assert!(!out.stdout_truncated);
        assert!(!out.stderr_truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_capture_has_independent_and_aggregate_limits() {
        let out = HostBackend
            .run(req(
                "/bin/sh",
                &[
                    "-c",
                    "head -c 2000000 /dev/zero; head -c 2000000 /dev/zero >&2",
                ],
                std::env::temp_dir(),
            ))
            .await
            .unwrap();
        assert_eq!(out.status, Some(0));
        assert!(out.stdout.len() <= EXEC_STDOUT_CAP);
        assert!(out.stderr.len() <= EXEC_STDERR_CAP);
        assert!(out.stdout.len() + out.stderr.len() <= EXEC_AGGREGATE_CAP);
        assert!(out.stdout_truncated);
        assert!(out.stderr_truncated);
    }

    /// The guard for the guards: wherever the OS can sandbox at all, our own
    /// generated profile must apply and run commands. Without this implication
    /// a profile defect reads as "platform unsupported", every gated security
    /// test skips, and the whole suite passes vacuously.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn native_profile_applies_wherever_the_platform_supports_sandboxing() {
        if !native_sandbox_supported() {
            return;
        }
        assert!(
            native_backend_available(),
            "the platform sandbox works but our generated profile does not apply — \
             the profile is broken"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_jails_writes_outside_workspace() {
        // Managed/nested macOS environments may expose sandbox-exec but deny
        // sandbox_apply. Selection degrades to HostBackend and the CLI warns;
        // only exercise the jail where the OS can actually apply it. Gating on
        // *platform* support keeps a broken profile from skipping this test.
        if !native_sandbox_supported() {
            eprintln!(
                "Seatbelt unavailable on this host; native backend correctly degrades to host"
            );
            return;
        }
        let ws = std::env::temp_dir().join(format!("medha-seatbelt-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Allow, vec![], ApprovedRoots::default());

        // Writing INSIDE the workspace is allowed.
        let inside = backend
            .run(req("/bin/sh", &["-c", "touch ok.txt"], ws.clone()))
            .await
            .unwrap();
        assert_eq!(
            inside.status,
            Some(0),
            "in-workspace write should succeed; stderr={}",
            String::from_utf8_lossy(&inside.stderr)
        );
        assert!(ws.join("ok.txt").exists());

        // HOME is an isolated writable tree, not the user's real home.
        let reported_home = backend
            .run(req("/bin/sh", &["-c", "printf %s \"$HOME\""], ws.clone()))
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&reported_home.stdout),
            backend.home.path.to_string_lossy()
        );

        // Writing to the real HOME by absolute path is denied.
        let escape_marker = format!(".medha-seatbelt-escape-{}", ulid::Ulid::new());
        let home = std::env::var("HOME").unwrap();
        let escape = std::path::Path::new(&home).join(&escape_marker);
        let cmd = format!("touch {}", shell_quote(&escape.to_string_lossy()));
        let outside = backend
            .run(req("/bin/sh", &["-c", &cmd], ws.clone()))
            .await
            .unwrap();
        assert_ne!(outside.status, Some(0), "write to HOME must be blocked");
        assert!(!escape.exists(), "escape file must not exist");

        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_children_cannot_read_host_credentials() {
        if !native_sandbox_supported() {
            return;
        }
        let base = std::env::temp_dir().join(format!("medha-seatbelt-read-{}", ulid::Ulid::new()));
        let ws = base.join("workspace");
        let host_home = base.join("host-home");
        std::fs::create_dir_all(&ws).unwrap();
        let credentials = [
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".medha/credentials",
            ".npmrc",
            ".git-credentials",
            ".docker/config.json",
            ".kube/config",
            ".zsh_history",
        ];
        for relative in credentials {
            let path = host_home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "TOP-SECRET").unwrap();
        }
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        for relative in credentials {
            let path = host_home.join(relative);
            let command = format!("cat {}", shell_quote(&path.to_string_lossy()));
            let output = backend
                .run(req("/bin/sh", &["-c", &command], ws.clone()))
                .await
                .unwrap();
            assert_ne!(
                output.status,
                Some(0),
                "native child read host credential {}",
                path.display()
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("TOP-SECRET"));
        }
        std::fs::remove_dir_all(&base).ok();
    }

    /// Own sockets and app frameworks work; the shared temp folder's sockets stay closed.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_children_get_local_sockets_only_where_they_can_write() {
        // Perl, not /usr/bin/python3: that is an xcrun stub, which on a fresh machine
        // first writes a cache to the shared temp folder this very test proves closed.
        if !native_sandbox_supported() || !Path::new("/usr/bin/perl").exists() {
            return;
        }
        let shared = std::env::temp_dir();
        let ws = shared.join(format!("medha-socket-ws-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        let run = |command: String| {
            let backend = backend.clone();
            let ws = ws.clone();
            async move {
                backend
                    .run(req("/bin/sh", &["-c", &command], ws))
                    .await
                    .unwrap()
            }
        };
        let serve = |socket: &Path| {
            format!(
                "/usr/bin/perl -MIO::Socket::UNIX -e 'my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM(), \
                 Local => $ARGV[0], Listen => 1) or die \"bind: $!\\n\"; IO::Socket::UNIX->new(\
                 Type => SOCK_STREAM(), Peer => $ARGV[0]) or die \"connect: $!\\n\"; \
                 print \"served\\n\"' {}",
                shell_quote(&socket.to_string_lossy())
            )
        };
        let inside = run(serve(&ws.join("s.sock"))).await;
        assert!(
            String::from_utf8_lossy(&inside.stdout).contains("served"),
            "a program must serve a socket to itself in its workspace: {}",
            String::from_utf8_lossy(&inside.stderr)
        );
        for elsewhere in [
            shared.join(format!("medha-sock-{}.sock", ulid::Ulid::new())),
            PathBuf::from(format!(
                "/private/tmp/medha-sock-{}.sock",
                ulid::Ulid::new()
            )),
        ] {
            let blocked = run(serve(&elsewhere)).await;
            assert!(
                !String::from_utf8_lossy(&blocked.stdout).contains("served"),
                "a socket outside writable roots must stay unreachable: {}",
                elsewhere.display()
            );
            std::fs::remove_file(&elsewhere).ok();
        }
        let apps = run("ls /Applications >/dev/null".into()).await;
        assert_eq!(apps.status, Some(0), "app bundles must be readable");
        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_sweep_removes_only_homes_whose_session_has_ended() {
        let base = std::env::temp_dir().join(format!("medha-sweep-{}", ulid::Ulid::new()));
        let root = base.join(ISOLATED_HOMES);
        std::fs::create_dir_all(&root).unwrap();
        let home = |name: &str| {
            std::fs::create_dir_all(root.join(name).join("tmp")).unwrap();
            root.join(format!("{name}.lock"))
        };
        let live = try_lock_file(&home("live")).unwrap();
        drop(try_lock_file(&home("ended")).unwrap());
        std::fs::create_dir_all(root.join("unrelated")).unwrap();

        let exited = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = exited.id();
        let mut exited = exited;
        exited.wait().unwrap();
        let legacy_dead = base.join(format!("medha-native-home-{dead_pid}-OLD"));
        let legacy_live = base.join(format!("medha-native-home-{}-OLD", std::process::id()));
        let other = base.join("medha-something-else");
        for dir in [&legacy_dead, &legacy_live, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }

        sweep_stale_homes(&root, &base);
        assert!(root.join("live").exists(), "a live session keeps its home");
        assert!(!root.join("ended").exists() && !root.join("ended.lock").exists());
        assert!(root.join("unrelated").exists());
        assert!(
            !legacy_dead.exists(),
            "an exited process's old home is removed"
        );
        assert!(legacy_live.exists(), "a running process's old home is kept");
        assert!(
            other.exists(),
            "folders Medha did not name are never touched"
        );
        drop(live);
        std::fs::remove_dir_all(&base).ok();
    }

    /// A service or server may run without `HOME`; credential folders must still be refused, never offered as a grant.
    #[test]
    fn credentials_stay_protected_when_home_is_unset() {
        const CHILD: &str = "MEDHA_NO_HOME_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = dirs::home_dir().expect("the user profile names a home");
            for secret in [".ssh", ".medha"] {
                // Callers resolve a path before asking, so the test does too.
                let asked = resolve_native_policy_path(&home.join(secret)).unwrap();
                assert!(!path_grant_is_safe(&asked), "{secret}");
            }
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "exec::tests::credentials_stay_protected_when_home_is_unset",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("HOME")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A denial naming a browser profile must never become an offer to open it.
    #[cfg(unix)]
    #[test]
    fn a_denied_browser_profile_is_never_offered_as_a_grant() {
        let Some(home) = home_dir() else {
            return;
        };
        let ws = std::env::temp_dir().join(format!("medha-browser-ws-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        for profile in [
            "Library/Application Support/Google/Chrome/Crashpad",
            "Library/Keychains/login.keychain-db",
            ".mozilla/firefox",
        ] {
            let line = format!(
                "setxattr on file {}: Operation not permitted (1)",
                home.join(profile).display()
            );
            for permission in [
                permissions::PermissionType::Read,
                permissions::PermissionType::Write,
            ] {
                let offered = escalation_candidates(
                    &denied_output(&line),
                    &ws,
                    &ApprovedRoots::default(),
                    permission,
                    None,
                );
                assert!(
                    offered.is_empty(),
                    "{profile} was offered as {permission:?}: {offered:?}"
                );
            }
        }
        std::fs::remove_dir_all(&ws).ok();
    }

    /// No clipboard, keychain daemon, service list or app launch from inside the jail.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_children_cannot_reach_the_clipboard_keychain_or_other_apps() {
        for service in [
            "com.apple.pasteboard",
            "com.apple.SecurityServer",
            "com.apple.coreservices.launchservicesd",
            "com.apple.coreservices.appleevents",
        ] {
            assert!(
                !SEATBELT_SERVICES.contains(service),
                "{service} is reachable"
            );
            assert!(
                !SEATBELT_NETWORK.contains(service),
                "{service} is reachable"
            );
        }
        if !native_sandbox_supported() {
            return;
        }
        let ws = std::env::temp_dir().join(format!("medha-services-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Allow, vec![], ApprovedRoots::default());
        let listed = backend
            .run(req("/usr/bin/security", &["list-keychains"], ws.clone()))
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&listed.stdout).contains(".keychain"),
            "a jailed command listed the user's keychains"
        );
        // SAFETY: getuid has no preconditions and cannot fail.
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let services = backend
            .run(req("/bin/launchctl", &["print", &domain], ws.clone()))
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&services.stdout).contains(" = {"),
            "a jailed command listed the user's running services: {}",
            String::from_utf8_lossy(&services.stderr)
        );
        std::fs::remove_dir_all(&ws).ok();
    }

    /// The mktemp shim keeps plain `mktemp` working and inside the private temp folder.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn plain_mktemp_works_inside_the_jail_and_stays_private() {
        if !native_sandbox_supported() {
            return;
        }
        let ws = std::env::temp_dir().join(format!("medha-mktemp-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        let private = backend.home.path.join("tmp").canonicalize().unwrap();
        for command in ["mktemp", "mktemp -d", "mktemp -t medha"] {
            let mut request = req("/bin/sh", &["-c", command], ws.clone());
            request.clear_env = true;
            request.env = vec![("PATH".into(), "/usr/bin:/bin".into())];
            let output = backend.run(request).await.unwrap();
            let made = String::from_utf8_lossy(&output.stdout).trim().to_string();
            assert_eq!(
                output.status,
                Some(0),
                "{command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let made = PathBuf::from(made).canonicalize().unwrap();
            assert!(
                made.starts_with(&private),
                "{command} wrote outside the private temp: {}",
                made.display()
            );
            std::fs::remove_dir_all(&made)
                .or_else(|_| std::fs::remove_file(&made))
                .unwrap();
        }
        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_profile_is_read_deny_by_default_and_filters_sensitive_writes() {
        let sensitive = home_dir()
            .unwrap_or_else(|| PathBuf::from("/Users/example"))
            .join(".ssh");
        let backend =
            SeatbeltBackend::new(NetPolicy::Deny, vec![sensitive], ApprovedRoots::default());
        assert!(backend.extra_writable.is_empty());
        let workspace =
            std::env::temp_dir().join(format!("medha-seatbelt-profile-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&workspace).unwrap();
        let profile = backend.profile(&req("/bin/true", &[], workspace.clone()));
        // Everything not granted starts denied.
        assert!(profile.contains("(deny default)"));
        assert!(!profile.contains("(allow default)"));
        assert!(!profile.contains("(remote ip)"));
        assert!(!profile.contains("(allow file-read* (subpath \"/\")"));
        // Traversal grants: the literal root and directory metadata only —
        // never a readable subtree.
        assert!(profile.contains("(allow file-read* (literal \"/\"))"));
        assert!(
            profile
                .contains("(allow file-read-metadata (vnode-type DIRECTORY) (vnode-type SYMLINK))")
        );
        assert!(profile.contains("/private/var/select"));
        std::fs::remove_dir_all(&workspace).ok();
    }

    /// A root approved at runtime opens the exec jail on the very next spawn —
    /// and only that root: an unapproved sibling stays denied.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_honours_runtime_approved_roots_without_restart() {
        if !native_sandbox_supported() {
            return;
        }
        let base = std::env::temp_dir().join(format!("medha-seatbelt-live-{}", ulid::Ulid::new()));
        let ws = base.join("workspace");
        let granted = base.join("granted");
        let sibling = base.join("sibling");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&granted).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(granted.join("notes.md"), "granted-content").unwrap();
        std::fs::write(sibling.join("notes.md"), "sibling-content").unwrap();

        let approved = ApprovedRoots::default();
        let backend = SeatbeltBackend::new(NetPolicy::Allow, vec![], approved.clone());
        let read_granted = format!(
            "cat {}",
            shell_quote(&granted.join("notes.md").to_string_lossy())
        );
        let read_sibling = format!(
            "cat {}",
            shell_quote(&sibling.join("notes.md").to_string_lossy())
        );

        let before = backend
            .run(req("/bin/sh", &["-c", &read_granted], ws.clone()))
            .await
            .unwrap();
        assert_ne!(before.status, Some(0), "unapproved root must start denied");

        approved.allow_read(granted.canonicalize().unwrap());

        let after = backend
            .run(req("/bin/sh", &["-c", &read_granted], ws.clone()))
            .await
            .unwrap();
        assert_eq!(
            after.status,
            Some(0),
            "approved root must open without restart; stderr={}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert!(String::from_utf8_lossy(&after.stdout).contains("granted-content"));

        let still_denied = backend
            .run(req("/bin/sh", &["-c", &read_sibling], ws.clone()))
            .await
            .unwrap();
        assert_ne!(
            still_denied.status,
            Some(0),
            "an unapproved sibling must stay denied"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn native_sandbox_defaults_to_network_deny() {
        assert_eq!(SandboxConfig::default().net, NetPolicy::Deny);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn native_sandbox_includes_installed_version_manager_payloads() {
        let Some(home) = home_dir() else {
            return;
        };
        let roots = native_toolchain_read_roots();
        for relative in [
            ".pyenv/versions",
            ".nvm/versions",
            ".volta/tools",
            ".sdkman/candidates",
        ] {
            let expected = home.join(relative);
            if expected.exists() {
                assert!(
                    roots.contains(&expected),
                    "installed version-manager payload was absent: {}",
                    expected.display()
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_can_execute_an_installed_pyenv_interpreter() {
        if !native_sandbox_supported() {
            return;
        }
        let Some(home) = home_dir() else {
            return;
        };
        let Ok(versions) = std::fs::read_dir(home.join(".pyenv/versions")) else {
            return;
        };
        let Some(python) = versions
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("bin/python3"))
            .find(|path| path.exists())
        else {
            return;
        };
        let ws = std::env::temp_dir().join(format!("medha-pyenv-sandbox-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        let output = backend
            .run(req(
                python.to_str().unwrap(),
                &["-c", "print('pyenv-ok')"],
                ws.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(
            output.status,
            Some(0),
            "pyenv interpreter was unreadable: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "pyenv-ok");
        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(unix)]
    fn denied_output(stderr: &str) -> ExecOutput {
        ExecOutput {
            status: Some(1),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn escalation_candidates_come_from_denial_lines_and_widen_files_to_parents() {
        let base = std::env::temp_dir().join(format!("medha-escal-{}", ulid::Ulid::new()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("notes.md");
        std::fs::write(&target, "x").unwrap();

        let stderr = format!("cat: {}: Operation not permitted", target.display());
        let candidates = escalation_candidates(
            &denied_output(&stderr),
            &ws,
            &ApprovedRoots::default(),
            permissions::PermissionType::Read,
            None,
        );
        assert_eq!(
            candidates,
            vec![outside.canonicalize().unwrap()],
            "a denied file must widen to its parent directory"
        );
        let reporter_prefixed = format!("/bin/sh: {}: Operation not permitted", target.display());
        assert_eq!(
            escalation_candidates(
                &denied_output(&reporter_prefixed),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Write,
                None,
            ),
            vec![outside.canonicalize().unwrap()],
            "a reporter executable already readable by the native profile is not a candidate"
        );

        // Success output or unrelated stderr must never produce candidates.
        assert!(
            escalation_candidates(
                &denied_output("cat: /nonexistent-dir-zz/f: No such file or directory"),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Read,
                None,
            )
            .is_empty()
        );

        // An in-workspace denial is not escalatable (nothing to approve).
        let inside = ws.join("f.txt");
        std::fs::write(&inside, "x").unwrap();
        let stderr = format!("cat: {}: Operation not permitted", inside.display());
        assert!(
            escalation_candidates(
                &denied_output(&stderr),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Read,
                None,
            )
            .is_empty()
        );

        // An already-approved root cannot be the cause; it is excluded.
        let approved = ApprovedRoots::default();
        approved.allow_read(outside.canonicalize().unwrap());
        let stderr = format!("cat: {}: Operation not permitted", target.display());
        assert!(
            escalation_candidates(
                &denied_output(&stderr),
                &ws,
                &approved,
                permissions::PermissionType::Read,
                None,
            )
            .is_empty()
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn escalation_candidates_never_offer_credential_paths() {
        let Some(home) = home_dir() else {
            return;
        };
        let ssh = home.join(".ssh");
        if !ssh.exists() {
            return;
        }
        let ws = std::env::temp_dir();
        let stderr = format!(
            "cat: {}: Operation not permitted",
            ssh.join("id_rsa").display()
        );
        assert!(
            escalation_candidates(
                &denied_output(&stderr),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Read,
                None,
            )
            .is_empty(),
            "credential paths must never reach an approval card"
        );
    }

    #[cfg(unix)]
    #[test]
    fn escalation_requires_the_denial_to_name_the_unapproved_path() {
        let ws = std::env::temp_dir();
        assert!(
            escalation_candidates(
                &denied_output("application: Permission denied"),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Write,
                None,
            )
            .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_write_targets_escalate_their_existing_parent() {
        let base = std::env::temp_dir().join(format!("medha-write-escal-{}", ulid::Ulid::new()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("new.txt");
        let stderr = format!("touch: {}: Operation not permitted", target.display());
        assert_eq!(
            escalation_candidates(
                &denied_output(&stderr),
                &ws,
                &ApprovedRoots::default(),
                permissions::PermissionType::Write,
                None,
            ),
            vec![outside.canonicalize().unwrap()]
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn native_extra_write_roots_resolve_symlink_aliases_before_filtering() {
        let base = std::env::temp_dir().join(format!("medha-native-extra-{}", ulid::Ulid::new()));
        let sensitive = base.join("sensitive");
        let alias = base.join("apparently-safe");
        std::fs::create_dir_all(&sensitive).unwrap();
        std::os::unix::fs::symlink(&sensitive, &alias).unwrap();

        assert!(
            safe_extra_writable_against(
                &[alias.join("future-child")],
                std::slice::from_ref(&sensitive),
            )
            .is_empty(),
            "a symlink alias must not turn a sensitive subtree into a writable root"
        );

        let allowed = base.join("allowed/future-child");
        let expected_allowed = resolve_native_policy_path(&allowed).unwrap();
        assert_eq!(
            safe_extra_writable_against(
                std::slice::from_ref(&allowed),
                std::slice::from_ref(&sensitive),
            ),
            vec![expected_allowed]
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn request_scoped_reads_defensively_reject_sensitive_roots() {
        let Some(home) = home_dir() else {
            return;
        };
        assert!(safe_request_readable(&[home.join(".ssh")]).is_empty());
        assert!(safe_request_readable(&[home.join(".aws")]).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_selection_degrades_to_host_when_seatbelt_cannot_apply() {
        if native_backend_available() {
            return;
        }
        let backend = select_backend(
            &SandboxConfig::default(),
            vec![],
            ApprovedRoots::default(),
            NetworkGrant::default(),
        );
        assert_eq!(backend.label(), "host");
    }

    #[test]
    fn container_argv_hardens_and_hides_host_env() {
        let be = ContainerBackend::new(
            "docker".into(),
            "alpine".into(),
            NetPolicy::Deny,
            Some("2g".into()),
            Some(256),
        );
        let mut r = req("sh", &["-c", "echo hi"], std::env::temp_dir());
        r.env = vec![("TAVILY_API_KEY".into(), "supersecret".into())];
        r.clear_env = true;
        let argv = owned_create_argv(&be, &r);
        let joined = argv.join(" ");

        assert_eq!(argv[0], "create");
        assert!(joined.contains("--name medha-command-test"));
        assert!(joined.contains("--pull never") && joined.contains("--no-healthcheck"));
        assert!(joined.contains("--entrypoint sh"));
        assert!(joined.contains(":/workspace") && joined.contains("-w /workspace"));
        assert!(joined.contains("--cap-drop ALL") && joined.contains("no-new-privileges"));
        assert!(
            joined.contains("--network none"),
            "net=deny → --network none"
        );
        assert!(joined.contains("--memory 2g") && joined.contains("--pids-limit 256"));
        // Host secrets must not enter the container.
        assert!(!joined.contains("TAVILY_API_KEY") && !joined.contains("supersecret"));
        // The command follows the image, in order.
        let img = argv.iter().position(|a| a == "alpine").unwrap();
        assert_eq!(&argv[img + 1..], &["-c".to_string(), "echo hi".to_string()]);
    }

    fn owned_create_argv(backend: &ContainerBackend, request: &ExecRequest) -> Vec<String> {
        backend
            .clone()
            .with_user(Some("65534:65534".into()))
            .build_owned_create_command(request, "medha-command-test", "/workspace")
            .unwrap()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn strict_cleanup_and_missing_container_images_never_fall_back_to_host() {
        for config in [
            SandboxConfig {
                strict_cleanup: true,
                ..SandboxConfig::default()
            },
            SandboxConfig {
                backend: BackendKind::Container,
                ..SandboxConfig::default()
            },
        ] {
            let backend = select_backend(
                &config,
                vec![],
                ApprovedRoots::default(),
                NetworkGrant::default(),
            );
            assert_eq!(backend.label(), "unavailable");
            assert!(
                backend
                    .build_command(&req("sh", &["-c", "true"], std::env::temp_dir()))
                    .is_err()
            );
        }
    }

    #[test]
    fn network_denial_signature_gates_on_config_intent_and_markers() {
        // A resolver failure under a net-denying backend is a signal.
        assert!(network_denial_signature(
            "",
            "getaddrinfo ENOTFOUND registry.example",
            true,
        ));
        // Same failure when the backend is not denying network: never a signal.
        assert!(!network_denial_signature(
            "",
            "getaddrinfo ENOTFOUND registry.example",
            false,
        ));
        // A masked zero exit (`… | tail; echo`) still signals — the marker, not
        // the exit code, is the evidence.
        assert!(network_denial_signature(
            "npm error code ENOTFOUND\nexit=0",
            "",
            true,
        ));
        // An unrelated failure is not a network denial.
        assert!(!network_denial_signature("", "syntax error", true));
    }

    /// The regression that motivated deriving markers from libc: these are the
    /// verbatim failures `pip` and `cargo` produce, and on darwin neither
    /// contains a single string the hand-written list carried.
    #[test]
    fn resolver_failures_are_matched_whatever_runtime_printed_them() {
        // This platform's own libc sentence, whatever it happens to be, must be
        // covered without anyone having typed it. On darwin that is pip's
        // "nodename nor servname provided"; on Linux, "name or service not known".
        // SAFETY: as in `build_network_denial_markers` — a static string.
        #[cfg(unix)]
        {
            // SAFETY: gai_strerror returns a static NUL-terminated string for any code.
            let native = unsafe { std::ffi::CStr::from_ptr(libc::gai_strerror(libc::EAI_NONAME)) }
                .to_string_lossy()
                .into_owned();
            assert!(
                network_denial_signature(
                    "",
                    &format!("connection failed: [Errno 8] {native}"),
                    true
                ),
                "this platform's own EAI_NONAME text must match: {native}"
            );
        }
        for output in [
            "Temporary failure in name resolution",
            "warning: spurious network error: failed to resolve address for example.invalid: \
             nodename nor servname provided, or not known; class=Net (12)",
            "fatal: unable to access 'https://example.invalid/': Could not resolve host: example.invalid",
            "dial tcp: lookup proxy.golang.org: no such host",
            "getaddrinfo EAI_AGAIN registry.example",
        ] {
            assert!(
                network_denial_signature("", output, true),
                "unmatched resolver failure: {output}"
            );
        }
    }

    /// Every marker is a substring test against arbitrary command output, so a
    /// too-generic entry silently turns ordinary compiler noise into a grant card.
    /// Landlock denies TCP `connect` and leaves UDP alone, so a Linux net-deny
    /// resolves the name fine and fails with a permission error carrying no
    /// resolver wording at all. These are the shapes that reaches us.
    #[test]
    fn a_refused_socket_is_matched_even_with_no_resolver_wording() {
        for output in [
            "npm error request to https://registry.npmjs.org/x failed, reason: connect EACCES 104.16.24.35:443",
            "curl: (7) Failed to connect to example.com port 443 after 1 ms: Permission denied",
            "Failed to establish a new connection: [Errno 13] Permission denied')': /simple/x/",
            "OSError: [Errno 1] Operation not permitted: connect",
        ] {
            assert!(
                network_denial_signature("", output, true),
                "unmatched socket refusal: {output}"
            );
        }
    }

    /// The conjunction must stay disjoint from the filesystem-denial signature,
    /// or a blocked file read offers a network grant that cannot help.
    #[test]
    fn a_refused_file_is_never_a_refused_socket() {
        for output in [
            "open '/etc/shadow': Permission denied",
            "mkdir: cannot create directory '/opt/x': Permission denied",
            "EACCES: permission denied, open '/private/etc/hosts'",
            // Operation and refusal on separate lines are not one event.
            "connect to the server\nchmod: /root: Operation not permitted",
        ] {
            assert!(
                !network_denial_signature("", output, true),
                "filesystem denial misread as a network denial: {output}"
            );
        }
    }

    #[test]
    fn live_scan_matches_a_refused_socket_line_split_across_reads() {
        let mut scan = DenialScan::new();
        scan.feed(b"npm error request to https://registry.npmjs.org/pptxgenjs failed, ");
        assert!(!scan.hit, "half a line is not yet a match");
        scan.feed(b"reason: connect EACCES 104.16.24.35:443\n");
        assert!(
            scan.hit,
            "a refused-socket line spanning two reads must still match"
        );
    }

    #[test]
    fn ordinary_build_failures_do_not_look_like_a_denied_network() {
        for output in [
            "error[E0433]: failed to resolve: use of undeclared crate or module `foo`",
            "error: linking with `cc` failed: exit status: 1",
            "Operation not permitted (os error 1)",
            "curl: (7) Failed to connect to localhost port 8080",
            "System error",
            "npm ERR! 404 Not Found - GET https://registry.npmjs.org/nope",
        ] {
            assert!(
                !network_denial_signature("", output, true),
                "false network denial on: {output}"
            );
        }
    }

    #[test]
    fn derived_markers_carry_this_platform_resolver_text() {
        let markers = &*NETWORK_DENIAL_MARKERS;
        assert!(
            markers
                .iter()
                .all(|m| m.len() >= 3 && m == &m.to_ascii_lowercase()),
            "markers must be lowercase and non-trivial: {markers:?}"
        );
        #[cfg(unix)]
        {
            // SAFETY: as in `build_network_denial_markers` — a static string.
            let noname = unsafe { std::ffi::CStr::from_ptr(libc::gai_strerror(libc::EAI_NONAME)) }
                .to_string_lossy()
                .to_ascii_lowercase();
            assert!(
                markers.contains(&noname),
                "the platform's own EAI_NONAME text must be a marker; had {markers:?}"
            );
        }
    }

    #[test]
    fn live_scan_matches_a_marker_split_across_two_reads() {
        let mut scan = DenialScan::new();
        scan.feed(b"npm error code ENOTF");
        assert!(!scan.hit, "half a marker is not a match");
        scan.feed(b"OUND\nnpm error syscall getaddrinfo\n");
        assert!(
            scan.hit,
            "a marker spanning two pipe reads must still match"
        );
    }

    #[test]
    fn live_scan_is_sticky_and_ignores_later_clean_output() {
        let mut scan = DenialScan::new();
        scan.feed(b"could not resolve host: registry.example\n");
        assert!(scan.hit);
        scan.feed(b"...retrying\n");
        assert!(scan.hit, "a hit must survive subsequent output");
    }

    #[tokio::test]
    async fn a_running_task_reports_its_resolver_failure_before_it_exits() {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("echo 'getaddrinfo ENOTFOUND registry.example' >&2; sleep 30");
        let process = spawn_background(command, true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !process.network_denial_seen() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            process.network_denial_seen(),
            "the failure must be visible while the command is still running"
        );
        assert!(process.is_running(), "detection must not require an exit");
        assert!(process.bytes_seen() > 0);
        process.kill();
        process.wait().await;
    }

    #[tokio::test]
    async fn detection_stays_disarmed_when_the_backend_allows_network() {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("echo 'getaddrinfo ENOTFOUND registry.example' >&2");
        let process = spawn_background(command, false).unwrap();
        process.wait().await;
        assert!(
            !process.network_denial_seen(),
            "a box that permits network must never offer a grant"
        );
    }

    #[test]
    fn container_network_grant_opens_the_box_but_hermetic_stays_denied() {
        let grant = NetworkGrant::default();
        let be = ContainerBackend::new(
            "docker".into(),
            "alpine".into(),
            NetPolicy::Deny,
            None,
            None,
        )
        .with_network_grant(grant.clone());
        let r = req("sh", &["-c", "true"], std::env::temp_dir());
        assert!(
            owned_create_argv(&be, &r)
                .join(" ")
                .contains("--network none"),
            "net=deny with no grant denies the network"
        );
        grant.grant();
        assert!(
            !owned_create_argv(&be, &r)
                .join(" ")
                .contains("--network none"),
            "a session grant opens the container network"
        );
        assert!(!be.denies_network(&r), "granted → no longer denies network");

        // A hermetic verification container ignores the grant entirely.
        let hermetic = ContainerBackend::new_hermetic(
            "docker".into(),
            "img".into(),
            None,
            None,
            "check".into(),
        )
        .with_network_grant(grant.clone());
        assert!(
            hermetic.effective_net(&r) == NetPolicy::Deny,
            "hermetic verification never opens on a shared grant"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_profile_opens_the_network_only_once_granted() {
        let grant = NetworkGrant::default();
        let be = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default())
            .with_network_grant(grant.clone());
        let r = req("sh", &["-c", "true"], std::env::temp_dir());
        assert!(!be.profile(&r).contains("(remote ip)"));
        assert_eq!(be.containment(), kernel::Containment::OsFsJailNoNet);
        grant.grant();
        assert!(be.profile(&r).contains("(remote ip)"));
        assert_eq!(be.containment(), kernel::Containment::OsFsJail);
    }

    /// Opt-in smoke test: needs macOS Seatbelt and access to the public npm registry.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires native macOS sandbox and public network access"]
    async fn seatbelt_network_grant_reaches_npm_registry() {
        assert!(native_sandbox_supported(), "native sandbox is required");
        let ws = std::env::temp_dir().join(format!("medha-network-smoke-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&ws).unwrap();
        let grant = NetworkGrant::default();
        let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default())
            .with_network_grant(grant.clone());
        let mut request = req(
            "/usr/bin/curl",
            &[
                "--fail",
                "--silent",
                "--show-error",
                "--max-time",
                "15",
                "https://registry.npmjs.org/pptxgenjs/latest",
            ],
            ws.clone(),
        );
        request.clear_env = true;
        request.env.clear();
        let host = HostBackend.run(request.clone()).await.unwrap();
        assert_eq!(
            host.status,
            Some(0),
            "host network unavailable: {}",
            String::from_utf8_lossy(&host.stderr)
        );
        grant.grant();
        let output = backend.run(request).await.unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
        assert_eq!(
            output.status,
            Some(0),
            "approved network must work: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("pptxgenjs"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_trusted_skill_scripts_run_without_exposing_state_or_symlink_targets() {
        const CHILD: &str = "MEDHA_SKILL_ACCESS_TEST_CHILD";
        if let Some(base) = std::env::var_os(CHILD) {
            let base = PathBuf::from(base);
            let skills = base.join("home/.medha/skills");
            let workspace = base.join("workspace");
            let approved = ApprovedRoots::default();
            approved.allow_read(skills.clone());
            let backend = SeatbeltBackend::new(NetPolicy::Deny, vec![], approved);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let allowed = backend
                    .run(req(
                        "/bin/sh",
                        &[skills.join("validator.sh").to_str().unwrap()],
                        workspace.clone(),
                    ))
                    .await
                    .unwrap();
                assert_eq!(
                    allowed.status,
                    Some(0),
                    "{}",
                    String::from_utf8_lossy(&allowed.stderr)
                );
                assert_eq!(allowed.stdout, b"verified");
                for path in [
                    base.join("home/.medha/config.toml"),
                    skills.join("secret-link"),
                ] {
                    let denied = backend
                        .run(req(
                            "/bin/cat",
                            &[path.to_str().unwrap()],
                            workspace.clone(),
                        ))
                        .await
                        .unwrap();
                    assert_ne!(
                        denied.status,
                        Some(0),
                        "state must stay protected: {}",
                        path.display()
                    );
                    assert!(denied.stdout.is_empty());
                }
                let denied = backend
                    .run(req(
                        "/usr/bin/touch",
                        &[skills.join("new-file").to_str().unwrap()],
                        workspace,
                    ))
                    .await
                    .unwrap();
                assert_ne!(denied.status, Some(0), "skills must remain read-only");
            });
            return;
        }
        if !native_sandbox_supported() {
            return;
        }
        let base = std::env::temp_dir().join(format!("medha-skill-access-{}", ulid::Ulid::new()));
        let skills = base.join("home/.medha/skills");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(base.join("workspace")).unwrap();
        std::fs::write(skills.join("validator.sh"), "printf verified").unwrap();
        std::fs::write(base.join("home/.medha/config.toml"), "private fixture").unwrap();
        std::os::unix::fs::symlink("../config.toml", skills.join("secret-link")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "exec::tests::seatbelt_trusted_skill_scripts_run_without_exposing_state_or_symlink_targets", "--nocapture"])
            .env(CHILD, &base).env("HOME", base.join("home")).output().unwrap();
        std::fs::remove_dir_all(base).unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The one-shot grant reaches the profile only because `build_command` is
    /// polled synchronously inside the task-local scope. Moving the spawn behind
    /// `tokio::spawn`/`spawn_blocking` would silently downgrade "once" to denied,
    /// so this asserts the whole path rather than the task-local alone.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn once_scope_opens_the_profile_and_does_not_outlive_the_future() {
        let be = SeatbeltBackend::new(NetPolicy::Deny, vec![], ApprovedRoots::default());
        let r = req("sh", &["-c", "true"], std::env::temp_dir());
        assert!(!be.profile(&r).contains("(remote ip)"));

        let opened = kernel::network_once_scope(async { be.profile(&r) }).await;
        assert!(
            opened.contains("(remote ip)"),
            "a once-scoped run must reach the network"
        );

        assert!(
            !be.profile(&r).contains("(remote ip)"),
            "the grant must not outlive the scoped future"
        );
        assert_eq!(be.containment(), kernel::Containment::OsFsJailNoNet);
    }

    #[test]
    fn hermetic_container_never_pulls_or_runs_image_entrypoint() {
        let be = ContainerBackend::new_hermetic(
            "/usr/bin/docker".into(),
            "local-check-image".into(),
            Some("4g".into()),
            Some(256),
            "medha-gate-test".into(),
        );
        let argv = be.build_create_argv(&req(
            "env",
            &["-i", "HOME=/workspace/home", "sh", "-c", "true"],
            std::env::temp_dir(),
        ));
        let joined = argv.join(" ");
        assert_eq!(argv.first().map(String::as_str), Some("create"));
        assert!(!argv.iter().any(|argument| argument == "run"));
        assert!(!argv.iter().any(|argument| argument == "--rm"));
        assert!(joined.contains("-v ") && joined.contains(":/workspace"));
        assert!(joined.contains("-w /workspace"));
        assert!(joined.contains("--cap-drop ALL"));
        assert!(joined.contains("--security-opt no-new-privileges"));
        assert!(joined.contains("--pull never"));
        assert!(joined.contains("--read-only"));
        assert!(joined.contains("--no-healthcheck"));
        assert!(joined.contains("--network none"));
        assert!(joined.contains("--name medha-gate-test"));
        assert!(joined.contains("--entrypoint env"));
        assert!(joined.contains("--memory 4g"));
        assert!(joined.contains("--pids-limit 256"));
        let image = argv
            .iter()
            .position(|argument| argument == "local-check-image")
            .unwrap();
        assert_eq!(
            &argv[image + 1..],
            &[
                "-i".to_string(),
                "HOME=/workspace/home".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                "true".to_string(),
            ]
        );
        assert_eq!(
            be.build_start_argv(),
            ["start", "-a", "medha-gate-test"].map(String::from)
        );
        let error = be
            .build_command(&req("sh", &["-c", "true"], std::env::temp_dir()))
            .expect_err("generic execution must not confuse create with a completed check");
        assert!(
            error
                .to_string()
                .contains("explicit create/start lifecycle")
        );
    }

    #[test]
    fn container_argv_allows_network_by_default() {
        let be = ContainerBackend::new("podman".into(), "img".into(), NetPolicy::Allow, None, None);
        let argv = owned_create_argv(&be, &req("sh", &["-c", "true"], std::env::temp_dir()));
        assert!(
            !argv.join(" ").contains("--network"),
            "net=allow leaves networking default"
        );
    }

    #[test]
    fn ssh_argv_cds_and_quotes_safely() {
        let be = SshBackend::new("user@host".into(), Some("/srv/app".into()));
        let argv = be.build_argv(&req("sh", &["-c", "echo done"], std::env::temp_dir()));
        assert_eq!(argv[0], "-o");
        assert!(argv.contains(&"user@host".to_string()));
        let remote = argv.last().unwrap();
        assert!(
            remote.starts_with("cd '/srv/app' &&"),
            "cd into remote dir: {remote}"
        );
        assert!(
            remote.contains("'sh' '-c' 'echo done'"),
            "args single-quoted: {remote}"
        );
    }

    #[test]
    fn a_shell_command_runs_through_an_interpreter_the_platform_actually_has() {
        for label in ["host", "native"] {
            let (program, args) = shell_argv(label, "git status");
            assert_eq!(args.last().unwrap(), "git status", "command must survive");
            if !cfg!(windows) {
                // bash where the machine has it, so macOS and a dash-based Linux read the line alike.
                let bash = ["/bin/bash", "/usr/bin/bash"]
                    .into_iter()
                    .find(|path| Path::new(path).is_file());
                assert_eq!(program, bash.unwrap_or("sh"));
                assert_eq!(
                    shell_name(label),
                    if bash.is_some() { "bash" } else { "sh" }
                );
                assert_eq!(&args[..1], ["-c"]);
            }
        }
    }

    fn bash_path() -> PathBuf {
        PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
    }
    fn ps_path() -> PathBuf {
        PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
    }

    #[test]
    fn windows_prefers_git_bash_then_powershell_then_cmd() {
        // Bash wins: the model writes Unix command lines, and PowerShell's
        // same-named aliases take different flags, so `grep -rn` would mangle
        // its arguments rather than fail cleanly.
        let both = WindowsShellCandidates {
            override_shell: None,
            bash: Some(bash_path()),
            powershell: Some(ps_path()),
        };
        assert_eq!(choose_windows_shell(&both), WinShell::Bash(bash_path()));

        let only_ps = WindowsShellCandidates {
            powershell: Some(ps_path()),
            ..Default::default()
        };
        assert_eq!(
            choose_windows_shell(&only_ps),
            WinShell::PowerShell(ps_path())
        );

        // cmd.exe always exists, so the cascade can never come up empty.
        assert_eq!(
            choose_windows_shell(&WindowsShellCandidates::default()),
            WinShell::Cmd
        );
    }

    #[test]
    fn an_explicit_override_beats_every_detected_shell() {
        // No cascade fits every machine, so the escape hatch has to be
        // absolute — a user with an unusual setup cannot wait on a release.
        let chosen = choose_windows_shell(&WindowsShellCandidates {
            override_shell: Some(PathBuf::from(r"D:\msys64\usr\bin\bash.exe")),
            bash: Some(bash_path()),
            powershell: Some(ps_path()),
        });
        assert_eq!(
            chosen,
            WinShell::Bash(PathBuf::from(r"D:\msys64\usr\bin\bash.exe"))
        );

        // …and is invoked with the flags that binary understands, not assumed.
        assert_eq!(
            classify_windows_shell(Path::new(r"C:\Windows\System32\cmd.exe")),
            WinShell::Cmd
        );
        assert!(matches!(
            classify_windows_shell(Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe")),
            WinShell::PowerShell(_)
        ));
        // Classification must not depend on the host's path separator, or a
        // Windows path read anywhere else reads as one long filename.
        for p in [
            r"C:\Program Files\Git\bin\bash.exe",
            "C:/Program Files/Git/bin/bash.exe",
            "bash.exe",
            "BASH.EXE",
        ] {
            assert!(
                matches!(classify_windows_shell(Path::new(p)), WinShell::Bash(_)),
                "{p} was not recognised as bash"
            );
        }
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("medha-{tag}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_store_alias_stub_is_not_accepted_as_a_shell() {
        // Zero-byte app execution aliases under WindowsApps\ satisfy is_file()
        // but cannot be spawned. Accepting one is worse than finding nothing:
        // the PATH tier reports success and the working absolute path below it
        // is never tried.
        let dir = scratch_dir("shellprobe");

        let stub = dir.join("pwsh.exe");
        std::fs::write(&stub, b"").unwrap();
        assert!(!is_runnable_shell(&stub), "a 0-byte alias must be rejected");

        let real = dir.join("bash.exe");
        std::fs::write(&real, b"MZ\x90\x00").unwrap();
        assert!(is_runnable_shell(&real));

        assert!(!is_runnable_shell(&dir.join("missing.exe")));
        assert!(!is_runnable_shell(&dir), "a directory is not a shell");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bash_is_derived_from_git_when_path_lacks_it() {
        // A default Git for Windows install puts only cmd\ on PATH, so looking
        // up bash.exe there misses it even though it is sitting next door.
        let dir = scratch_dir("gitbash");
        let git_root = dir.join("Git");
        std::fs::create_dir_all(git_root.join("cmd")).unwrap();
        std::fs::create_dir_all(git_root.join("bin")).unwrap();
        let git_exe = git_root.join("cmd").join("git.exe");
        std::fs::write(&git_exe, b"MZ").unwrap();

        assert_eq!(bash_beside_git(&git_exe), None, "no bash yet");

        let bash = git_root.join("bin").join("bash.exe");
        std::fs::write(&bash, b"MZ").unwrap();
        assert_eq!(bash_beside_git(&git_exe), Some(bash));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_windows_shell_receives_the_command_unmodified() {
        // Wrapping must not change the string approved by the policy scanner.
        let cmd = r#"git commit -m "a message with spaces && ;""#;
        for shell in [
            WinShell::Bash(bash_path()),
            WinShell::PowerShell(ps_path()),
            WinShell::Cmd,
        ] {
            let (_, args) = shell.argv(cmd);
            // PowerShell gets only the fixed UTF-8 line in front; the approved text follows byte for byte.
            let sent = args.last().unwrap();
            let approved = match shell {
                WinShell::PowerShell(_) => sent.strip_prefix(POWERSHELL_UTF8),
                _ => Some(sent.as_str()),
            };
            assert_eq!(approved, Some(cmd), "{shell:?} rewrote the command");
        }
    }

    #[test]
    fn each_windows_shell_gets_the_flags_that_disable_ambient_startup_files() {
        // AutoRun (cmd) and the user profile (PowerShell) both run before the
        // command and could alter one that was already approved.
        assert_eq!(WinShell::Cmd.argv("x").1[..3], ["/D", "/S", "/C"]);
        assert_eq!(
            WinShell::PowerShell(ps_path()).argv("x").1[..2],
            ["-NoProfile", "-Command"]
        );
        assert_eq!(WinShell::Bash(bash_path()).argv("x").1[..1], ["-c"]);
    }

    #[test]
    fn remote_backends_keep_sh_even_when_medha_runs_on_windows() {
        // Container and SSH execute on Unix-like hosts, so the interpreter
        // follows the target, not the machine medha happens to run on.
        for label in ["container", "ssh"] {
            let (program, args) = shell_argv(label, "ls");
            assert_eq!(program, "sh", "{label} should target a Unix shell");
            assert_eq!(args, vec!["-c".to_string(), "ls".to_string()]);
        }
    }
}
