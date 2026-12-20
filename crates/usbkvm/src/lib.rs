//! UsbKVM daemon: command line, startup order, HTTP(S) server, `/kvm/*` API, agent API,
//! web assets, statistics, recording and replay. See "usbkvm" in `ARCHITECTURE.md`.

pub mod agent;
/// The `/kvm/*` and agent API types, shared with the web UI.
pub use usbkvm_api as api_types;
pub mod app;
pub mod assets;
pub mod auth;
pub mod backend;
pub mod cli;
pub mod content;
pub mod events;
pub mod fake;
pub mod hid;
pub mod http;
pub mod logger;
pub mod mirror;
pub mod pipeline;
pub mod recording;
pub mod replay;
pub mod settings;
pub mod tls;
#[cfg(target_os = "linux")]
pub mod usb;
pub mod webrtc;
pub mod wifi;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

use crate::app::{App, Config, Hooks, Parts};
use crate::backend::{Platform, StopToken};
use crate::cli::{OnOff, Options};
use crate::recording::Recorder;

/// The platform for the command line: the replay source with `--replay`, otherwise the USB
/// gadget (`usbg`, `displaylink` and `video`; Linux only).
pub fn create_platform(options: &Options) -> Result<Platform> {
    if let Some(path) = &options.replay {
        return replay::platform(path, options);
    }
    #[cfg(target_os = "linux")]
    return usb::platform(options);
    #[cfg(not(target_os = "linux"))]
    {
        let _udc = options.udc_name()?;
        anyhow::bail!("The USB gadget needs Linux; use --replay <recording> to run the server")
    }
}

/// Held for reading while a child process (nmcli, iw) is spawned, and for writing by a
/// restart in place from the moment the USB files stop being closed on exec: no child gets
/// them (one that kept ep0 open would keep the function alive after the daemon exits).
pub static SPAWN_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Entry point of the `usbkvm` binary.
pub fn main() -> ExitCode {
    // First, while this is the only thread: what a restart in place handed over, and the
    // signals blocked (every thread inherits the mask; see `signals`).
    #[cfg(target_os = "linux")]
    {
        usb::restart::take_from_env();
        signals::block();
    }
    logger::install_log_bridge();

    let options = match Options::try_parse() {
        Ok(o) => o,
        Err(e) => {
            let _ = e.print();
            return match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => ExitCode::SUCCESS,
                _ => ExitCode::from(1),
            };
        }
    };
    if options.self_test {
        #[cfg(target_os = "linux")]
        let restart = format!(" restart-in-place={}", usb::restart::FORMAT);
        #[cfg(not(target_os = "linux"))]
        let restart = "";
        return match webrtc::crypto::self_test() {
            Ok(()) => {
                println!("usbkvm self-test passed: webrtc{restart}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("usbkvm self-test failed: {e}");
                ExitCode::from(1)
            }
        };
    }
    if options.reload.is_some() || options.record_start {
        let name = if options.reload.is_some() { "--reload" } else { "--record-start" };
        #[cfg(target_os = "linux")]
        let result = match options.reload {
            Some(pid) => usb::reload::run(pid),
            None => usb::reload::record_start(),
        };
        #[cfg(not(target_os = "linux"))]
        let result: Result<String, String> = Err("no restart in place here: it needs the Linux USB gadget".to_owned());
        return match result {
            Ok(message) => {
                println!("usbkvm {name}: {message}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("usbkvm {name}: {e}");
                ExitCode::from(1)
            }
        };
    }
    // After the self-test, which must not truncate a capture in progress.
    let recorder = match Recorder::from_env() {
        Ok(r) => r,
        Err(e) => {
            logger::error(&format!("Cannot record the DisplayLink stream: {e}"));
            return ExitCode::from(1);
        }
    };
    if options.debug {
        logger::set_debug(true);
    }
    if options.statistics {
        logger::set_statistics(true);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            logger::error(&e.to_string());
            return ExitCode::from(1);
        }
    };
    let result = runtime.block_on(run(options, recorder.clone()));
    if let Some(recorder) = &recorder {
        recorder.finish();
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            logger::error(&format!("{e:#}"));
            ExitCode::from(1)
        }
    }
}

/// SIGUSR1 toggles debug logging without a restart (a restart makes the host see the
/// device unplugged). SIGUSR2 (`systemctl reload usbkvm`) restarts in place, which the host
/// does not see (Linux, USB gadget only).
fn spawn_signal_handlers(usb_gadget: bool) {
    #[cfg(target_os = "linux")]
    signals::spawn(usb_gadget);
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = usb_gadget;
        tokio::spawn(async {
            use tokio::signal::unix::{SignalKind, signal};
            let Ok(mut usr1) = signal(SignalKind::user_defined1()) else {
                return;
            };
            while usr1.recv().await.is_some() {
                let on = logger::toggle_debug();
                println!("Debug logging {}", if on { "on" } else { "off" });
            }
        });
    }
    #[cfg(not(unix))]
    let _ = usb_gadget;
}

