//! The setup page, shown instead of the viewer to clients of the Pi's setup network
//! (`--setup-ap`): the networks in range, a password for the one picked, and the result of
//! the Pi's try, which it makes while the setup network stays on.

use std::cell::RefCell;

use usbkvm_api::{WifiNetworksResponse, WifiVisible};
use wasm_bindgen::JsCast;
use web_sys::{Event, HtmlButtonElement, HtmlDivElement, HtmlElement, HtmlInputElement, HtmlUListElement};

use crate::api;
use crate::dom::{Opts, body, by_id, document, on, sleep, spawn, toggle_class};

struct Setup {
    result: HtmlDivElement,
    networks: HtmlUListElement,
    scan_button: HtmlButtonElement,
    other_button: HtmlButtonElement,
    form: HtmlElement,
    ssid_input: HtmlInputElement,
    password_label: HtmlElement,
    password_input: HtmlInputElement,
    connect_button: HtmlButtonElement,
    /// The last scan.
    seen: RefCell<Vec<WifiVisible>>,
    /// The Pi joined a network: the setup network goes off, and failed status requests
    /// leave this message alone.
    done: std::cell::Cell<bool>,
    /// The result says why the server refused the network, which the status does not know:
    /// it stays until another try or pick.
    refused: std::cell::Cell<bool>,
    /// The kind, title and detail in the result box while it shows.
    shown: RefCell<Option<[String; 3]>>,
}

thread_local! {
    static SETUP: &'static Setup = Box::leak(Box::new(Setup {
        result: by_id("setupResult"),
        networks: by_id("setupNetworks"),
        scan_button: by_id("setupScanButton"),
        other_button: by_id("setupOtherButton"),
        form: by_id("setupForm"),
        ssid_input: by_id("setupSsidInput"),
        password_label: by_id("setupPasswordLabel"),
        password_input: by_id("setupPasswordInput"),
        connect_button: by_id("setupConnectButton"),
        seen: RefCell::new(Vec::new()),
        done: std::cell::Cell::new(false),
        refused: std::cell::Cell::new(false),
        shown: RefCell::new(None),
    }));
}

fn setup() -> &'static Setup {
    SETUP.with(|s| *s)
}

fn element<T: JsCast>(tag: &str, class: &str) -> T {
    let element = document().create_element(tag).expect("createElement");
    element.set_class_name(class);
    element.unchecked_into()
}

pub fn start() {
    let s = setup();
    let _ = body().set_attribute("data-mode", "setup");
    toggle_class(&by_id::<HtmlElement>("setupScreen"), "hidden", false);
    on(&s.scan_button, "click", Opts::default(), |_: Event| spawn(scan()));
    on(&s.other_button, "click", Opts::default(), |_: Event| pick(None));
    on(&s.form, "submit", Opts::default(), |event: Event| {
        event.prevent_default();
        spawn(connect());
    });
    spawn(scan());
    spawn(watch());
}

async fn scan() {
    let s = setup();
    s.scan_button.set_disabled(true);
    if s.seen.borrow().is_empty() {
        show_list_message("Looking for networks...");
    }
    match api::wifi_scan().await {
        Ok(scan) => {
            *s.seen.borrow_mut() = scan.networks;
            show_networks();
        }
        Err(e) => show_list_message(&format!("Could not scan: {e}")),
    }
    s.scan_button.set_disabled(false);
}

fn show_list_message(message: &str) {
    let list = &setup().networks;
    list.set_text_content(None);
    let item: HtmlElement = element("li", "setup-networks-empty");
    item.set_text_content(Some(message));
    let _ = list.append_child(&item);
}

