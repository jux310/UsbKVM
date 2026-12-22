//! The Pi's saved Wi-Fi networks, through NetworkManager's `nmcli` (`--nmcli`): list, scan,
//! add (name and password; the Pi joins it when it is in range and no other network is
//! connected) and remove. Removing the connected network answers first and forgets it a
//! moment later (the request most likely came over it); the Pi then joins another saved
//! network or, with `--setup-ap`, starts its setup network. Without `--setup-ap`, the only
//! saved network cannot be removed while connected, since nothing would reach the Pi.
//!
//! With `--setup-ap`, a supervisor starts an access point (the Pi's own setup network) when
//! no saved network has been connected for a minute. It runs on its own interface
//! ([`AP_INTERFACE`], added with `iw`) next to the station's, on the channel of the
//! strongest network in range, so a network added from the setup page is tried while the
//! setup network stays on: the page shows the result, the Pi keeps the network when it
//! joins (and turns the setup network off shortly after) and forgets it otherwise. The chip
//! has one channel for both, so before a try the access point moves to the network's
//! channel when it differs (its clients reconnect). Where the second interface cannot be
//! added, the access point takes the station's interface and goes off during a try. While
//! nobody uses the access point, the saved networks are tried again every few minutes.
//! Its DNS answers every name with the Pi, so phones open the setup page as a captive
//! portal.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::api_types::{WifiJoined, WifiNetwork, WifiNetworksResponse, WifiVisible};

const TIMEOUT: Duration = Duration::from_secs(20);

/// NetworkManager's name for the access point's connection, left out of the saved networks.
pub const AP_CONNECTION: &str = "usbkvm-setup";
/// The Pi's address on its access point (clients get 10.42.0.x).
pub const AP_ADDRESS: &str = "10.42.0.1";
/// The access point's own interface, next to the station's.
pub const AP_INTERFACE: &str = "uap0";
/// The access point's channel when no network is in range.
const DEFAULT_CHANNEL: u32 = 6;
/// Per-interface IPv4 settings (`forwarding`).
const IP_CONF: &str = "/proc/sys/net/ipv4/conf";
/// NetworkManager's dnsmasq for shared connections (the access point's DHCP and DNS) reads
/// this file.
const AP_DNS_FILE: &str = "/etc/NetworkManager/dnsmasq-shared.d/usbkvm.conf";

/// `--setup-ap` and `--setup-ap-password` (empty: an open network).
#[derive(Clone, Debug, Default)]
pub struct SetupAp {
    pub ssid: String,
    pub password: String,
}

/// How the supervisor paces itself.
#[derive(Clone, Debug)]
pub struct Timing {
    /// Between checks of the Wi-Fi device.
    pub check: Duration,
    /// Without a connection this long, the access point starts.
    pub grace: Duration,
    /// With the access point on and unused this long, the saved networks are tried again.
    pub retry: Duration,
    /// How long a join may take.
    pub join: Duration,
    /// Before the access point goes down (the answer to the add reaches the browser) and
    /// before scanning after it went down.
    pub settle: Duration,
    /// After a network added on the access point is joined, the access point stays on this
    /// long, so the setup page shows where the Pi went.
    pub linger: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            check: Duration::from_secs(10),
            grace: Duration::from_secs(60),
            retry: Duration::from_secs(180),
            join: Duration::from_secs(45),
            settle: Duration::from_secs(3),
            linger: Duration::from_secs(10),
        }
    }
}

pub struct Wifi {
    nmcli: PathBuf,
    /// `iw`, to add [`AP_INTERFACE`]; without it the access point takes the station's
    /// interface.
    iw: Option<PathBuf>,
    /// One change at a time, so two adds cannot both pass the duplicate check, and no
    /// change while the supervisor switches between the access point and a network.
    lock: tokio::sync::Mutex<()>,
    ap: Option<SetupAp>,
    timing: Timing,
    /// Where the access point's DNS answers go ([`AP_DNS_FILE`]).
    dns_file: Option<PathBuf>,
    /// Holds `<interface>/forwarding` ([`IP_CONF`]).
    ip_conf: PathBuf,
    /// The access point is on.
    ap_on: AtomicBool,
    /// The access point's interface and channel while it is on.
    ap_link: Mutex<Option<(String, u32)>>,
    /// The connection of a network added while the access point was on, to try next.
    pending: Mutex<Option<String>>,
    /// The saved connections of the same name that `pending` replaces once it is joined
    /// (kept until then: a wrong password must not cost the one that worked).
    replacing: Mutex<Vec<String>>,
    /// What the setup page shows about the last network added on the access point.
    setup: Mutex<SetupStatus>,
    /// The last scan, strongest first.
    seen: Mutex<Vec<Seen>>,
    wake: tokio::sync::Notify,
}

#[derive(Clone, Debug, Default)]
struct SetupStatus {
    joining: Option<String>,
    joined: Option<WifiJoined>,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct Seen {
    ssid: String,
    signal: u8,
    secured: bool,
    channel: u32,
}

#[derive(Debug)]
pub enum WifiError {
    /// The request cannot be done (bad name or password, saved already, connected).
    Refused(String),
    /// `nmcli` failed or could not run.
    Failed(String),
}

impl std::fmt::Display for WifiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WifiError::Refused(m) | WifiError::Failed(m) => f.write_str(m),
        }
    }
}

