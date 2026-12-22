//! `cargo xtask deploy`: installs a usbkvm binary (and the systemd units) on the Pi, restarts
//! the daemon once, then checks that the host is sending frames again.
//!
//! ```text
//! cargo xtask deploy [--rollback] [--no-restart] [--web] [HOST]
//! ```
//!
//! - default: builds target/pi/usbkvm from this checkout (`cargo xtask build-pi`) and installs
//!   it; with USBKVM_BIN set, installs that file instead.
//! - `--rollback`: reinstalls the build the last deploy replaced, which every deploy saves
//!   on the Pi as /usr/local/lib/usbkvm/usbkvm.prev, with the usbkvm.service it ran under
//!   (usbkvm.prev.service).
//! - `--no-restart`: installs without touching the USB; the new build starts at the next
//!   service start. Restarting the host then needs no re-plug: the host reboot wedges the
//!   Pi's USB controller and usbkvm-recover.timer reboots the Pi into the new build.
//! - `--web`: publishes only the web UI (target/web, built first) to /usr/share/usbkvm/www,
//!   without a restart: refused unless the running daemon serves that directory and was
//!   built against the same API types (`cargo xtask api-hash` against `usbkvm --version`).
//!
//! After a binary deploy the daemon serves the web UI it embeds: the deploy leaves www.next
//! pointing at an empty release, which the service switches in when it starts, so the web UI
//! always matches the daemon. A rollback brings back the web UI the previous build ran with.
//!
//! The checks use the agent API; with a password set (web UI Settings) set USBKVM_PASSWORD.
//! HOST defaults to `$PI_HOSTNAME.local` (`usbkvm.local`); the ssh user is USBKVM_SSH_USER, else
//! PI_USER, else ssh's own choice. USBKVM_ARGS gives the daemon extra options through a drop-in
//! (`sd::local_dropin`; without it the drop-in is removed). All of them can go in the
//! git-ignored `.env` (see `.env.example`).
//!
//! The new build must pass `usbkvm --self-test` on the Pi first (a build that uses an
//! instruction the Pi lacks dies there, not in the service). Then the daemon restarts in place
//! (`systemctl reload`, which runs `usbkvm --reload`, see `crates/usbkvm/src/usb/reload.rs`)
//! when the running build and the new one hand over in the same version and the unit still
//! starts the daemon the way it was started: the USB device stays plugged in, and the web UI
//! switches once the new process has taken over. Otherwise the reload fails, changing nothing,
//! and the service restarts, which re-plugs the USB device. Rapid re-plugs hung Windows (8 in
//! 7 minutes on 2026-11-24); five restarts 4 to 41 minutes apart in one
//! Windows boot worked (2026-11-26). So that restart waits until 5 minutes have passed since
//! the previous re-plug (FORCE=1 does not wait), and it never retries the USB on failure.
//!
//! The parts that run on the Pi are `sh` scripts (below), sent over ssh's stdin with the
//! password in their first line, so it never shows on a command line.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Res, repo, web};

const SAVED: &str = "/usr/local/lib/usbkvm/usbkvm.prev";
const WEB_ROOT: &str = "/usr/share/usbkvm";
/// Where the uploads wait for the install, in the ssh user's home (`stage` in
/// REMOTE_INSTALL).
const STAGE: &str = ".usbkvm-deploy";
/// The files of `systemd/` that `prepare-sd` and every binary deploy install.
pub const UNITS: [&str; 6] =
    ["usbkvm.service", "usbkvm-recover.service", "usbkvm-recover.timer", "usbkvm-cpufreq.service", "usbkvm-watchdog.conf", "usbkvm-sysctl.conf"];

/// The Pi side's `api URL [curl options]`: calls the daemon on localhost with the password
/// in curl's config on stdin, also off the command line. It follows the daemon's redirect to
/// HTTPS (`--https-redirect`, with the password: same host) and accepts its self-signed
/// certificate.
const API_FUNCTION: &str = r#"api() {
	u=$1
	shift
	{ [ -z "$password" ] || printf 'user = "x:%s"\n' "$(printf '%s' "$password" | sed 's/[\\"]/\\&/g')"; } |
		curl -K - -s -k --location-trusted --max-time 5 "$@" "http://localhost$u"
}
"#;

