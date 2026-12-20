//! `usbkvm --reload <pid>`: the unit's ExecReload (`systemctl reload usbkvm`, also what
//! `cargo xtask deploy` uses). It runs the installed build, which is the one the daemon `<pid>`
//! would exec, and restarts that daemon in place only when that is safe:
//! - both builds hand over in the same version ([`FORMAT`], from the running build's
//!   `--self-test`);
//! - the next start would launch the daemon as the running one was launched: the files of the
//!   unit (and drop-ins) the daemon started with, which `usbkvm --record-start` (an
//!   `ExecStartPre`) saved in [`STARTED_UNIT`] for this start's invocation, give the same
//!   process lines ([`launch_lines`]) as the files on disk, which systemd has loaded (no
//!   daemon-reload pending), the service manager's environment (`systemctl show-environment`,
//!   which every start of the service gets) is the same, and neither an `EnvironmentFile` nor
//!   `PassEnvironment` is involved (what they bring can change without the unit);
//!
//! then it sends SIGUSR2 and waits for the daemon's [`STATUS`]: `taken over <pid>` from the
//! new process, or why it skipped. On success it switches the web UI to the one installed with
//! the build (`<web-dir>.next`, which `ExecStartPre` switches on a start). Any refusal fails
//! the reload and changes nothing: restart the service instead (a USB re-plug).

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use clap::Parser;

use super::restart::{FORMAT, REQUEST, STATUS};

/// The unit's files (path and content, in systemd's order) and the service manager's
/// environment the running daemon started with ([`Started`], JSON).
pub const STARTED_UNIT: &str = "/run/usbkvm.unit";

/// What a start of the service took from systemd besides the command line.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
struct Started {
    files: Vec<(String, String)>,
    manager_environment: String,
}

impl Started {
    fn now() -> Result<Self, String> {
        Ok(Self { files: unit_files()?, manager_environment: systemctl(&["show-environment"])? })
    }
}

/// The unit file alone as the running daemon started with it (`cargo xtask deploy` saves it
/// for --rollback, with [`STARTED_LOCAL`]; other drop-ins stay where they are).
pub const STARTED_FRAGMENT: &str = "/run/usbkvm.service";

/// The drop-in of the machine's own options (`usbkvm.service.d/local.conf`) as the running
/// daemon started with it, absent when it had none (`cargo xtask deploy` saves it with
/// [`STARTED_FRAGMENT`]). It belongs to the invocation in [`STARTED_LOCAL_INVOCATION`]: a
/// build from before it leaves an old copy behind.
pub const STARTED_LOCAL: &str = "/run/usbkvm.local.conf";
pub const STARTED_LOCAL_INVOCATION: &str = "/run/usbkvm.local.invocation";

/// The systemd invocation those copies belong to (written last): copies left by another
/// start (one whose unit did not record them) do not count.
pub const STARTED_INVOCATION: &str = "/run/usbkvm.invocation";

/// How long the daemon may take: its own wait for a pause (25 s), the exec and the restore.
const WAIT: Duration = Duration::from_secs(40);

/// `[Service]` directives that only tell systemd how to start, stop, reload and restart the
/// service, not how the daemon process runs: they may change across a restart in place. Every
/// other line (the command line, the environment, the sandbox, the limits, any directive added
/// later, and anything systemd would not read as a directive) must stay as it was.
const MANAGEMENT: &[&str] = &[
    "ExecCondition",
    "ExecStartPre",
    "ExecStartPost",
    "ExecReload",
    "ExecStop",
    "ExecStopPost",
    "Restart",
    "RestartSec",
    "RestartSteps",
    "RestartMaxDelaySec",
    "RestartMode",
    "RestartPreventExitStatus",
    "RestartForceExitStatus",
    "SuccessExitStatus",
    "TimeoutSec",
    "TimeoutStartSec",
    "TimeoutStopSec",
    "TimeoutAbortSec",
    "TimeoutStartFailureMode",
    "TimeoutStopFailureMode",
];

/// systemd's WHITESPACE.
const WHITESPACE: &[char] = &[' ', '\t', '\n', '\r'];