/// The station's Wi-Fi device as `nmcli device` shows it, and whether the access point is up.
struct Device {
    name: String,
    /// Connected through a saved network.
    station: bool,
    /// The access point is up (on its own interface or on this one).
    ap: bool,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Wifi {
    pub fn new(nmcli: PathBuf, ap: Option<SetupAp>) -> Wifi {
        Wifi { dns_file: Some(PathBuf::from(AP_DNS_FILE)), iw: Some(PathBuf::from("iw")), ..Wifi::with_timing(nmcli, ap, Timing::default()) }
    }

    pub fn with_timing(nmcli: PathBuf, ap: Option<SetupAp>, timing: Timing) -> Wifi {
        Wifi {
            nmcli,
            iw: None,
            lock: tokio::sync::Mutex::new(()),
            ap,
            timing,
            dns_file: None,
            ip_conf: PathBuf::from(IP_CONF),
            ap_on: AtomicBool::new(false),
            ap_link: Mutex::new(None),
            pending: Mutex::new(None),
            replacing: Mutex::new(Vec::new()),
            setup: Mutex::new(SetupStatus::default()),
            seen: Mutex::new(Vec::new()),
            wake: tokio::sync::Notify::new(),
        }
    }

    /// Adds the access point on its own interface with this `iw` (tests).
    pub fn with_iw(self, iw: PathBuf) -> Wifi {
        Wifi { iw: Some(iw), ..self }
    }

    /// Writes `<interface>/forwarding` under `dir` instead of [`IP_CONF`] (tests).
    pub fn with_ip_conf(self, dir: PathBuf) -> Wifi {
        Wifi { ip_conf: dir, ..self }
    }

    pub fn setup_ap(&self) -> Option<&SetupAp> {
        self.ap.as_ref()
    }

    pub fn access_point_on(&self) -> bool {
        self.ap_on.load(Ordering::Relaxed)
    }

    /// The answer for `/kvm/wifi`.
    pub fn response(&self, networks: Vec<WifiNetwork>) -> WifiNetworksResponse {
        let setup = locked(&self.setup).clone();
        WifiNetworksResponse {
            networks,
            access_point: self.ap_on.load(Ordering::Relaxed),
            joining: setup.joining,
            joined: setup.joined,
            join_error: setup.error,
        }
    }

    pub async fn networks(&self) -> Result<Vec<WifiNetwork>, WifiError> {
        let _one = self.lock.lock().await;
        self.list().await
    }

    async fn list(&self) -> Result<Vec<WifiNetwork>, WifiError> {
        let mut networks = Vec::new();
        for line in self.run(&["-t", "-f", "NAME,UUID,TYPE,STATE", "connection", "show"]).await?.lines() {
            let fields = split_terse(line);
            let [name, id, kind, state] = fields.as_slice() else { continue };
            if kind != "802-11-wireless" || name == AP_CONNECTION {
                continue;
            }
            // Not while it is `activating`: that try can take long, and fail.
            networks.push(WifiNetwork { id: id.clone(), ssid: String::new(), connected: state == "activated" });
        }
        if networks.is_empty() {
            return Ok(networks);
        }
        // The names of all of them at once, as `connection.uuid:<id>` and
        // `802-11-wireless.ssid:<name>` lines; nmcli escapes nothing in this form.
        let mut args = vec!["-t", "-f", "connection.uuid,802-11-wireless.ssid", "connection", "show"];
        args.extend(networks.iter().flat_map(|n| ["uuid", n.id.as_str()]));
        let names = self.run(&args).await?;
        let mut id = "";
        for line in names.lines() {
            if let Some(uuid) = line.strip_prefix("connection.uuid:") {
                id = uuid;
            } else if let Some(ssid) = line.strip_prefix("802-11-wireless.ssid:")
                && let Some(network) = networks.iter_mut().find(|n| n.id == id)
            {
                network.ssid = ssid.to_owned();
            }
        }
        networks.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.ssid.cmp(&b.ssid)));
        Ok(networks)
    }

    /// The networks in range, strongest first: a fresh scan (it also works with the access
    /// point on), or the last one when the radio refuses.
    pub async fn scan(&self) -> Result<Vec<WifiVisible>, WifiError> {
        let _one = self.lock.lock().await;
        let Some(device) = self.device().await? else {
            return Err(WifiError::Failed("The Pi has no Wi-Fi device".into()));
        };
        self.rescan(&device.name).await;
        let saved = self.list().await?;
        let seen = locked(&self.seen).clone();
        Ok(seen
            .into_iter()
            .map(|s| WifiVisible { saved: saved.iter().any(|n| n.ssid == s.ssid), ssid: s.ssid, signal: s.signal, secured: s.secured })
            .collect())
    }

    async fn rescan(&self, device: &str) {
        let list = |rescan| ["-t", "-f", "SSID,SIGNAL,SECURITY,CHAN", "device", "wifi", "list", "ifname", device, "--rescan", rescan];
        // A forced scan is refused right after another one; then the last results do.
        let output = match self.run_for(self.timing.join, &list("yes")).await {
            Ok(output) => output,
            Err(_) => match self.run(&list("auto")).await {
                Ok(output) => output,
                Err(_) => return,
            },
        };
        let own = self.ap.as_ref().map(|ap| ap.ssid.as_str());
        let mut seen: Vec<Seen> = Vec::new();
        for line in output.lines() {
            let fields = split_terse(line);
            let [ssid, signal, security, channel] = fields.as_slice() else { continue };
            if ssid.is_empty() || Some(ssid.as_str()) == own {
                continue;
            }
            let network = Seen {
                ssid: ssid.clone(),
                signal: signal.parse::<u8>().unwrap_or(0).min(100),
                secured: !security.is_empty() && security != "--",
                channel: channel.parse().unwrap_or(0),
            };
            match seen.iter_mut().find(|s| s.ssid == network.ssid) {
                Some(known) if known.signal >= network.signal => {}
                Some(known) => *known = network,
                None => seen.push(network),
            }
        }
        seen.sort_by(|a, b| b.signal.cmp(&a.signal).then_with(|| a.ssid.cmp(&b.ssid)));
        *locked(&self.seen) = seen;
    }

    /// Saves a network. With the access point on, the supervisor then tries it, and it
    /// replaces a saved network of the same name once it is joined (that one did not
    /// connect, or the access point would be off). `from_setup`: the request came over the
    /// setup network, so it is refused once the access point is off.
    pub async fn add(&self, ssid: &str, password: &str, from_setup: bool) -> Result<Vec<WifiNetwork>, WifiError> {
        if let Some(error) = validate(ssid, password) {
            return Err(WifiError::Refused(error));
        }
        let _one = self.lock.lock().await;
        let on_ap = self.ap_on.load(Ordering::Relaxed);
        if from_setup && !on_ap {
            return Err(WifiError::Refused("The setup network is off: the Pi is on a saved network now".into()));
        }
        if on_ap {
            let setup = locked(&self.setup);
            if let Some(ssid) = setup.joining.as_ref().or(setup.joined.as_ref().map(|j| &j.ssid)) {
                return Err(WifiError::Refused(format!("The Pi is on '{ssid}' already, or still trying it: wait for the result")));
            }
        }
        let mut replaces = Vec::new();
        for saved in self.list().await?.into_iter().filter(|n| n.ssid == ssid) {
            if saved.connected {
                // Replacing it would take the Pi off it (and another setup client's try with it).
                return Err(WifiError::Refused(format!("The Pi is connected to '{ssid}' already")));
            }
            if !on_ap {
                return Err(WifiError::Refused(format!("'{ssid}' is saved already; remove it first to change its password")));
            }
            replaces.push(saved.id);
        }
        // A network added on the access point is joined by the supervisor once the access
        // point is on its channel, not by NetworkManager before; autoconnect follows a join.
        let autoconnect = if on_ap { "no" } else { "yes" };
        let mut args = vec!["connection", "add", "type", "wifi", "con-name", ssid, "ssid", ssid, "connection.autoconnect", autoconnect];
        if !password.is_empty() {
            args.extend(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", password]);
        }
        self.run(&args).await?;
        let networks = self.list().await?;
        if on_ap && let Some(added) = networks.iter().find(|n| n.ssid == ssid && !replaces.contains(&n.id)) {
            *locked(&self.pending) = Some(added.id.clone());
            *locked(&self.replacing) = replaces;
            *locked(&self.setup) = SetupStatus { joining: Some(ssid.to_owned()), ..SetupStatus::default() };
            self.wake.notify_one();
        }
        Ok(networks)
    }

    pub async fn remove(self: &Arc<Self>, id: &str) -> Result<Vec<WifiNetwork>, WifiError> {
        let _one = self.lock.lock().await;
        let networks = self.list().await?;
        let Some(network) = networks.iter().find(|n| n.id == id) else {
            return Err(WifiError::Refused("No saved Wi-Fi network has that id".into()));
        };
        if !network.connected {
            self.run(&["connection", "delete", "uuid", id]).await?;
            return self.list().await;
        }
        if self.ap.is_none() && networks.len() == 1 {
            return Err(WifiError::Refused(format!(
                "'{}' is the only saved network and there is no setup network (--setup-ap): nothing could reach the Pi without it",
                network.ssid
            )));
        }
        let (wifi, uuid) = (self.clone(), id.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(wifi.timing.settle).await;
            let _one = wifi.lock.lock().await;
            if let Err(e) = wifi.run(&["connection", "delete", "uuid", &uuid]).await {
                crate::logger::error(&format!("Wi-Fi: could not forget the network in use: {e}"));
            }
        });
        Ok(networks.into_iter().filter(|n| n.id != id).collect())
    }

    /// Runs forever (with `--setup-ap`): starts the access point when no saved network is
    /// connected, tries the networks added on it, and turns it off once a saved network is
    /// connected.
    pub async fn supervise(self: Arc<Self>) {
        let mut offline_since = Instant::now();
        let mut ap_since = Instant::now();
        let mut ap_rx = None;
        let mut linger_until: Option<Instant> = None;
        let mut last_error = String::new();
        loop {
            // The access point goes off when its linger ends, not at the next check.
            let now = Instant::now();
            let wait = linger_until.filter(|until| *until > now).map_or(self.timing.check, |until| (until - now).min(self.timing.check));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.wake.notified() => {}
            }
            let _one = self.lock.lock().await;
            let device = match self.device().await {
                Ok(Some(device)) => device,
                Ok(None) => continue,
                Err(e) => {
                    let message = format!("Wi-Fi: {e}");
                    if message != last_error {
                        crate::logger::error(&message);
                        last_error = message;
                    }
                    continue;
                }
            };
            last_error.clear();
            self.ap_on.store(device.ap, Ordering::Relaxed);
            if device.ap && locked(&self.ap_link).is_none() {
                self.adopt_ap(&device.name).await;
            }

            let pending = if device.ap { locked(&self.pending).take() } else { None };
            if let Some(id) = pending {
                if self.try_network(&device.name, &id).await {
                    linger_until = Some(Instant::now() + self.timing.linger);
                }
                (ap_since, ap_rx) = (Instant::now(), self.ap_rx());
                continue;
            }
            if device.station {
                offline_since = Instant::now();
                if device.ap {
                    // After a join from the setup page, the page shows the result a while.
                    if linger_until.is_none_or(|until| Instant::now() >= until) {
                        linger_until = None;
                        self.stop_ap().await;
                    }
                } else {
                    // Both are about the access point, which is off.
                    locked(&self.pending).take();
                    locked(&self.replacing).clear();
                    *locked(&self.setup) = SetupStatus::default();
                }
                continue;
            }
            if !device.ap {
                if offline_since.elapsed() >= self.timing.grace {
                    self.start_ap(&device.name).await;
                    // When it did not start, the next try waits another grace period.
                    offline_since = Instant::now();
                    (ap_since, ap_rx) = (Instant::now(), self.ap_rx());
                }
                continue;
            }
            // The network joined from the setup page dropped before the access point went off:
            // the page offers the networks again.
            if locked(&self.setup).joined.is_some() {
                linger_until = None;
                *locked(&self.setup) = SetupStatus::default();
            }
            if ap_since.elapsed() >= self.timing.retry {
                // Received packets mean a client is on the access point (maybe adding a
                // network), so it stays for another round.
                let rx = self.ap_rx();
                let idle = rx.is_none() || rx == ap_rx;
                if idle && self.list().await.is_ok_and(|n| !n.is_empty()) {
                    self.retry_saved(&device.name).await;
                }
                (ap_since, ap_rx) = (Instant::now(), self.ap_rx());
            }
        }
    }

    /// The station's device (not [`AP_INTERFACE`]) and whether the access point is up.
    async fn device(&self) -> Result<Option<Device>, WifiError> {
        let (mut station, mut ap) = (None, false);
        for line in self.run(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device"]).await?.lines() {
            let fields = split_terse(line);
            let [name, kind, state, connection] = fields.as_slice() else { continue };
            if kind != "wifi" {
                continue;
            }
            let connected = state.starts_with("connected");
            let is_ap = connected && connection == AP_CONNECTION;
            ap |= is_ap;
            if name != AP_INTERFACE && station.is_none() {
                station = Some((name.clone(), connected && !is_ap));
            }
        }
        Ok(station.map(|(name, station)| Device { name, station, ap }))
    }

    /// Creates the access point's connection again (so it follows the options) and starts
    /// it, on [`AP_INTERFACE`] when that can be added, on the channel of the strongest
    /// network in range.
    async fn start_ap(&self, device: &str) {
        let Some(ap) = &self.ap else { return };
        self.write_dns_names();
        self.rescan(device).await;
        let channel = locked(&self.seen).iter().map(|s| s.channel).find(|c| (1..=14).contains(c)).unwrap_or(DEFAULT_CHANNEL);
        let own_interface = self.add_ap_interface(device).await;
        let ifname = if own_interface { AP_INTERFACE } else { device };
        let _ = self.run(&["connection", "delete", "id", AP_CONNECTION]).await;
        let (address, channel_text) = (format!("{AP_ADDRESS}/24"), channel.to_string());
        let mut args = vec![
            "connection",
            "add",
            "type",
            "wifi",
            "ifname",
            ifname,
            "con-name",
            AP_CONNECTION,
            "ssid",
            &ap.ssid,
            "connection.autoconnect",
            "no",
            "802-11-wireless.mode",
            "ap",
            "802-11-wireless.band",
            "bg",
            "802-11-wireless.channel",
            &channel_text,
            "ipv4.method",
            "shared",
            "ipv4.addresses",
            &address,
            "ipv6.method",
            "disabled",
        ];
        // Its own address, not the station's.
        let mac = own_interface.then(|| ap_mac(device)).flatten();
        if let Some(mac) = &mac {
            args.extend(["802-11-wireless.cloned-mac-address", mac]);
        }
        if !ap.password.is_empty() {
            // The Pi's brcmfmac needs plain WPA2-CCMP without management frame protection.
            args.extend(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", &ap.password]);
            args.extend(["wifi-sec.proto", "rsn", "wifi-sec.pairwise", "ccmp", "wifi-sec.group", "ccmp", "wifi-sec.pmf", "disable"]);
        }
        let result = match self.run(&args).await {
            Ok(_) => self.run_for(self.timing.join, &["connection", "up", "id", AP_CONNECTION]).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(_) => {
                self.ap_on.store(true, Ordering::Relaxed);
                *locked(&self.ap_link) = Some((ifname.to_owned(), channel));
                if !self.no_forwarding(ifname) {
                    // An open network that routes into the Pi's other networks stays off.
                    self.stop_ap().await;
                    return;
                }
                eprintln!("Wi-Fi: no saved network connected; access point '{}' on at {AP_ADDRESS} ({ifname}, channel {channel})", ap.ssid);
            }
            Err(e) => {
                crate::logger::error(&format!("Wi-Fi: the access point did not start: {e}"));
                if own_interface {
                    self.remove_ap_interface().await;
                }
            }
        }
    }

    /// Adds [`AP_INTERFACE`] next to `device` and waits for NetworkManager to see it.
    async fn add_ap_interface(&self, device: &str) -> bool {
        let Some(iw) = &self.iw else { return false };
        if self.has_ap_interface().await {
            return true;
        }
        if let Err(e) = run_program(iw, TIMEOUT, &["dev", device, "interface", "add", AP_INTERFACE, "type", "__ap"]).await {
            crate::logger::error(&format!("Wi-Fi: no interface of its own for the access point ({e}); it takes {device} instead"));
            return false;
        }
        for _ in 0..50 {
            if self.has_ap_interface().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        crate::logger::error(&format!("Wi-Fi: NetworkManager does not show {AP_INTERFACE}; the access point takes {device} instead"));
        self.remove_ap_interface().await;
        false
    }

    /// An access point left on by an earlier start of the daemon: kept, with its clients
    /// off the Pi's other networks, or turned off when that fails.
    async fn adopt_ap(&self, device: &str) {
        let ifname = if self.has_ap_interface().await { AP_INTERFACE } else { device };
        // The channel it is on (`channel 10 (2457 MHz), ...`); 0 when unknown, so a try
        // always moves it.
        let info = match &self.iw {
            Some(iw) => run_program(iw, TIMEOUT, &["dev", ifname, "info"]).await.unwrap_or_default(),
            None => String::new(),
        };
        let channel = info.lines().find_map(|l| l.trim().strip_prefix("channel ")?.split(' ').next()?.parse().ok()).unwrap_or(0);
        *locked(&self.ap_link) = Some((ifname.to_owned(), channel));
        if !self.no_forwarding(ifname) {
            self.stop_ap().await;
        }
    }

    /// Its clients get the Pi's DHCP and DNS but no route through it: NetworkManager's shared
    /// mode would forward them to the network the Pi joins. Written after each activation,
    /// which sets forwarding on again. Whether it holds.
    fn no_forwarding(&self, ifname: &str) -> bool {
        let path = self.ip_conf.join(ifname).join("forwarding");
        match std::fs::write(&path, "0") {
            Ok(()) => true,
            Err(e) => {
                crate::logger::error(&format!("Wi-Fi: cannot write {}: {e}; the setup network goes off", path.display()));
                false
            }
        }
    }

    async fn has_ap_interface(&self) -> bool {
        self.run(&["-t", "-f", "DEVICE", "device"]).await.is_ok_and(|list| list.lines().any(|l| l == AP_INTERFACE))
    }

    async fn remove_ap_interface(&self) {
        if let Some(iw) = &self.iw {
            let _ = run_program(iw, TIMEOUT, &["dev", AP_INTERFACE, "del"]).await;
        }
    }

    async fn stop_ap(&self) {
        let _ = self.run(&["connection", "down", "id", AP_CONNECTION]).await;
        let link = locked(&self.ap_link).take();
        if link.is_none_or(|(ifname, _)| ifname == AP_INTERFACE) && self.iw.is_some() && self.has_ap_interface().await {
            self.remove_ap_interface().await;
        }
        self.ap_on.store(false, Ordering::Relaxed);
        eprintln!("Wi-Fi: access point off");
    }

    /// Packets the access point received from its clients.
    fn ap_rx(&self) -> Option<u64> {
        let ifname = locked(&self.ap_link).as_ref().map(|(ifname, _)| ifname.clone())?;
        rx_packets(&ifname)
    }

    /// Tries a network added on the access point: kept when the Pi joins it, forgotten
    /// otherwise. Whether it joined.
    async fn try_network(&self, device: &str, id: &str) -> bool {
        let replaces = std::mem::take(&mut *locked(&self.replacing));
        let ssid = self.list().await.ok().and_then(|n| n.into_iter().find(|n| n.id == id)).map(|n| n.ssid).unwrap_or_default();
        let link = locked(&self.ap_link).clone();
        let Some((ifname, ap_channel)) = link.filter(|(ifname, _)| ifname != device) else {
            return self.try_without_ap(device, id, &ssid, &replaces).await;
        };
        // One channel for both: the access point moves to the network's, and its clients
        // reconnect.
        let channel = locked(&self.seen).iter().find(|s| s.ssid == ssid).map(|s| s.channel).filter(|c| (1..=14).contains(c));
        if let Some(channel) = channel.filter(|c| *c != ap_channel) {
            // The answer to the add reaches the page before its clients drop.
            tokio::time::sleep(self.timing.settle).await;
            if let Err((reactivated, e)) = self.move_ap(channel).await {
                // Back where its clients were, so the page learns why; off when that channel is
                // unknown or the move back fails too. A profile that could not be changed left
                // the access point as it was.
                if reactivated && (ap_channel == 0 || self.move_ap(ap_channel).await.is_err()) {
                    self.stop_ap().await;
                }
                let _ = self.run(&["connection", "delete", "uuid", id]).await;
                let message = format!("The setup network could not move to the channel of '{ssid}' ({e}); the Pi forgot it");
                eprintln!("Wi-Fi: {message}");
                *locked(&self.setup) = SetupStatus { error: Some(message), ..SetupStatus::default() };
                return false;
            }
            *locked(&self.ap_link) = Some((ifname, channel));
        }
        self.join_and_report(device, id, &ssid, &replaces).await
    }

    /// Moves the access point to `channel`. The error says whether it was reactivated
    /// (otherwise it runs as before).
    async fn move_ap(&self, channel: u32) -> Result<(), (bool, WifiError)> {
        self.run(&["connection", "modify", "id", AP_CONNECTION, "802-11-wireless.channel", &channel.to_string()]).await.map_err(|e| (false, e))?;
        self.run_for(self.timing.join, &["connection", "up", "id", AP_CONNECTION]).await.map_err(|e| (true, e))?;
        if !self.no_forwarding(AP_INTERFACE) {
            return Err((true, WifiError::Failed("its clients could not be kept off the Pi's other networks".into())));
        }
        Ok(())
    }

    /// Where the access point has the station's interface: it goes off while the Pi tries
    /// the network, and comes back when that fails.
    async fn try_without_ap(&self, device: &str, id: &str, ssid: &str, replaces: &[String]) -> bool {
        // The answer to the add reaches the browser first.
        tokio::time::sleep(self.timing.settle).await;
        self.stop_ap().await;
        let joined = self.join_and_report(device, id, ssid, replaces).await;
        if !joined {
            self.start_ap(device).await;
        }
        joined
    }

    /// `replaces`: saved connections of the same name, deleted once it is joined.
    async fn join_and_report(&self, device: &str, id: &str, ssid: &str, replaces: &[String]) -> bool {
        match self.join(id, device).await {
            Ok(()) => {
                let _ = self.run(&["connection", "modify", "uuid", id, "connection.autoconnect", "yes"]).await;
                for old in replaces {
                    let _ = self.run(&["connection", "delete", "uuid", old]).await;
                }
                let address = self.address(device).await;
                eprintln!("Wi-Fi: joined '{ssid}' from the setup network; it stays saved");
                *locked(&self.setup) = SetupStatus { joined: Some(WifiJoined { ssid: ssid.to_owned(), address }), ..SetupStatus::default() };
                true
            }
            Err(e) => {
                let _ = self.run(&["connection", "delete", "uuid", id]).await;
                let message = format!("The Pi could not join '{ssid}' ({}) and forgot it", join_failure(&e));
                eprintln!("Wi-Fi: {message}");
                *locked(&self.setup) = SetupStatus { error: Some(message), ..SetupStatus::default() };
                false
            }
        }
    }

    /// While nobody uses the access point: it goes off for a try of the saved networks in
    /// range, and comes back when none is joined.
    async fn retry_saved(&self, device: &str) {
        self.stop_ap().await;
        if !self.join_saved(device).await && !self.device().await.is_ok_and(|d| d.is_some_and(|d| d.station)) {
            self.start_ap(device).await;
        }
    }

    /// The device's IPv4 address, without the prefix length.
    async fn address(&self, device: &str) -> Option<String> {
        let output = self.run(&["-g", "IP4.ADDRESS", "device", "show", device]).await.ok()?;
        let first = output.split(['|', '\n']).map(str::trim).find(|a| !a.is_empty())?;
        Some(first.split('/').next().unwrap_or(first).to_owned())
    }

    /// Every name leads to the Pi on its access point: phones then open its setup page as a
    /// captive portal, and `usbkvm.local` works without mDNS (Android).
    fn write_dns_names(&self) {
        let Some(path) = &self.dns_file else { return };
        let content = format!("# Written by usbkvm (--setup-ap): every name leads to the Pi on its setup network.\naddress=/#/{AP_ADDRESS}\n");
        if std::fs::read_to_string(path).is_ok_and(|c| c == content) {
            return;
        }
        let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(path, &content));
        if let Err(e) = written {
            crate::logger::error(&format!("Wi-Fi: cannot write {}: {e}", path.display()));
        }
    }

    async fn join(&self, id: &str, device: &str) -> Result<(), WifiError> {
        let wait = self.timing.join.as_secs().max(1).to_string();
        self.run_for(self.timing.join + Duration::from_secs(5), &["--wait", &wait, "connection", "up", "uuid", id, "ifname", device]).await.map(|_| ())
    }

    /// Joins the first saved network in range.
    async fn join_saved(&self, device: &str) -> bool {
        tokio::time::sleep(self.timing.settle).await;
        let Ok(saved) = self.list().await else { return false };
        self.rescan(device).await;
        let visible: Vec<String> = locked(&self.seen).iter().map(|s| s.ssid.clone()).collect();
        for network in saved.iter().filter(|n| visible.contains(&n.ssid)) {
            match self.join(&network.id, device).await {
                Ok(()) => {
                    eprintln!("Wi-Fi: joined '{}'; access point off", network.ssid);
                    return true;
                }
                Err(e) => eprintln!("Wi-Fi: could not join '{}': {e}", network.ssid),
            }
        }
        false
    }

    async fn run(&self, args: &[&str]) -> Result<String, WifiError> {
        self.run_for(TIMEOUT, args).await
    }

    async fn run_for(&self, timeout: Duration, args: &[&str]) -> Result<String, WifiError> {
        run_program(&self.nmcli, timeout, args).await
    }
}