/// `--web`: the version and command line of the service's daemon (a `usbkvm --replay` may run
/// next to it).
const REMOTE_RUNNING: &str = r#"p=$(systemctl show -P MainPID usbkvm) && [ "$p" -gt 0 ] && sudo /proc/$p/exe --version && tr "\0" " " < /proc/$p/cmdline"#;

/// `--web`: switches www to the uploaded release, if the API answers. Arguments: web root,
/// release.
const REMOTE_WEB: &str = r#"set -eu
root=$1
release=$2
cd "$root"
# The check after the switch needs the API: find out first, and change nothing on a 401.
if [ "$(api /kvm/info -o /dev/null -w '%{http_code}' || true)" = 401 ]; then
	sudo rm -rf "web/$release"
	echo "the API asks for a password: export USBKVM_PASSWORD (nothing published)" >&2
	exit 2
fi
sudo ln -sfn "web/$release" www.tmp
sudo mv -T www.tmp www
# Keep the release in use, the one before it and the one saved for --rollback.
keep=" $(readlink www) $(cat /usr/local/lib/usbkvm/usbkvm.prev.www 2>/dev/null || true) "
for d in $(ls -1dt web/* | tail -n +3); do
	case "$keep" in *" $d "*) ;; *) sudo rm -rf "$d" ;; esac
done
served=$(api /kvm/viewer_bg.wasm | sha256sum | cut -c1-64)
local=$(sha256sum "web/$release/kvm/viewer_bg.wasm" | cut -c1-64)
if [ "$served" = "$local" ]; then
	echo "web UI $release published; open pages pick it up on reload"
else
	echo "web UI $release is in place but the server returns another viewer_bg.wasm (with a password set, export USBKVM_PASSWORD)" >&2
	exit 2
fi
"#;

/// A binary deploy (or rollback) on the Pi. Arguments: rollback, saved path, restart, web
/// root, force (1: restart without waiting for the re-plug gate).
const REMOTE_INSTALL: &str = r#"set -eu
rollback=$1
saved=$2
restart=$3
web_root=$4
force=$5
# What this deploy uploaded (STAGE, in the ssh user's home, mode 700: not a /tmp path
# other users can write to first).
stage=$HOME/.usbkvm-deploy
# The check after the restart needs the API: find out now, before anything changes (a
# restart is a USB re-plug). A daemon that does not answer at all is fine here.
if [ "$restart" = 1 ] && [ "$(api /kvm/info -o /dev/null -w '%{http_code}' || true)" = 401 ]; then
	rm -rf "$stage"
	echo "the API asks for a password: export USBKVM_PASSWORD (nothing installed)" >&2
	exit 2
fi
# A binary that cannot even start (wrong architecture, missing library) would
# leave the host with a crash-looping device: check it before the restart.
"$stage"/usbkvm --version > /dev/null 2>&1 || "$stage"/usbkvm --help > /dev/null 2>&1 || {
	echo "the uploaded usbkvm does not run on the Pi; nothing installed" >&2
	exit 1
}
# Every instruction the WebRTC cryptography uses, on this CPU: a build that dies here with
# SIGILL never reaches the service. (The saved build of a rollback ran here before.)
if [ "$rollback" = 0 ]; then
	if ! test_output=$("$stage"/usbkvm --self-test 2>&1); then
		echo "the uploaded usbkvm fails its self-test on the Pi; nothing installed:" >&2
		echo "$test_output" >&2
		exit 1
	fi
	release=
else
	# The repository's unit may pass options the older build rejects: only its own unit.
	[ -f "$saved.service" ] || {
		echo "no unit saved with the previous build ($saved.service); nothing installed" >&2
		exit 1
	}
	cp "$saved.service" "$stage"/usbkvm.service
	# With the drop-in of this machine's options it ran with (none: no drop-in).
	[ ! -f "$saved.local.conf" ] || cp "$saved.local.conf" "$stage"/local.conf
	release=$(cat "$saved.www" 2>/dev/null | sed 's|^web/||' || true)
fi
pid=$(systemctl show -P MainPID usbkvm 2>/dev/null || echo 0)
# Keep the build this deploy replaces for --rollback: the one running, with the unit it was
# started with (ExecStartPre copies it to /run/usbkvm.service, and the drop-in of this
# machine's options to /run/usbkvm.local.conf; other drop-ins stay where they are)
# and the web UI it serves (www; www.next belongs to a build installed but not started yet).
# Without a running daemon, the installed build and unit. Not when the same build is
# deployed again, which would lose the real previous one. The unit goes with the build: a
# newer unit can pass options an older build rejects.
current=/usr/bin/usbkvm
current_unit=$(systemctl show -P FragmentPath usbkvm 2>/dev/null || true)
current_local=/etc/systemd/system/usbkvm.service.d/local.conf
if [ "${pid:-0}" -gt 0 ]; then
	current=/proc/$pid/exe
	invocation=$(systemctl show -P InvocationID usbkvm 2>/dev/null || true)
	if [ -n "$invocation" ] && [ "$(sudo cat /run/usbkvm.invocation 2>/dev/null)" = "$invocation" ]; then
		current_unit=/run/usbkvm.service
		# A build from before that copy runs a unit without $USBKVM_ARGS: no drop-in.
		current_local=/nonexistent
		[ "$(sudo cat /run/usbkvm.local.invocation 2>/dev/null)" != "$invocation" ] || current_local=/run/usbkvm.local.conf
	else
		# No copy of this start (a unit from before them, or a start with unit edits not
		# loaded): the unit it runs with is not known, so the saved pair stays.
		current_unit=
	fi
fi
if [ "$rollback" = 0 ] && [ -n "$current_unit" ] && sudo test -x "$current" && ! sudo cmp -s "$stage"/usbkvm "$current"; then
	sudo install -d "$(dirname "$saved")"
	sudo cp "$current" "$saved"
	# A unit saved with an older build must not stay next to this one.
	sudo rm -f "$saved.service"
	if [ -f "$current_unit" ]; then
		sudo cp "$current_unit" "$saved.service"
	fi
	sudo rm -f "$saved.local.conf"
	[ ! -f "$current_local" ] || sudo cp "$current_local" "$saved.local.conf"
	sudo rm -f "$saved.www"
	cur=$(readlink "$web_root/www" 2>/dev/null || true)
	[ -z "$cur" ] || echo "$cur" | sudo tee "$saved.www" > /dev/null
	echo "saved the running build ($(sudo stat -L -c %s "$current") bytes) as $saved"
fi
# The web UI that goes with this build, switched in by the service when it starts: the one
# published with --web that a rolled-back build served, else the one the build embeds (an
# empty release: the daemon serves its own copy of what is not there).
[ -n "$release" ] && [ -d "$web_root/web/$release" ] || release=embedded
sudo mkdir -p "$web_root/web/$release"
sudo ln -sfn "web/$release" "$web_root/www.tmp"
sudo mv -T "$web_root/www.tmp" "$web_root/www.next"
# Releases nothing points to any more.
keep=" $(readlink "$web_root/www" 2>/dev/null || true) web/$release $(cat "$saved.www" 2>/dev/null || true) "
for d in "$web_root"/web/*; do
	case "$keep" in *" web/${d##*/} "*) ;; *) sudo rm -rf "$d" ;; esac