async fn shutdown_signal() {
    #[cfg(target_os = "linux")]
    signals::SHUTDOWN.notified().await;
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// Linux: the daemon's signals (SIGTERM, SIGINT, SIGUSR1, SIGUSR2), taken on one thread.
/// `main` blocks them first thing, so every thread has them blocked, and so does the next
/// process of a restart in place (execve keeps the exec'ing thread's mask and the pending
/// signals). The thread waits until one is pending, then takes it holding
/// `usb::restart::HANDOVER`, which a restart in place holds from its last check through the
/// exec: a signal sent meanwhile is left for the next process instead of being lost.
#[cfg(target_os = "linux")]
mod signals {
    use std::sync::LazyLock;

    use crate::{logger, usb};

    /// Notified on SIGTERM or SIGINT.
    pub static SHUTDOWN: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

    fn set() -> libc::sigset_t {
        // SAFETY: a signal set on the stack, initialised by sigemptyset.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGUSR1, libc::SIGUSR2] {
                libc::sigaddset(&mut set, signal);
            }
            set
        }
    }

    /// Blocks them on this thread (and the threads it starts from now on).
    pub fn block() {
        // SAFETY: a valid signal set.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set(), std::ptr::null_mut()) };
    }

    /// Starts the signal thread (once).
    pub fn spawn(usb_gadget: bool) {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            // SAFETY: a valid signal set; the descriptor is owned by the thread below.
            let fd = unsafe { libc::signalfd(-1, &set(), libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
            if fd < 0 {
                logger::error_with("No signal handling", &std::io::Error::last_os_error());
                return;
            }
            let spawned = std::thread::Builder::new().name("Signals".into()).spawn(move || {
                loop {
                    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    // SAFETY: one valid pollfd.
                    if unsafe { libc::poll(&mut poll, 1, -1) } <= 0 {
                        continue;
                    }
                    let _handover = usb::restart::HANDOVER.lock().unwrap_or_else(|e| e.into_inner());
                    // SAFETY: zeroed is a valid signalfd_siginfo.
                    let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
                    let size = std::mem::size_of::<libc::signalfd_siginfo>();
                    // SAFETY: reads one signalfd_siginfo into `info`.
                    if unsafe { libc::read(fd, (&mut info as *mut libc::signalfd_siginfo).cast(), size) } != size as isize {
                        continue;
                    }
                    match info.ssi_signo as i32 {
                        libc::SIGUSR1 => {
                            let on = logger::toggle_debug();
                            println!("Debug logging {}", if on { "on" } else { "off" });
                        }
                        libc::SIGUSR2 if usb_gadget => usb::restart::request(),
                        libc::SIGUSR2 => println!("SIGUSR2 ignored: no USB gadget to restart in place"),
                        _ => {
                            usb::restart::stopping();
                            SHUTDOWN.notify_one();
                        }
                    }
                }
            });
            if let Err(e) = spawned {
                logger::error_with("No signal handling", &e);
            }
        });
    }
}

/// Runs the daemon until SIGTERM or SIGINT.
pub async fn run(options: Options, recorder: Option<Arc<Recorder>>) -> Result<()> {
    run_until(options, recorder, shutdown_signal()).await
}

