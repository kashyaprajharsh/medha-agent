//! The one next step a shell result names after the sandbox stopped it.

use std::path::PathBuf;

/// Headless browsers outlive their screenshot, so a shell command waits out its deadline.
pub(crate) const BROWSER: &str = "A browser started from the shell never exits on its own and \
     cannot run inside Medha's sandbox. To see a page, call read with render: true and the \
     page's path or URL instead. Do not rerun this command.";

pub(crate) fn launches_browser(command: &str) -> bool {
    let command = command.to_ascii_lowercase();
    command.contains("--headless")
        || [
            "google chrome",
            "google-chrome",
            "chromium",
            "chrome.exe",
            "msedge",
            "microsoft edge",
            "brave browser",
            "headless_shell",
        ]
        .iter()
        .any(|name| command.contains(name))
}

/// Commands run without a terminal, so one that stops to ask fails instead of waiting.
pub(crate) const TERMINAL_PROMPT: &str = "This command stopped to ask for a password, passphrase or \
     confirmation on a terminal, and commands here have none, so it cannot be answered. Use a form \
     that does not ask (a saved credential or token, ssh -o BatchMode=yes, a --yes flag). If it \
     signs in with the user's own keys, rerun it unchanged once with outside_sandbox: true; \
     otherwise tell the user it needs them.";

pub(crate) fn asked_on_terminal(output: &str) -> bool {
    [
        "could not read Username",
        "could not read Password",
        "Host key verification failed",
        "a terminal is required to read the password",
        "/dev/tty: Device not configured",
        "/dev/tty: No such device or address",
    ]
    .iter()
    .any(|message| output.contains(message))
}

/// When a failed command wrote to `~/Desktop` or another user folder name, what the model must know: `~` is not the user's.
/// Some tools, such as uutils' mkdir, refuse without naming the path, so a `refused` command's own text is read too.
pub(crate) fn private_home_folder(command: &str, output: &str, refused: bool) -> Option<String> {
    let mut found = sandbox::exec::private_user_folders_in(output);
    if found.is_empty() && refused {
        found = sandbox::exec::private_user_folders_in_command(command);
    }
    let (private, real) = found.first()?;
    Some(format!(
        "~ in a command is Medha's private home for commands, not the user's home, so {} is not \
         the user's folder and nothing reached it. The user's own is {}. To put a file there, \
         rerun with that absolute path in place of ~ and add its folder to write_paths; the user \
         reviews that run. Never tell the user a file is in one of their folders unless a command \
         wrote it to that absolute path.",
        private.display(),
        real.display()
    ))
}

/// None unless the output shows the sandbox itself refusing.
pub(crate) fn sandbox_blocked(
    command: &str,
    output: &str,
    denied_paths: &[PathBuf],
) -> Option<String> {
    if launches_browser(command) {
        return Some(BROWSER.into());
    }
    if let Some(root) = protected_in(output) {
        let credential = sandbox::CREDENTIAL_RELATIVE
            .iter()
            .any(|relative| root.ends_with(relative));
        return Some(if credential {
            format!(
                "{} holds the user's keys or tokens, which the sandbox never opens and no grant \
                 adds. If the task needs a command that signs in with them, such as ssh or git \
                 push, rerun it unchanged once with outside_sandbox: true. The user reviews that run.",
                root.display()
            )
        } else {
            format!(
                "{} holds browser sessions, keychains or passwords. Medha never opens it: do not \
                 retry, request it, or run the command outside the sandbox. Tell the user if the \
                 task needs it.",
                root.display()
            )
        });
    }
    if local_socket_refused(output) {
        return Some(
            "Medha's sandbox closes local sockets such as a container daemon's, and no grant \
             opens them. If the task needs this command, rerun it unchanged once with \
             outside_sandbox: true. The user reviews that run."
                .into(),
        );
    }
    // The shared temp root itself: a grant would open every app's files. Folders inside it are ordinary.
    let shared_temp = ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"];
    if denied_paths.iter().any(|path| {
        shared_temp
            .iter()
            .any(|temp| path == std::path::Path::new(temp))
    }) {
        return Some(
            "The shared temp directory is closed in Medha's sandbox; do not request it. Put \
             throwaway files in the scratch folder named in your Environment, or use mktemp \
             or $TMPDIR inside the command, then rerun."
                .into(),
        );
    }
    if !denied_paths.is_empty() {
        return Some(
            "Medha's sandbox blocked the directories in denied_paths. Do not try variations. \
             Rerun this command unchanged once with those directories in write_paths \
             (read_paths if it only reads). The user reviews that run."
                .into(),
        );
    }
    // After a cd the refused folder is unknown; the same work with workdir lets it be named and granted.
    if sandbox::changes_folder(command) && sandbox_refused(output) {
        return Some(
            "Medha's sandbox refused part of this command, but it changes folder with cd, so \
             Medha cannot tell which folder was refused. Run it again with workdir set to that \
             folder instead of cd; a refusal then names the folder, and adding it to write_paths \
             (read_paths if it only reads) lets the user approve it."
                .into(),
        );
    }
    sandbox_refused(output).then(|| {
        "Medha's sandbox blocked this command and no narrower grant applies. Do not try \
         variations or workarounds; they hit the same sandbox. If the task needs this \
         command, rerun it unchanged once with outside_sandbox: true. The user reviews that run."
            .into()
    })
}

/// Matched on whole roots, since protected paths contain spaces.
fn protected_in(output: &str) -> Option<PathBuf> {
    let output = output.to_lowercase();
    sandbox::protected_paths()
        .into_iter()
        .find(|root| output.contains(&root.to_string_lossy().to_lowercase()))
}

/// A daemon client names its Unix socket and fails the same way however the network is set.
pub(crate) fn local_socket_refused(output: &str) -> bool {
    output.lines().map(str::to_ascii_lowercase).any(|line| {
        line.contains("unix")
            && (line.contains("permission denied") || line.contains("operation not permitted"))
    })
}

/// Seatbelt refuses with EPERM, Landlock with EACCES; macOS EACCES is the file's own mode.
fn sandbox_refused(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    output.contains("operation not permitted")
        || output.contains("blocked by sandbox")
        || (!cfg!(target_os = "macos") && output.contains("permission denied"))
}

#[cfg(test)]
#[path = "shell_hints_tests.rs"]
mod tests;