done
sudo install -m755 "$stage"/usbkvm /usr/bin/usbkvm.new
sudo mv /usr/bin/usbkvm.new /usr/bin/usbkvm
sudo install -m644 "$stage"/usbkvm.service "$stage"/usbkvm-recover.service "$stage"/usbkvm-recover.timer "$stage"/usbkvm-cpufreq.service /etc/systemd/system/
sudo install -D -m644 "$stage"/usbkvm-watchdog.conf /etc/systemd/system.conf.d/usbkvm-watchdog.conf
sudo install -D -m644 "$stage"/usbkvm-sysctl.conf /etc/sysctl.d/99-usbkvm.conf
# Its name before, which Raspberry Pi OS's 98-rpi.conf overrode.
sudo rm -f /etc/sysctl.d/90-usbkvm.conf
sudo sysctl -q -p /etc/sysctl.d/99-usbkvm.conf || true
# This machine's extra daemon options (USBKVM_ARGS; on a rollback, the ones saved with that
# build), or none.
if [ -f "$stage"/local.conf ]; then
	sudo install -D -m644 "$stage"/local.conf /etc/systemd/system/usbkvm.service.d/local.conf
else
	sudo rm -f /etc/systemd/system/usbkvm.service.d/local.conf
fi
# An old hand-made drop-in replaced the unit's whole ExecStart (to add --statistics),
# hiding every option added to the unit since.
sudo rm -f /etc/systemd/system/usbkvm.service.d/statistics.conf
sudo rmdir /etc/systemd/system/usbkvm.service.d 2>/dev/null || true
rm -rf "$stage"
# Arms the hardware watchdog now; restarts no service.
sudo systemctl daemon-reexec
sudo systemctl daemon-reload
sudo systemctl enable -q usbkvm usbkvm-recover.timer usbkvm-cpufreq
sudo systemctl start usbkvm-recover.timer usbkvm-cpufreq
# Nothing uses Bluetooth (config.txt turns it off with disable-bt from the next boot).
sudo systemctl disable -q --now bluetooth 2>/dev/null || true
if [ "$restart" = 0 ]; then
	echo "installed; it starts with the next service start (restart the host: usbkvm-recover reboots the Pi)"
	exit 0
