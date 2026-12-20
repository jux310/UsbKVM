//! Keyboard layouts from <https://kbdlayout.info/> for the web UI.
//!
//! `cargo xtask kbd-download OUTPUT_DIR < klids.txt` reads `KLID<TAB>notes` lines, finds
//! each layout's file name and downloads its "XML for processing" (15 s apart, to be kind to
//! the site), printing `KLID<TAB>name<TAB>notes`.
//!
//! `cargo xtask kbd-convert [-s] [-o] [-p] FILE.xml...` converts them into the web UI's
//! layout files (`crates/webui/static/kvm/kbd/<id>.json`): each character to the steps that
//! type it, `-s` as HID usages (what the web UI and the agent API read) and without it as
//! key names. The characters are sorted, so the output is deterministic.

use std::collections::{BTreeMap, HashMap};

/// Windows virtual key to `KeyboardEvent.code`, for modifiers.
fn vk_code(vk: &str) -> Option<&'static str> {
    Some(match vk {
        "VK_MENU" => "AltLeft",
        "VK_LMENU" => "AltLeft",
        "VK_RMENU" => "AltRight",
        "VK_OEM_4" => "BracketLeft",
        "VK_OEM_6" => "BracketRight",
        "VK_CAPITAL" => "CapsLock",
        "VK_OEM_COMMA" => "Comma",
        "VK_CONTROL" => "ControlLeft",
        "VK_LCONTROL" => "ControlLeft",
        "VK_RCONTROL" => "ControlRight",
        "VK_OEM_8" => "ControlRight",
        "VK_DELETE" => "Delete",
        "VK_0" => "Digit0",
        "VK_1" => "Digit1",
        "VK_2" => "Digit2",
        "VK_3" => "Digit3",
        "VK_4" => "Digit4",
        "VK_5" => "Digit5",
        "VK_6" => "Digit6",
        "VK_7" => "Digit7",
        "VK_8" => "Digit8",
        "VK_9" => "Digit9",
        "VK_OEM_PLUS" => "Equal",
        "VK_RETURN" => "Enter",
        "VK_OEM_102" => "IntlBackslash",
        "VK_A" => "KeyA",
        "VK_B" => "KeyB",
        "VK_C" => "KeyC",
        "VK_D" => "KeyD",
        "VK_E" => "KeyE",
        "VK_F" => "KeyF",
        "VK_G" => "KeyG",
        "VK_H" => "KeyH",
        "VK_I" => "KeyI",
        "VK_J" => "KeyJ",
        "VK_K" => "KeyK",
        "VK_L" => "KeyL",
        "VK_M" => "KeyM",
        "VK_N" => "KeyN",
        "VK_O" => "KeyO",
        "VK_P" => "KeyP",
        "VK_Q" => "KeyQ",
        "VK_R" => "KeyR",
        "VK_S" => "KeyS",
        "VK_T" => "KeyT",
        "VK_U" => "KeyU",
        "VK_V" => "KeyV",
        "VK_W" => "KeyW",
        "VK_X" => "KeyX",
        "VK_Y" => "KeyY",
        "VK_Z" => "KeyZ",
        "VK_OEM_MINUS" => "Minus",
        "VK_OEM_7" => "Quote",
        "VK_OEM_PERIOD" => "Period",
        "VK_OEM_1" => "Semicolon",
        "VK_SHIFT" => "ShiftLeft",
        "VK_LSHIFT" => "ShiftLeft",
        "VK_RSHIFT" => "ShiftRight",
        "VK_OEM_2" => "Slash",
        "VK_SPACE" => "Space",
        "VK_TAB" => "Tab",
        _ => return None,
    })
}

/// Scan code (set 1) to `KeyboardEvent.code`, for the keys that type characters.
fn sc_code(sc: u32) -> Option<&'static str> {
    Some(match sc {
        0x29 => "Backquote",
        0x2b => "Backslash",
        0x1a => "BracketLeft",
        0x1b => "BracketRight",
        0x33 => "Comma",
        0x0b => "Digit0",
        0x02 => "Digit1",
        0x03 => "Digit2",
        0x04 => "Digit3",
        0x05 => "Digit4",
        0x06 => "Digit5",
        0x07 => "Digit6",
        0x08 => "Digit7",
        0x09 => "Digit8",
        0x0a => "Digit9",
        0x0d => "Equal",
        0x1c => "Enter",
        0x56 => "IntlBackslash",
        0x1e => "KeyA",
        0x30 => "KeyB",
        0x2e => "KeyC",
        0x20 => "KeyD",
        0x12 => "KeyE",
        0x21 => "KeyF",
        0x22 => "KeyG",
        0x23 => "KeyH",
        0x17 => "KeyI",
        0x24 => "KeyJ",
        0x25 => "KeyK",
        0x26 => "KeyL",
        0x32 => "KeyM",
        0x31 => "KeyN",
        0x18 => "KeyO",
        0x19 => "KeyP",
        0x10 => "KeyQ",
        0x13 => "KeyR",
        0x1f => "KeyS",
        0x14 => "KeyT",
        0x16 => "KeyU",
        0x2f => "KeyV",
        0x11 => "KeyW",
        0x2d => "KeyX",
        0x15 => "KeyY",
        0x2c => "KeyZ",
        0x0c => "Minus",
        0x28 => "Quote",
        0x34 => "Period",
        0x27 => "Semicolon",
        0x35 => "Slash",
        0x39 => "Space",
        0x0f => "Tab",
        _ => return None,
    })
}

