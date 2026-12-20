//! The keys panel over the screen: its style, the side it sits on (dragged or chosen) and its
//! offset along that side, and whether it fits beside the screen image.

use std::cell::{Cell, RefCell};

use web_sys::{DragEvent, Event, HtmlButtonElement, HtmlCanvasElement, HtmlDivElement, HtmlSelectElement, PointerEvent};

use crate::dom::{
    CAPTURE_ACTIVE, CAPTURE_PASSIVE, Listener, Opts, by_id, clear_timeout, has_class, has_touchscreen, js_num, listener, on, parse_float, query_all,
    set_timeout, toggle_class, window,
};
use crate::settings;

const POSITIONS: [&str; 4] = ["left", "right", "top", "bottom"];
const POSITION_SETTING: &str = "keyPanelSide";
const OFFSET_SETTING: &str = "keyPanelOffset";

struct Overlay {
    screen_container: HtmlDivElement,
    screen_canvas: HtmlCanvasElement,
    grip_button: HtmlButtonElement,
    area: HtmlDivElement,
    container: HtmlDivElement,
    drop_areas: Vec<HtmlDivElement>,
    style_select: HtmlSelectElement,
    position_select: HtmlSelectElement,
    styles: Vec<String>,
    /// Pointer (x, y) and offset where a drag started.
    start: Cell<(f64, f64, f64)>,
    position: Cell<&'static str>,
    offset: Cell<f64>,
    dragover: RefCell<Option<Listener>>,
}

thread_local! {
    static OVERLAY: &'static Overlay = Box::leak(Box::new(Overlay::new()));
}

fn overlay() -> &'static Overlay {
    OVERLAY.with(|o| *o)
}

impl Overlay {
    fn new() -> Self {
        let style_select: HtmlSelectElement = by_id("key-panel-style");
        let options = style_select.options();
        let styles = (0..options.length())
            .filter_map(|i| options.item(i))
            .filter_map(|o| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlOptionElement>(o).ok())
            .map(|o| o.value())
            .collect();
        Self {
            screen_container: by_id("screen-frame"),
            screen_canvas: by_id("screen-canvas"),
            grip_button: by_id("key-panel-grip"),
            area: by_id("key-panel-area"),
            container: by_id("key-panel"),
            drop_areas: query_all(".overlay-drop-area"),
            style_select,
            position_select: by_id("key-panel-side"),
            styles,
            start: Cell::new((0.0, 0.0, 0.0)),
            position: Cell::new("left"),
            offset: Cell::new(0.0),
            dragover: RefCell::new(None),
        }
    }

    fn set_style(&self, value: &str) {
        self.style_select.set_value(value);
        for style in &self.styles {
            toggle_class(&self.area, style, style == value);
        }
    }

    fn set_dragging(&self, value: bool) {
        toggle_class(&self.area, "dragging", value);
        on_screen_size_changed();
        if value {
            let mut dragover = self.dragover.borrow_mut();
            if dragover.is_none() {
                *dragover = Some(listener(&window(), "dragover", CAPTURE_PASSIVE, |event: DragEvent| overlay().update_offset(&event)));
            }
        } else {
            if let Some(l) = self.dragover.borrow_mut().take() {
                l.remove();
            }
            settings::set(OFFSET_SETTING, settings::number(self.offset.get()));
        }
    }

    fn set_position(&self, target: &HtmlDivElement, save: bool) {
        for position in POSITIONS {
            if toggle_class(&self.area, position, has_class(target, position)) {
                self.position.set(position);
                self.offset.set(0.0);
                self.position_select.set_value(position);
                if save {
                    settings::set(POSITION_SETTING, position.into());
                    settings::set(OFFSET_SETTING, 0.into());
                }
            }
        }
    }

    fn drop_area(&self, position: &str) -> &HtmlDivElement {
        self.drop_areas.iter().find(|a| has_class(a, position)).expect("drop area")
    }

    fn is_vertical(&self) -> bool {
        matches!(self.position.get(), "left" | "right")
    }

    fn update_offset(&self, event: &DragEvent) {
        let (x0, y0, offset0) = self.start.get();
        let (x, y) = (f64::from(event.screen_x()), f64::from(event.screen_y()));
        let (along, across) = if self.is_vertical() { (y - y0, x - x0) } else { (x - x0, y - y0) };
        if across.abs() < 50.0 {
            self.set_offset(offset0 + along);
        }
    }

    fn set_offset(&self, offset: f64) {
        let style = self.area.style();
        let _ = style.set_property("--overlay-offset", &format!("{}px", js_num(offset)));
        let _ = style.set_property("--overlay-offset-clamp-x", &format!("{}px", (f64::from(self.container.offset_width()) / 2.0).ceil()));
        let _ = style.set_property("--overlay-offset-clamp-y", &format!("{}px", (f64::from(self.container.offset_height()) / 2.0).ceil()));
        self.offset.set(offset);
    }

