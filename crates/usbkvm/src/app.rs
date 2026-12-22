//! Shared server state and the hooks the gadget reports to.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::agent::layout::KeyboardLayout;
use crate::api_types::{AgentsStateResponse, Event, KeyboardLedsResponse, UsbStateResponse};
use crate::assets::Assets;
use crate::backend::*;
use crate::events::EventBus;
use crate::hid::HidController;
use crate::logger;
use crate::recording::Recorder;
use crate::settings::EncoderSettings;

/// Largest screen the device model accepts.
pub const MAX_SCREEN_WIDTH: i32 = 1920;
pub const MAX_SCREEN_HEIGHT: i32 = 1080;

/// Bytes of [`App::freeze`]: keyboard LEDs and whether agents are paused.
pub const KEPT_LEN: usize = 2;

/// Server settings taken from the command line.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// JPEG settings for clients that do not ask for their own.
    pub default_encoder: EncoderSettings,
    /// `--h264 on`; the stream also needs the hardware encoder.
    pub h264_enabled: bool,
    /// `--https-redirect`: the port of the first TLS listener.
    pub redirect_https_port: Option<u16>,
    pub web_dir: Option<PathBuf>,
    /// `--allow-replug`.
    pub allow_replug: bool,
    /// `--keyboard-layout` (checked when parsed).
    pub keyboard_layout: String,
    /// `--password-file`.
    pub password_file: Option<PathBuf>,
    /// `--nmcli`.
    pub nmcli: Option<PathBuf>,
    /// `--setup-ap` (with `--nmcli`).
    pub setup_ap: Option<crate::wifi::SetupAp>,
    /// The host names requests may name (`Host`), lowercase: the machine's own name, that
    /// name with `.local`, `localhost` and `--allow-host`. IP addresses always pass.
    pub host_names: Vec<String>,
}

pub struct App {
    pub config: Config,
    pub screen: Arc<dyn Screen>,
    pub video: Arc<dyn Video>,
    pub usb: Arc<dyn Usb>,
    pub stats: Arc<dyn StatisticsSource>,
    pub hid: HidController,
    pub keyboard_layout: KeyboardLayout,
    /// Random per start: agent frame numbers are only comparable within one instance.
    pub instance: String,
    pub events: EventBus,
    pub assets: Assets,
    /// Last keyboard LED output report from the host.
    leds: AtomicU8,
    /// Attached state last published on the event bus (starts as "not attached").
    usb_attached: Mutex<bool>,
    /// Agent action batches run one at a time so their input does not interleave.
    pub agent_lock: Arc<tokio::sync::Mutex<()>>,
    /// Paused from the web UI, and the running batch.
    agents: Mutex<AgentsStateResponse>,
    /// One agent capture at a time; the encode holds it even when the request is dropped.
    pub capture_lock: Arc<tokio::sync::Mutex<()>>,
    pub auth: crate::auth::Auth,
    /// For work the USB threads (not async) start, like the release after a resume.
    runtime: Option<tokio::runtime::Handle>,
    pub wifi: Option<Arc<crate::wifi::Wifi>>,
}

/// The parts of a [`Platform`] the HTTP server uses.
pub struct Parts {
    pub screen: Arc<dyn Screen>,
    pub video: Arc<dyn Video>,
    pub hid: Arc<dyn HidDevice>,
    pub usb: Arc<dyn Usb>,
    pub stats: Arc<dyn StatisticsSource>,
}

impl App {
    pub fn new(config: Config, parts: Parts) -> Arc<App> {
        let keyboard_layout = KeyboardLayout::load(
            &Assets::embedded(),
            if config.keyboard_layout.is_empty() { crate::agent::layout::DEFAULT_LAYOUT } else { &config.keyboard_layout },
        )
        .expect("the keyboard layout is checked when the options are parsed");
        let auth = crate::auth::Auth::load(config.password_file.clone());
        let wifi = config.nmcli.clone().map(|nmcli| Arc::new(crate::wifi::Wifi::new(nmcli, config.setup_ap.clone())));
        let runtime = tokio::runtime::Handle::try_current().ok();
        if let (Some(wifi), Some(runtime)) = (&wifi, &runtime)
            && wifi.setup_ap().is_some()
        {
            runtime.spawn(wifi.clone().supervise());
        }
        Arc::new(App {
            hid: HidController::new(parts.hid, parts.usb.clone(), parts.screen.clone(), config.allow_replug),
            keyboard_layout,
            instance: uuid::Uuid::new_v4().simple().to_string()[..12].to_owned(),
            config,
            screen: parts.screen,
            video: parts.video,
            usb: parts.usb,
            stats: parts.stats,
            events: EventBus::new(),
            assets: Assets::embedded(),
            leds: AtomicU8::new(0),
            usb_attached: Mutex::new(false),
            agent_lock: Arc::new(tokio::sync::Mutex::new(())),
            agents: Mutex::new(AgentsStateResponse { paused: false, active: false, summary: None }),
            capture_lock: Arc::new(tokio::sync::Mutex::new(())),
            auth,
            wifi,
            runtime,
        })
    }