async fn run_program(program: &Path, timeout: Duration, args: &[&str]) -> Result<String, WifiError> {
    let name = program.file_name().map_or_else(|| program.display().to_string(), |n| n.to_string_lossy().into_owned());
    let mut command = tokio::process::Command::new(program);
    // English messages (see `join_failure`), but UTF-8: in the C locale nmcli prints `?` for
    // every other character of a network name.
    command.args(args).env("LC_ALL", "C.UTF-8").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let child = {
        let _spawning = crate::SPAWN_LOCK.read().unwrap_or_else(|e| e.into_inner());
        command.spawn()
    };
    let child = match child {
        Ok(child) => child.wait_with_output(),
        Err(e) => return Err(WifiError::Failed(format!("Cannot run {}: {e}", program.display()))),
    };
    let output = match tokio::time::timeout(timeout, child).await {
        Err(_) => return Err(WifiError::Failed(format!("{name} did not answer in {} s", timeout.as_secs()))),
        Ok(Err(e)) => return Err(WifiError::Failed(format!("Cannot run {}: {e}", program.display()))),
        Ok(Ok(output)) => output,
    };
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(WifiError::Failed(if message.is_empty() { format!("{name} failed ({})", output.status) } else { message }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A locally administered address for the access point, from the station's.
fn ap_mac(device: &str) -> Option<String> {
    let mac = std::fs::read_to_string(format!("/sys/class/net/{device}/address")).ok()?;
    let rest = mac.trim().split_once(':')?.1;
    Some(format!("02:{rest}"))
}

/// What a failed join means, in words for the setup page.
fn join_failure(e: &WifiError) -> String {
    let message = e.to_string();
    if message.contains("Secrets were required") || message.contains("802.1X supplicant took too long") {
        "the password was not accepted".into()
    } else if message.contains("No network with SSID") || message.contains("not found") {
        "it is not in range".into()
    } else if message.contains("IP configuration could not be reserved") || message.contains("ip-config-unavailable") {
        "it gave no address".into()
    } else {
        message
    }
}

/// Packets the device received (from clients, on an access point).
fn rx_packets(device: &str) -> Option<u64> {
    std::fs::read_to_string(format!("/sys/class/net/{device}/statistics/rx_packets")).ok()?.trim().parse().ok()
}

/// Why a network cannot be added: WPA needs 8 to 63 characters (or 64 hex digits); no
/// password is an open network.
pub fn validate(ssid: &str, password: &str) -> Option<String> {
    if ssid.is_empty() || ssid.len() > 32 {
        return Some("The network name needs 1 to 32 bytes".into());
    }
    if ssid.chars().any(char::is_control) {
        return Some("The network name cannot have control characters".into());
    }
    let hex = password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit());
    let passphrase = (8..=63).contains(&password.len()) && password.bytes().all(|b| (0x20..0x7f).contains(&b));
    if !password.is_empty() && !hex && !passphrase {
        return Some("A Wi-Fi password has 8 to 63 characters (letters, digits, symbols and spaces), or 64 hex digits".into());
    }
    None
}

/// The fields of one line of `nmcli -t` (`:` separates, `\` escapes).
fn split_terse(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => fields.last_mut().unwrap().extend(chars.next()),
            ':' => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terse_lines() {
        assert_eq!(split_terse("a1:802-11-wireless:yes"), ["a1", "802-11-wireless", "yes"]);
        assert_eq!(split_terse(r"Home\:5G\\x"), [r"Home:5G\x"]);
        assert_eq!(split_terse(""), [""]);
    }

    #[test]
    fn rules() {
        assert!(validate("Home", "").is_none());
        assert!(validate("Home", "12345678").is_none());
        assert!(validate("Home", "1234567").is_some());
        assert!(validate("Home", &"a".repeat(64)).is_none());
        assert!(validate("Home", &"g".repeat(64)).is_some());
        assert!(validate("Home", "naïve-password").is_some());
        assert!(validate("", "12345678").is_some());
        assert!(validate(&"x".repeat(33), "12345678").is_some());
    }

    /// A stand-in for nmcli with one Wi-Fi device: `device` holds its state, `good` the
    /// networks it can join and `visible` the ones in range (`SSID:SIGNAL:SECURITY:CHAN`).
    /// Once the fake iw adds the access point's interface (`uap0` exists), `apdev` holds its
    /// state and the access point lives there.
    #[cfg(unix)]
    const FAKE_NMCLI: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/calls"
# In an ASCII locale nmcli prints `?` for anything else.
in_locale() { case "$LC_ALL" in *UTF-8) cat ;; *) LC_ALL=C tr '\200-\377' '?' ;; esac; }
case "$*" in
"-t -f NAME,UUID,TYPE,STATE connection show") cat "$d/list" ;;
"-t -f connection.uuid,802-11-wireless.ssid connection show uuid "*) shift 5
  while [ $# -gt 0 ]; do echo "connection.uuid:$2"; echo "802-11-wireless.ssid:$(grep "^$2 " "$d/ssids" | cut -d' ' -f2- | in_locale)"; echo; shift 2; done ;;
"-t -f DEVICE,TYPE,STATE,CONNECTION device") [ -f "$d/uap0" ] && cat "$d/apdev"; cat "$d/device" ;;
"-t -f DEVICE device") cut -d: -f1 "$d/device"; [ -f "$d/uap0" ] && echo uap0 ;;
"connection delete id usbkvm-setup") exit 10 ;;
"connection add type wifi ifname "*) ;;
"connection add "*) n=$(wc -l < "$d/ssids" | tr -d ' '); echo "$6:u$n:802-11-wireless:" >> "$d/list"; echo "u$n $6" >> "$d/ssids" ;;
"connection delete uuid "*) grep -v ":$4:" "$d/list" > "$d/l2"; mv "$d/l2" "$d/list" ;;
"connection modify id usbkvm-setup "*|"connection modify uuid "*" connection.autoconnect yes") ;;
"connection up id usbkvm-setup") if [ -f "$d/uap0" ]; then echo "uap0:wifi:connected:usbkvm-setup" > "$d/apdev"; else echo "wlan0:wifi:connected:usbkvm-setup" > "$d/device"; fi ;;
"connection down id usbkvm-setup") if [ -f "$d/uap0" ]; then echo "uap0:wifi:disconnected:" > "$d/apdev"; else echo "wlan0:wifi:disconnected:" > "$d/device"; fi ;;
"--wait 1 connection up uuid "*" ifname wlan0") s=$(grep "^$6 " "$d/ssids" | cut -d' ' -f2-)
  if grep -qx "$s" "$d/good"; then echo "wlan0:wifi:connected:$s" > "$d/device"; else echo "Error: Connection activation failed: Secrets were required, but not provided" >&2; exit 4; fi ;;