    /// Free space between the screen image and the container edge on that side, minus the
    /// room the panel needs, and the distance from the container's center to the image's edge
    /// on that side.
    fn area_margin(&self, position: &str, drop_area: &HtmlDivElement) -> (f64, f64) {
        let width = f64::from(self.screen_container.offset_width());
        let height = f64::from(self.screen_container.offset_height());
        let canvas = &self.screen_canvas;
        let (left, top) = (f64::from(canvas.offset_left()), f64::from(canvas.offset_top()));
        let gap = match position {
            "left" => left,
            "right" => width - left - f64::from(canvas.offset_width()),
            "top" => top,
            _ => height - top - f64::from(canvas.offset_height()),
        };
        let vertical = matches!(position, "left" | "right");
        let half = (if vertical { width } else { height }) / 2.0;
        let needed = f64::from(if vertical { drop_area.offset_width() } else { drop_area.offset_height() });
        (gap - needed.max(self.panel_thickness()), half - gap)
    }

    /// The panel's size across its side: its keys' short dimension plus the area's padding.
    fn panel_thickness(&self) -> f64 {
        let padding = window()
            .get_computed_style(&self.area)
            .ok()
            .flatten()
            .map(|s| {
                parse_float(&s.get_property_value("padding-left").unwrap_or_default()) + parse_float(&s.get_property_value("padding-right").unwrap_or_default())
            })
            .unwrap_or(f64::NAN);
        let padding = if padding.is_nan() || padding == 0.0 { 16.0 } else { padding };
        f64::from(self.container.offset_width().min(self.container.offset_height())) + padding
    }
}

/// Places the panel again after the screen, the window or the toolbar changed size.
pub fn on_screen_size_changed() {
    const FIXED_CLASS: &str = "fixed";
    let o = overlay();
    for position in POSITIONS {
        let drop_area = o.drop_area(position);
        let (margin, distance) = o.area_margin(position, drop_area);
        let can_be_fixed = if has_class(drop_area, FIXED_CLASS) { margin >= 1.0 } else { margin > 10.0 };
        let property = format!("--overlay-distance-{position}");
        let style = o.screen_container.style();
        if can_be_fixed {
            let _ = style.set_property(&property, &format!("{}px", distance.ceil()));
        } else {
            let _ = style.remove_property(&property);
        }
        toggle_class(drop_area, FIXED_CLASS, can_be_fixed);
        if has_class(&o.area, position) {
            toggle_class(&o.area, FIXED_CLASS, can_be_fixed);
        }
    }
    o.set_offset(o.offset.get());
}

pub fn init() {
    let o = overlay();
    if has_touchscreen() {
        o.set_style("slim");
        o.set_position(o.drop_area("bottom"), false);
    }

    settings::link_visibility_toggle("keyPanelOpen", &o.grip_button, &o.area, "closed", |_| {});
    settings::link_select("keyPanelStyle", &o.style_select, |value| {
        overlay().set_style(&value);
        on_screen_size_changed();
    });

    on(&o.position_select, "change", Opts::default(), |_: Event| {
        let o = overlay();
        o.set_position(o.drop_area(&o.position_select.value()), true);
        on_screen_size_changed();
    });

    if let Some(saved) = settings::get_str(POSITION_SETTING)
        && POSITIONS.contains(&saved.as_str())
    {
        o.set_position(o.drop_area(&saved), false);
    }
    if let Some(offset) = settings::get_num(OFFSET_SETTING)
        && offset != 0.0
    {
        o.set_offset(offset);
    }

    on(&o.grip_button, "dragstart", Opts::default(), |_: Event| overlay().set_dragging(true));

    on(&o.area, "pointerdown", CAPTURE_ACTIVE, |event: PointerEvent| {
        let o = overlay();
        o.start.set((f64::from(event.screen_x()), f64::from(event.screen_y()), o.offset.get()));
    });

    for area in &o.drop_areas {
        let target = area.clone();
        on(area, "dragenter", Opts::default(), move |event: DragEvent| {
            let o = overlay();
            o.set_position(&target, false);
            o.start.set((f64::from(event.screen_x()), f64::from(event.screen_y()), o.offset.get()));
        });
        on(area, "dragover", Opts::default(), |event: Event| event.prevent_default());
        let target = area.clone();
        on(area, "drop", Opts::default(), move |event: Event| {
            event.prevent_default();
            let o = overlay();
            o.set_position(&target, true);
            o.set_dragging(false);
        });
    }

    on(&window(), "dragend", CAPTURE_PASSIVE, |_: Event| overlay().set_dragging(false));

    let deferred = Cell::new(0);
    on(&window(), "resize", Opts::default(), move |_: Event| {
        on_screen_size_changed();
        clear_timeout(deferred.get());
        deferred.set(set_timeout(100, on_screen_size_changed));
    });

    on_screen_size_changed();
}
