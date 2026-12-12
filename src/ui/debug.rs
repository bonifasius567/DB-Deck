//! Debug-build helpers for checking the UI without clicking around.
//!
//! `DBDECK_OPEN=<connection id>`  select a connection at startup
//! `DBDECK_TAB=<browse|query|maintenance|logs>`  switch to a tab
//! `DBDECK_QUERY=<text>`  run text in the Query tab
//! `DBDECK_SCREENSHOT=<file.png>`  save a PNG of the window after 4 s, then quit

use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use super::window::Window;

pub fn autopilot(win: &Rc<Window>) {
    if let Ok(id) = std::env::var("DBDECK_OPEN") {
        win.open(&id);
    }
    if let Ok(tab) = std::env::var("DBDECK_TAB") {
        let w = win.clone();
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if let Some(stack) = find::<adw::ViewStack>(w.window.upcast_ref()) {
                stack.set_visible_child_name(&tab);
            }
        });
    }
    if let Ok(q) = std::env::var("DBDECK_QUERY") {
        let w = win.clone();
        glib::timeout_add_local_once(Duration::from_millis(600), move || w.run_query(&q));
    }
    if let Ok(path) = std::env::var("DBDECK_SCREENSHOT") {
        let window = win.window.clone();
        glib::timeout_add_local_once(Duration::from_secs(4), move || {
            if let Err(e) = screenshot(&window, &path) {
                eprintln!("dbdeck: screenshot failed: {e}");
            }
            window.close();
        });
    }
}

fn screenshot(window: &adw::ApplicationWindow, path: &str) -> anyhow::Result<()> {
    let (w, h) = (window.width() as f64, window.height() as f64);
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, w, h);
    let node = snapshot
        .to_node()
        .ok_or_else(|| anyhow::anyhow!("empty snapshot"))?;
    let renderer = window
        .renderer()
        .ok_or_else(|| anyhow::anyhow!("no renderer"))?;
    let texture = renderer.render_texture(&node, None);
    texture.save_to_png(path)?;
    Ok(())
}

/// First descendant of type `T` that is currently mapped.
pub fn find<T: IsA<gtk::Widget>>(root: &gtk::Widget) -> Option<T> {
    let mut child = root.first_child();
    while let Some(c) = child {
        if c.is_mapped() {
            if let Ok(t) = c.clone().downcast::<T>() {
                return Some(t);
            }
            if let Some(t) = find::<T>(&c) {
                return Some(t);
            }
        }
        child = c.next_sibling();
    }
    None
}