"-t -f SSID,SIGNAL,SECURITY,CHAN device wifi list ifname wlan0 --rescan yes") cat "$d/visible" ;;
"-g IP4.ADDRESS device show wlan0") echo "192.168.1.34/24" ;;
*) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#;

    /// A stand-in for iw: adds and deletes the access point's interface.
    #[cfg(unix)]
    const FAKE_IW: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "iw $*" >> "$d/calls"
case "$*" in
"dev wlan0 interface add uap0 type __ap") touch "$d/uap0"; echo "uap0:wifi:disconnected:" > "$d/apdev" ;;
"dev uap0 del") rm -f "$d/uap0" ;;
*) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#;

    #[cfg(unix)]
    fn fake_tools(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("usbkvm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (tool, script) in [("nmcli", FAKE_NMCLI), ("iw", FAKE_IW)] {
            // A concurrent fork from the test harness could inherit a writable descriptor
            // and cause ETXTBSY when another child tries to exec this script.
            let status = std::process::Command::new("sh")
                .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"", "write-fixture", script])
                .arg(dir.join(tool))
                .status()
                .unwrap();
            assert!(status.success(), "could not write {tool} fixture");
        }
        for (file, content) in files {
            std::fs::write(dir.join(file), content).unwrap();
        }
        // The interfaces' `forwarding` files (`with_ip_conf`), not the machine's.
        for ifname in ["wlan0", AP_INTERFACE] {
            std::fs::create_dir_all(dir.join("conf").join(ifname)).unwrap();
            std::fs::write(dir.join("conf").join(ifname).join("forwarding"), "1").unwrap();
        }
        dir
    }

    #[cfg(unix)]
    fn quick() -> Timing {
        Timing {
            check: Duration::from_millis(20),
            grace: Duration::from_millis(100),
            retry: Duration::from_millis(300),
            join: Duration::from_secs(1),
            settle: Duration::from_millis(10),
            linger: Duration::from_millis(300),
        }
    }

    #[cfg(unix)]
    async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done().await {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn without_its_own_interface_the_access_point_goes_off_while_a_network_is_tried() {
        let dir = fake_tools("ap", &[("list", ""), ("ssids", ""), ("device", "wlan0:wifi:disconnected:\n"), ("good", "Home\n"), ("visible", "")]);
        let write = |name: &str, content: &str| std::fs::write(dir.join(name), content).unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let wifi =
            Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick()).with_ip_conf(dir.join("conf"));
        let wifi = Arc::new(Wifi { dns_file: Some(dir.join("dnsmasq-shared.d/usbkvm.conf")), ..wifi });
        let supervisor = tokio::spawn(wifi.clone().supervise());
        let on_ap = || read("device").contains("usbkvm-setup");

        wait_until("the access point is on", async || on_ap() && wifi.response(vec![]).access_point).await;
        let calls = read("calls");
        assert!(
            calls.contains(
                "connection add type wifi ifname wlan0 con-name usbkvm-setup ssid UsbKVM connection.autoconnect no 802-11-wireless.mode ap \
                 802-11-wireless.band bg 802-11-wireless.channel 6 ipv4.method shared ipv4.addresses 10.42.0.1/24 ipv6.method disabled\n"
            ),
            "{calls}"
        );
        let dns = read("dnsmasq-shared.d/usbkvm.conf");
        assert!(dns.contains("address=/#/10.42.0.1\n"), "{dns}");
        assert_eq!(read("conf/wlan0/forwarding"), "0", "its clients get no route through the Pi");

        // A network it cannot join is forgotten, and the access point comes back.
        let networks = wifi.add("Office", "12345678", true).await.unwrap();
        assert_eq!(networks.iter().map(|n| n.ssid.as_str()).collect::<Vec<_>>(), ["Office"]);
        wait_until("the join failed", async || wifi.response(vec![]).join_error.is_some()).await;
        wait_until("the access point is back", async || on_ap()).await;
        assert!(wifi.networks().await.unwrap().is_empty());
        assert!(wifi.response(vec![]).join_error.unwrap().contains("'Office'"));

        // One it joins stays.
        wifi.add("Home", "12345678", true).await.unwrap();
        wait_until("it joined Home", async || read("device") == "wlan0:wifi:connected:Home\n").await;
        wait_until("the access point is off", async || !wifi.response(vec![]).access_point).await;
        assert_eq!(wifi.networks().await.unwrap()[0].ssid, "Home");
        assert_eq!(wifi.response(vec![]).join_error, None);

        // Home goes away: back to the access point, which leaves for it when it is in range again.
        write("device", "wlan0:wifi:disconnected:\n");
        wait_until("the access point is on again", async || on_ap()).await;
        let scans = || read("calls").matches("--rescan yes").count();
        wait_until("it scanned for Home", async || scans() > 0).await;
        wait_until("the access point is back after the scan", async || on_ap()).await;
        write("visible", "Home:80:WPA2:6\n");
        wait_until("it joined Home again", async || read("device") == "wlan0:wifi:connected:Home\n").await;

        // Removing the network in use answers first, forgets it a moment later, and the
        // access point comes up.
        write("list", &read("list").replace(":\n", ":activated\n"));
        let networks = wifi.remove(&wifi.networks().await.unwrap()[0].id).await.unwrap();
        assert!(networks.is_empty());
        wait_until("Home is forgotten", async || wifi.networks().await.unwrap().is_empty()).await;
        write("device", "wlan0:wifi:disconnected:\n");
        wait_until("the access point is on after the removal", async || on_ap()).await;

        supervisor.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_network_is_tried_while_the_access_point_stays_on() {
        let visible = "Home:80:WPA2:11\nOffice:60:WPA2:3\nUsbKVM:99::6\n:50:WPA2:1\n";
        let dir = fake_tools("apsta", &[("list", ""), ("ssids", ""), ("device", "wlan0:wifi:disconnected:\n"), ("good", "Home\n"), ("visible", visible)]);
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let wifi = Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick())
            .with_ip_conf(dir.join("conf"))
            .with_iw(dir.join("iw"));
        let wifi = Arc::new(wifi);
        let supervisor = tokio::spawn(wifi.clone().supervise());
        let ap_up = || read("apdev").contains("connected:usbkvm-setup");

        // Its own interface, on the channel of the strongest network.
        wait_until("the access point is on", async || ap_up() && wifi.response(vec![]).access_point).await;
        let calls = read("calls");
        assert!(calls.contains("iw dev wlan0 interface add uap0 type __ap\n"), "{calls}");
        assert!(
            calls.contains("connection add type wifi ifname uap0 con-name usbkvm-setup ssid UsbKVM ") && calls.contains("802-11-wireless.channel 11 "),
            "{calls}"
        );

        // The scan, without the Pi's own network and hidden ones.
        let scan = wifi.scan().await.unwrap();
        assert_eq!(scan.iter().map(|n| (n.ssid.as_str(), n.signal, n.secured)).collect::<Vec<_>>(), [("Home", 80, true), ("Office", 60, true)]);

        // A wrong password: the access point moves to the network's channel, stays on, and
        // the page learns why.
        wifi.add("Office", "12345678", true).await.unwrap();
        assert_eq!(wifi.response(vec![]).joining.as_deref(), Some("Office"));
        assert!(read("calls").contains("con-name Office ssid Office connection.autoconnect no "), "joined by the supervisor, not NetworkManager");
        wait_until("the try failed", async || wifi.response(vec![]).join_error.is_some()).await;
        let response = wifi.response(vec![]);
        assert!(response.join_error.unwrap().contains("the password was not accepted"));
        assert!(response.access_point && ap_up() && response.joining.is_none());
        assert!(read("calls").contains("connection modify id usbkvm-setup 802-11-wireless.channel 3\n"));
        assert!(!read("calls").contains("connection down id usbkvm-setup"), "the access point stayed on");
        assert!(wifi.networks().await.unwrap().is_empty());

        // The right one: joined, reported with the address, and the access point goes off
        // after a while (with its interface).
        wifi.add("Home", "12345678", true).await.unwrap();
        wait_until("it joined Home", async || wifi.response(vec![]).joined.is_some()).await;
        let joined = wifi.response(vec![]).joined.unwrap();
        assert_eq!((joined.ssid.as_str(), joined.address.as_deref()), ("Home", Some("192.168.1.34")));
        assert!(ap_up(), "the access point lingers so the page shows the result");
        assert!(wifi.add("Office", "12345678", true).await.is_err(), "nothing replaces the network it just joined");
        assert!(read("calls").contains(" connection.autoconnect yes\n"), "{}", read("calls"));
        wait_until("the access point is off", async || !wifi.response(vec![]).access_point && !dir.join("uap0").exists()).await;
        assert!(read("calls").contains("iw dev uap0 del\n"));
        wait_until("the setup status is cleared", async || wifi.response(vec![]).joined.is_none()).await;
        assert_eq!(wifi.networks().await.unwrap()[0].ssid, "Home");

        supervisor.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_try_keeps_the_saved_network_of_that_name() {
        let dir = fake_tools(
            "keepsaved",
            &[
                ("list", "Home:u0:802-11-wireless:\n"),
                ("ssids", "u0 Home\n"),
                ("device", "wlan0:wifi:disconnected:\n"),
                ("good", ""),
                ("visible", "Home:80:WPA2:6\n"),
            ],
        );
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let wifi = Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick())
            .with_ip_conf(dir.join("conf"))
            .with_iw(dir.join("iw"));
        let wifi = Arc::new(wifi);
        let supervisor = tokio::spawn(wifi.clone().supervise());
        wait_until("the access point is on", async || wifi.response(vec![]).access_point && read("apdev").contains("connected:usbkvm-setup")).await;

        // Another password for Home that does not work: the one saved before stays.
        wifi.add("Home", "12345678", true).await.unwrap();
        assert!(!read("calls").contains("connection delete uuid u0"), "not before the try");
        wait_until("the try failed", async || wifi.response(vec![]).join_error.is_some()).await;
        let saved = wifi.networks().await.unwrap();
        assert_eq!(saved.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["u0"]);

        supervisor.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_network_the_pi_is_on_is_never_replaced() {
        // The access point on (another setup client, or one whose result was shown) and the
        // Pi on Home: adding Home again would take the Pi off it.
        let dir = fake_tools("keep", &[("list", "Home:u0:802-11-wireless:activated\n"), ("ssids", "u0 Home\n"), ("device", "wlan0:wifi:connected:Home\n")]);
        let wifi =
            Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick()).with_ip_conf(dir.join("conf"));
        wifi.ap_on.store(true, Ordering::Relaxed);
        let refused = wifi.add("Home", "12345678", true).await.unwrap_err().to_string();
        assert!(refused.contains("connected to 'Home' already"), "{refused}");
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(!calls.contains("connection delete") && !calls.contains("connection add"), "{calls}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_saved_network_still_being_tried_can_get_a_new_password() {
        // Its password changed: NetworkManager keeps trying the old one.
        let dir = fake_tools("activating", &[("list", "Home:u0:802-11-wireless:activating\n"), ("ssids", "u0 Home\n")]);
        let wifi = Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick());
        wifi.ap_on.store(true, Ordering::Relaxed);
        assert!(!wifi.networks().await.unwrap()[0].connected);
        wifi.add("Home", "12345678", true).await.unwrap();
        assert_eq!(wifi.response(vec![]).joining.as_deref(), Some("Home"));
        assert_eq!(*locked(&wifi.replacing), ["u0"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn network_names_keep_their_accents() {
        let dir = fake_tools("accents", &[("list", ""), ("ssids", "")]);
        let wifi = Wifi::with_timing(dir.join("nmcli"), Some(SetupAp { ssid: "UsbKVM".into(), password: String::new() }), quick());
        wifi.ap_on.store(true, Ordering::Relaxed);
        assert_eq!(wifi.add("Café", "12345678", true).await.unwrap()[0].ssid, "Café");
        assert_eq!(wifi.response(vec![]).joining.as_deref(), Some("Café"), "the supervisor tries it");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
