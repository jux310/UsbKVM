//! Settings for the Pi's saved Wi-Fi networks and the optional password of the web UI
//! (asked for by the lock screen, [`crate::lock`]).

use std::cell::Cell;

use usbkvm_api::{KvmInfoResponse, WifiNetworksResponse};
use wasm_bindgen::JsCast;
use web_sys::{Event, HtmlButtonElement, HtmlDivElement, HtmlElement, HtmlInputElement, HtmlSpanElement, HtmlUListElement};

use crate::api;
use crate::dom::{Opts, by_id, confirm, document, has_class, on, on_async_click, spawn, toggle_class};
use crate::notice;

struct PiSettings {
    wifi_list: HtmlUListElement,
    wifi_form: HtmlDivElement,
    wifi_unavailable: HtmlDivElement,
    wifi_ssid_input: HtmlInputElement,
    wifi_password_input: HtmlInputElement,
    wifi_add_button: HtmlButtonElement,
    password_form: HtmlDivElement,
    password_unavailable: HtmlDivElement,
    password_status: HtmlSpanElement,
    password_input: HtmlInputElement,
    password_confirm_input: HtmlInputElement,
    set_password_button: HtmlButtonElement,
    remove_password_button: HtmlButtonElement,
    logout_button: HtmlButtonElement,
    wifi_loaded: Cell<bool>,
    wifi_scanning: Cell<bool>,
}

thread_local! {
    static PI: &'static PiSettings = Box::leak(Box::new(PiSettings {
        wifi_list: by_id("wifiList"),
        wifi_form: by_id("wifiForm"),
        wifi_unavailable: by_id("wifiUnavailable"),
        wifi_ssid_input: by_id("wifiSsidInput"),
        wifi_password_input: by_id("wifiPasswordInput"),
        wifi_add_button: by_id("wifiAddButton"),
        password_form: by_id("passwordForm"),
        password_unavailable: by_id("passwordUnavailable"),
        password_status: by_id("passwordStatus"),
        password_input: by_id("passwordInput"),
        password_confirm_input: by_id("passwordConfirmInput"),
        set_password_button: by_id("setPasswordButton"),
        remove_password_button: by_id("removePasswordButton"),
        logout_button: by_id("logoutButton"),
        wifi_loaded: Cell::new(false),
        wifi_scanning: Cell::new(false),
    }));
}

fn pi() -> &'static PiSettings {
    PI.with(|p| *p)
}

/// The server's settings: which forms it offers, and whether a password is set.
pub fn on_info(info: &KvmInfoResponse) {
    let p = pi();
    toggle_class(&p.wifi_form, "hidden", !info.wifi_available);
    toggle_class(&p.wifi_unavailable, "hidden", info.wifi_available);
    if info.wifi_available && !p.wifi_loaded.replace(true) {
        spawn(async {
            match api::wifi_networks().await {
                Ok(networks) => {
                    show_networks(&networks);
                    if let Some(error) = &networks.join_error {
                        notice::show(error);
                    }
                }
                Err(e) => {
                    pi().wifi_loaded.set(false);
                    notice::show(&format!("Could not read the Wi-Fi networks: {e}"));
                }
            }
        });
    }

    toggle_class(&p.password_form, "hidden", !info.password_available);
    toggle_class(&p.password_unavailable, "hidden", info.password_available);
    p.password_status.set_text_content(Some(if info.password_set { "On" } else { "Off" }));
    toggle_class(&p.password_status, "badge-strong", info.password_set);
    p.set_password_button.set_text_content(Some(if info.password_set { "Change password" } else { "Set password" }));
    toggle_class(&p.remove_password_button, "hidden", !info.password_set);
    toggle_class(&p.logout_button, "hidden", !info.password_set);
}

/// Settings > Network opened: reads the saved networks again, and scans for those in range,
/// offered as names in the add form. Only then, because the Pi's radio leaves its channel to
/// scan, which the video and the input also use.
pub fn on_network_opened() {
    let p = pi();
    if has_class(&p.wifi_form, "hidden") || p.wifi_scanning.replace(true) {
        return;
    }
    spawn(async {
        match api::wifi_networks().await {
            Ok(networks) => show_networks(&networks),
            Err(e) => notice::show(&format!("Could not read the Wi-Fi networks: {e}")),
        }
        if let Ok(scan) = api::wifi_scan().await {
            let list: HtmlElement = by_id("wifiNearby");
            list.set_text_content(None);
            for network in scan.networks.iter().filter(|n| !n.saved) {
                let option: web_sys::HtmlOptionElement = element("option");
                option.set_value(&network.ssid);
                let _ = list.append_child(&option);
            }
        }
        pi().wifi_scanning.set(false);
    });
}