/// [`run`] until `shutdown` completes (or the control loop ends).
pub async fn run_until(options: Options, recorder: Option<Arc<Recorder>>, shutdown: impl std::future::Future<Output = ()>) -> Result<()> {
    let mut platform = create_platform(&options)?;
    spawn_signal_handlers(options.replay.is_none());

    let cert = tls::load_certificate(options.cert.as_deref(), options.cert_key.as_deref(), options.auto_create_cert)?;
    let app = App::new(
        config_from(&options),
        Parts {
            screen: platform.screen.clone(),
            video: platform.video.clone(),
            hid: platform.hid.clone(),
            usb: platform.usb.clone(),
            stats: platform.stats.clone(),
        },
    );

    let listeners = http::server::bind(&options.listen, cert.as_ref())?;
    for l in &listeners {
        logger::debug(|| format!("Listening on {}{}", l.local_addr, if l.tls.is_some() { " (TLS)" } else { "" }));
    }

    platform.gadget.configure().context("Cannot configure the USB gadget")?;

    if logger::statistics_enabled() {
        let stats_app = app.clone();
        logger::spawn_statistics_logger(move || stats_app.statistics());
    }

    let stop = StopToken::new();
    let loops = platform.gadget.start(Hooks::new(app.clone(), recorder))?;
    // Requests only now: after a restart in place, the HID reports the host holds and the
    // screen are restored first (the listeners queue connections meanwhile).
    http::server::serve(listeners, http::router(app.clone()));
    tokio::spawn(mirror::supervise(app.clone(), mirror::Timing::default()));

    let receive = loops.receive;
    let receive_stop = stop.clone();
    std::thread::Builder::new().name("gadget loop".into()).spawn(move || {
        // Exit instead of carrying on without a receive loop: the device would stay attached
        // with nobody reading the bulk endpoint, which freezes the host's display driver.
        // Exiting closes the FunctionFS files and detaches it. A panic counts too (release
        // builds abort on panic anyway; this covers debug builds).
        let stopped = receive_stop.clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| receive(receive_stop))) {
            Ok(Ok(())) if stopped.is_stopped() => {}
            Ok(Ok(())) => {
                eprintln!("USB receive loop ended");
                std::process::abort();
            }
            Ok(Err(e)) => {
                logger::error(&format!("{e:?}"));
                eprintln!("USB receive loop failed: {e}");
                std::process::abort();
            }
            Err(_) => {
                eprintln!("USB receive loop panicked");
                std::process::abort();
            }
        }
    })?;

    // After a restart in place the gadget stays as the previous process left it: bound, or
    // unbound by ExecStop when systemd is stopping the service.
    #[cfg(target_os = "linux")]
    let resumed = usb::restart::resumed();
    #[cfg(not(target_os = "linux"))]
    let resumed = false;
    if options.attach && !resumed {
        let usb = app.usb.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            logger::debug(|| "Attaching to UDC".to_owned());
            if let Err(e) = tokio::task::spawn_blocking(move || usb.bind()).await.unwrap() {
                logger::error_with("Attach failed", &e);
            }
        });
    }

    let control_stop = stop.clone();
    let mut control = tokio::task::spawn_blocking(move || (loops.control)(control_stop));
    let result = tokio::select! {
        r = &mut control => r.context("control loop panicked")?,
        _ = shutdown => {
            stop.stop();
            match tokio::time::timeout(Duration::from_secs(3), control).await {
                Ok(r) => r.context("control loop panicked")?,
                Err(_) => Ok(()),
            }
        }
    };
    stop.stop();
    result
}

/// Starts only the HTTP server (no gadget) on parsed options, for tests and tools.
/// Returns the app and the bound addresses, in `--listen` order.
pub async fn start_server(options: &Options, parts: Parts) -> Result<(Arc<App>, Vec<std::net::SocketAddr>)> {
    let cert = tls::load_certificate(options.cert.as_deref(), options.cert_key.as_deref(), options.auto_create_cert)?;
    let app = App::new(config_from(options), parts);
    let listeners = http::server::bind(&options.listen, cert.as_ref())?;
    let addrs = listeners.iter().map(|l| l.local_addr).collect();
    http::server::serve(listeners, http::router(app.clone()));
    Ok((app, addrs))
}

fn config_from(options: &Options) -> Config {
    Config {
        default_encoder: options.encoder_settings(),
        h264_enabled: options.h264 == OnOff::On,
        redirect_https_port: if options.https_redirect { options.https_port() } else { None },
        web_dir: options.web_dir.as_ref().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())),
        allow_replug: options.allow_replug,
        keyboard_layout: options.keyboard_layout.clone(),
        password_file: options.password_file.clone(),
        nmcli: options.nmcli.clone(),
        setup_ap: options.setup_ap.clone().map(|ssid| crate::wifi::SetupAp { ssid, password: options.setup_ap_password.clone().unwrap_or_default() }),
        host_names: host_names(&tls::host_name(), &options.allow_host),
    }
}

/// The names of [`Config::host_names`] for a machine called `host`.
fn host_names(host: &str, extra: &[String]) -> Vec<String> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let mut names = vec!["localhost".to_owned()];
    if !host.is_empty() {
        names.push(format!("{host}.local"));
        names.push(host);
    }
    names.extend(extra.iter().map(|n| n.trim().trim_end_matches('.').to_ascii_lowercase()).filter(|n| !n.is_empty()));
    names
}

/// Parses a command line (without the program name) like the binary does.
pub fn parse_options(args: &[&str]) -> Result<Options, clap::Error> {
    Options::try_parse_from(std::iter::once("usbkvm").chain(args.iter().copied()))
}