fi
# Whether process $1 runs the build installed now.
runs_installed() {
	[ "${1:-0}" -gt 0 ] && [ "$(sudo readlink /proc/"$1"/exe)" = /usr/bin/usbkvm ] && sudo cmp -s /proc/"$1"/exe /usr/bin/usbkvm
}
# A restart of the service is a re-plug: once 5 minutes have passed since the last one
# (FORCE=1 does not wait), also when the service was not running. The last re-plug: the
# marker (this tool's restarts, the daemon's own recovery) or the Pi's boot, read now.
restart_service() {
	while :; do
		# A crash while this waited already started the installed build, a re-plug by itself.
		now=$(systemctl show -P MainPID usbkvm)
		if [ "$now" != "${pid:-0}" ] && runs_installed "$now"; then
			sudo touch /run/usbkvm-deployed
			echo "the service started the installed build by itself; not restarting it again" >&2
			return 0
		fi
		# Decided and done under the lock the daemon's own recovery re-plug takes, so the two
		# never re-plug one right after the other.
		replug_wait=$(sudo flock /run/usbkvm-replug.lock sh -c '
			ago=$(cut -d. -f1 /proc/uptime)
			if [ -e /run/usbkvm-deployed ]; then
				since=$(( $(date +%s) - $(stat -c %Y /run/usbkvm-deployed) ))
				[ "$since" -ge "$ago" ] || ago=$since
			fi
			wait=$(( 300 - ago ))
			[ "$1" = 0 ] || wait=0
			if [ "$wait" -le 0 ]; then
				touch /run/usbkvm-deployed
				systemctl restart usbkvm >&2 || true
			fi
			echo "$wait"' sh "$force")
		[ "$replug_wait" -gt 0 ] || return 0
		echo "waiting $replug_wait s: the device was re-plugged less than 5 minutes ago" >&2
		sleep "$replug_wait"
	done
}
if [ "${pid:-0}" -gt 0 ]; then
	# `usbkvm --reload` (the unit's ExecReload) restarts in place when the running build and
	# this one hand over in the same version and the unit still starts the daemon the way it
	# was started; it waits for the new process and switches the web UI. When it cannot, it
	# fails and changes nothing: then the service restarts (a re-plug, once allowed).
	# Success only when the new process said it took over (a unit that sends SIGUSR2 itself,
	# as a rolled-back one may, returns at once whatever happens) and runs the installed build.
	sudo rm -f /run/usbkvm.restart
	if sudo systemctl reload usbkvm && [ "$(sudo cat /run/usbkvm.restart 2>/dev/null)" = "taken over $pid" ] && runs_installed "$pid"; then
		echo "restarted in place; the USB device stayed plugged in"
	else
		now=$(systemctl show -P MainPID usbkvm)
		if [ "$now" != "$pid" ] && runs_installed "$now"; then
			sudo touch /run/usbkvm-deployed
			echo "the daemon restarted instead of in place: the USB device was re-plugged" >&2
			sudo journalctl -u usbkvm -n 5 -o cat --no-pager >&2 || true
		else
			echo "no restart in place; restarting the service instead:" >&2
			sudo journalctl -u usbkvm -n 3 -o cat --no-pager >&2 || true
			restart_service
		fi
	fi
else
	restart_service
fi
# A start of the service attaches the device again, but a build from before this mark of a
# disconnect from the web UI does not remove it, and usbkvm-recover then ignores a wedged
# controller. One newer than the start is true: a restart in place keeps USB disconnected.
[ /run/usbkvm.detached -nt /run/usbkvm.invocation ] || sudo rm -f /run/usbkvm.detached
# Whatever happened above, the service must now run the installed build.
running=$(systemctl show -P MainPID usbkvm)
if ! runs_installed "$running"; then
	echo "the service does not run the installed build (MainPID $running; journalctl -u usbkvm)" >&2
	exit 2
fi
# The host takes the display again: the agent API's view of the DisplayLink function.
for i in $(seq 1 20); do
	sleep 3
	info=$(api /api/agent/v1/info -w '\n%{http_code}' || true)
	case "$info" in
	*'"display_enabled":true'*) echo "host enabled the display after $((i * 3)) s"; exit 0 ;;
	*401) echo "the API asks for a password: export USBKVM_PASSWORD (the service is running)" >&2; exit 2 ;;
	esac