/// The lines of one unit file that shape the daemon process, read the way systemd v257's
/// `config_parse` reads a file: a line whose first non-blank character is `#` or `;` is
/// dropped; the first line of the file that starts with a byte order mark loses it (the
/// first one only); a line ending in an unescaped backslash continues with the next one (the
/// backslash becoming a space); each logical line is stripped of blanks. Section headers set
/// the section; `[Unit]` and `[Install]` lines and the [`MANAGEMENT`] directives of
/// `[Service]` are left out, and every other line is kept with its section (`[section]` and
/// the line), a directive as `key=value` with the blanks around both dropped, anything else as
/// it is. A file with a carriage return or a NUL byte (which systemd also takes as line ends)
/// is kept whole instead: the same bytes are read the same way, whatever the parser.
pub fn launch_lines(file: &str) -> Vec<String> {
    if file.contains(['\r', '\0']) {
        return vec![format!("unparsed file: {file:?}")];
    }
    let mut logical = Vec::new();
    let mut continuation: Option<String> = None;
    let mut bom_seen = false;
    for line in file.lines() {
        if line.trim_start_matches(WHITESPACE).starts_with(['#', ';']) {
            continue;
        }
        let mut l = line;
        if !bom_seen && let Some(rest) = line.strip_prefix('\u{feff}') {
            l = rest;
            bom_seen = true;
        }
        let mut p = match continuation.take() {
            Some(mut c) => {
                c.push_str(l);
                c
            }
            None => l.to_owned(),
        };
        let mut escaped = false;
        for c in p.chars() {
            escaped = !escaped && c == '\\';
        }
        if escaped {
            p.pop();
            p.push(' ');
            continuation = Some(p);
            continue;
        }
        logical.push(p);
    }
    logical.extend(continuation);

    let mut section: Option<String> = None;
    let mut lines = Vec::new();
    for line in &logical {
        let line = line.trim_matches(WHITESPACE);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            section = Some(line[1..line.len() - 1].to_owned());
            continue;
        }
        if matches!(section.as_deref(), Some("Unit" | "Install")) {
            continue;
        }
        let in_section = section.as_deref().map_or_else(String::new, |s| format!("[{s}]"));
        match line.split_once('=') {
            Some((key, value)) => {
                let key = key.trim_matches(WHITESPACE);
                if section.as_deref() == Some("Service") && MANAGEMENT.contains(&key) {
                    continue;
                }
                lines.push(format!("{in_section}{key}={}", value.trim_matches(WHITESPACE)));
            }
            None => lines.push(format!("{in_section}{line}")),
        }
    }
    lines
}

/// The process lines of a unit's files, in order.
fn launch(files: &[(String, String)]) -> Vec<String> {
    files.iter().flat_map(|(_, content)| launch_lines(content)).collect()
}

/// The unit's files on disk, in systemd's order: the unit file, then its drop-ins.
fn unit_files() -> Result<Vec<(String, String)>, String> {
    let mut paths = vec![systemctl(&["show", "-P", "FragmentPath", "usbkvm"])?.trim().to_owned()];
    paths.extend(systemctl(&["show", "-P", "DropInPaths", "usbkvm"])?.split_whitespace().map(str::to_owned));
    paths
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(|path| match std::fs::read_to_string(&path) {
            Ok(content) => Ok((path, content)),
            Err(e) => Err(format!("cannot read {path}: {e}")),
        })
        .collect()
}

/// `usbkvm --record-start` (an `ExecStartPre`): saves the unit's files and the manager's
/// environment as this start uses them ([`STARTED_UNIT`], [`STARTED_FRAGMENT`]) and then this
/// start's invocation
/// ([`STARTED_INVOCATION`]). Nothing is certified while a unit change waits for a
/// daemon-reload: the files on disk are then not what systemd starts the daemon with.
pub fn record_start() -> Result<String, String> {
    let _ = std::fs::remove_file(STARTED_INVOCATION);
    if systemctl(&["show", "-P", "NeedDaemonReload", "usbkvm"])?.trim() != "no" {
        return Err("a unit change waits for a daemon-reload: this start is not recorded (no restart in place until the next start)".into());
    }
    let started = Started::now()?;
    let invocation = std::env::var("INVOCATION_ID").map_err(|_| "no INVOCATION_ID (run it from the unit)".to_owned())?;
    let json = serde_json::to_string(&started).map_err(|e| e.to_string())?;
    std::fs::write(STARTED_UNIT, json).map_err(|e| format!("{STARTED_UNIT}: {e}"))?;
    let fragment = started.files.first().map(|(_, c)| c.as_str()).unwrap_or_default();
    std::fs::write(STARTED_FRAGMENT, fragment).map_err(|e| format!("{STARTED_FRAGMENT}: {e}"))?;
    match started.files.iter().find(|(path, _)| path.ends_with("/usbkvm.service.d/local.conf")) {
        Some((_, local)) => std::fs::write(STARTED_LOCAL, local).map_err(|e| format!("{STARTED_LOCAL}: {e}"))?,
        None => match std::fs::remove_file(STARTED_LOCAL) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{STARTED_LOCAL}: {e}")),
            _ => {}
        },
    }
    std::fs::write(STARTED_LOCAL_INVOCATION, format!("{invocation}\n")).map_err(|e| format!("{STARTED_LOCAL_INVOCATION}: {e}"))?;
    std::fs::write(STARTED_INVOCATION, format!("{invocation}\n")).map_err(|e| format!("{STARTED_INVOCATION}: {e}"))?;
    Ok(format!("recorded the unit of start {invocation}"))
}

