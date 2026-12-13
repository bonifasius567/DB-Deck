//! Debug-build helpers for checking the UI without clicking around.
//!
//! `DBDECK_OPEN=<connection id>`  select (and expand) a connection in the tree
//! `DBDECK_EXPAND=<a/b/c>`  expand down to the node with path keys a, b, c and select it
//! `DBDECK_TAB=<query|properties|maintenance|logs|export|import>`  open a tab (or the
//!   Export / Import dialog) for the selected node
//! `DBDECK_QUERY=<text>`  open a Query tab for the connection and run text
//! `DBDECK_TOOL=<beautify|comment|explain|snippets|find|replace|shortcuts|goto|more>`  with DBDECK_QUERY: put the text in
//!   the editor without running it, then use that Query-tab tool
//! `DBDECK_COMPLETE=<text>`  open a Query tab with text (not run) and show the
//!   suggestion popup at `‸` in the text (or at its end)
//! `DBDECK_FILTER=<text>`  type into the tree's filter box once the path is revealed
//! `DBDECK_ACTION=<name[:string]>`  activate a window action, e.g. `add-connection`
//!   or `remove-connection:redis` (shows the confirmation)
//! `DBDECK_RESIZE=<column>:<px>`  set the width of a result grid column, as dragging
//!   its header border does (applied 1.5 s before the screenshot)
//! `DBDECK_SCROLL_X=end`  scroll the result grid to its right edge before the screenshot
//! `DBDECK_SIDEBAR=<show|hide>`  show or hide the Object Explorer after 2.5 s
//! `DBDECK_SIZE=<width>x<height>`  resize the window first (to check narrow layouts)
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
    if let Some((w, h)) = env("DBDECK_SIZE").and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?))
    }) {
        win.window.set_default_size(w, h);
    }
    if let Some(sidebar) = env("DBDECK_SIDEBAR") {
        let split = win.split.clone();
        glib::timeout_add_local_once(Duration::from_millis(2500), move || {
            split.set_show_sidebar(sidebar == "show")
        });
    }
    if let Some(id) = env("DBDECK_OPEN") {
        let path: Vec<String> = env("DBDECK_EXPAND")
            .map(|p| p.split('/').map(str::to_owned).collect())
            .unwrap_or_default();
        let (tab, query, filter) = (env("DBDECK_TAB"), env("DBDECK_QUERY"), env("DBDECK_FILTER"));
        let complete = env("DBDECK_COMPLETE");
        let tool = env("DBDECK_TOOL");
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
                    Some(t @ ("export" | "import")) => {
                        let db = ti
                            .ctx
                            .driver
                            .context_of(&ti.node.path)
                            .unwrap_or_else(|| ti.node.label.clone());
                        if t == "export" {
                            super::transfer::present_export(&ti.ctx, &db);
                        } else {
                            super::transfer::present_import(&ti.ctx, Some(&db), Rc::new(|| {}));
                        }
                    }
                    Some("query") => {
                        let db = ti.ctx.driver.context_of(&ti.node.path);
                        w.tabs.open_query(&ti.ctx, db, "", false, None);
                    }
                    _ => {}
                }
                if let Some(q) = &query {
                    let db = ti.ctx.driver.context_of(&ti.node.path);
                    let page = w.tabs.open_query(&ti.ctx, db, q, tool.is_none(), None);
                    if let Some(tool) = tool.clone() {
                        glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                            page.debug_tool(&tool)
                        });
                    }
                }
                if let Some(text) = &complete {
                    let db = ti.ctx.driver.context_of(&ti.node.path);
                    let offset = text.split('‸').next().unwrap_or_default().chars().count();
                    let text = text.replace('‸', "");
                    let page = w.tabs.open_query(&ti.ctx, db, &text, false, None);
                    // Give the schema objects time to load first.
                    glib::timeout_add_local_once(Duration::from_millis(1500), move || {
                        page.show_completion_at(offset as i32)
                    });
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
            .and_then(|d| d.parse::<u64>().ok())
            .unwrap_or(4000);
        let window = win.window.clone();
        let (resize, scroll_x) = (env("DBDECK_RESIZE"), env("DBDECK_SCROLL_X"));
        if resize.is_some() || scroll_x.is_some() {
            let window = window.clone();
            let at = delay.saturating_sub(1500);
            glib::timeout_add_local_once(Duration::from_millis(at), move || {
                adjust_grid(&window, resize.as_deref(), scroll_x.is_some())
            });
        }
        // Redraw everything first, so no widget is captured from an old frame.
        let w = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay.saturating_sub(500)), move || {
            let mut stack = vec![w.upcast::<gtk::Widget>()];
            while let Some(widget) = stack.pop() {
                widget.queue_draw();
                let mut child = widget.first_child();
                while let Some(c) = child {
                    child = c.next_sibling();
                    stack.push(c);
                }
            }
        });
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

/// Resize a column of the first visible result grid and/or scroll it to the right.
fn adjust_grid(window: &adw::ApplicationWindow, resize: Option<&str>, scroll_end: bool) {
    let mut stack = vec![window.clone().upcast::<gtk::Widget>()];
    let mut grid = None;
    while let Some(widget) = stack.pop() {
        if widget.is_mapped() {
            if let Some(view) = widget.downcast_ref::<gtk::ColumnView>() {
                grid = Some(view.clone());
                break;
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            stack.push(c.clone());
            child = c.next_sibling();
        }
    }
    let Some(view) = grid else {
        eprintln!("dbdeck: no result grid to adjust");
        return;
    };
    if let Some((col, px)) = resize.and_then(|r| r.split_once(':')) {
        let column = col
            .parse::<u32>()
            .ok()
            .and_then(|i| view.columns().item(i))
            .and_downcast::<gtk::ColumnViewColumn>();
        match (column, px.parse::<i32>()) {
            (Some(c), Ok(px)) => c.set_fixed_width(px),
            _ => eprintln!("dbdeck: bad DBDECK_RESIZE {col}:{px}"),
        }
    }
    if scroll_end {
        if let Some(scroll) = view.ancestor(gtk::ScrolledWindow::static_type()) {
            let adj = scroll.downcast::<gtk::ScrolledWindow>().unwrap().hadjustment();
            glib::idle_add_local_once(move || adj.set_value(adj.upper() - adj.page_size()));
        }
    }
}

fn screenshot(window: &adw::ApplicationWindow, path: &str) -> anyhow::Result<()> {
    let (w, h) = (window.width() as f64, window.height() as f64);
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, w, h);
    // Popovers are separate surfaces: draw open ones under what they point at.
    let mut stack = vec![window.clone().upcast::<gtk::Widget>()];
    while let Some(widget) = stack.pop() {
        let mut child = widget.first_child();
        while let Some(c) = child {
            stack.push(c.clone());
            child = c.next_sibling();
        }
        let Some(popover) = widget.downcast_ref::<gtk::Popover>() else {
            continue;
        };
        if !popover.is_mapped() {
            continue;
        }
        let Some(parent) = popover.parent() else {
            continue;
        };
        let rect = match popover.pointing_to() {
            (true, r) => r,
            _ => gtk::gdk::Rectangle::new(0, 0, parent.width(), parent.height()),
        };
        let anchor = gtk::graphene::Point::new(rect.x() as f32, (rect.y() + rect.height()) as f32);
        let Some(at) = parent.compute_point(window, &anchor) else {
            continue;
        };
        snapshot.save();
        snapshot.translate(&at);
        gtk::WidgetPaintable::new(Some(popover)).snapshot(
            &snapshot,
            popover.width() as f64,
            popover.height() as f64,
        );
        snapshot.restore();
    }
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