fn show_networks() {
    let s = setup();
    let seen = s.seen.borrow();
    if seen.is_empty() {
        show_list_message("No network in range. Scan again, or use Other network for a hidden one.");
        return;
    }
    s.networks.set_text_content(None);
    let picked = s.ssid_input.value();
    for network in seen.iter() {
        let item: HtmlElement = element("li", "");
        let button: HtmlButtonElement = element("button", "setup-network");
        button.set_type("button");
        let _ = button.set_attribute("aria-pressed", if picked == network.ssid && s.ssid_input.read_only() { "true" } else { "false" });
        let name: HtmlElement = element("span", "setup-network-name");
        name.set_text_content(Some(&network.ssid));
        let _ = button.append_child(&name);
        let meta: HtmlElement = element("span", "setup-network-meta");
        if network.saved {
            let saved: HtmlElement = element("span", "badge");
            saved.set_text_content(Some("Saved"));
            let _ = meta.append_child(&saved);
        }
        if network.secured {
            let lock: HtmlElement = element("span", "setup-network-lock");
            lock.set_inner_html(r##"<svg class="icon" aria-hidden="true"><use href="#i-lock"/></svg>"##);
            lock.set_title("Needs a password");
            let _ = meta.append_child(&lock);
        }
        let bars: HtmlElement = element("span", "signal");
        let level = match network.signal {
            75.. => 4,
            50..=74 => 3,
            25..=49 => 2,
            _ => 1,
        };
        let _ = bars.set_attribute("data-level", &level.to_string());
        let _ = bars.set_attribute("aria-label", &format!("Signal {}%", network.signal));
        bars.set_inner_html("<i></i><i></i><i></i><i></i>");
        let _ = meta.append_child(&bars);
        let _ = button.append_child(&meta);
        let picked = network.clone();
        on(&button, "click", Opts::default(), move |_: Event| pick(Some(&picked)));
        let _ = item.append_child(&button);
        let _ = s.networks.append_child(&item);
    }
}

/// Shows the form for a network of the list, or for one typed by hand (`None`).
fn pick(network: Option<&WifiVisible>) {
    let s = setup();
    if s.refused.replace(false) {
        hide_result();
    }
    toggle_class(&s.form, "hidden", false);
    s.ssid_input.set_value(network.map_or("", |n| n.ssid.as_str()));
    s.ssid_input.set_read_only(network.is_some());
    toggle_class(&s.ssid_input, "hidden", network.is_some());
    toggle_class(&by_id::<HtmlElement>("setupSsidLabel"), "hidden", network.is_some());
    let password = network.is_none_or(|n| n.secured);
    toggle_class(&s.password_label, "hidden", !password);
    toggle_class(&s.password_input, "hidden", !password);
    s.password_input.set_value("");
    s.connect_button.set_text_content(Some(&match network {
        Some(n) => format!("Connect to {}", n.ssid),
        None => "Connect".to_owned(),
    }));
    show_networks();
    let _ = if network.is_none() {
        s.ssid_input.focus()
    } else if password {
        s.password_input.focus()
    } else {
        s.connect_button.focus()
    };
}

async fn connect() {
    let s = setup();
    // A name from the list goes as it is (spaces included); a typed one is trimmed.
    let ssid = if s.ssid_input.read_only() { s.ssid_input.value() } else { s.ssid_input.value().trim().to_owned() };
    if ssid.is_empty() {
        let _ = s.ssid_input.focus();
        return;
    }
    s.connect_button.set_disabled(true);
    s.refused.set(false);
    match api::add_wifi(ssid, s.password_input.value()).await {
        Ok(status) => show_status(&status),
        Err(e) => {
            s.refused.set(true);
            show_result("error", &format!("Could not save the network: {e}"), None);
            s.connect_button.set_disabled(false);
        }
    }
}

/// Follows the Pi's try of the network added here.
async fn watch() {
    loop {
        sleep(2000).await;
        // Fails while the setup network drops, and for good once the Pi left it.
        if let Ok(status) = api::wifi_networks().await {
            show_status(&status);
        }
    }
}

fn show_status(status: &WifiNetworksResponse) {
    let s = setup();
    if let Some(joined) = &status.joined {
        s.done.set(true);
        let address = joined.address.as_deref().map(|a| format!(" (or http://{a})")).unwrap_or_default();
        show_result(
            "ok",
            &format!("Connected to {}", joined.ssid),
            Some(&format!(
                "UsbKVM is now on that network: join {} on this device and open http://usbkvm.local{address}. This setup network turns off in a few seconds.",
                joined.ssid
            )),
        );
        // Nothing left to pick: the Pi is leaving this network.
        toggle_class(&by_id::<HtmlElement>("setupPicker"), "hidden", true);
        s.connect_button.set_disabled(true);
        return;
    }
    if s.done.get() {
        // Answered from the network the Pi joined: the success stays.
        if !status.access_point {
            return;
        }
        // Still on the setup network without it: that network dropped, back to picking.
        s.done.set(false);
        toggle_class(&by_id::<HtmlElement>("setupPicker"), "hidden", false);
    }
    if let Some(ssid) = &status.joining {
        s.refused.set(false);
        show_result("busy", &format!("Trying {ssid}..."), Some("This takes up to a minute. The setup network may drop for a moment; stay on it."));
        s.connect_button.set_disabled(true);
    } else if s.refused.get() {
        s.connect_button.set_disabled(false);
    } else if let Some(error) = &status.join_error {
        show_result("error", error, Some("Check the password and try again."));
        s.connect_button.set_disabled(false);
    } else {
        hide_result();
        s.connect_button.set_disabled(false);
    }
}

fn hide_result() {
    let s = setup();
    s.shown.take();
    toggle_class(&s.result, "hidden", true);
}

fn show_result(kind: &str, title: &str, detail: Option<&str>) {
    let s = setup();
    // Each status says it again: a screen reader would too if the text were written anew.
    let content = [kind, title, detail.unwrap_or_default()].map(str::to_owned);
    if s.shown.replace(Some(content.clone())) == Some(content) {
        return;
    }
    let result = &s.result;
    result.set_class_name(&format!("setup-result setup-result-{kind}"));
    result.set_text_content(None);
    let heading: HtmlElement = element("div", "setup-result-title");
    heading.set_text_content(Some(title));
    let _ = result.append_child(&heading);
    if let Some(detail) = detail {
        let text: HtmlElement = element("div", "setup-result-detail");
        text.set_text_content(Some(detail));
        let _ = result.append_child(&text);
    }
}