/// Restarts the daemon `pid` in place; the message says what happened.
pub fn run(pid: u32) -> Result<String, String> {
    let restart = "restart the service instead";
    let exe = format!("/proc/{pid}/exe");
    let output = Command::new(&exe).arg("--self-test").output().map_err(|e| format!("cannot run the running build ({exe}): {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let running = text.split_whitespace().find_map(|w| w.strip_prefix("restart-in-place=")).map(str::to_owned);
    if running.as_deref() != Some(FORMAT.to_string().as_str()) {
        return Err(format!("the running build hands over in version {}, this one in {FORMAT}: {restart}", running.as_deref().unwrap_or("none")));
    }

    let invocation = systemctl(&["show", "-P", "InvocationID", "usbkvm"])?;
    let started: Started = std::fs::read_to_string(STARTED_INVOCATION)
        .ok()
        .filter(|i| !i.trim().is_empty() && i.trim() == invocation.trim())
        .and_then(|_| std::fs::read_to_string(STARTED_UNIT).ok())
        .and_then(|json| serde_json::from_str(&json).ok())
        .ok_or_else(|| format!("how the running daemon was started is not known ({STARTED_UNIT} of this start): {restart}"))?;
    if systemctl(&["show", "-P", "NeedDaemonReload", "usbkvm"])?.trim() != "no" {
        return Err(format!("the unit changed on disk and is not loaded (systemctl daemon-reload): {restart}"));
    }
    let now = Started::now()?;
    if now.manager_environment != started.manager_environment {
        return Err(format!("the service manager's environment changed (systemctl set-environment): {restart}"));
    }
    // Variables passed from systemd's own environment, which nothing here can see change.
    if !systemctl(&["show", "-P", "PassEnvironment", "usbkvm"])?.trim().is_empty() {
        return Err(format!("the unit passes on systemd's own environment (PassEnvironment), which can change unseen: {restart}"));
    }
    let (was, will) = (launch(&started.files), launch(&now.files));
    // Also systemd's own reading of the loaded unit, whatever the text looks like.
    let environment_files = systemctl(&["show", "-P", "EnvironmentFiles", "usbkvm"])?;
    if !environment_files.trim().is_empty() || was.iter().chain(&will).any(|l| l.starts_with("EnvironmentFile=")) {
        return Err(format!("the unit reads an EnvironmentFile, which can change without it: {restart}"));
    }
    if was != will {
        return Err(format!("the unit starts the daemon differently now: {restart}"));
    }

    let _ = std::fs::remove_file(STATUS);
    // The daemon acts on SIGUSR2 only with this request naming it.
    std::fs::write(REQUEST, pid.to_string()).map_err(|e| format!("cannot write {REQUEST}: {e}"))?;
    // SAFETY: kill with a signal number.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR2) } != 0 {
        return Err(format!("cannot signal the daemon: {}", std::io::Error::last_os_error()));
    }
    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(200));
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return Err("the daemon exited during the restart (systemd starts it again: a USB re-plug)".into());
        }
        match std::fs::read_to_string(STATUS) {
            Ok(status) if status.trim() == format!("taken over {pid}") => break,
            Ok(status) if status.starts_with("skipped") => return Err(format!("the daemon {}", status.trim())),
            _ => {}
        }
        if start.elapsed() > WAIT {
            return Err(format!("the daemon did not restart in place within {} s", WAIT.as_secs()));
        }
    }

    // The web UI installed with this build, next to the one the daemon serves (its
    // --web-dir, read as the daemon read it).
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let args: Vec<String> = cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let web_dir = crate::cli::Options::try_parse_from(&args).ok().and_then(|o| o.web_dir);
    if let Some(root) = web_dir {
        let next = format!("{}.next", root.display());
        if std::fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink()) {
            std::fs::rename(&next, &root).map_err(|e| format!("restarted in place, but the web UI was not switched ({next}): {e}"))?;
        }
    }
    Ok("restarted in place; the USB device stayed plugged in".into())
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("systemctl").args(args).output().map_err(|e| format!("systemctl: {e}"))?;
    if !output.status.success() {
        return Err(format!("systemctl {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_lines_but_management_are_kept() {
        let unit = "[Unit]\nDescription=UsbKVM\n[Service]\nExecStartPre=-/bin/true\nExecStart=/usr/bin/usbkvm --attach\nExecReload=/usr/bin/usbkvm --reload $MAINPID\nEnvironment=A=1\nPassEnvironment=USBKVM_DL_RECORD\nRestart=always\nLimitCORE=0\n[Install]\nWantedBy=multi-user.target\n";
        assert_eq!(
            launch_lines(unit),
            ["[Service]ExecStart=/usr/bin/usbkvm --attach", "[Service]Environment=A=1", "[Service]PassEnvironment=USBKVM_DL_RECORD", "[Service]LimitCORE=0"]
        );
    }

    #[test]
    fn blanks_continuations_and_comments() {
        let unit = "[Service]\nEnvironmentFile = /etc/default/usbkvm\nExecStart=/usr/bin/usbkvm \\\n  --attach\n; ExecStart=/commented\nEnvironmentFile \\\n# a comment inside\n= /etc/other\n";
        assert_eq!(
            launch_lines(unit),
            ["[Service]EnvironmentFile=/etc/default/usbkvm", "[Service]ExecStart=/usr/bin/usbkvm    --attach", "[Service]EnvironmentFile=/etc/other"]
        );
        // Two backslashes are an escaped one: the line ends there.
        let unit = "[Service]\nEnvironment=A=x\\\\\nEnvironmentFile=/etc/default/usbkvm\n";
        assert_eq!(launch_lines(unit), ["[Service]Environment=A=x\\\\", "[Service]EnvironmentFile=/etc/default/usbkvm"]);
    }

    #[test]
    fn one_byte_order_mark_per_file() {
        // Before the only section header.
        let unit = "\u{feff}[Service]\nEnvironmentFile=/etc/default/usbkvm\n";
        assert_eq!(launch_lines(unit), ["[Service]EnvironmentFile=/etc/default/usbkvm"]);
        // On a later line: the first one that starts a line.
        let unit = "[Service]\n\u{feff}EnvironmentFile=/etc/default/usbkvm\n";
        assert_eq!(launch_lines(unit), ["[Service]EnvironmentFile=/etc/default/usbkvm"]);
        // A second one stays part of its line, which then differs from the plain one.
        let twice = "\u{feff}[Service]\n\u{feff}Environment=A=1\n";
        let once = "\u{feff}[Service]\nEnvironment=A=1\n";
        assert_ne!(launch_lines(twice), launch_lines(once));
        // Comments are dropped before: a comment after a byte order mark is not one, and its
        // backslash joins the header to it, so the assignment is outside any section.
        let with_bom = "\u{feff}# Path C:\\\n[Service]\nEnvironment=MODE=new\n";
        let without = "# Path C:\\\n[Service]\nEnvironment=MODE=new\n";
        assert_eq!(launch_lines(with_bom), ["# Path C: [Service]", "Environment=MODE=new"]);
        assert_eq!(launch_lines(without), ["[Service]Environment=MODE=new"]);
    }

    #[test]
    fn files_are_read_one_by_one() {
        let files = vec![
            ("/a.service".to_owned(), "\u{feff}[Service]\nExecStart=/x\n".to_owned()),
            ("/b.conf".to_owned(), "\u{feff}[Service]\nEnvironment=A=1\n".to_owned()),
        ];
        assert_eq!(launch(&files), ["[Service]ExecStart=/x", "[Service]Environment=A=1"]);
    }

    #[test]
    fn the_section_counts() {
        let service = "[Service]\nEnvironment=MODE=new\n";
        let disabled = "[X-Disabled]\nEnvironment=MODE=new\n";
        assert_ne!(launch_lines(service), launch_lines(disabled));
    }

    #[test]
    fn other_line_ends_keep_the_file_whole() {
        let unit = "[Service]\n# note\rEnvironment=MODE=new\n";
        let other = "[Service]\n# note\rEnvironment=MODE=old\n";
        assert_eq!(launch_lines(unit), launch_lines(unit));
        assert_ne!(launch_lines(unit), launch_lines(other));
        assert_ne!(launch_lines(unit), launch_lines("[Service]\n"));
    }
}