done
echo "the host did not take the display within 60 s; not touching the USB again" >&2
exit 2
"#;

/// The arguments of REMOTE_INSTALL.
fn install_args(rollback: bool, restart: bool, force: bool) -> String {
    format!("{} {SAVED} {} {WEB_ROOT} {}", rollback as u8, restart as u8, force as u8)
}

/// What the Pi's `sh` reads for `script`: a first line that sets $password, quoted for sh,
/// then `api` and the script.
fn remote_input(script: &str, password: &str) -> String {
    format!("password='{}'\n{API_FUNCTION}{script}", password.replace('\'', "'\\''"))
}

struct Target {
    destination: String,
    password: String,
}

impl Target {
    fn ssh(&self) -> Command {
        let mut command = Command::new("ssh");
        command.args(["-o", "BatchMode=yes", &self.destination]);
        command
    }

    /// The output of a command on the Pi; None when it fails.
    fn output(&self, remote: &str) -> Res<Option<String>> {
        let output = self.ssh().arg(remote).stderr(Stdio::inherit()).output().map_err(|e| format!("ssh: {e}"))?;
        Ok(output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }

    fn succeeds(&self, remote: &str) -> Res<bool> {
        Ok(self.ssh().arg(remote).status().map_err(|e| format!("ssh: {e}"))?.success())
    }

    fn copy(&self, files: &[PathBuf], remote: &str) -> Res<()> {
        let status = Command::new("scp").arg("-q").args(files).arg(format!("{}:{remote}", self.destination)).status().map_err(|e| format!("scp: {e}"))?;
        if status.success() { Ok(()) } else { Err("scp failed".into()) }
    }

    /// Runs `script` on the Pi with `sh -s ARGS`, after the password and `api` lines; exits
    /// with its status when it fails.
    fn script(&self, script: &str, args: &str) -> Res<()> {
        let mut child = self.ssh().arg(format!("sh -s {args}")).stdin(Stdio::piped()).spawn().map_err(|e| format!("ssh: {e}"))?;
        child.stdin.take().expect("stdin").write_all(remote_input(script, &self.password).as_bytes()).map_err(|e| format!("ssh: {e}"))?;
        let status = child.wait().map_err(|e| format!("ssh: {e}"))?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(())
    }

    /// Uploads target/web (built now) as a new release directory on the Pi; returns its name.
    fn upload_web(&self, root: &Path) -> Res<String> {
        web::build("", None)?;
        let stamp = Command::new("date").arg("+%Y%m%d%H%M%S").output().map_err(|e| format!("date: {e}"))?;
        let head = Command::new("git").arg("-C").arg(root).args(["rev-parse", "--short", "HEAD"]).output().map_err(|e| format!("git: {e}"))?;
        let release = format!("{}-{}", String::from_utf8_lossy(&stamp.stdout).trim(), String::from_utf8_lossy(&head.stdout).trim());
        let mut tar = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["--no-xattrs", "-C"])
            .arg(root.join("target/web"))
            .args(["-czf", "-", "."])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("tar: {e}"))?;
        let upload = self
            .ssh()
            .arg(format!("sudo mkdir -p {WEB_ROOT}/web/{release} && sudo tar --no-same-owner -xzf - -C {WEB_ROOT}/web/{release}"))
            .stdin(tar.stdout.take().expect("tar output"))
            .status()
            .map_err(|e| format!("ssh: {e}"))?;
        if !tar.wait().map_err(|e| format!("tar: {e}"))?.success() || !upload.success() {
            return Err("uploading the web UI failed".into());
        }
        Ok(release)
    }
}

