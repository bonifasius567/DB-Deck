//! Debug-build helpers for checking the UI without clicking around.
//!
//! `DBDECK_OPEN=<connection id>`  select (and expand) a connection in the tree
//! `DBDECK_EXPAND=<a/b/c>`  expand down to the node with path keys a, b, c and select it
//! `DBDECK_TAB=<query|properties|maintenance|logs>`  open a tab for the selected node
//! `DBDECK_QUERY=<text>`  open a Query tab for the connection and run text
//! `DBDECK_FILTER=<text>`  type into the tree's filter box once the path is revealed
//! `DBDECK_ACTION=<name[:string]>`  activate a window action, e.g. `add-connection`
//!   or `remove-connection:redis` (shows the confirmation)
//! `DBDECK_SCREENSHOT=<file.png>`  save a PNG of the window after `DBDECK_SHOT_DELAY` ms
//!   (default 4000), then quit

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use super::window::Window;

pub fn autopilot(win: &Rc<Window>) {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(id) = env("DBDECK_OPEN") {
        let path: Vec<String> = env("DBDECK_EXPAND")
            .map(|p| p.split('/').map(str::to_owned).collect())
            .unwrap_or_default();
        let (tab, query, filter) = (env("DBDECK_TAB"), env("DBDECK_QUERY"), env("DBDECK_FILTER"));
        let w = win.clone();
        let tries = Cell::new(0);
        // Wait for each level to load, then act on the selected node.
        glib::timeout_add_local(Duration::from_millis(250), move || {
            tries.set(tries.get() + 1);
            if !w.explorer.reveal(&id, &path) && tries.get() < 60 {
                return glib::ControlFlow::Continue;
            }
            if let Some(f) = &filter {
                w.explorer.set_filter(f);
            }
            if let Some(ti) = w.explorer.selected() {
                match tab.as_deref() {
                    Some("properties") => w.tabs.open_properties(&ti.ctx, &ti.node),
                    Some("maintenance") => w.tabs.open_maintenance(&ti.ctx),
                    Some("logs") => w.tabs.open_logs(&ti.ctx),
                    Some("query") => {
                        let db = ti.ctx.driver.context_of(&ti.node.path);
                        w.tabs.open_query(&ti.ctx, db, "", false, None);
                    }
                    _ => {}
                }
                if let Some(q) = &query {
                    let db = ti.ctx.driver.context_of(&ti.node.path);
                    w.tabs.open_query(&ti.ctx, db, q, true, None);
                }
            }
            glib::ControlFlow::Break
        });
    }
    if let Some(action) = env("DBDECK_ACTION") {
        let w = win.clone();
        glib::timeout_add_local_once(Duration::from_millis(500), move || {
            let (name, arg) = match action.split_once(':') {
                Some((n, a)) => (n.to_string(), Some(a.to_variant())),
                None => (action.clone(), None),
            };
            if let Err(e) =
                WidgetExt::activate_action(&w.window, &format!("win.{name}"), arg.as_ref())
            {
                eprintln!("dbdeck: DBDECK_ACTION {action}: {e}");
            }
        });
    }
    if let Some(path) = env("DBDECK_SCREENSHOT") {
        let delay = env("DBDECK_SHOT_DELAY")
            .and_then(|d| d.parse().ok())
            .unwrap_or(4000);
        let window = win.window.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            if let Err(e) = screenshot(&window, &path) {
                eprintln!("dbdeck: screenshot failed: {e}");
            }
            // Quit the app: closing the window would only close an open dialog.
            match window.application() {
                Some(app) => app.quit(),
                None => window.close(),
            }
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
