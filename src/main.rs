//! DB Deck — a libadwaita app to connect to and maintain the local databases
//! created by setup.sh (PostgreSQL, SQL Server, MongoDB, Redis, Kafka in Podman pods).

mod beautify;
mod completion;
mod config;
mod driver;
mod fsutil;
mod model;
mod podman;
mod runtime;
mod secret;
mod tls;
mod transfer;
mod ui;

use adw::prelude::*;

const APP_ID: &str = "dev.local.DbDeck";

fn main() -> gtk::glib::ExitCode {
    tls::install_provider();
    // Start the I/O runtime before any window exists.
    runtime::runtime();

    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(config::DEFAULT_CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
    app.connect_activate(|app| {
        if let Some(win) = app.active_window() {
            win.present();
            return;
        }
        let win = ui::window::Window::new(app);
        win.window.present();
        #[cfg(debug_assertions)]
        ui::debug::autopilot(&win);
        // The window's signal handlers hold `Rc<Window>` clones, keeping the controller alive.
    });
    app.run()
}
