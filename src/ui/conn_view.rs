//! Content page of one connection: header with tabs + pod controls.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;

use super::browser::Browser;
use super::logs::LogsPage;
use super::maintenance::MaintenancePage;
use super::query::QueryPage;
use super::{Ctx, glib_escape};
use crate::podman::{self, PodState};
use crate::runtime;

pub struct ConnView {
    pub page: adw::NavigationPage,
    ctx: Rc<Ctx>,
    banner: adw::Banner,
    pill: gtk::Label,
    pod_button: gtk::Button,
    maintenance: Rc<MaintenancePage>,
    query: Rc<QueryPage>,
    stack: adw::ViewStack,
    state: Cell<Option<PodState>>,
}

impl ConnView {
    /// `on_pod_changed` asks the window to refresh pod states right away.
    pub fn new(ctx: Rc<Ctx>, on_pod_changed: Rc<dyn Fn()>) -> Rc<Self> {
        let stack = adw::ViewStack::new();

        let query = QueryPage::new(ctx.clone());
        let open_query: Rc<dyn Fn()> = {
            let stack = stack.clone();
            Rc::new(move || stack.set_visible_child_name("query"))
        };
        let browser = {
            let (query, open_query) = (query.clone(), open_query.clone());
            Browser::new(
                ctx.clone(),
                Rc::new(move |p| {
                    open_query();
                    query.run_text(p.database, &p.text);
                }),
            )
        };
        let logs = LogsPage::new(ctx.clone());

        // Pod start/stop shared by the header button, banner and maintenance tab.
        let pod_action: Rc<dyn Fn(&'static str)> = {
            let ctx = ctx.clone();
            let refresh = on_pod_changed.clone();
            Rc::new(move |action| {
                let Some(pod) = ctx.conn.pod.clone() else {
                    return;
                };
                let (ctx, refresh) = (ctx.clone(), refresh.clone());
                let driver = ctx.driver.clone();
                ctx.toast(format!("podman pod {action} {pod}…"));
                runtime::spawn(
                    async move {
                        let r = podman::pod_action(pod, action).await;
                        // Old connections are dead after a stop/restart.
                        driver.disconnect().await;
                        r
                    },
                    move |r| {
                        match r {
                            Ok(()) => ctx.toast(format!("Pod {}: {action} selesai", ctx.conn.name)),
                            Err(e) => ctx.error(&e),
                        }
                        refresh();
                    },
                );
            })
        };
        let maintenance = MaintenancePage::new(
            ctx.clone(),
            query.clone(),
            open_query.clone(),
            pod_action.clone(),
        );

        stack.add_titled_with_icon(
            &browser.widget,
            Some("browse"),
            "Jelajah",
            "folder-open-symbolic",
        );
        stack.add_titled_with_icon(
            &query.widget,
            Some("query"),
            "Query",
            "utilities-terminal-symbolic",
        );
        stack.add_titled_with_icon(
            &maintenance.widget,
            Some("maintenance"),
            "Perawatan",
            "emblem-system-symbolic",
        );
        if ctx.conn.container.is_some() {
            stack.add_titled_with_icon(
                &logs.widget,
                Some("logs"),
                "Log",
                "text-x-generic-symbolic",
            );
        }

        // Load tab contents lazily when they are first shown.
        {
            let (browser, logs, maintenance) = (browser.clone(), logs.clone(), maintenance.clone());
            let checked = Cell::new(false);
            stack.connect_visible_child_name_notify(move |s| {
                match s.visible_child_name().as_deref() {
                    Some("browse") => browser.ensure_loaded(),
                    Some("logs") => logs.reload(),
                    Some("maintenance") if !checked.replace(true) => maintenance.check_version(),
                    _ => {}
                }
            });
        }

        let switcher = adw::ViewSwitcher::builder()
            .stack(&stack)
            .policy(adw::ViewSwitcherPolicy::Wide)
            .build();
        let header = adw::HeaderBar::builder().title_widget(&switcher).build();

        let pill = gtk::Label::new(None);
        pill.add_css_class("status-pill");
        let pod_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
        let reconnect = super::icon_button("network-wired-symbolic", "Putuskan & sambung ulang");
        header.pack_end(&reconnect);
        if ctx.conn.pod.is_some() {
            header.pack_end(&pod_button);
            header.pack_end(&pill);
        }

        let banner = adw::Banner::builder().button_label("Jalankan pod").build();

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&banner);
        toolbar.set_content(Some(&stack));
        let bottom = adw::ViewSwitcherBar::builder().stack(&stack).build();
        toolbar.add_bottom_bar(&bottom);

