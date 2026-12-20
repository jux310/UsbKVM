//! Contrast probe (feature `contrast-probe`, for `cargo xtask contrast`): text under 4.5:1 (3:1 when
//! large) and control borders (fields, selects, switches) under 3:1, each against the first
//! opaque background of its ancestors with translucent layers composited on top. The page
//! gets it as `window.usbkvmContrast()`, which returns the failures as JSON.

use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{CssStyleDeclaration, Element, HtmlInputElement, HtmlSelectElement, HtmlTextAreaElement};

use crate::dom::{document, parse_float, window};

type Rgba = [f64; 4];

fn style(element: &Element) -> CssStyleDeclaration {
    window().get_computed_style(element).ok().flatten().expect("computed style")
}

fn property(style: &CssStyleDeclaration, name: &str) -> String {
    style.get_property_value(name).unwrap_or_default()
}

/// `rgb(...)` or `rgba(...)`; anything else is transparent.
fn parse(color: &str) -> Rgba {
    let Some(inner) = color
        .find("rgb")
        .and_then(|i| color[i..].find('(').map(|j| i + j + 1))
        .and_then(|start| color[start..].find(')').map(|end| &color[start..start + end]))
    else {
        return [0.0; 4];
    };
    let p: Vec<f64> = inner.split([' ', ',', '/']).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap_or(0.0)).collect();
    if p.len() < 3 {
        return [0.0; 4];
    }
    [p[0], p[1], p[2], p.get(3).copied().unwrap_or(1.0)]
}

fn over(top: Rgba, under: Rgba) -> Rgba {
    let a = top[3];
    [top[0] * a + under[0] * (1.0 - a), top[1] * a + under[1] * (1.0 - a), top[2] * a + under[2] * (1.0 - a), 1.0]
}

fn luminance(c: Rgba) -> f64 {
    let f = |v: f64| {
        let v = v / 255.0;
        if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2])
}

fn ratio(a: Rgba, b: Rgba) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

fn ancestors(element: &Element) -> impl Iterator<Item = Element> + use<> {
    std::iter::successors(Some(element.clone()), |e| e.parent_element())
}

fn opacity(element: &Element) -> f64 {
    ancestors(element).map(|e| property(&style(&e), "opacity").parse::<f64>().unwrap_or(1.0)).product()
}

fn background(element: &Element) -> Rgba {
    let mut layers = Vec::new();
    for e in ancestors(element) {
        let c = parse(&property(&style(&e), "background-color"));
        if c[3] > 0.0 {
            layers.push(c);
            if c[3] >= 1.0 {
                break;
            }
        }
    }
    layers.iter().rev().fold([0.0, 0.0, 0.0, 1.0], |bg, layer| over(*layer, bg))
}

fn visible(element: &Element) -> bool {
    let r = element.get_bounding_client_rect();
    if r.width() == 0.0 || r.height() == 0.0 {
        return false;
    }
    if ancestors(element).any(|e| {
        let s = style(&e);
        property(&s, "visibility") == "hidden" || property(&s, "display") == "none"
    }) {
        return false;
    }
    let (w, h) = (window().inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(0.0), window().inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(0.0));
    r.bottom() > 0.0 && r.right() > 0.0 && r.top() < h && r.left() < w
}

fn disabled(element: &Element) -> bool {
    element.closest(":disabled, [aria-disabled=\"true\"]").ok().flatten().is_some()
        || element.closest("label").ok().flatten().and_then(|l| l.query_selector(":scope > input:disabled").ok().flatten()).is_some()
}

fn name(element: &Element) -> String {
    if !element.id().is_empty() {
        return format!("#{}", element.id());
    }
    let classes = element.class_name();
    let classes: Vec<&str> = classes.split_whitespace().collect();
    let tag = element.tag_name().to_lowercase();
    if classes.is_empty() { tag } else { format!("{tag}.{}", classes.join(".")) }
}

fn has_text(element: &Element) -> bool {
    let nodes = element.child_nodes();
    let text_node = (0..nodes.length()).filter_map(|i| nodes.item(i)).any(|n| n.node_type() == 3 && n.text_content().is_some_and(|t| !t.trim().is_empty()));
    text_node
        || element.dyn_ref::<HtmlTextAreaElement>().is_some_and(|t| !t.value().is_empty())
        || element.is_instance_of::<HtmlSelectElement>()
        || element.dyn_ref::<HtmlInputElement>().is_some_and(|i| i.type_() == "number")
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// The contrast failures of what is on screen now.
pub fn failures() -> Vec<Value> {
    let mut fails = Vec::new();
    let list = document().query_selector_all("body *").expect("selector");
    for element in (0..list.length()).filter_map(|i| list.item(i)).filter_map(|n| n.dyn_into::<Element>().ok()) {
        // Paused UI (USB disconnected) is dimmed on purpose: skip what sits under an opacity < 1.
        if !visible(&element) || disabled(&element) || opacity(&element) < 1.0 {
            continue;
        }
        let s = style(&element);
        if has_text(&element) {
            let bg = background(&element);
            let fg = over(parse(&property(&s, "color")), bg);
            let size = parse_float(&property(&s, "font-size"));
            let large = size >= 24.0 || (size >= 18.66 && property(&s, "font-weight").parse::<f64>().unwrap_or(400.0) >= 700.0);
            let r = ratio(fg, bg);
            if r < if large { 3.0 } else { 4.5 } {
                let text = element.dyn_ref::<HtmlTextAreaElement>().map(|t| t.value()).or_else(|| element.text_content()).unwrap_or_default();
                let text: String = text.trim().chars().take(30).collect();
                fails.push(json!({"kind": "text", "el": name(&element), "text": text, "ratio": round2(r)}));
            }
        }
        if element.matches("select, textarea, input[type=\"number\"], input[type=\"text\"], input[type=\"password\"], .switch").unwrap_or(false) {
            let parent_bg = element.parent_element().map(|p| background(&p)).unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let border = over(parse(&property(&s, "border-top-color")), parent_bg);
            let fill = over(parse(&property(&s, "background-color")), parent_bg);
            // 3:1 against what surrounds it, from the border or from the fill.
            let r = ratio(border, parent_bg).max(ratio(fill, parent_bg));
            if r < 3.0 {
                fails.push(json!({"kind": "control", "el": name(&element), "ratio": round2(r)}));
            }
        }
    }
    fails
}

/// Puts `usbkvmContrast()` on `window`.
pub fn install() {
    let probe = Closure::<dyn Fn() -> String>::new(|| Value::Array(failures()).to_string());
    let _ = js_sys::Reflect::set(&window(), &"usbkvmContrast".into(), probe.as_ref());
    probe.forget();
}