fn element<T: JsCast>(tag: &str) -> T {
    document().create_element(tag).expect("createElement").unchecked_into()
}

fn show_networks(response: &WifiNetworksResponse) {
    let list = &pi().wifi_list;
    list.set_text_content(None);
    for network in &response.networks {
        let item: HtmlElement = element("li");
        let name: HtmlElement = element("span");
        name.set_class_name("item-name");
        name.set_text_content(Some(&network.ssid));
        name.set_title(&network.ssid);
        let _ = item.append_child(&name);
        if network.connected {
            let badge: HtmlElement = element("span");
            badge.set_class_name("badge badge-strong");
            badge.set_text_content(Some("Connected"));
            let _ = item.append_child(&badge);
        }
        let remove: HtmlButtonElement = element("button");
        remove.set_type("button");
        remove.set_class_name("btn btn-ghost btn-danger");
        remove.set_text_content(Some("Remove"));
        remove.set_title(&format!("Forget {}", network.ssid));
        let (ssid, id, connected) = (network.ssid.clone(), network.id.clone(), network.connected);
        on_async_click(&remove, move || {
            let (ssid, id) = (ssid.clone(), id.clone());
            async move {
                let question = if connected {
                    format!(
                        "Forget \"{ssid}\"? The Pi is connected through it: it disconnects in a few seconds and joins another saved network, or starts its setup network if none is in range. This page loses its connection."
                    )
                } else {
                    format!("Forget the Wi-Fi network \"{ssid}\"?")
                };
                if !confirm(&question) {
                    return;
                }
                match api::remove_wifi(id).await {
                    Ok(networks) => {
                        show_networks(&networks);
                        if connected {
                            notice::info(&format!("Forgetting \"{ssid}\": the Pi disconnects from it in a few seconds."));
                        }
                    }
                    Err(e) => notice::show(&format!("Could not remove the network: {e}")),
                }
            }
        });
        let _ = item.append_child(&remove);
        let _ = list.append_child(&item);
    }
    if response.networks.is_empty() {
        let item: HtmlElement = element("li");
        item.set_class_name("item-empty");
        item.set_text_content(Some("No saved networks"));
        let _ = list.append_child(&item);
    }
}

pub fn init() {
    let p = pi();
    let update_add = || {
        let p = pi();
        p.wifi_add_button.set_disabled(p.wifi_ssid_input.value().trim().is_empty());
    };
    on(&p.wifi_ssid_input, "input", Opts::default(), move |_: Event| update_add());
    update_add();
    on_async_click(&p.wifi_add_button, move || async move {
        let p = pi();
        let ssid = p.wifi_ssid_input.value().trim().to_owned();
        match api::add_wifi(ssid.clone(), p.wifi_password_input.value()).await {
            Ok(networks) => {
                show_networks(&networks);
                notice::info(&if networks.access_point {
                    format!(
                        "Joining \"{ssid}\": this setup network goes off now. If the Pi cannot join, it forgets the network and the setup network comes back within a minute."
                    )
                } else {
                    format!("Saved \"{ssid}\": the Pi joins it when it is in range and no other network is connected.")
                });
                p.wifi_ssid_input.set_value("");
                p.wifi_password_input.set_value("");
                update_add();
            }
            Err(e) => notice::show(&format!("Could not add the network: {e}")),
        }
    });

    let update_set = || {
        let p = pi();
        let password = p.password_input.value();
        p.set_password_button.set_disabled(password.is_empty() || password != p.password_confirm_input.value());
    };
    on(&p.password_input, "input", Opts::default(), move |_: Event| update_set());
    on(&p.password_confirm_input, "input", Opts::default(), move |_: Event| update_set());
    update_set();
    on_async_click(&p.set_password_button, move || async move {
        let p = pi();
        match api::set_password(Some(p.password_input.value())).await {
            Ok(info) => {
                // This browser keeps a session; others get the lock screen.
                on_info(&info);
                p.password_input.set_value("");
                p.password_confirm_input.set_value("");
                update_set();
                notice::info("The password is set: other browsers now show the lock screen.");
            }
            Err(e) => notice::show(&format!("Could not set the password: {e}")),
        }
    });
    on_async_click(&p.logout_button, crate::lock::logout);
    on_async_click(&p.remove_password_button, || async {
        if !confirm("Remove the password? Anyone on the network can then use the KVM.") {
            return;
        }
        match api::set_password(None).await {
            Ok(info) => {
                on_info(&info);
                notice::info("The password is removed.");
            }
            Err(e) => notice::show(&format!("Could not remove the password: {e}")),
        }
    });
}