/// Brings the Pi's config.txt to what `prepare-sd` writes (`sd::boot_config`); it takes
/// effect at the next boot, so nothing is re-plugged now.
fn boot_config(target: &Target) -> Res<()> {
    const CONFIG: &str = "/boot/firmware/config.txt";
    let Some(config) = target.output(&format!("cat {CONFIG}"))? else {
        eprintln!("{CONFIG} not readable; boot settings left as they are");
        return Ok(());
    };
    let wanted = crate::sd::boot_config(&config);
    if wanted == config {
        return Ok(());
    }
    let mut child = target
        .ssh()
        .arg(format!("sudo tee {CONFIG}.new > /dev/null && sudo mv {CONFIG}.new {CONFIG} && sync"))
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    child.stdin.take().expect("stdin").write_all(wanted.as_bytes()).map_err(|e| format!("ssh: {e}"))?;
    if !child.wait().map_err(|e| format!("ssh: {e}"))?.success() {
        return Err(format!("writing {CONFIG} failed"));
    }
    println!("{CONFIG} updated; it takes effect at the next boot of the Pi");
    Ok(())
}

pub fn run(args: &[String]) -> Res<()> {
    let (mut rollback, mut restart, mut web_only) = (false, true, false);
    let mut host = None;
    for arg in args {
        match arg.as_str() {
            "--rollback" => rollback = true,
            "--no-restart" => restart = false,
            "--web" => web_only = true,
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}: cargo xtask deploy [--rollback] [--no-restart] [--web] [HOST]")),
            name => host = Some(name.to_owned()),
        }
    }
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let host = host.unwrap_or_else(|| format!("{}.local", var("PI_HOSTNAME").as_deref().unwrap_or("usbkvm")));
    // Without a user, ssh picks one (~/.ssh/config, else the local user name).
    let destination = match var("USBKVM_SSH_USER").or_else(|| var("PI_USER")) {
        Some(user) => format!("{user}@{host}"),
        None => host,
    };
    let root = repo();
    let target = Target { destination, password: std::env::var("USBKVM_PASSWORD").unwrap_or_default() };

    if web_only {
        let running = target.output(REMOTE_RUNNING)?.ok_or("usbkvm is not running on the Pi")?;
        if !running.contains(&format!("--web-dir {WEB_ROOT}/www")) {
            return Err(format!("The running daemon serves its embedded web UI; it reads {WEB_ROOT}/www from its next start (deploy the binary)."));
        }
        let running_api = running.lines().find_map(|l| l.strip_prefix("usbkvm ").and_then(|l| l.rsplit_once(" api ")).map(|(_, h)| h.trim().to_owned()));
        let local_api = usbkvm_api::SOURCE_HASH;
        if running_api.as_deref() != Some(local_api) {
            return Err(format!(
                "The web UI is built against other API types ({local_api}) than the running daemon ({}): deploy the binary.",
                running_api.as_deref().unwrap_or("unknown")
            ));
        }
        if target.succeeds(&format!("test -L {WEB_ROOT}/www.next"))? {
            return Err(format!("A binary deploy is pending ({WEB_ROOT}/www.next): its web UI starts with it."));
        }
        let release = target.upload_web(&root)?;
        return target.script(REMOTE_WEB, &format!("{WEB_ROOT} {release}"));
    }

    // FORCE=1: a service restart does not wait for the re-plug gate (read on the Pi when it
    // restarts, see REMOTE_INSTALL).
    let force = std::env::var("FORCE").as_deref() == Ok("1");

    // Built from this checkout before the Pi is touched, so a deploy never installs a stale
    // target/pi/usbkvm; USBKVM_BIN installs that file instead.
    let binary = match std::env::var_os("USBKVM_BIN") {
        _ if rollback => None,
        Some(binary) => {
            let binary = PathBuf::from(binary);
            if !binary.is_file() {
                return Err(format!("USBKVM_BIN: {} not found", binary.display()));
            }
            Some(binary)
        }
        None => {
            crate::pi::run(&[])?;
            Some(root.join("target/pi/usbkvm"))
        }
    };

    boot_config(&target)?;
    let mut units: Vec<PathBuf> = UNITS.iter().map(|u| root.join("systemd").join(u)).collect();
    // A rollback restores the drop-in saved with that build instead (REMOTE_INSTALL).
    if let Some(conf) = if rollback { None } else { crate::sd::local_dropin()? } {
        let path = root.join("target/local.conf");
        std::fs::create_dir_all(root.join("target")).map_err(|e| format!("target: {e}"))?;
        std::fs::write(&path, conf).map_err(|e| format!("{}: {e}", path.display()))?;
        units.push(path);
    }
    if !target.succeeds(&format!("rm -rf {STAGE} && mkdir -m 700 {STAGE}"))? {
        return Err(format!("could not create ~/{STAGE} on the Pi"));
    }
    if let Some(binary) = binary {
        // The binary goes to STAGE/usbkvm whatever its name (USBKVM_BIN).
        target.copy(&[binary], &format!("{STAGE}/usbkvm"))?;
        target.copy(&units, &format!("{STAGE}/"))?;
    } else {
        target.copy(&units, &format!("{STAGE}/"))?;
        if !target.succeeds(&format!("test -x {SAVED}"))? {
            return Err(format!("No previous build saved on the Pi ({SAVED})."));
        }
        if !target.succeeds(&format!("cp {SAVED} {STAGE}/usbkvm"))? {
            return Err("copying the saved build failed".into());
        }
    }
    target.script(REMOTE_INSTALL, &install_args(rollback, restart, force))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With every character that sh or curl's configuration could take as its own.
    const PASSWORD: &str = r#"it's $1 "x" \"#;

    /// Runs `steps` in a new container that stands in for the Pi (`deploy/fake_pi.sh`).
    fn on_the_pi(steps: &str) {
        let file = |name: &str, content: &str| format!("cat > {name} <<'END OF {name}'\n{content}END OF {name}\n");
        let script = format!(
            "UNITS='{}'\n{}{}{}\n{steps}",
            UNITS.join(" "),
            include_str!("deploy/fake_pi.sh"),
            file("/install.sh", &remote_input(REMOTE_INSTALL, PASSWORD)),
            file("/web.sh", &remote_input(REMOTE_WEB, PASSWORD)),
        );
        let output = Command::new("docker").args(["run", "--rm", "--network", "none", "rust:1-bookworm", "sh", "-c", &script]).output().expect("docker");
        assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }

    fn deploy(restart: bool, force: bool) -> String {
        format!("stage /fake/new\nsh -s {} < /install.sh", install_args(false, restart, force))
    }

    fn rollback() -> String {
        format!("stage $saved\nsh -s {} < /install.sh", install_args(true, true, true))
    }

    fn publish(release: &str) -> String {
        format!("upload_web {release} {release}\nsh -s {WEB_ROOT} {release} < /web.sh")
    }

    #[test]
    #[ignore = "needs Docker"]
    fn first_deploy_and_its_rollback() {
        on_the_pi(&format!(
            r#"{}
            expect "build new, unit new, web UI embedded, starts 2"
            grep -F 'user = "x:it'"'"'s $1 \"x\" \\"' /fake/curl-config
            touch /run/usbkvm.detached
            {}
            expect "build old, unit old, web UI embedded, starts 3"
            test ! -e /run/usbkvm.detached"#,
            deploy(true, true),
            rollback()
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn restart_in_place() {
        on_the_pi(&format!(
            r#"{}
            touch /fake/in-place
            touch -d "1 hour ago" /run/usbkvm.invocation
            touch /run/usbkvm.detached
            {}
            expect "build new, unit new, web UI embedded, starts 1"
            test -e /run/usbkvm.detached"#,
            publish("published"),
            deploy(true, false)
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn rollback_brings_back_the_published_web_ui() {
        on_the_pi(&format!(
            r#"{}
            expect "build old, unit old, web UI published, starts 1"
            {}
            expect "build new, unit new, web UI embedded, starts 2"
            {}
            expect "build old, unit old, web UI published, starts 3""#,
            publish("published"),
            deploy(true, true),
            rollback()
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn rollback_of_a_pending_deploy() {
        on_the_pi(&format!(
            r#"{}
            {}
            expect "build old, unit new, web UI published, starts 1"
            {}
            expect "build old, unit old, web UI published, starts 2""#,
            publish("published"),
            deploy(false, false),
            rollback()
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn a_restart_waits_for_the_gate() {
        on_the_pi(&format!(
            r#"touch /run/usbkvm-deployed
            echo 'cp /fake/starts /fake/starts-while-waiting
                touch -d "5 minutes ago" /run/usbkvm-deployed' > /fake/while-waiting
            {}
            test "$(wc -l < /fake/starts-while-waiting)" = 1
            expect "build new, unit new, web UI embedded, starts 2""#,
            deploy(true, false)
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn a_crash_while_waiting_is_the_only_restart() {
        on_the_pi(&format!(
            r#"touch /run/usbkvm-deployed /run/usbkvm.detached
            echo 'kill "$(cat /fake/pid)"
                systemctl start usbkvm
                touch -d "5 minutes ago" /run/usbkvm-deployed' > /fake/while-waiting
            {}
            expect "build new, unit new, web UI embedded, starts 2"
            test "$(stat -c %Y /run/usbkvm-deployed)" -gt "$(date -d '1 minute ago' +%s)"
            test ! -e /run/usbkvm.detached"#,
            deploy(true, false)
        ));
    }

    #[test]
    #[ignore = "needs Docker"]
    fn web_deploy_next_to_a_replay() {
        on_the_pi(&format!(
            r#"/usr/bin/usbkvm --replay recording &
            until [ "$(pidof usbkvm | wc -w)" = 2 ]; do /usr/bin/sleep 0.01; done
            running=$(sh -c '{REMOTE_RUNNING}')
            [ "$running" = "$(printf 'old\n/usr/bin/usbkvm --attach --web-dir {WEB_ROOT}/www ')" ]
            {}
            expect "build old, unit old, web UI published, starts 1""#,
            publish("published")
        ));
    }
}