/// Number pad scan codes: their characters come from the main keys.
const SC_NUMPAD: [u32; 16] = [0xe035, 0x37, 0x4a, 0x47, 0x48, 0x49, 0x4b, 0x4c, 0x4d, 0x4f, 0x50, 0x51, 0x52, 0x53, 0xe01c, 0x4e];

/// Characters that are keys of their own (Enter, Tab, ...), not text.
const EXCLUDED_CHARS: [&str; 8] = ["", "\r", "\n", "\t", "\u{8}", "\u{7f}", "\u{1b}", "\u{3}"];

#[derive(Debug)]
struct Element {
    name: String,
    attrs: HashMap<String, String>,
    children: Vec<Element>,
}

/// `&amp;` and the other XML entities, and `&#NNN;` (one UTF-16 unit, as the files use).
fn decode_entities(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let end = rest[start..].find(';').ok_or_else(|| format!("Invalid entity at: {}", &rest[start..]))? + start;
        let entity = &rest[start + 1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "apos" => out.push('\''),
            "quot" => out.push('"'),
            _ => {
                let code: u32 = entity.strip_prefix('#').and_then(|n| n.parse().ok()).ok_or_else(|| format!("Invalid entity: &{entity};"))?;
                out.push(char::from_u32(code & 0xffff).ok_or_else(|| format!("Unpaired surrogate in &{entity};"))?);
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The small XML subset of the kbdlayout.info files: elements with attributes, no text.
fn parse_xml(xml: &str) -> Result<Vec<Element>, String> {
    fn attrs(mut s: &str) -> Result<HashMap<String, String>, String> {
        let mut attrs = HashMap::new();
        s = s.trim();
        while !s.is_empty() {
            let eq = s.find("=\"").filter(|&i| i > 0 && s[..i].chars().all(|c| c.is_alphanumeric() || c == '_'));
            let eq = eq.ok_or_else(|| format!("Invalid XML attribute at: {}", s.chars().take(50).collect::<String>()))?;
            let value_end = s[eq + 2..].find('"').ok_or("Unterminated XML attribute")? + eq + 2;
            attrs.insert(s[..eq].to_owned(), decode_entities(&s[eq + 2..value_end])?);
            s = s[value_end + 1..].trim();
        }
        Ok(attrs)
    }

    fn elements(xml: &mut &str) -> Result<Vec<Element>, String> {
        let mut out = Vec::new();
        loop {
            *xml = xml.trim_start();
            if xml.is_empty() || xml.starts_with("</") {
                return Ok(out);
            }
            if xml.starts_with("<?") || xml.starts_with("<!--") {
                let close = if xml.starts_with("<?") { "?>" } else { "-->" };
                let end = xml.find(close).ok_or("Unterminated XML declaration or comment")?;
                *xml = &xml[end + close.len()..];
                continue;
            }
            let body = xml.strip_prefix('<').ok_or_else(|| format!("Invalid XML at: {}", xml.chars().take(50).collect::<String>()))?;
            let end = body.find('>').ok_or("Unterminated XML tag")?;
            let tag = &body[..end];
            let (tag, empty) = match tag.strip_suffix('/') {
                Some(tag) => (tag, true),
                None => (tag, false),
            };
            let name_end = tag.find(char::is_whitespace).unwrap_or(tag.len());
            let name = tag[..name_end].to_owned();
            let attrs = attrs(&tag[name_end..])?;
            *xml = &body[end + 1..];
            let children = if empty { Vec::new() } else { elements(xml)? };
            if !empty {
                let closing = format!("</{name}>");
                *xml = xml.trim_start().strip_prefix(closing.as_str()).ok_or_else(|| format!("Missing closing tag {name}"))?;
            }
            out.push(Element { name, attrs, children });
        }
    }

    let mut rest = xml.trim_start_matches('\u{feff}');
    elements(&mut rest)
}

#[derive(Clone, Debug)]
struct KeyDef {
    scancode: u32,
    text: String,
    modifiers: Vec<String>,
    dead_key_of: Option<String>,
}

fn text_attr(element: &Element) -> Result<Option<String>, String> {
    if let Some(text) = element.attrs.get("Text").filter(|t| !t.is_empty()) {
        return Ok(Some(text.clone()));
    }
    let Some(code) = element.attrs.get("TextCodepoints").filter(|c| !c.is_empty()) else { return Ok(None) };
    let code = u32::from_str_radix(code, 16).map_err(|_| format!("Invalid TextCodepoints {code}"))?;
    if code == 0 {
        return Ok(None);
    }
    // One UTF-16 unit, as String.fromCharCode gives it.
    Ok(Some(char::from_u32(code & 0xffff).ok_or_else(|| format!("Unpaired surrogate U+{code:04X}"))?.to_string()))
}

fn key_defs(layout: &Element) -> Result<Vec<KeyDef>, String> {
    let physical = layout.children.first().filter(|_| layout.name == "KeyboardLayout").filter(|p| p.name == "PhysicalKeys");
    let physical = physical.ok_or("Invalid XML schema, expected <KeyboardLayout><PhysicalKeys>")?;
    let mut defs = Vec::new();
    for pk in &physical.children {
        if pk.name != "PK" {
            return Err("Invalid XML schema, expected <PK>".into());
        }
        let vk = pk.attrs.get("VK").filter(|v| !v.is_empty());
        let sc = u32::from_str_radix(pk.attrs.get("SC").map_or("0", String::as_str), 16).unwrap_or(0);
        if vk.is_none() || sc == 0 || SC_NUMPAD.contains(&sc) {
            continue;
        }
        for result in &pk.children {
            if result.name != "Result" {
                return Err("Invalid XML schema, expected <Result>".into());
            }
            let modifiers = result.attrs.get("With").filter(|w| !w.is_empty()).map_or_else(Vec::new, |w| w.split(' ').map(str::to_owned).collect());
            if let Some(text) = text_attr(result)? {
                defs.push(KeyDef { scancode: sc, text, modifiers: modifiers.clone(), dead_key_of: None });
            }
            for table in &result.children {
                if table.name != "DeadKeyTable" {
                    return Err("Invalid XML schema, expected <DeadKeyTable>".into());
                }
                for dead in &table.children {
                    if dead.name != "Result" {
                        return Err("Invalid XML schema, expected <Result>".into());
                    }
                    if let (Some(text), Some(with)) = (text_attr(dead)?, dead.attrs.get("With").filter(|w| !w.is_empty())) {
                        defs.push(KeyDef { scancode: sc, text, modifiers: modifiers.clone(), dead_key_of: Some(with.clone()) });
                    }
                }
            }
        }
    }
    // Plain keys before dead key sequences, fewer modifiers first, then by text: this order
    // decides which of the several ways to type a character wins below. Stable.
    defs.sort_by(|a, b| {
        a.dead_key_of
            .is_some()
            .cmp(&b.dead_key_of.is_some())
            .then(a.modifiers.len().cmp(&b.modifiers.len()))
            .then_with(|| a.text.encode_utf16().cmp(b.text.encode_utf16()))
    });
    Ok(defs)
}

/// The steps that type one key of `def`: one chord (modifiers first), plus the steps of the
/// key typed after it when it is a dead key.
fn key_steps(def: &KeyDef, right_alt_is_alt_gr: bool, all: &[KeyDef]) -> Option<Vec<Vec<String>>> {
    let base = sc_code(def.scancode)?;
    let has = |modifier: &str| def.modifiers.iter().any(|x| x == modifier);
    let mut chord = Vec::with_capacity(def.modifiers.len() + 1);
    for modifier in &def.modifiers {
        if right_alt_is_alt_gr && modifier == "VK_CONTROL" && has("VK_MENU") {
            continue;
        }
        let code = if right_alt_is_alt_gr && modifier == "VK_MENU" && has("VK_CONTROL") { "AltRight" } else { vk_code(modifier)? };
        chord.push(code.to_owned());
    }
    chord.push(base.to_owned());
    let mut steps = vec![chord];
    if let Some(dead) = &def.dead_key_of {
        let Some(next) = all.iter().find(|k| k.dead_key_of.is_none() && &k.text == dead) else {
            eprintln!("No key steps for '{dead}'");
            return None;
        };
        let Some(next_steps) = key_steps(next, right_alt_is_alt_gr, &[]) else {
            eprintln!("No key steps for '{dead}' (cannot build its chord)");
            return None;
        };
        steps.extend(next_steps);
    }
    Some(steps)
}

/// The HID usages of the steps of one key; a name without a usage skips the character.
fn hid_steps(steps: &[Vec<String>]) -> Option<Vec<Vec<u8>>> {
    let mut usages = Vec::with_capacity(steps.len());
    for chord in steps {
        let mut group = Vec::with_capacity(chord.len());
        for key in chord {
            let usage = webui::keys::js_key_to_hid(key, "");
            if usage == 0 {
                eprintln!("No HID usage for key {key}");
                return None;
            }
            group.push(usage);
        }
        usages.push(group);
    }
    Some(usages)
}

pub fn convert(xml: &str, hid: bool) -> Result<String, String> {
    let layout = parse_xml(xml)?.into_iter().next().ok_or("XML is empty")?;
    let defs = key_defs(&layout)?;
    let right_alt_is_alt_gr = layout.attrs.get("RightAltIsAltGr").is_some_and(|v| v == "true");

    // The first key of a character in the order above wins; keys whose steps cannot be
    // built are skipped. Sorted by character, so the output is deterministic.
    let mut by_name: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    for def in &defs {
        if EXCLUDED_CHARS.contains(&def.text.as_str()) || def.modifiers.iter().any(|x| x == "VK_CAPITAL") {
            continue;
        }
        if let Some(steps) = key_steps(def, right_alt_is_alt_gr, &defs) {
            by_name.entry(def.text.clone()).or_insert(steps);
        }
    }
    let json = if hid {
        let mut by_usage: BTreeMap<String, Vec<Vec<u8>>> = BTreeMap::new();
        for (text, steps) in &by_name {
            if let Some(steps) = hid_steps(steps) {
                by_usage.insert(text.clone(), steps);
            }
        }
        serde_json::to_string(&by_usage)
    } else {
        serde_json::to_string(&by_name)
    };
    Ok(json.expect("serializable"))
}

pub fn convert_files(args: &[String]) -> Result<(), String> {
    let (mut hid, mut stdout, mut print_names) = (false, false, false);
    for arg in args {
        match arg.as_str() {
            "-s" => hid = true,
            "-o" => stdout = true,
            "-p" => print_names = true,
            path => {
                if print_names {
                    eprintln!("{path}");
                }
                let json =
                    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}")).and_then(|xml| convert(&xml, hid)).map_err(|e| format!("{path}: {e}"))?;
                if stdout {
                    println!("{json}");
                } else {
                    let out = path.strip_suffix(".xml").or_else(|| path.strip_suffix(".XML")).unwrap_or(path);
                    std::fs::write(format!("{out}.json"), json).map_err(|e| format!("{out}.json: {e}"))?;
                }
            }
        }
    }
    Ok(())
}

pub fn download(args: &[String]) -> Result<(), String> {
    let [output_dir] = args else {
        return Err("usage: cargo xtask kbd-download OUTPUT_DIR < klids.txt".into());
    };
    let output_dir = std::path::Path::new(output_dir);
    // The layout page redirects to its file name: read the redirect instead of following it.
    let agent: ureq::Agent = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false).build().into();
    for line in std::io::stdin().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let (klid, notes) = line.split_once('\t').unwrap_or((line.as_str(), ""));
        if !klid.is_empty() {
            if klid.len() != 8 || !klid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("Invalid KLID: {klid}"));
            }
            eprintln!("{klid}: fetching file name ...");
            let response = agent.get(format!("https://kbdlayout.info/{klid}/")).call().map_err(|e| format!("{klid}: {e}"))?;
            let location = response.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or_default();
            let name = location.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_owned();
            if name.is_empty() {
                return Err(format!("KLID {klid} not found"));
            }
            println!("{klid}\t{name}\t{notes}");
            let file = output_dir.join(format!("{name}.xml"));
            if file.exists() {
                eprintln!("{klid}: file exists: {name}");
            } else {
                eprintln!("{klid}: downloading layout {name} ...");
                let mut response = agent.get(format!("https://kbdlayout.info/{name}/download/xml")).call().map_err(|e| format!("{name}: {e}"))?;
                let xml = response.body_mut().read_to_vec().map_err(|e| format!("{name}: {e}"))?;
                std::fs::write(&file, xml).map_err(|e| format!("{}: {e}", file.display()))?;
            }
        }
        eprintln!("Waiting ...");
        std::thread::sleep(std::time::Duration::from_secs(15));
    }
    Ok(())
}