        // Narrow windows: move the tabs to the bottom bar.
        let bin = adw::BreakpointBin::builder()
            .child(&toolbar)
            .width_request(360)
            .height_request(320)
            .build();
        let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            640.0,
            adw::LengthUnit::Sp,
        ));
        bp.add_setter(&switcher, "visible", Some(&false.to_value()));
        bp.add_setter(&bottom, "reveal", Some(&true.to_value()));
        bin.add_breakpoint(bp);

        let page = adw::NavigationPage::builder()
            .title(glib_escape(&ctx.conn.name))
            .child(&bin)
            .build();
        page.set_tag(Some(&ctx.conn.id));

        let this = Rc::new(Self {
            page,
            ctx,
            banner,
            pill,
            pod_button,
            maintenance,
            query: query.clone(),
            stack: stack.clone(),
            state: Cell::new(None),
        });

        {
            let pa = pod_action.clone();
            this.banner.connect_button_clicked(move |_| pa("start"));
        }
        {
            let t = this.clone();
            let pa = pod_action.clone();
            this.pod_button.connect_clicked(move |_| {
                pa(if t.state.get().is_some_and(PodState::is_up) {
                    "stop"
                } else {
                    "start"
                })
            });
        }
        {
            let ctx = this.ctx.clone();
            let browser = browser.clone();
            reconnect.connect_clicked(move |_| {
                let driver = ctx.driver.clone();
                let browser = browser.clone();
                runtime::spawn(async move { driver.disconnect().await }, move |()| {
                    browser.reload()
                });
            });
        }

        stack.set_visible_child_name("browse");
        browser.ensure_loaded();
        this
    }

    /// Switch to the Query tab and run `text`.
    pub fn run_query(&self, text: &str) {
        self.stack.set_visible_child_name("query");
        self.query.run_text(None, text);
    }

    pub fn set_pod_state(&self, state: PodState) {
        if self.ctx.conn.pod.is_none() || self.state.get() == Some(state) {
            return;
        }
        let was_down = self.state.get().is_some_and(|s| !s.is_up());
        self.state.set(Some(state));

        for c in ["running", "degraded", "stopped", "missing"] {
            self.pill.remove_css_class(c);
        }
        self.pill.add_css_class(state.css_class());
        self.pill.set_text(state.label());

        let up = state.is_up();
        self.pod_button.set_icon_name(if up {
            "media-playback-stop-symbolic"
        } else {
            "media-playback-start-symbolic"
        });
        self.pod_button
            .set_tooltip_text(Some(if up { "Hentikan pod" } else { "Jalankan pod" }));
        self.pod_button
            .set_sensitive(state != PodState::Missing && state != PodState::Unknown);

        let pod = self.ctx.conn.pod.as_deref().unwrap_or_default();
        match state {
            PodState::Stopped => {
                self.banner.set_title(&glib_escape(&format!(
                    "Pod '{pod}' berhenti — database tidak bisa diakses"
                )));
                self.banner.set_button_label(Some("Jalankan pod"));
                self.banner.set_revealed(true);
            }
            PodState::Missing => {
                self.banner.set_title(&glib_escape(&format!(
                    "Pod '{pod}' belum dibuat — jalankan setup.sh dulu"
                )));
                self.banner.set_button_label(None);
                self.banner.set_revealed(true);
            }
            _ => self.banner.set_revealed(false),
        }
        self.maintenance.set_pod_state(state);
        if was_down && up {
            self.ctx.toast(format!(
                "{} berjalan — server mungkin butuh beberapa detik untuk siap",
                self.ctx.conn.name
            ));
        }
    }
}