    /// Waits at most 500 ms until what the decoder received is published.
    pub async fn flush_frame(&self) {
        let _ = tokio::time::timeout(Duration::from_millis(500), self.screen.flush()).await;
    }

    pub fn leds(&self) -> u8 {
        self.leds.load(Ordering::Relaxed)
    }

    pub fn agents_state(&self) -> AgentsStateResponse {
        self.agents.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// For a restart in place: the keyboard LEDs (the host sees no re-plug, so it does not
    /// send them again) and whether agents are paused. No pause is accepted while the guard
    /// is held, so none is lost.
    pub fn freeze(&self) -> (MutexGuard<'_, AgentsStateResponse>, [u8; KEPT_LEN]) {
        let agents = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        let kept = [self.leds(), agents.paused as u8];
        (agents, kept)
    }

    /// Takes over what [`Self::freeze`] returned in the previous process.
    pub fn thaw(&self, kept: [u8; KEPT_LEN]) {
        self.leds.store(kept[0], Ordering::Relaxed);
        self.agents.lock().unwrap_or_else(|e| e.into_inner()).paused = kept[1] != 0;
    }

    /// Updates the agent state and publishes an `agents/state` event when it changed.
    pub fn update_agents_state(&self, update: impl FnOnce(&mut AgentsStateResponse)) {
        let mut agents = self.agents.lock().unwrap_or_else(|e| e.into_inner());
        let before = agents.clone();
        update(&mut agents);
        if *agents != before {
            let event = Event::AgentsState(agents.clone());
            drop(agents);
            self.events.publish(event);
        }
    }

    /// The USB state for `/kvm/usb/state` and the `usb/state` event.
    pub fn usb_state_response(&self, attached: bool) -> UsbStateResponse {
        UsbStateResponse { attached, absolute_mouse: self.hid.absolute_mouse_active() }
    }

    /// Publishes a `usb/state` event (after a mouse function switch).
    pub fn publish_usb_state(&self) {
        // Under the lock, so a hooks event cannot publish in between with another state.
        let attached = self.usb_attached.lock().unwrap_or_else(|e| e.into_inner());
        self.events.publish(Event::UsbState(self.usb_state_response(*attached)));
    }

    /// `H264Available`.
    pub fn h264_available(&self) -> bool {
        self.config.h264_enabled && self.video.h264_available()
    }

    pub fn statistics(&self) -> Statistics {
        self.stats.snapshot()
    }
}

/// What the gadget calls back into: USB state changes, keyboard LEDs and the stream
/// recorder.
#[derive(Clone)]
pub struct Hooks {
    app: Arc<App>,
    recorder: Option<Arc<Recorder>>,
}

impl Hooks {
    pub fn new(app: Arc<App>, recorder: Option<Arc<Recorder>>) -> Self {
        Self { app, recorder }
    }

    /// Call on every FunctionFS state change with the UDC state read then; publishes a
    /// `usb/state` event when the attached state changed.
    pub fn usb_state(&self, state: UdcState) {
        // Configured again (after a suspend or a bus reset, say): release what a report that
        // did not get through may have left pressed.
        if state == UdcState::Configured
            && let Some(runtime) = &self.app.runtime
        {
            let app = self.app.clone();
            runtime.spawn(async move { app.hid.release_if_stale().await });
        }
        let attached = state.is_attached();
        let mut last = self.app.usb_attached.lock().unwrap();
        if *last != attached {
            *last = attached;
            // Published under the lock, in the order the states happened.
            self.app.events.publish(Event::UsbState(self.app.usb_state_response(attached)));
        }
    }

    /// Call with each LED output report read from the keyboard function.
    pub fn keyboard_leds(&self, report: u8) {
        logger::debug(|| format!("Got keyboard LEDs report: {report:#04x}"));
        // Only changes: a host sending the same report over and over must not flood the
        // web UI's event queues.
        if self.app.leds.swap(report, Ordering::Relaxed) != report {
            self.app.events.publish(Event::KeyboardLeds(KeyboardLedsResponse::from_report(report)));
        }
    }

    /// Call with each bulk transfer as received (before decoding); a no-op unless
    /// `USBKVM_DL_RECORD` is set.
    pub fn record(&self, transfer: &[u8]) {
        if let Some(recorder) = &self.recorder {
            recorder.record(transfer);
        }
    }

    /// A capture (`USBKVM_DL_RECORD`) is being written.
    pub fn recording(&self) -> bool {
        self.recorder.is_some()
    }

    pub fn app(&self) -> &Arc<App> {
        &self.app
    }
}
