use crate::{
    app::Kind,
    config::{self, Config, SharedConfig},
    dashboard_style as style,
    i18n::{tr, trf},
    place_search::PlaceSearch,
    studio::Studio,
};
use eframe::egui;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, Receiver},
};
use std::time::Duration;
use windows::{
    core::w,
    Win32::{
        Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::CreateMutexW,
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
};

pub const TITLE: &str = "BetterTaskbar Dashboard";
const PAGE_MESSAGE: u32 = WM_APP + 42;
static REQUESTED: AtomicUsize = AtomicUsize::new(usize::MAX);
const ACTION_MESSAGE: u32 = PAGE_MESSAGE + 1;
static REQUESTED_ACTION: AtomicUsize = AtomicUsize::new(usize::MAX);
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    General,
    Widgets,
    Weather,
    Calendar,
    Mail,
    NowPlaying,
    Departures,
    News,
    Usage,
    Studio,
    About,
}
impl Page {
    /// The settings page of a widget.
    pub fn of(kind: Kind) -> Self {
        match kind {
            Kind::Weather => Self::Weather,
            Kind::Calendar(_) => Self::Calendar,
            Kind::Mail(_) => Self::Mail,
            Kind::NowPlaying => Self::NowPlaying,
            Kind::Departures(_) => Self::Departures,
            Kind::News => Self::News,
            Kind::Usage(_) => Self::Usage,
        }
    }
    /// Pages with a Save button for their own settings.
    fn has_settings(self) -> bool {
        matches!(
            self,
            Self::Weather
                | Self::Calendar
                | Self::Mail
                | Self::NowPlaying
                | Self::Departures
                | Self::News
        )
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Widgets => "widgets",
            Self::Weather => "weather",
            Self::Calendar => "calendar",
            Self::Mail => "mail",
            Self::NowPlaying => "now-playing",
            Self::Departures => "departures",
            Self::News => "news",
            Self::Usage => "usage",
            Self::Studio => "studio",
            Self::About => "about",
        }
    }
    pub fn parse(key: &str) -> Self {
        match key {
            "general" => Self::General,
            "weather" => Self::Weather,
            "calendar" => Self::Calendar,
            "mail" => Self::Mail,
            "now-playing" => Self::NowPlaying,
            "departures" => Self::Departures,
            "news" => Self::News,
            "usage" => Self::Usage,
            "studio" => Self::Studio,
            "about" => Self::About,
            _ => Self::Widgets,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::General => tr("General"),
            Self::Widgets => tr("Widgets"),
            Self::Weather => tr("Weather"),
            Self::Calendar => tr("Calendar"),
            Self::Mail => tr("Mail"),
            Self::NowPlaying => tr("Now Playing"),
            Self::Departures => tr("Next Departure"),
            Self::News => tr("News"),
            Self::Usage => tr("Usage providers"),
            Self::Studio => tr("Theme Studio"),
            Self::About => tr("About"),
        }
    }
    const ALL: [Self; 11] = [
        Self::General,
        Self::Widgets,
        Self::Weather,
        Self::Calendar,
        Self::Mail,
        Self::NowPlaying,
        Self::Departures,
        Self::News,
        Self::Usage,
        Self::Studio,
        Self::About,
    ];
}

pub fn open(page: Page) {
    open_request(page as usize);
}

fn settings_request(kind: Kind) -> usize {
    Page::ALL.len() + kind.index()
}

fn decode_page_request(code: usize) -> Option<(Page, Option<Kind>)> {
    if let Some(&page) = Page::ALL.get(code) {
        return Some((page, None));
    }
    let &kind = Kind::ALL.get(code.checked_sub(Page::ALL.len())?)?;
    Some((Page::of(kind), Some(kind)))
}

pub fn open_settings(kind: Kind) {
    open_request(settings_request(kind));
}

fn startup_page_request() -> Option<usize> {
    std::env::args().find_map(|a| {
        a.strip_prefix("--settings-request=")
            .and_then(|s| s.parse().ok())
    })
}

fn open_request(code: usize) {
    let Some((page, _)) = decode_page_request(code) else {
        return;
    };
    if let Some(hwnd) = crate::shell::find_by_title(TITLE) {
        unsafe {
            let _ = PostMessageW(Some(hwnd), PAGE_MESSAGE, WPARAM(code), LPARAM(0));
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
        return;
    }
    if let Err(e) = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .arg(format!("--dashboard={}", page.key()))
            .arg(format!("--settings-request={code}"))
            .spawn()
    }) {
        crate::log::line("dashboard", &format!("Cannot open dashboard: {e}"));
    }
}

/// Codes for `open_action`: one slot per widget, each with room for
/// "no preselection" plus every action.
const ACTION_SLOTS: usize = 8;
const _: () = assert!(crate::click_action::Action::ALL.len() < ACTION_SLOTS);

/// Open the selected widget's editor, optionally preselecting an unsaved mode.
pub fn open_action(kind: Kind, action: Option<crate::click_action::Action>) {
    let mode = action
        .and_then(|a| {
            crate::click_action::Action::ALL
                .iter()
                .position(|v| *v == a)
        })
        .map_or(0, |i| i + 1);
    let code = kind.index() * ACTION_SLOTS + mode;
    if let Some(hwnd) = crate::shell::find_by_title(TITLE) {
        open(Page::Widgets);
        unsafe {
            let _ = PostMessageW(Some(hwnd), ACTION_MESSAGE, WPARAM(code), LPARAM(0));
        }
    } else if let Err(e) = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .arg("--dashboard=widgets")
            .arg(format!("--edit-action={code}"))
            .spawn()
    }) {
        crate::log::line("dashboard", &format!("Cannot open action settings: {e}"));
    }
}

/// A Microsoft 365 sign-in running in the background.
struct SignIn {
    /// Started from the Mail page (else Calendar): that page's source is
    /// switched to Microsoft 365 when it succeeds.
    kind: Kind,
    /// The settings signed in with.
    with: config::M365Cfg,
    rx: Receiver<SignInEvent>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The device code to show, once Microsoft has sent it.
    prompt: Option<crate::m365::Prompt>,
    /// The browser sign-in page, to open again if the first tab was closed.
    browser_url: Option<String>,
}

enum SignInEvent {
    Code(crate::m365::Prompt),
    Done(Result<crate::m365::CompletedSignIn, String>),
}

struct Dashboard {
    cfg: SharedConfig,
    base: Config,
    draft: Config,
    page: Page,
    search: PlaceSearch,
    stop_search: crate::place_search::StopSearch,
    new_feed: crate::config::FeedSource,
    /// The Lines box as typed. Kept apart from the parsed list, so a comma
    /// just typed is not dropped before the next number follows it.
    lines_text: String,
    dep_slot: u8,
    mail_slot: u8,
    calendar_slot: u8,
    notice: Option<(bool, String)>,
    test: Option<Receiver<Result<String, String>>>,
    test_configuration: Option<(Kind, Config)>,
    sign_in: Option<SignIn>,
    studio: Studio,
    #[cfg(debug_assertions)]
    preview_frame: usize,
    hooked: bool,
    close_prompt: bool,
    last_refresh: std::time::Instant,
    action_focus: Option<Kind>,
}
impl Dashboard {
    fn new(ctx: &egui::Context, page: Page) -> Self {
        style::configure(ctx);
        let cfg = config::shared();
        let base = cfg.lock().unwrap().clone();
        let studio = Studio::new(Kind::Weather, &base);
        let mut dashboard = Self {
            cfg,
            base: base.clone(),
            draft: base,
            page,
            search: PlaceSearch::default(),
            stop_search: Default::default(),
            new_feed: Default::default(),
            lines_text: String::new(),
            dep_slot: 0,
            mail_slot: 0,
            calendar_slot: 0,
            notice: None,
            test: None,
            test_configuration: None,
            sign_in: None,
            studio,
            #[cfg(debug_assertions)]
            preview_frame: 0,
            hooked: false,
            close_prompt: false,
            last_refresh: std::time::Instant::now(),
            action_focus: None,
        };
        if let Some(code) = startup_page_request() {
            dashboard.focus_page(code);
        }
        if let Some(code) = std::env::args().find_map(|a| {
            a.strip_prefix("--edit-action=")
                .and_then(|s| s.parse().ok())
        }) {
            dashboard.focus_action(code);
        }
        dashboard
    }
    fn focus_page(&mut self, code: usize) {
        if let Some((page, kind)) = decode_page_request(code) {
            self.page = page;
            if let Some(kind) = kind {
                self.select_slot(kind);
            }
        }
    }
    fn focus_action(&mut self, code: usize) {
        if let Some(&kind) = Kind::ALL
            .get(code / ACTION_SLOTS)
            .filter(|k| k.exists(&self.draft))
        {
            self.page = Page::Widgets;
            if let Some(&action) = (code % ACTION_SLOTS)
                .checked_sub(1)
                .and_then(|i| crate::click_action::Action::ALL.get(i))
            {
                kind.state_mut(&mut self.draft).double_click.action = Some(action);
            }
            self.action_focus = Some(kind);
        }
    }
    fn dirty(&self) -> bool {
        self.base.weather != self.draft.weather
            || self.base.calendar != self.draft.calendar
            || self.base.calendar_slots != self.draft.calendar_slots
            || self.base.mail != self.draft.mail
            || self.base.mail_slots != self.draft.mail_slots
            || self.base.m365 != self.draft.m365
            || self.base.departures != self.draft.departures
            || self.base.departure_slots != self.draft.departure_slots
            || self.base.news != self.draft.news
            || Kind::ALL
                .into_iter()
                .any(|k| k.state(&self.base).double_click != k.state(&self.draft).double_click)
            || self.studio.dirty()
    }
    fn save(&mut self, all: bool) -> bool {
        let mut draft = settings_for_save(&self.base, &self.draft, self.page, all);
        if let Err(error) = validate(&draft) {
            self.notice = Some((false, error));
            return false;
        }
        let base = self.base.clone();
        // A sign-in belongs to one app and tenant. If either changed, the
        // stored refresh token is for the old one: drop it, not just the
        // displayed account name, so it cannot come back on a re-entry.
        let identity_changed = (
            draft.m365.client_id.trim().to_ascii_lowercase(),
            draft.m365.tenant.trim().to_ascii_lowercase(),
        ) != (
            base.m365.client_id.trim().to_ascii_lowercase(),
            base.m365.tenant.trim().to_ascii_lowercase(),
        );
        match config::try_update_checked(&self.cfg, |latest| {
            merge_settings(latest, &base, &draft);
            validate(latest)
        }) {
            Ok(()) => {
                let sign_out_error = if identity_changed {
                    crate::m365::sign_out()
                        .and_then(|()| config::try_update(&self.cfg, |c| c.m365.account.clear()))
                        .map(|()| {
                            draft.m365.account.clear();
                            self.draft.m365.account.clear();
                        })
                        .err()
                } else {
                    None
                };
                self.base.weather = draft.weather.clone();
                self.base.calendar = draft.calendar.clone();
                if all || self.page == Page::Calendar {
                    let saved = self.cfg.lock().unwrap().calendar_slots.clone();
                    self.base.calendar_slots.clone_from(&saved);
                    self.draft.calendar_slots = saved;
                }
                self.base.mail = draft.mail.clone();
                if all || self.page == Page::Mail {
                    let saved = self.cfg.lock().unwrap().mail_slots.clone();
                    self.base.mail_slots.clone_from(&saved);
                    self.draft.mail_slots = saved;
                }
                if sign_out_error.is_none() {
                    self.base.m365 = draft.m365.clone();
                }
                self.base.departures = draft.departures.clone();
                if all || self.page == Page::Departures {
                    let saved = self.cfg.lock().unwrap().departure_slots.clone();
                    self.base.departure_slots.clone_from(&saved);
                    self.draft.departure_slots = saved;
                }
                self.base.news = draft.news.clone();
                let latest = self.cfg.lock().unwrap();
                for kind in crate::app::user_facing_kinds(&latest) {
                    if (all || page_includes_widget(self.page, kind))
                        && kind.exists(&self.base)
                        && kind.exists(&self.draft)
                    {
                        let action = kind.state(&latest).double_click.clone();
                        kind.state_mut(&mut self.base).double_click = action.clone();
                        kind.state_mut(&mut self.draft).double_click = action;
                    }
                }
                drop(latest);
                let saved = sign_out_error.is_none();
                self.notice = Some(match sign_out_error {
                    Some(error) => (false, error),
                    None => (
                        true,
                        tr("Settings saved. Widgets pick up changes automatically.").into(),
                    ),
                });
                saved
            }
            Err(error) => {
                self.notice = Some((false, error));
                false
            }
        }
    }
    fn refresh(&mut self) {
        if self.last_refresh.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_refresh = std::time::Instant::now();
        config::refresh(&self.cfg);
        let fresh = self.cfg.lock().unwrap().clone();
        self.cancel_missing_slot_work(&fresh);
        macro_rules! sync {
            ($field:ident) => {
                if self.draft.$field == self.base.$field {
                    self.draft.$field = fresh.$field.clone();
                    self.base.$field = fresh.$field.clone();
                }
            };
        }
        sync!(weather);
        sync!(calendar);
        refresh_slots(
            &mut self.base.calendar_slots,
            &mut self.draft.calendar_slots,
            &fresh.calendar_slots,
        );
        sync!(mail);
        refresh_slots(
            &mut self.base.mail_slots,
            &mut self.draft.mail_slots,
            &fresh.mail_slots,
        );
        sync!(m365);
        sync!(departures);
        refresh_slots(
            &mut self.base.departure_slots,
            &mut self.draft.departure_slots,
            &fresh.departure_slots,
        );
        if !Kind::Departures(self.dep_slot).exists(&self.draft) {
            self.select_departure_slot(0);
        }
        sync!(news);
        for kind in crate::app::user_facing_kinds(&fresh) {
            if !kind.exists(&self.draft) || !kind.exists(&self.base) {
                continue;
            }
            kind.state_mut(&mut self.draft).double_click.refresh_from(
                &mut kind.state_mut(&mut self.base).double_click,
                &kind.state(&fresh).double_click,
            );
        }
    }

    fn save_action(&mut self, kind: Kind) {
        if !kind.exists(&self.draft) || !kind.exists(&self.base) {
            self.notice = Some((false, tr("This pill no longer exists.").into()));
            return;
        }
        let draft = kind.state(&self.draft).double_click.clone();
        let base = kind.state(&self.base).double_click.clone();
        let result = config::try_update_checked(&self.cfg, |latest| {
            if !kind.exists(latest) {
                return Err(tr("This pill no longer exists.").into());
            }
            draft.merge_into(&base, &mut kind.state_mut(latest).double_click);
            kind.state(latest)
                .double_click
                .resolve(kind, latest)
                .map(|_| ())
        });
        match result {
            Ok(()) => {
                let saved = kind.state(&self.cfg.lock().unwrap()).double_click.clone();
                kind.state_mut(&mut self.base).double_click = saved.clone();
                kind.state_mut(&mut self.draft).double_click = saved;
                self.notice = Some((
                    true,
                    trf(
                        "{widget} double-click action saved.",
                        &[("widget", &kind.display_name(&self.draft))],
                    ),
                ));
            }
            Err(error) => self.notice = Some((false, error)),
        }
    }

    fn discard_page(&mut self) {
        self.draft = settings_for_save(&self.draft, &self.base, self.page, false);
        self.notice = None;
    }

    fn action_settings(&mut self, ui: &mut egui::Ui, kind: Kind) {
        use crate::click_action::{Action, Target};
        if !kind.exists(&self.draft) {
            return;
        }
        ui.push_id(("double-click", kind.key()), |ui| {
            let default_url = kind.default_url(&self.draft);
            let click = &mut kind.state_mut(&mut self.draft).double_click;
            let mut action = click.action(kind);
            ui.horizontal(|ui| {
                let label = ui.label(tr("On double-click"));
                egui::ComboBox::from_id_salt("mode").selected_text(action.label_for(kind)).show_ui(ui, |ui| {
                    for a in Action::for_kind(kind) { ui.selectable_value(&mut action, a, a.label_for(kind)); }
                }).response.labelled_by(label.id);
            });
            if action != click.action(kind) { click.action = Some(action); }
            match action {
                Action::OpenUrl => {
                    let label = ui.label("URL");
                    ui.add(egui::TextEdit::singleline(&mut click.url).hint_text(&default_url).desired_width(ui.available_width())).labelled_by(label.id);
                    ui.label(egui::RichText::new(trf("Blank uses {url}", &[("url", &default_url)])).color(style::MUTED));
                }
                Action::Refresh => { ui.label(egui::RichText::new(tr("Fetches this widget’s data again. Repeated requests wait for the 30-second cooldown.")).color(style::MUTED)); }
                Action::OpenItem => {
                    let text = match kind {
                        Kind::News => tr("Opens the article for the headline on screen. The headline holds still while you click."),
                        Kind::NowPlaying => tr("Brings up the app that is playing."),
                        _ => tr("Opens what the widget shows."),
                    };
                    ui.label(egui::RichText::new(text).color(style::MUTED));
                }
                Action::LaunchApp => {
                    let label = ui.label(tr("Application (.exe)"));
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut click.app).hint_text("C:\\Program Files\\App\\App.exe").desired_width((ui.available_width() - 100.0).max(120.0))).labelled_by(label.id);
                        if ui.button(tr("Browse…")).clicked() {
                            if let Some(path) = crate::click_action::choose_app() { click.app = path; }
                        }
                    });
                }
            }
            let valid = kind.state(&self.draft).double_click.resolve(kind, &self.draft);
            if let Err(error) = &valid { ui.colored_label(style::DANGER, error); }
            else if let Ok(Target::App(path)) = &valid {
                if !path.is_file() { ui.colored_label(style::MUTED, tr("This app is not currently at that path.")); }
            }
            let dirty = kind.state(&self.draft).double_click != kind.state(&self.base).double_click;
            ui.horizontal(|ui| {
                if ui.add_enabled(dirty && valid.is_ok() && kind.exists(&self.base), egui::Button::new(tr("Apply action")).fill(style::ACCENT)).clicked() { self.save_action(kind); }
                if ui.add_enabled(dirty, egui::Button::new(tr("Discard action edits"))).clicked() {
                    kind.state_mut(&mut self.draft).double_click = kind.state(&self.base).double_click.clone();
                }
            });
        });
    }
    fn widget_toggle(&mut self, ui: &mut egui::Ui, kind: Kind) {
        let mut enabled = kind.state(&self.cfg.lock().unwrap()).enabled;
        if style::toggle(ui, &mut enabled).changed() {
            let result = config::try_update_checked(&self.cfg, |c| {
                if !kind.exists(c) {
                    return Err(tr("This pill no longer exists.").into());
                }
                let state = kind.state_mut(c);
                state.enabled = enabled;
                state.visible = enabled;
                Ok(())
            });
            if let Err(error) = result {
                self.notice = Some((false, error));
            }
        }
    }

    fn select_slot(&mut self, kind: Kind) {
        match kind {
            Kind::Mail(slot) => self.mail_slot = slot,
            Kind::Calendar(slot) => self.calendar_slot = slot,
            Kind::Departures(slot) => self.select_departure_slot(slot),
            _ => {}
        }
    }

    fn add_slot(&mut self, family: fn(u8) -> Kind) {
        let mut added = 0;
        let result = config::try_update_checked(&self.cfg, |latest| {
            added = match family(0) {
                Kind::Mail(_) => latest.add_mail_slot(),
                Kind::Calendar(_) => latest.add_calendar_slot(),
                Kind::Departures(_) => latest.add_departure_slot(),
                _ => unreachable!(),
            }
            .ok_or_else(|| tr("All pill slots are in use.").to_owned())?;
            Ok(())
        });
        if let Err(error) = result {
            self.notice = Some((false, error));
            return;
        }
        let kind = family(added);
        let latest = self.cfg.lock().unwrap();
        for target in [&mut self.base, &mut self.draft] {
            match kind {
                Kind::Mail(slot) => {
                    target
                        .mail_slots
                        .insert(slot, latest.mail_slots[&slot].clone());
                }
                Kind::Calendar(slot) => {
                    target
                        .calendar_slots
                        .insert(slot, latest.calendar_slots[&slot].clone());
                }
                Kind::Departures(slot) => {
                    target
                        .departure_slots
                        .insert(slot, latest.departure_slots[&slot].clone());
                }
                _ => unreachable!(),
            }
        }
        drop(latest);
        self.page = Page::of(kind);
        self.select_slot(kind);
    }

    fn slot_row(&mut self, ui: &mut egui::Ui, family: fn(u8) -> Kind, limit: u8, selected: u8) {
        ui.horizontal_wrapped(|ui| {
            for slot in 0..limit {
                let kind = family(slot);
                if kind.exists(&self.draft)
                    && ui
                        .selectable_label(selected == slot, (slot + 1).to_string())
                        .on_hover_text(kind.display_name(&self.draft))
                        .clicked()
                {
                    self.select_slot(kind);
                }
            }
            if ui.button("+").on_hover_text(tr("Add")).clicked() {
                self.add_slot(family);
            }
            if selected != 0 && ui.button(tr("Remove this pill")).clicked() {
                self.remove_slot(family(selected));
                self.select_slot(family(0));
            }
        });
        ui.add_space(12.0);
    }

    fn remove_slot(&mut self, kind: Kind) {
        match kind {
            Kind::Mail(slot) => {
                self.draft.mail_slots.remove(&slot);
            }
            Kind::Calendar(slot) => {
                self.draft.calendar_slots.remove(&slot);
            }
            Kind::Departures(slot) => self.draft.remove_departure_slot(slot),
            _ => unreachable!(),
        }
        self.cancel_slot_work(|target| target == kind);
    }

    fn cancel_missing_slot_work(&mut self, fresh: &Config) {
        self.cancel_slot_work(|kind| !kind.exists(fresh));
    }

    fn cancel_slot_work(&mut self, removed: impl Fn(Kind) -> bool) {
        if self.sign_in.as_ref().is_some_and(|work| removed(work.kind)) {
            self.sign_in
                .take()
                .unwrap()
                .cancel
                .store(true, Ordering::SeqCst);
        }
        if self
            .test_configuration
            .as_ref()
            .is_some_and(|(kind, _)| removed(*kind))
        {
            self.test = None;
            self.test_configuration = None;
            self.notice = None;
        }
    }

    fn widgets(&mut self, ui: &mut egui::Ui, usage_only: bool) {
        style::heading(
            ui,
            if usage_only {
                tr("Usage providers")
            } else {
                tr("Widgets")
            },
            if usage_only {
                tr("Usage widgets use the sign-in from each provider’s app or CLI.")
            } else {
                tr("Choose what lives on your taskbar. Each widget has its own settings and theme.")
            },
        );
        if !usage_only {
            ui.menu_button(tr("Add widget"), |ui| {
                for family in [
                    Kind::Mail as fn(u8) -> Kind,
                    Kind::Calendar,
                    Kind::Departures,
                ] {
                    if ui.button(family(0).label()).clicked() {
                        self.add_slot(family);
                        ui.close();
                    }
                }
            });
        }
        let current = self.cfg.lock().unwrap().clone();
        if usage_only {
            style::group(ui, |ui| {
                ui.label(egui::RichText::new(tr("Refresh")).size(16.0).strong());
                ui.horizontal(|ui| {
                    for minutes in config::USAGE_REFRESH_CHOICES {
                        let chosen = current.usage_refresh().as_secs() == minutes * 60;
                        if ui
                            .selectable_label(
                                chosen,
                                trf("Every {minutes} min", &[("minutes", &minutes)]),
                            )
                            .clicked()
                            && !chosen
                        {
                            if let Err(error) =
                                config::try_update(&self.cfg, |c| c.usage_refresh_minutes = minutes)
                            {
                                self.notice = Some((false, error));
                            }
                        }
                    }
                });
                ui.colored_label(
                    style::MUTED,
                    tr("How often each enabled provider is asked for its usage. Less often means fewer requests to the provider."),
                );
            });
            ui.add_space(12.0);
        }
        for kind in crate::app::user_facing_kinds(&current) {
            if usage_only && !matches!(kind, Kind::Usage(_)) {
                continue;
            }
            style::group(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(kind.display_name(&current))
                                .size(16.0)
                                .strong(),
                        );
                        ui.label(egui::RichText::new(description(kind)).color(style::MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.widget_toggle(ui, kind);
                    });
                });
                ui.horizontal(|ui| {
                    // On the Usage page the providers' settings are this page:
                    // a Settings button would lead back to itself.
                    if (Page::of(kind) != Page::Usage || !usage_only)
                        && ui.button(tr("Settings")).clicked()
                    {
                        self.page = Page::of(kind);
                        self.select_slot(kind);
                    }
                    if ui.button(tr("Edit theme")).clicked() {
                        self.studio.select(kind, &current);
                        self.page = Page::Studio;
                    }
                    let mut placement = kind.state(&current).placement;
                    egui::ComboBox::from_id_salt(("widget-placement", kind.key()))
                        .selected_text(match placement {
                            config::Placement::Taskbar => tr("Taskbar"),
                            config::Placement::Desktop => tr("Desktop"),
                            config::Placement::Floating => tr("Floating"),
                        })
                        .show_ui(ui, |ui| {
                            for (p, label) in [
                                (config::Placement::Taskbar, tr("Taskbar")),
                                (config::Placement::Desktop, tr("Desktop")),
                                (config::Placement::Floating, tr("Floating")),
                            ] {
                                ui.selectable_value(&mut placement, p, label);
                            }
                        });
                    if placement != kind.state(&current).placement {
                        if let Err(error) = config::try_update(&self.cfg, |c| {
                            if kind.exists(c) {
                                kind.state_mut(c).placement = placement;
                            }
                        }) {
                            self.notice = Some((false, error));
                        }
                    }
                    if kind.state(&current).enabled
                        && !kind.state(&current).visible
                        && ui.button(tr("Show widget")).clicked()
                    {
                        if let Err(e) = config::try_update(&self.cfg, |c| {
                            if kind.exists(c) {
                                kind.state_mut(c).visible = true;
                            }
                        }) {
                            self.notice = Some((false, e));
                        }
                    }
                });
                if current.magnetized
                    && kind.state(&current).placement == config::Placement::Taskbar
                {
                    if let Some(message) = crate::magnet::message(kind) {
                        ui.colored_label(style::MUTED, message);
                    }
                }
                if let Kind::Usage(provider) = kind {
                    ui.label(egui::RichText::new(setup(provider)).color(style::MUTED));
                    if kind.state(&current).enabled {
                        ui.colored_label(style::MUTED, crate::widgets::usage::status(provider));
                    }
                }
                let label = trf(
                    "Double-click: {action}",
                    &[(
                        "action",
                        &kind.state(&current).double_click.action(kind).label(),
                    )],
                );
                let focus = self.action_focus == Some(kind);
                let response = egui::CollapsingHeader::new(label)
                    .id_salt(("action-editor", kind.key()))
                    .open(focus.then_some(true))
                    .show(ui, |ui| self.action_settings(ui, kind));
                if focus {
                    response
                        .header_response
                        .scroll_to_me(Some(egui::Align::Center));
                    self.action_focus = None;
                }
            });
            ui.add_space(8.0);
        }
    }
    fn general(&mut self, ui: &mut egui::Ui) {
        style::heading(
            ui,
            tr("General"),
            tr("Settings that apply to every widget and to this window."),
        );
        let current = self.cfg.lock().unwrap().clone();
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Language")).size(16.0).strong());
            let mut language = current.language;
            ui.horizontal(|ui| {
                for choice in crate::i18n::Language::ALL {
                    ui.selectable_value(&mut language, choice, choice.label());
                }
            });
            if language != current.language {
                if let Err(error) = config::try_update(&self.cfg, |c| c.language = language) {
                    self.notice = Some((false, error));
                }
            }
            ui.colored_label(
                style::MUTED,
                tr("The dashboard, the tray menu and the text on the widgets. \
                    Same as Windows shows Norwegian when Windows is set to Norwegian."),
            );
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(
                egui::RichText::new(tr("Taskbar placement"))
                    .size(16.0)
                    .strong(),
            );
            let mut magnetized = current.magnetized;
            if ui
                .checkbox(&mut magnetized, tr("Magnetic taskbar placement"))
                .changed()
            {
                if let Err(error) = config::try_update(&self.cfg, |c| c.magnetized = magnetized) {
                    self.notice = Some((false, error));
                }
            }
            ui.colored_label(
                style::MUTED,
                tr(
                    "Right-side widgets pack toward the notification area and left-side \
                    widgets toward the left edge, and move along when app icons come \
                    and go. Switch it off to keep each widget exactly where you drop it.",
                ),
            );
            ui.add_space(6.0);
            ui.label(tr("Place every widget, as in the tray menu"));
            let common = crate::tray::common_placement(&current);
            ui.horizontal(|ui| {
                for (placement, label) in [
                    (config::Placement::Taskbar, tr("Pin all to taskbar")),
                    (config::Placement::Desktop, tr("Pin all to desktop")),
                    (config::Placement::Floating, tr("Float all on top")),
                ] {
                    if ui
                        .selectable_label(common == Some(placement), label)
                        .clicked()
                    {
                        if let Err(error) = config::try_update(&self.cfg, |c| {
                            for kind in crate::app::user_facing_kinds(c).collect::<Vec<_>>() {
                                if kind.exists(c) {
                                    kind.state_mut(c).placement = placement;
                                };
                            }
                        }) {
                            self.notice = Some((false, error));
                        }
                    }
                }
            });
        });
    }

    fn weather(&mut self, ui: &mut egui::Ui) {
        style::heading(
            ui,
            tr("Weather"),
            tr("Choose a place, keep favorites, or enter coordinates."),
        );
        style::group(ui, |ui| {
            self.widget_toggle(ui, Kind::Weather);
            self.action_settings(ui, Kind::Weather);
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            if let Some(place) = &mut self.draft.weather.place {
                style::field(ui, tr("Place"), &mut place.name, false);
                ui.horizontal(|ui| {
                    ui.label(tr("Latitude"));
                    ui.add(
                        egui::DragValue::new(&mut place.lat)
                            .speed(0.001)
                            .range(-90.0..=90.0)
                            .max_decimals(4),
                    );
                    ui.label(tr("Longitude"));
                    ui.add(
                        egui::DragValue::new(&mut place.lon)
                            .speed(0.001)
                            .range(-180.0..=180.0)
                            .max_decimals(4),
                    );
                });
            } else if ui.button(tr("Set a place")).clicked() {
                self.draft.weather.place = config::WeatherCfg::default().place;
            }
            ui.horizontal(|ui| {
                ui.label(tr("Refresh interval (seconds)"));
                ui.add(
                    egui::DragValue::new(&mut self.draft.weather.refresh_secs).range(1800..=86400),
                );
            });
            if let Some(place) = &self.draft.weather.place {
                if ui.button(tr("Add current place to favorites")).clicked()
                    && !self.draft.weather.favorites.contains(place)
                {
                    self.draft.weather.favorites.push(place.clone());
                }
            }
        });
        ui.add_space(14.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Find a place")).size(16.0).strong());
            if let Some(place) = self.search.ui(ui) {
                if !self.draft.weather.favorites.contains(&place) {
                    self.draft.weather.favorites.push(place.clone());
                }
                self.draft.weather.place = Some(place);
            }
        });
        ui.add_space(14.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Favorites")).size(16.0).strong());
            let mut remove = None;
            if self.draft.weather.favorites.is_empty() {
                ui.colored_label(
                    style::MUTED,
                    tr("No favorites yet. Search for a place or add your current one."),
                );
            }
            for (i, place) in self.draft.weather.favorites.iter().enumerate() {
                ui.push_id(i, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(
                                self.draft.weather.place.as_ref() == Some(place),
                                &place.name,
                            )
                            .clicked()
                        {
                            self.draft.weather.place = Some(place.clone());
                        }
                        if ui.small_button(tr("Remove")).clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = remove {
                self.draft.weather.favorites.remove(i);
            }
        });
    }
    fn connection(&mut self, ui: &mut egui::Ui, mail: bool) {
        let (family, limit, selected) = if mail {
            (
                Kind::Mail as fn(u8) -> Kind,
                config::MAIL_SLOTS,
                self.mail_slot,
            )
        } else {
            (
                Kind::Calendar as fn(u8) -> Kind,
                config::CALENDAR_SLOTS,
                self.calendar_slot,
            )
        };
        if !family(selected).exists(&self.draft) {
            self.select_slot(family(0));
        }
        let slot = if mail {
            self.mail_slot
        } else {
            self.calendar_slot
        };
        let kind = family(slot);
        let microsoft = if mail {
            crate::m365::is_m365(&self.draft.mail_for(slot).unwrap().provider)
        } else {
            crate::m365::is_m365(&self.draft.calendar_for(slot).unwrap().provider)
        };
        style::heading(
            ui,
            &kind.display_name(&self.draft),
            if microsoft {
                tr("Connect a Microsoft 365 account.")
            } else if mail {
                tr("Connect an IMAP server, such as Proton Mail Bridge.")
            } else {
                tr("Connect a CalDAV server, such as iOxide.")
            },
        );
        self.slot_row(ui, family, limit, slot);
        let slot = if mail {
            self.mail_slot
        } else {
            self.calendar_slot
        };
        let kind = family(slot);
        self.widget_toggle(ui, kind);
        style::group(ui, |ui| {
            let name = if mail {
                &mut self.draft.mail_for_mut(slot).unwrap().name
            } else {
                &mut self.draft.calendar_for_mut(slot).unwrap().name
            };
            style::field(ui, tr("Name"), name, false);
            self.action_settings(ui, kind);
        });
        ui.add_space(12.0);
        let m365 = style::group(ui, |ui| {
            let (provider, choices): (&mut String, [(&str, &str); 2]) = if mail {
                (
                    &mut self.draft.mail_for_mut(slot).unwrap().provider,
                    [
                        ("imap", tr("IMAP (Proton Mail Bridge)")),
                        (crate::m365::PROVIDER, "Microsoft 365"),
                    ],
                )
            } else {
                (
                    &mut self.draft.calendar_for_mut(slot).unwrap().provider,
                    [
                        ("caldav", tr("CalDAV (iOxide)")),
                        (crate::m365::PROVIDER, "Microsoft 365"),
                    ],
                )
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(tr("Source"));
                let current = choices
                    .iter()
                    .find(|(key, _)| provider.trim().eq_ignore_ascii_case(key))
                    .map_or(provider.as_str(), |(_, label)| label)
                    .to_owned();
                egui::ComboBox::from_id_salt(if mail {
                    "mail-provider"
                } else {
                    "calendar-provider"
                })
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for (key, label) in choices {
                        ui.selectable_value(provider, key.into(), label);
                    }
                });
            });
            crate::m365::is_m365(provider)
        });
        ui.add_space(12.0);
        if m365 {
            self.m365_settings(ui, kind);
        }
        style::group(ui, |ui| {
            if m365 {
                let (refresh, rotate) = if mail {
                    let c = self.draft.mail_for_mut(slot).unwrap();
                    (&mut c.refresh_secs, Some(&mut c.rotate_secs))
                } else {
                    (
                        &mut self.draft.calendar_for_mut(slot).unwrap().refresh_secs,
                        None,
                    )
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(tr("Refresh interval (seconds)"));
                    ui.add(egui::DragValue::new(refresh).range(30..=86400));
                    if let Some(rotate) = rotate {
                        ui.label(tr("Rotate subject (seconds)"));
                        ui.add(egui::DragValue::new(rotate).range(1..=3600));
                    }
                });
            } else if mail {
                let c = self.draft.mail_for_mut(slot).unwrap();
                style::field(ui, tr("Server"), &mut c.host, false);
                ui.horizontal_wrapped(|ui| {
                    ui.label(tr("Port"));
                    ui.add(egui::DragValue::new(&mut c.port).range(1..=65535));
                    ui.label(tr("Connection"));
                    egui::ComboBox::from_id_salt("mail-security")
                        .selected_text(&c.security)
                        .show_ui(ui, |ui| {
                            for mode in ["starttls", "tls", "plain"] {
                                ui.selectable_value(&mut c.security, mode.into(), mode);
                            }
                        });
                });
                style::field(ui, tr("Username"), &mut c.username, false);
                style::field(ui, tr("Password"), &mut c.password, true);
                ui.horizontal_wrapped(|ui| {
                    ui.label(tr("Refresh (seconds)"));
                    ui.add(egui::DragValue::new(&mut c.refresh_secs).range(30..=86400));
                    ui.label(tr("Rotate subject (seconds)"));
                    ui.add(egui::DragValue::new(&mut c.rotate_secs).range(1..=3600));
                });
            } else {
                let c = self.draft.calendar_for_mut(slot).unwrap();
                style::field(ui, tr("Server"), &mut c.host, false);
                ui.horizontal_wrapped(|ui| {
                    ui.label(tr("Port"));
                    ui.add(egui::DragValue::new(&mut c.port).range(1..=65535));
                    ui.checkbox(&mut c.tls, tr("Use TLS (HTTPS)"));
                });
                style::field(ui, tr("Calendar path"), &mut c.path, false);
                style::field(ui, tr("Username"), &mut c.username, false);
                style::field(ui, tr("Password"), &mut c.password, true);
                ui.horizontal_wrapped(|ui| {
                    ui.label(tr("Refresh interval (seconds)"));
                    ui.add(egui::DragValue::new(&mut c.refresh_secs).range(30..=86400));
                });
            }
            if !m365 {
                ui.add_space(8.0);
                ui.colored_label(
                    style::MUTED,
                    tr("Credentials stay in your local widgets.json file and are stored as plain text."),
                );
            }
        });
        ui.add_space(12.0);
        if ui
            .add_enabled(
                self.test.is_none(),
                egui::Button::new(tr("Test connection")),
            )
            .clicked()
        {
            let draft = self.draft.clone();
            if let Err(e) = validate(&draft) {
                self.notice = Some((false, e));
                return;
            }
            let (tx, rx) = mpsc::channel();
            self.test = Some(rx);
            self.test_configuration = Some((kind, draft.clone()));
            self.notice = Some((true, tr("Testing connection…").into()));
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let result = if mail {
                    crate::widgets::mail::fetch_unread(draft.mail_for(slot).unwrap(), &draft.m365)
                        .map(|u| {
                            trf(
                                "Connected. {count} unread messages.",
                                &[("count", &u.count)],
                            )
                        })
                } else {
                    crate::caldav::fetch_from(draft.calendar_for(slot).unwrap(), &draft.m365).map(
                        |f| {
                            trf(
                                "Connected. {calendars} calendars, {events} upcoming events.",
                                &[("calendars", &f.calendars), ("events", &f.events)],
                            )
                        },
                    )
                };
                let result = result.map_err(|error| {
                    let secret = if mail {
                        &draft.mail_for(slot).unwrap().password
                    } else {
                        &draft.calendar_for(slot).unwrap().password
                    };
                    if secret.is_empty() {
                        error
                    } else {
                        error.replace(secret, "[redacted]")
                    }
                });
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        }
        if self.test.is_some() {
            ui.spinner();
        }
    }

    /// Microsoft 365 app id, tenant and sign-in, shared by Mail and Calendar.
    fn m365_settings(&mut self, ui: &mut egui::Ui, kind: Kind) {
        style::group(ui, |ui| {
            let busy = self.sign_in.is_some();
            ui.add_enabled_ui(!busy, |ui| {
                let c = &mut self.draft.m365;
                style::field(ui, tr("Application (client) ID"), &mut c.client_id, false);
                style::field(ui, tr("Tenant"), &mut c.tenant, false);
            });
            ui.colored_label(
                style::MUTED,
                tr("From your app registration in Microsoft Entra ID. “organizations” works for most work accounts. See docs/microsoft-365.md."),
            );
            // A sign-in belongs to one app and tenant; editing either signs
            // the draft out until it is changed back.
            let same_app = (
                self.draft.m365.client_id.trim(),
                self.draft.m365.tenant.trim(),
            ) == (
                self.base.m365.client_id.trim(),
                self.base.m365.tenant.trim(),
            );
            self.draft.m365.account = if same_app {
                self.base.m365.account.clone()
            } else {
                String::new()
            };
            ui.add_space(8.0);
            if let Some(sign_in) = &self.sign_in {
                match (&sign_in.prompt, &sign_in.browser_url) {
                    (Some(prompt), _) => {
                        ui.label(trf(
                            "Open {uri} and enter the code {code}.",
                            &[
                                ("uri", &prompt.verification_uri),
                                ("code", &prompt.user_code),
                            ],
                        ));
                        ui.horizontal(|ui| {
                            if ui.button(tr("Copy code")).clicked() {
                                ui.ctx().copy_text(prompt.user_code.clone());
                            }
                            if ui.button(tr("Open sign-in page")).clicked() {
                                let _ = crate::shell::try_open_url(&prompt.verification_uri);
                            }
                        });
                    }
                    (None, Some(url)) => {
                        ui.label(tr("Finish signing in in your browser."));
                        if ui.button(tr("Open sign-in page")).clicked() {
                            let _ = crate::shell::try_open_url(url);
                        }
                    }
                    (None, None) => {
                        ui.label(tr("Contacting Microsoft…"));
                    }
                }
                ui.horizontal(|ui| {
                    ui.spinner();
                    if ui.button(tr("Cancel")).clicked() {
                        sign_in.cancel.store(true, Ordering::SeqCst);
                    }
                });
            } else if self.draft.m365.signed_in() {
                ui.horizontal(|ui| {
                    ui.label(trf(
                        "Signed in as {account}.",
                        &[("account", &self.draft.m365.account)],
                    ));
                    if ui.button(tr("Sign out")).clicked() {
                        self.m365_sign_out();
                    }
                });
            } else {
                ui.label(tr("Not signed in."));
                ui.horizontal(|ui| {
                    if ui.button(tr("Sign in with browser")).clicked() {
                        self.m365_sign_in(ui.ctx(), kind, false);
                    }
                    if ui
                        .button(tr("Sign in with a code"))
                        .on_hover_text(tr("For when the browser sign-in cannot reach this PC. Some organisations block this method."))
                        .clicked()
                    {
                        self.m365_sign_in(ui.ctx(), kind, true);
                    }
                });
            }
            ui.add_space(8.0);
            ui.colored_label(
                style::MUTED,
                tr("The sign-in is encrypted for your Windows user and kept beside widgets.json. Only the ID, tenant and account name are stored in widgets.json."),
            );
        });
        ui.add_space(12.0);
    }

    fn m365_sign_in(&mut self, ctx: &egui::Context, kind: Kind, with_code: bool) {
        let with = self.draft.m365.clone();
        if !crate::m365::valid_client_id(&with.client_id) {
            self.notice = Some((false, tr("Enter the application (client) ID from Microsoft Entra ID; it looks like 0b1e6f2a-4c3d-….").into()));
            return;
        }
        if !crate::m365::valid_tenant(&with.tenant) {
            self.notice = Some((
                false,
                tr("Enter “organizations”, or your tenant’s domain or ID.").into(),
            ));
            return;
        }
        let (tx, rx) = mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut browser_url = None;
        if with_code {
            let (with, cancel, ctx) = (with.clone(), cancel.clone(), ctx.clone());
            std::thread::spawn(move || {
                let result = crate::m365::start_sign_in(&with).and_then(|(prompt, pending)| {
                    let _ = tx.send(SignInEvent::Code(prompt));
                    ctx.request_repaint();
                    crate::m365::finish_sign_in(pending, &cancel)
                });
                let _ = tx.send(SignInEvent::Done(result));
                ctx.request_repaint();
            });
        } else {
            let browser = match crate::m365::start_browser_sign_in(&with) {
                Ok(b) => b,
                Err(e) => {
                    self.notice = Some((false, e));
                    return;
                }
            };
            browser_url = Some(browser.url.clone());
            if let Err(e) = crate::shell::try_open_url(&browser.url) {
                self.notice = Some((false, e));
            }
            let (cancel, ctx) = (cancel.clone(), ctx.clone());
            std::thread::spawn(move || {
                let result = crate::m365::finish_browser_sign_in(browser, &cancel);
                let _ = tx.send(SignInEvent::Done(result));
                ctx.request_repaint();
            });
        }
        self.sign_in = Some(SignIn {
            kind,
            with,
            rx,
            cancel,
            prompt: None,
            browser_url,
        });
    }

    /// Take what the background sign-in has sent. On success the sign-in and
    /// the page's choice of Microsoft 365 are saved at once, so the widget
    /// picks them up without a separate Save.
    fn poll_sign_in(&mut self) {
        let Some(sign_in) = &mut self.sign_in else {
            return;
        };
        let event = match sign_in.rx.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                SignInEvent::Done(Err("sign-in stopped".into()))
            }
        };
        let result = match event {
            SignInEvent::Code(prompt) => {
                sign_in.prompt = Some(prompt);
                return;
            }
            SignInEvent::Done(result) => result,
        };
        let SignIn { kind, mut with, .. } = self.sign_in.take().unwrap();
        let completed = match result {
            Ok(completed) => completed,
            Err(e) => {
                self.notice = Some((
                    false,
                    trf("Microsoft 365 sign-in failed: {error}", &[("error", &e)]),
                ));
                return;
            }
        };
        with.account = completed.account().to_owned();
        let saved = if kind.exists(&self.draft) {
            config::save_sign_in(&self.cfg, completed, |c| apply_sign_in(c, kind, &with))
        } else {
            Err(tr("This pill no longer exists.").into())
        };
        if saved.is_ok() {
            for c in [&mut self.base, &mut self.draft] {
                let _ = apply_sign_in(c, kind, &with);
            }
        }
        self.notice = Some(match saved {
            Ok(()) => (
                true,
                format!(
                    "{}: {}",
                    kind.display_name(&self.draft),
                    trf("Signed in as {account}.", &[("account", &with.account)]),
                ),
            ),
            Err(e) => (false, e),
        });
    }

    fn m365_sign_out(&mut self) {
        let result = crate::m365::sign_out()
            .and_then(|()| config::try_update(&self.cfg, |c| c.m365.account.clear()));
        if result.is_ok() {
            self.base.m365.account.clear();
            self.draft.m365.account.clear();
        }
        self.notice = Some(match result {
            Ok(()) => (true, tr("Signed out of Microsoft 365.").into()),
            Err(e) => (false, e),
        });
    }
}

impl Dashboard {
    fn now_playing(&mut self, ui: &mut egui::Ui) {
        style::heading(
            ui,
            tr("Now Playing"),
            tr("Shows what Windows’ own media controls show: Spotify, browsers, Media Player and other apps that report playback."),
        );
        style::group(ui, |ui| {
            self.widget_toggle(ui, Kind::NowPlaying);
            self.action_settings(ui, Kind::NowPlaying);
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.colored_label(
                style::MUTED,
                tr("Nothing to set up. The widget reads the current media session every two seconds, on this PC only."),
            );
        });
    }

    fn select_departure_slot(&mut self, slot: u8) {
        self.dep_slot = if Kind::Departures(slot).exists(&self.draft) {
            slot
        } else {
            0
        };
        self.lines_text = self
            .draft
            .departures_for(self.dep_slot)
            .unwrap()
            .lines
            .join(", ");
        self.stop_search = Default::default();
    }

    fn departures(&mut self, ui: &mut egui::Ui) {
        if !Kind::Departures(self.dep_slot).exists(&self.draft) {
            self.select_departure_slot(0);
        }
        style::heading(
            ui,
            &Kind::Departures(self.dep_slot).display_name(&self.draft),
            tr("Upcoming departures from a saved stop, with a traffic level for the route."),
        );
        self.slot_row(ui, Kind::Departures, config::DEPARTURE_SLOTS, self.dep_slot);
        self.widget_toggle(ui, Kind::Departures(self.dep_slot));
        style::group(ui, |ui| {
            self.action_settings(ui, Kind::Departures(self.dep_slot))
        });
        let departures = self.draft.departures_for_mut(self.dep_slot).unwrap();
        let stop_search = &mut self.stop_search;
        let lines_text = &mut self.lines_text;
        ui.add_space(12.0);
        style::group(ui, |ui| {
            style::field(ui, tr("Name"), &mut departures.name, false);
            ui.colored_label(
                style::MUTED,
                tr("Shown in the tray and dashboard; empty uses the stop name"),
            );
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Stop")).size(16.0).strong());
            match &departures.stop {
                Some(stop) => {
                    ui.label(&stop.name);
                    ui.colored_label(style::MUTED, &stop.id);
                }
                None => {
                    ui.colored_label(
                        style::MUTED,
                        tr("No stop chosen yet. Search for one below."),
                    );
                }
            }
            ui.add_space(6.0);
            if let Some(stop) = stop_search.ui(ui) {
                let favorites = &mut departures.favorites;
                if !favorites.contains(&stop) {
                    favorites.push(stop.clone());
                }
                departures.stop = Some(stop);
            }
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Saved stops")).size(16.0).strong());
            ui.colored_label(
                style::MUTED,
                tr("Switch between these from the widget’s right-click menu."),
            );
            let mut remove = None;
            for (i, stop) in departures.favorites.iter().enumerate() {
                ui.push_id(("stop", i), |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(departures.stop.as_ref() == Some(stop), &stop.name)
                            .clicked()
                        {
                            departures.stop = Some(stop.clone());
                        }
                        if ui.small_button(tr("Remove")).clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = remove {
                departures.favorites.remove(i);
            }
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Filters")).size(16.0).strong());
            // Start again from the saved list only when it changed some
            // other way (loaded, discarded, saved elsewhere).
            if parse_lines(lines_text) != departures.lines {
                *lines_text = departures.lines.join(", ");
            }
            ui.label(tr("Lines (comma separated, blank for all)"));
            if ui
                .add(
                    egui::TextEdit::singleline(lines_text)
                        .hint_text("31, 37")
                        .desired_width(240.0),
                )
                .changed()
            {
                departures.lines = parse_lines(lines_text);
            }
            ui.label(tr("Direction (comma separated, blank for all)"));
            ui.add(
                egui::TextEdit::singleline(&mut departures.direction)
                    .hint_text("Sentrum, Helsfyr")
                    .desired_width(240.0),
            );
            ui.colored_label(
                style::MUTED,
                tr(
                    "Shows only departures whose final destination, as written on the front \
                 of the bus or train, contains one of these. Not case-sensitive, and part \
                 of a name is enough. Use it to see one direction of a line; list every \
                 end stop in that direction when the line has several.",
                ),
            );
            ui.horizontal(|ui| {
                ui.label(tr("Refresh (seconds)"));
                ui.add(egui::DragValue::new(&mut departures.refresh_secs).range(30..=3600));
            });
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Traffic")).size(16.0).strong());
            ui.checkbox(
                &mut departures.road_traffic,
                tr("Read road situations along the route from Statens vegvesen"),
            );
            ui.horizontal(|ui| {
                ui.label(tr("Counts situations within (metres)"));
                ui.add(egui::DragValue::new(&mut departures.traffic_radius_m).range(50..=2000));
            });
            ui.colored_label(
                style::MUTED,
                tr("None / Low / Medium / High comes from road situations (accidents, closures, roadworks) near the stops ahead, and from Entur’s disruption messages for the line. A bus running late does not count. With no road data, buses and trams show Unknown rather than None."),
            );
        });
    }

    fn news(&mut self, ui: &mut egui::Ui) {
        style::heading(
            ui,
            tr("News"),
            tr("Rotating headlines with their source and age. Double-click opens the headline on screen."),
        );
        style::group(ui, |ui| {
            self.widget_toggle(ui, Kind::News);
            self.action_settings(ui, Kind::News);
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Sources")).size(16.0).strong());
            ui.colored_label(
                style::MUTED,
                tr("Feeds list the newest stories first, which is not always the outlet’s own ranking."),
            );
            let mut remove = None;
            let mut swap = None;
            let count = self.draft.news.feeds.len();
            // Measured once: inside a row the available width grows with the
            // row's own content, and the buttons would be pushed off the page.
            let width = ui.available_width();
            let url_width = (width - 340.0).max(160.0);
            let new_url_width = (width - 220.0).max(160.0);
            for (i, feed) in self.draft.news.feeds.iter_mut().enumerate() {
                ui.push_id(("feed", i), |ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut feed.enabled, "");
                        ui.add(egui::TextEdit::singleline(&mut feed.name).desired_width(120.0));
                        ui.add(egui::TextEdit::singleline(&mut feed.url).desired_width(url_width));
                        if ui
                            .add_enabled(i > 0, egui::Button::new("↑").small())
                            .clicked()
                        {
                            swap = Some(i - 1);
                        }
                        if ui
                            .add_enabled(i + 1 < count, egui::Button::new("↓").small())
                            .clicked()
                        {
                            swap = Some(i);
                        }
                        if ui.small_button(tr("Remove")).clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = swap {
                self.draft.news.feeds.swap(i, i + 1);
            }
            if let Some(i) = remove {
                self.draft.news.feeds.remove(i);
            }
            ui.add_space(8.0);
            ui.label(egui::RichText::new(tr("Add a source")).strong());
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_feed.name)
                        .hint_text(tr("Name"))
                        .desired_width(120.0),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_feed.url)
                        .hint_text(tr("https://example.com/feed.xml (RSS or Atom)"))
                        .desired_width(new_url_width),
                );
                let valid = !self.new_feed.name.trim().is_empty()
                    && crate::click_action::web_url(&self.new_feed.url).is_ok();
                if ui
                    .add_enabled(valid, egui::Button::new(tr("Add")))
                    .clicked()
                {
                    let mut feed = std::mem::take(&mut self.new_feed);
                    feed.name = feed.name.trim().to_owned();
                    feed.url = feed.url.trim().to_owned();
                    feed.enabled = true;
                    self.draft.news.feeds.push(feed);
                }
            });
            if ui.button(tr("Add missing built-in sources")).clicked() {
                for preset in config::news_presets() {
                    if !self.draft.news.feeds.iter().any(|f| f.url == preset.url) {
                        self.draft.news.feeds.push(crate::config::FeedSource {
                            enabled: false,
                            ..preset
                        });
                    }
                }
            }
        });
        ui.add_space(12.0);
        style::group(ui, |ui| {
            ui.label(egui::RichText::new(tr("Rotation")).size(16.0).strong());
            let n = &mut self.draft.news;
            ui.horizontal(|ui| {
                ui.label(tr("Next headline every (seconds)"));
                ui.add(egui::DragValue::new(&mut n.rotate_secs).range(3..=600));
            });
            ui.checkbox(
                &mut n.pause_on_hover,
                tr("Pause while the pointer is on the widget"),
            );
            ui.horizontal(|ui| {
                ui.label(tr("Refresh feeds (seconds)"));
                ui.add(egui::DragValue::new(&mut n.refresh_secs).range(300..=86400));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Skip headlines older than (hours)"));
                ui.add(egui::DragValue::new(&mut n.max_age_hours).range(1..=720));
            });
            ui.colored_label(
                style::MUTED,
                tr("The same story from two sources is shown once. When feeds cannot be reached, the widget keeps the last headlines and marks them offline."),
            );
        });
    }
}

impl eframe::App for Dashboard {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if !self.hooked {
            if let Some(hwnd) = crate::shell::hwnd_of(frame) {
                hook(hwnd);
                self.hooked = true;
            }
        }
        let request = REQUESTED.swap(usize::MAX, Ordering::Relaxed);
        self.focus_page(request);
        let action = REQUESTED_ACTION.swap(usize::MAX, Ordering::Relaxed);
        if action != usize::MAX {
            self.focus_action(action);
        }
        self.refresh();
        crate::i18n::apply(self.cfg.lock().unwrap().language);
        self.poll_sign_in();
        if let Some(rx) = &self.test {
            match rx.try_recv() {
                Ok(result) => {
                    self.test = None;
                    config::refresh(&self.cfg);
                    let tested_kind = self.test_configuration.take();
                    self.notice = Some(if let Some((kind, tested)) = tested_kind {
                        if !kind.exists(&self.draft) || !kind.exists(&self.cfg.lock().unwrap()) {
                            (false, tr("This pill no longer exists.").into())
                        } else if !test_settings_match(&tested, &self.draft, kind) {
                            (false, tr("Settings changed during the test. Test again to check the current settings.").into())
                        } else {
                            let name = kind.display_name(&self.draft);
                            match result {
                                Ok(message) => (true, format!("{name}: {message}")),
                                Err(error) => (false, format!("{name}: {error}")),
                            }
                        }
                    } else {
                        match result {
                            Ok(s) => (true, s),
                            Err(e) => (false, e),
                        }
                    });
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.test = None;
                    self.test_configuration = None;
                    self.notice = Some((false, tr("Connection check stopped. Try again.").into()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if ui.ctx().input(|i| i.viewport().close_requested()) && self.dirty() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_prompt = true;
        }
        ui.painter().rect_filled(ui.max_rect(), 0, style::SURFACE);
        egui::Frame::new().inner_margin(egui::Margin{left:10,right:10,top:0,bottom:10}).show(ui,|ui|{
        let full_height = ui.available_height();
        ui.horizontal_top(|ui|{
            ui.allocate_ui_with_layout(egui::vec2(156.0,full_height),egui::Layout::top_down(egui::Align::Min),|ui|{
                ui.set_width(156.0);ui.add_space(18.0);ui.label(egui::RichText::new("BetterTaskbar").size(18.0).strong());ui.add_space(16.0);
                for page in Page::ALL {if style::nav(ui,self.page==page,page.title()).clicked(){self.page=page;}}
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min),|ui|{ui.label(egui::RichText::new(format!("v{}",env!("CARGO_PKG_VERSION"))).color(style::MUTED));});
            });ui.separator();
            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(),full_height),egui::Layout::top_down(egui::Align::Min),|ui|{
                egui::Frame::new().inner_margin(egui::Margin::symmetric(20,16)).show(ui,|ui|{
                    ui.set_width(ui.available_width());
                    if let Some((ok,message))=&self.notice{ui.colored_label(if *ok{style::MUTED}else{style::DANGER},message);ui.add_space(8.0);}
                    if self.page==Page::Studio {self.studio.ui(ui,&self.cfg);return;}
                    egui::ScrollArea::vertical().id_salt("dashboard-page").show(ui,|ui|{match self.page{
                        Page::General=>self.general(ui),Page::Widgets=>self.widgets(ui,false),Page::Usage=>self.widgets(ui,true),Page::Weather=>self.weather(ui),Page::Calendar=>self.connection(ui,false),Page::Mail=>self.connection(ui,true),Page::NowPlaying=>self.now_playing(ui),Page::Departures=>self.departures(ui),Page::News=>self.news(ui),
                        Page::About=>{style::heading(ui,"BetterTaskbar",tr("Your taskbar widgets, in one place."));style::group(ui,|ui|{ui.label(tr("Usage providers and dashboard styling are adapted from Claude Code Usage Monitor by Code Zeno Pty Ltd."));ui.hyperlink_to("Claude Code Usage Monitor (MIT)","https://github.com/CodeZeno/Claude-Code-Usage-Monitor");ui.hyperlink_to(tr("BetterTaskbar source and third-party notices"),"https://github.com/mrk1987/bettertaskbar");ui.label(tr("Weather: MET Norway / Yr. Place search: Open-Meteo / GeoNames."));ui.label(tr("Departures and stop search: Entur (NLOD). Road situations: Statens vegvesen DATEX II (NLOD)."));ui.label(tr("News headlines link to each outlet’s own site."));egui::CollapsingHeader::new(tr("CodeZeno MIT license")).show(ui,|ui|{ui.label(include_str!("../vendor/codezeno-usage-core/LICENSE"));ui.label(include_str!("../assets/lobe-icons.LICENSE"));});});},Page::Studio=>{}
                    }
                    if self.page.has_settings(){ui.add_space(16.0);ui.horizontal(|ui|{if ui.add(egui::Button::new(tr("Save changes")).fill(style::ACCENT)).clicked(){self.save(false);}
if ui.button(tr("Discard edits")).clicked(){self.discard_page();}});}
                    });
                });
            });
        });
        });
        if self.close_prompt {
            egui::Window::new(tr("Unsaved changes"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(tr("Save your settings and theme before closing?"));
                    ui.horizontal(|ui| {
                        if ui.button(tr("Keep editing")).clicked() {
                            self.close_prompt = false;
                        }
                        if ui.button(tr("Discard and close")).clicked() {
                            self.base = self.draft.clone();
                            self.studio.discard();
                            self.close_prompt = false;
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button(tr("Save and close")).clicked()
                            && self.save(true)
                            && self.studio.save(&self.cfg)
                        {
                            self.close_prompt = false;
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });
        }
        #[cfg(debug_assertions)]
        {
            self.preview_frame += 1;
            crate::preview::capture(ui.ctx(), self.preview_frame);
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}

fn hook(hwnd: HWND) {
    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if msg == PAGE_MESSAGE {
            REQUESTED.store(w.0, Ordering::Relaxed);
            return LRESULT(0);
        }
        if msg == ACTION_MESSAGE {
            REQUESTED_ACTION.store(w.0, Ordering::Relaxed);
            return LRESULT(0);
        }
        DefSubclassProc(hwnd, msg, w, l)
    }
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(proc), 42, 0);
        let color = 0x00202020u32;
        let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CAPTION_COLOR,
            &color as *const _ as *const _,
            4,
        );
    }
}

pub fn run(page: Page) {
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\BetterTaskbarDashboard")) };
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let _guard = match mutex {
        Ok(handle) => unsafe { windows::core::Owned::new(handle) },
        Err(e) => {
            crate::log::line("dashboard", &e.to_string());
            return;
        }
    };
    if exists {
        if crate::shell::find_by_title(TITLE).is_some() {
            open_request(startup_page_request().unwrap_or(page as usize));
        }
        return;
    }
    if !std::env::args().any(|a| a == "--preview")
        && crate::shell::find_by_title(crate::HUB_TITLE).is_none()
    {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).spawn();
        }
    }
    std::env::set_var("WGPU_BACKEND", "dx12");
    std::env::set_var("WGPU_DX12_PRESENTATION_SYSTEM", "visual");
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([1040.0, 640.0]),
        ..Default::default()
    };
    crate::rendering::configure(&mut options);
    if let Err(e) = eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| Ok(Box::new(Dashboard::new(&cc.egui_ctx, page)))),
    ) {
        crate::log::line("dashboard", &e.to_string());
    }
}

fn description(kind: Kind) -> &'static str {
    match kind {
        Kind::Weather => tr("Forecast, temperatures and precipitation"),
        Kind::Calendar(_) => tr("What is on now and what comes next"),
        Kind::Mail(_) => tr("Unread count and rotating message subjects"),
        Kind::NowPlaying => tr("Track, artist and playback state from Windows media"),
        Kind::Departures(_) => tr("Next bus, tram, metro, train or boat, with a traffic level"),
        Kind::News => tr("Rotating headlines from news feeds you choose"),
        Kind::Usage(_) => tr("Usage limits and reset times"),
    }
}
fn setup(p: codezeno_usage_core::providers::ProviderId) -> &'static str {
    use codezeno_usage_core::providers::ProviderId::*;
    match p{Claude=>tr("Sign in with Claude Code or the Claude desktop app."),Codex=>tr("Sign in with the Codex CLI or desktop app."),Antigravity=>tr("Sign in with the Antigravity CLI."),OpenCode=>tr("Use OPENCODE_GO_WORKSPACE_ID and OPENCODE_GO_AUTH_COOKIE, or OpenCode Go’s config.json."),Cursor=>tr("Sign in with Cursor. Its local session is detected automatically."),Grok=>tr("Run grok login to sign in with your xAI account."),Copilot=>tr("Sign in with the Copilot CLI or GitHub CLI (gh auth login).")}
}
fn validate(c: &Config) -> Result<(), String> {
    for kind in crate::app::user_facing_kinds(c) {
        kind.state(c)
            .double_click
            .resolve(kind, c)
            .map_err(|e| format!("{}: {e}", kind.display_name(c)))?;
    }
    for slot in 0..config::MAIL_SLOTS.max(config::CALENDAR_SLOTS) {
        let mail = c.mail_for(slot).unwrap_or(&c.mail);
        let calendar = c.calendar_for(slot).unwrap_or(&c.calendar);
        for host in [&calendar.host, &mail.host] {
            if host.trim().is_empty() || host.contains(['\r', '\n', '/', '\\']) {
                return Err(
                    tr("Enter a server hostname or IP address, without a URL or path.").into(),
                );
            }
        }
        if calendar.port == 0 || mail.port == 0 {
            return Err(tr("Server ports must be between 1 and 65535.").into());
        }
        if [
            &calendar.username,
            &calendar.password,
            &mail.username,
            &mail.password,
        ]
        .iter()
        .any(|s| s.contains(['\r', '\n']))
        {
            return Err(tr("Usernames and passwords cannot contain line breaks.").into());
        }
        if !["starttls", "tls", "plain", "none"]
            .contains(&mail.security.to_ascii_lowercase().as_str())
        {
            return Err(tr("Choose STARTTLS, TLS or plain for the mail connection.").into());
        }
        if !["imap", crate::m365::PROVIDER]
            .contains(&mail.provider.trim().to_ascii_lowercase().as_str())
            || !["caldav", crate::m365::PROVIDER]
                .contains(&calendar.provider.trim().to_ascii_lowercase().as_str())
        {
            return Err(tr("Choose a source for Mail and Calendar.").into());
        }
        if crate::m365::is_m365(&mail.provider) || crate::m365::is_m365(&calendar.provider) {
            if !crate::m365::valid_client_id(&c.m365.client_id) {
                return Err(tr("Enter the application (client) ID from Microsoft Entra ID; it looks like 0b1e6f2a-4c3d-….").into());
            }
            if !crate::m365::valid_tenant(&c.m365.tenant) {
                return Err(tr("Enter “organizations”, or your tenant’s domain or ID.").into());
            }
        }
        if !(1800..=86400).contains(&c.weather.refresh_secs)
            || !(30..=86400).contains(&calendar.refresh_secs)
            || !(30..=86400).contains(&mail.refresh_secs)
            || !(1..=3600).contains(&mail.rotate_secs)
        {
            return Err(tr("Choose a weather refresh from 1800–86400 seconds, mail/calendar refresh from 30–86400 seconds, and subject rotation from 1–3600 seconds.").into());
        }
    }
    for slot in 0..config::DEPARTURE_SLOTS {
        let Some(departures) = c.departures_for(slot) else {
            continue;
        };
        if !(30..=3600).contains(&departures.refresh_secs)
            || !(50..=2000).contains(&departures.traffic_radius_m)
        {
            return Err(tr("Choose a departure refresh from 30–3600 seconds and a traffic radius from 50–2000 metres.").into());
        }
    }
    if !(300..=86400).contains(&c.news.refresh_secs)
        || !(3..=600).contains(&c.news.rotate_secs)
        || !(1..=720).contains(&c.news.max_age_hours)
    {
        return Err(tr("Choose a news refresh from 300–86400 seconds, rotation from 3–600 seconds and a maximum age from 1–720 hours.").into());
    }
    for feed in &c.news.feeds {
        if feed.name.trim().is_empty() || feed.name.contains(['\r', '\n']) {
            return Err(tr("Give every news source a name on one line.").into());
        }
        crate::click_action::web_url(&feed.url).map_err(|e| {
            trf(
                "News source “{name}”: {error}",
                &[("name", &feed.name), ("error", &e)],
            )
        })?;
    }
    if let Some(place) = &c.weather.place {
        if !place.lat.is_finite()
            || !place.lon.is_finite()
            || !(-90.0..=90.0).contains(&place.lat)
            || !(-180.0..=180.0).contains(&place.lon)
        {
            return Err(tr("Enter valid latitude and longitude coordinates.").into());
        }
    }
    Ok(())
}
fn refresh_slots<T: Clone + PartialEq>(
    base: &mut std::collections::BTreeMap<u8, T>,
    draft: &mut std::collections::BTreeMap<u8, T>,
    fresh: &std::collections::BTreeMap<u8, T>,
) {
    for (&slot, current) in fresh {
        if base.get(&slot) == draft.get(&slot) {
            base.insert(slot, current.clone());
            draft.insert(slot, current.clone());
        }
    }
    draft.retain(|slot, _| fresh.contains_key(slot));
    base.retain(|slot, _| fresh.contains_key(slot));
}

fn apply_sign_in(c: &mut Config, kind: Kind, with: &config::M365Cfg) -> Result<(), String> {
    let provider = match kind {
        Kind::Mail(slot) => c.mail_for_mut(slot).map(|settings| &mut settings.provider),
        Kind::Calendar(slot) => c
            .calendar_for_mut(slot)
            .map(|settings| &mut settings.provider),
        _ => None,
    }
    .ok_or_else(|| tr("This pill no longer exists.").to_owned())?;
    *provider = crate::m365::PROVIDER.into();
    c.m365 = with.clone();
    Ok(())
}

fn test_settings_match(tested: &Config, current: &Config, kind: Kind) -> bool {
    kind.exists(current)
        && tested.m365 == current.m365
        && match kind {
            Kind::Mail(slot) => tested.mail_for(slot) == current.mail_for(slot),
            Kind::Calendar(slot) => tested.calendar_for(slot) == current.calendar_for(slot),
            _ => false,
        }
}

fn settings_for_save(base: &Config, draft: &Config, page: Page, all: bool) -> Config {
    if all {
        return draft.clone();
    }
    let mut selected = base.clone();
    match page {
        Page::Weather => selected.weather = draft.weather.clone(),
        Page::Calendar => {
            selected.calendar = draft.calendar.clone();
            selected.calendar_slots = draft.calendar_slots.clone();
            selected.m365 = draft.m365.clone();
        }
        Page::Mail => {
            selected.mail = draft.mail.clone();
            selected.mail_slots = draft.mail_slots.clone();
            selected.m365 = draft.m365.clone();
        }
        Page::Departures => {
            selected.departures = draft.departures.clone();
            selected.departure_slots = draft.departure_slots.clone();
        }
        Page::News => selected.news = draft.news.clone(),
        _ => {}
    }
    for kind in crate::app::user_facing_kinds(draft) {
        if !kind.exists(&selected) {
            continue;
        }
        if page_includes_widget(page, kind) {
            kind.state_mut(&mut selected).double_click = kind.state(draft).double_click.clone();
        }
    }
    selected
}

fn page_includes_widget(page: Page, kind: Kind) -> bool {
    match page {
        Page::Widgets => true,
        Page::Weather => kind == Kind::Weather,
        Page::Calendar => matches!(kind, Kind::Calendar(_)),
        Page::Mail => matches!(kind, Kind::Mail(_)),
        Page::NowPlaying => kind == Kind::NowPlaying,
        Page::Departures => matches!(kind, Kind::Departures(_)),
        Page::News => kind == Kind::News,
        Page::Usage => matches!(kind, Kind::Usage(_)),
        _ => false,
    }
}

/// Line numbers from the Lines box: comma separated, blanks skipped.
fn parse_lines(text: &str) -> Vec<String> {
    text.split(',')
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

fn merge_settings(latest: &mut Config, base: &Config, draft: &Config) {
    for slot in 1..config::DEPARTURE_SLOTS {
        match (
            base.departure_slots.get(&slot),
            draft.departure_slots.get(&slot),
        ) {
            (Some(_), None) => {
                latest.departure_slots.remove(&slot);
            }
            (Some(before), Some(edited)) => {
                if let Some(current) = latest.departure_slots.get_mut(&slot) {
                    macro_rules! merge { ($($field:ident),+) => { $(
                        if edited.departures.$field != before.departures.$field {
                            current.departures.$field = edited.departures.$field.clone();
                        }
                    )+ } }
                    merge!(
                        name,
                        stop,
                        favorites,
                        lines,
                        direction,
                        refresh_secs,
                        road_traffic,
                        traffic_radius_m
                    );
                }
            }
            _ => {}
        }
    }
    for kind in crate::app::user_facing_kinds(draft) {
        if !kind.exists(latest) {
            continue;
        }
        kind.state(draft).double_click.merge_into(
            &kind.state(base).double_click,
            &mut kind.state_mut(latest).double_click,
        );
    }
    macro_rules! fields {($group:ident,$($field:ident),+)=>{$(if draft.$group.$field!=base.$group.$field{latest.$group.$field=draft.$group.$field.clone();})+}}
    fields!(weather, place, favorites, refresh_secs);
    fields!(m365, client_id, tenant, account);
    macro_rules! merge_source {
        ($primary:ident, $slots:ident, $limit:expr, $($field:ident),+) => {
            fields!($primary, $($field),+);
            for slot in 1..$limit {
                match (base.$slots.get(&slot), draft.$slots.get(&slot)) {
                    (Some(_), None) => { latest.$slots.remove(&slot); }
                    (Some(before), Some(edited)) => {
                        if let Some(current) = latest.$slots.get_mut(&slot) {
                            $(if before.settings.$field != edited.settings.$field {
                                current.settings.$field = edited.settings.$field.clone();
                            })+
                        }
                    }
                    _ => {}
                }
            }
        };
    }
    merge_source!(
        calendar,
        calendar_slots,
        config::CALENDAR_SLOTS,
        name,
        provider,
        host,
        port,
        tls,
        username,
        password,
        path,
        refresh_secs
    );
    merge_source!(
        mail,
        mail_slots,
        config::MAIL_SLOTS,
        name,
        provider,
        host,
        port,
        security,
        username,
        password,
        refresh_secs,
        rotate_secs
    );
    fields!(
        departures,
        name,
        stop,
        favorites,
        lines,
        direction,
        refresh_secs,
        road_traffic,
        traffic_radius_m
    );
    fields!(
        news,
        feeds,
        refresh_secs,
        rotate_secs,
        pause_on_hover,
        max_age_hours
    );
}
#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Dashboard {
        let cfg = Config::default();
        Dashboard {
            cfg: std::sync::Arc::new(std::sync::Mutex::new(cfg.clone())),
            base: cfg.clone(),
            draft: cfg.clone(),
            page: Page::Widgets,
            search: PlaceSearch::default(),
            stop_search: Default::default(),
            new_feed: Default::default(),
            lines_text: String::new(),
            dep_slot: 0,
            mail_slot: 0,
            calendar_slot: 0,
            notice: None,
            test: None,
            test_configuration: None,
            sign_in: None,
            studio: Studio::new(Kind::Weather, &cfg),
            preview_frame: 0,
            hooked: false,
            close_prompt: false,
            last_refresh: std::time::Instant::now(),
            action_focus: None,
        }
    }

    #[test]
    fn removing_or_refreshing_away_a_slot_drops_its_pending_work() {
        for refresh in [false, true] {
            let mut dashboard = fixture();
            let slot = dashboard.draft.add_mail_slot().unwrap();
            let kind = Kind::Mail(slot);
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (sign_in_tx, rx) = mpsc::channel();
            dashboard.sign_in = Some(SignIn {
                kind,
                with: Default::default(),
                rx,
                cancel: cancel.clone(),
                prompt: None,
                browser_url: None,
            });
            let (test_tx, test_rx) = mpsc::channel();
            dashboard.test = Some(test_rx);
            dashboard.test_configuration = Some((kind, dashboard.draft.clone()));

            if refresh {
                dashboard.cancel_missing_slot_work(&Config::default());
            } else {
                dashboard.remove_slot(kind);
                assert_eq!(dashboard.draft.add_mail_slot(), Some(slot));
            }
            assert!(cancel.load(Ordering::SeqCst));
            assert!(dashboard.sign_in.is_none());
            assert!(dashboard.test.is_none());
            assert!(dashboard.test_configuration.is_none());
            assert!(sign_in_tx
                .send(SignInEvent::Done(Err("late".into())))
                .is_err());
            assert!(test_tx.send(Ok("late".into())).is_err());
        }
    }

    #[test]
    fn removed_departure_slot_is_not_recreated_by_action_editor() {
        let mut dashboard = fixture();
        let slot = dashboard.base.add_departure_slot().unwrap();
        dashboard.base.departures_for_mut(slot).unwrap().name = "Saved route".into();
        dashboard.draft = dashboard.base.clone();
        let before = dashboard.base.departure_slots[&slot].clone();
        dashboard.draft.remove_departure_slot(slot);
        dashboard.action_focus = Some(Kind::Departures(slot));
        *dashboard.cfg.lock().unwrap() = dashboard.base.clone();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| dashboard.widgets(ui, false));
        output.textures_delta.clear();
        assert!(!Kind::Departures(slot).exists(&dashboard.draft));
        assert_eq!(dashboard.base.departure_slots[&slot], before);
    }

    #[test]
    fn removed_departure_slot_is_not_recreated_by_save_action() {
        // Isolate persistence from the user's real widgets.json, even on failure.
        if std::env::var_os("BTW_REMOVED_SLOT_TEST").is_none() {
            let dir = std::env::temp_dir()
                .join(format!("BetterTaskbar-removed-slot-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dashboard::tests::removed_departure_slot_is_not_recreated_by_save_action",
                ])
                .env("APPDATA", &dir)
                .env("BTW_REMOVED_SLOT_TEST", "1")
                .status()
                .unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(status.success());
            return;
        }
        let mut dashboard = fixture();
        let slot = dashboard.base.add_departure_slot().unwrap();
        dashboard.base.departures_for_mut(slot).unwrap().name = "Saved route".into();
        dashboard.draft = dashboard.base.clone();
        *dashboard.cfg.lock().unwrap() = dashboard.base.clone();
        let before = dashboard.base.departure_slots[&slot].clone();
        dashboard.draft.remove_departure_slot(slot);
        dashboard.save_action(Kind::Departures(slot));
        assert!(!Kind::Departures(slot).exists(&dashboard.draft));
        assert_eq!(dashboard.base.departure_slots[&slot], before);
        assert_eq!(dashboard.cfg.lock().unwrap().departure_slots[&slot], before);
        assert!(!config::path().exists(), "rejected action must not save");
    }

    #[test]
    fn settings_page_request_selects_the_requested_departure_slot() {
        let mut dashboard = fixture();
        for _ in 1..config::DEPARTURE_SLOTS {
            dashboard.draft.add_departure_slot();
        }
        for slot in 0..config::DEPARTURE_SLOTS {
            dashboard.draft.departures_for_mut(slot).unwrap().lines = vec![slot.to_string()];
        }
        for kind in Kind::ALL {
            dashboard.select_departure_slot(0);
            dashboard.focus_page(settings_request(kind));
            assert!(dashboard.page == Page::of(kind));
            if let Kind::Departures(slot) = kind {
                assert_eq!(dashboard.dep_slot, slot);
                assert_eq!(dashboard.lines_text, slot.to_string());
            }
        }
    }

    #[test]
    fn departure_slot_selection_and_page_fit_with_six_slots() {
        use crate::cpu_render::{self, Canvas, Textures};
        let mut dashboard = fixture();
        for _ in 1..config::DEPARTURE_SLOTS {
            dashboard.draft.add_departure_slot();
        }
        dashboard.draft.departures_for_mut(1).unwrap().lines = vec!["31".into()];
        dashboard.draft.departures_for_mut(2).unwrap().lines = vec!["5".into()];
        dashboard.select_departure_slot(1);
        assert_eq!(dashboard.lines_text, "31");
        dashboard.lines_text.push(',');
        dashboard.select_departure_slot(2);
        assert_eq!(dashboard.lines_text, "5");
        assert_eq!(dashboard.draft.departures_for(1).unwrap().lines, ["31"]);
        assert!(dashboard.dirty());
        let ctx = egui::Context::default();
        style::configure(&ctx);
        let mut textures = Textures::default();
        for language in [
            crate::i18n::Language::English,
            crate::i18n::Language::Norwegian,
        ] {
            crate::i18n::apply(language);
            for width in [440, 820] {
                for _ in 0..3 {
                    let output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width as f32, 1400.0),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            egui::Frame::new()
                                .fill(style::SURFACE)
                                .inner_margin(20)
                                .show(ui, |ui| {
                                    dashboard.departures(ui);
                                    assert!(
                                        ui.min_rect().right() <= width as f32 + 1.0,
                                        "departure page overflows at {width}"
                                    );
                                });
                        },
                    );
                    textures.set(&output.textures_delta);
                    let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
                    assert!(!primitives.is_empty());
                    if let Some(dir) = std::env::var_os("BTW_DEPARTURE_SHOT_DIR") {
                        let mut canvas = Canvas::new(width, 1400);
                        cpu_render::paint(
                            &mut canvas,
                            &primitives,
                            &textures,
                            output.pixels_per_point,
                        );
                        let pixels: Vec<u8> = canvas.pixels.iter().flat_map(|p| *p).collect();
                        let dir = std::path::PathBuf::from(dir);
                        std::fs::create_dir_all(&dir).unwrap();
                        image::save_buffer(
                            dir.join(format!("departures-{language:?}-{width}.png")),
                            &pixels,
                            width as u32,
                            1400,
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                    }
                    textures.free(output.textures_delta);
                }
            }
        }
        crate::i18n::apply(crate::i18n::Language::English);
        dashboard.draft.remove_departure_slot(2);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| dashboard.departures(ui));
        output.textures_delta.clear();
        assert_eq!(dashboard.dep_slot, 0);
        assert_eq!(dashboard.lines_text, "");
    }

    #[test]
    fn departure_page_saves_and_discards_slots_without_other_pages() {
        let base = Config::default();
        let mut draft = base.clone();
        let slot = draft.add_departure_slot().unwrap();
        draft.departures_for_mut(slot).unwrap().name = "Metro".into();
        draft.departures_for_mut(slot).unwrap().lines = vec!["5".into()];
        Kind::Departures(slot)
            .state_mut(&mut draft)
            .double_click
            .action = Some(crate::click_action::Action::OpenUrl);
        draft.mail.username = "pending".into();
        let selected = settings_for_save(&base, &draft, Page::Departures, false);
        assert_eq!(selected.departure_slots, draft.departure_slots);
        assert_eq!(selected.mail, base.mail);
        let discarded = settings_for_save(&draft, &base, Page::Departures, false);
        assert!(discarded.departure_slots.is_empty());
        assert_eq!(discarded.mail.username, "pending");
    }

    #[test]
    fn departure_slot_merge_preserves_concurrent_positions_and_unedited_settings() {
        let mut base = Config::default();
        base.add_departure_slot();
        base.add_departure_slot();
        base.add_departure_slot();
        let mut draft = base.clone();
        draft.departures_for_mut(1).unwrap().name = "Bus".into();
        draft.departures.name = "Home".into();
        draft.remove_departure_slot(2);
        let mut latest = base.clone();
        Kind::Departures(1).state_mut(&mut latest).x = 900;
        latest.departures_for_mut(1).unwrap().direction = "External".into();
        latest.departures_for_mut(3).unwrap().lines = vec!["31".into()];
        merge_settings(&mut latest, &base, &draft);
        assert_eq!(latest.departures.name, "Home");
        assert_eq!(latest.departures_for(1).unwrap().name, "Bus");
        assert_eq!(latest.departures_for(1).unwrap().direction, "External");
        assert_eq!(Kind::Departures(1).state(&latest).x, 900);
        assert!(!Kind::Departures(2).exists(&latest));
        assert_eq!(latest.departures_for(3).unwrap().lines, ["31"]);
        // A concurrent removal is not undone by an unrelated settings save.
        latest.remove_departure_slot(1);
        merge_settings(&mut latest, &base, &draft);
        assert!(!Kind::Departures(1).exists(&latest));
    }

    #[test]
    fn every_slot_is_validated() {
        let mut c = Config::default();
        let slot = c.add_departure_slot().unwrap();
        c.departures_for_mut(slot).unwrap().refresh_secs = 5;
        assert!(validate(&c).is_err());
    }
    #[test]
    fn a_comma_typed_in_lines_survives_until_the_next_number() {
        // The Lines box frame by frame, as `departures` runs it: the reset
        // check, then one key typed, then the list parsed from the box.
        let mut saved: Vec<String> = Vec::new();
        let mut text = String::new();
        for key in "81, 87".chars() {
            if parse_lines(&text) != saved {
                text = saved.join(", ");
            }
            text.push(key);
            saved = parse_lines(&text);
        }
        assert_eq!(text, "81, 87", "every key typed stays in the box");
        assert_eq!(saved, ["81", "87"]);
        // Changed elsewhere (discarded, reloaded): the box follows.
        saved = vec!["31".into()];
        if parse_lines(&text) != saved {
            text = saved.join(", ");
        }
        assert_eq!(text, "31");
        assert_eq!(parse_lines("81,"), ["81"]);
        assert_eq!(parse_lines(" 81 , ,87 "), ["81", "87"]);
        assert!(parse_lines(" , ").is_empty());
    }

    #[test]
    fn action_editor_fits_the_settings_column_and_can_render_a_fixture() {
        use crate::{
            click_action::Action,
            cpu_render::{self, Canvas, Textures},
        };
        let mut dashboard = fixture();
        dashboard.draft.calendar_widget.double_click.action = Some(Action::Refresh);
        dashboard.draft.mail_widget.double_click.action = Some(Action::LaunchApp);
        dashboard.draft.mail_widget.double_click.app = "C:\\Windows\\System32\\notepad.exe".into();
        let ctx = egui::Context::default();
        style::configure(&ctx);
        let mut textures = Textures::default();
        for width in [820, 440] {
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width as f32, 900.0),
                    )),
                    ..Default::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    egui::Frame::new()
                        .fill(style::SURFACE)
                        .inner_margin(20)
                        .show(ui, |ui| {
                            style::heading(
                                ui,
                                "Double-click actions",
                                "Choose what each widget does when double-clicked.",
                            );
                            for kind in [Kind::Weather, Kind::Calendar(0), Kind::Mail(0)] {
                                style::group(ui, |ui| {
                                    ui.strong(kind.label());
                                    dashboard.action_settings(ui, kind);
                                });
                                ui.add_space(12.0);
                            }
                            assert!(
                                ui.min_rect().right() <= width as f32 + 1.0,
                                "action editor overflows at width {width}"
                            );
                        });
                });
                textures.set(&output.textures_delta);
                let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
                assert!(!primitives.is_empty());
                if let Some(dir) = std::env::var_os("BTW_ACTION_SHOT_DIR") {
                    let mut canvas = Canvas::new(width, 900);
                    cpu_render::paint(&mut canvas, &primitives, &textures, output.pixels_per_point);
                    let pixels: Vec<u8> = canvas.pixels.iter().flat_map(|p| *p).collect();
                    let dir = std::path::PathBuf::from(dir);
                    std::fs::create_dir_all(&dir).unwrap();
                    image::save_buffer(
                        dir.join(format!("actions-{width}.png")),
                        &pixels,
                        width as u32,
                        900,
                        image::ColorType::Rgba8,
                    )
                    .unwrap();
                }
                textures.free(output.textures_delta);
            }
        }
    }
    #[test]
    fn source_slot_merge_and_sign_in_keep_the_original_target() {
        let mut dashboard = fixture();
        let slot = dashboard.base.add_mail_slot().unwrap();
        dashboard.draft = dashboard.base.clone();
        let kind = Kind::Mail(slot);
        dashboard.draft.mail_for_mut(slot).unwrap().port = 1993;
        let mut latest = dashboard.base.clone();
        latest.mail_for_mut(slot).unwrap().username = "external edit".into();
        kind.state_mut(&mut latest).x = 900;
        merge_settings(&mut latest, &dashboard.base, &dashboard.draft);
        assert_eq!(latest.mail_for(slot).unwrap().port, 1993);
        assert_eq!(latest.mail_for(slot).unwrap().username, "external edit");
        assert_eq!(kind.state(&latest).x, 900);
        let tested = latest.clone();
        dashboard.select_slot(Kind::Mail(0));
        latest.mail.port += 1;
        assert!(test_settings_match(&tested, &latest, kind));
        let with = config::M365Cfg {
            account: "test account".into(),
            ..Default::default()
        };
        apply_sign_in(&mut latest, kind, &with).unwrap();
        assert_eq!(latest.mail.provider, "imap");
        assert_eq!(latest.mail_for(slot).unwrap().provider, "m365");
        latest.mail_slots.remove(&slot);
        assert!(!test_settings_match(&tested, &latest, kind));
        assert!(apply_sign_in(&mut latest, kind, &with).is_err());
        merge_settings(&mut latest, &dashboard.base, &dashboard.draft);
        assert!(!kind.exists(&latest));

        let mut base = dashboard.base.clone();
        let other = base.add_mail_slot().unwrap();
        let mut draft = base.clone();
        draft.mail_slots.remove(&slot);
        let mut latest = base.clone();
        latest.mail_for_mut(other).unwrap().username = "other pill".into();
        let selected = settings_for_save(&base, &draft, Page::Mail, false);
        merge_settings(&mut latest, &base, &selected);
        assert!(!kind.exists(&latest));
        assert_eq!(latest.mail_for(other).unwrap().username, "other pill");
        assert!(kind.exists(&settings_for_save(&draft, &base, Page::Mail, false)));
        assert!(kind.exists(&settings_for_save(&base, &draft, Page::Widgets, false)));
    }

    #[test]
    fn mail_and_calendar_pages_fit_with_four_slots() {
        let mut dashboard = fixture();
        for _ in 1..4 {
            dashboard.draft.add_mail_slot().unwrap();
            dashboard.draft.add_calendar_slot().unwrap();
        }
        dashboard.mail_slot = 3;
        dashboard.calendar_slot = 3;
        for language in [
            crate::i18n::Language::English,
            crate::i18n::Language::Norwegian,
        ] {
            crate::i18n::apply(language);
            for mail in [true, false] {
                let ctx = egui::Context::default();
                style::configure(&ctx);
                for width in [440.0, 820.0] {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 1400.0),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            egui::Frame::new().inner_margin(20).show(ui, |ui| {
                                dashboard.connection(ui, mail);
                                assert!(
                                    ui.min_rect().right() <= width + 1.0,
                                    "{language:?}, mail={mail}, width={width}, right={}",
                                    ui.min_rect().right()
                                );
                            });
                        },
                    );
                    output.textures_delta.clear();
                }
            }
        }
        crate::i18n::apply(crate::i18n::Language::English);
    }

    #[test]
    fn changed_connection_fields_invalidate_old_test_results() {
        let tested = Config::default();
        let mut current = tested.clone();
        current.mail.port += 1;
        assert!(!test_settings_match(&tested, &current, Kind::Mail(0)));
        assert!(test_settings_match(&tested, &current, Kind::Calendar(0)));
    }
    #[test]
    fn saving_one_page_keeps_unrelated_unsaved_edits_pending() {
        let base = Config::default();
        let mut draft = base.clone();
        draft.mail.username = "mail edit".into();
        draft.calendar.username = "calendar edit".into();
        let selected = settings_for_save(&base, &draft, Page::Mail, false);
        assert_eq!(selected.mail.username, "mail edit");
        assert_eq!(selected.calendar, base.calendar);
        assert_eq!(draft.calendar.username, "calendar edit");
        assert_eq!(
            settings_for_save(&base, &draft, Page::Mail, true)
                .calendar
                .username,
            "calendar edit"
        );
    }
    #[test]
    fn settings_save_keeps_concurrent_drags_and_unedited_fields() {
        let base = Config::default();
        let mut draft = base.clone();
        draft.mail.port = 1993;
        let mut latest = base.clone();
        latest.weather_widget.x = 200;
        latest.mail.username = "external edit".into();
        merge_settings(&mut latest, &base, &draft);
        assert_eq!(latest.mail.port, 1993);
        assert_eq!(latest.mail.username, "external edit");
        assert_eq!(latest.weather_widget.x, 200);
    }
    #[test]
    fn action_saves_and_discards_are_scoped_to_the_selected_page() {
        use crate::click_action::Action;
        let base = Config::default();
        let mut draft = base.clone();
        draft.mail_widget.double_click.action = Some(Action::Refresh);
        draft.weather_widget.double_click.url = "https://example.com/weather".into();
        let selected = settings_for_save(&base, &draft, Page::Mail, false);
        assert_eq!(
            selected.mail_widget.double_click.action,
            Some(Action::Refresh)
        );
        assert_eq!(
            selected.weather_widget.double_click,
            base.weather_widget.double_click
        );
        let discarded = settings_for_save(&draft, &base, Page::Mail, false);
        assert_eq!(
            discarded.mail_widget.double_click,
            base.mail_widget.double_click
        );
        assert_eq!(
            discarded.weather_widget.double_click,
            draft.weather_widget.double_click
        );
        let mut latest = base.clone();
        latest.mail_widget.x = 900;
        latest.mail_widget.double_click.app = "C:\\Apps\\Mail.exe".into();
        merge_settings(&mut latest, &base, &selected);
        assert_eq!(latest.mail_widget.x, 900);
        assert_eq!(latest.mail_widget.double_click.app, "C:\\Apps\\Mail.exe");
        assert_eq!(
            latest.mail_widget.double_click.action,
            Some(Action::Refresh)
        );
    }
    #[test]
    fn invalid_coordinates_and_multiline_credentials_are_rejected() {
        let mut c = Config::default();
        c.mail.password = "a\r\nb".into();
        assert!(validate(&c).is_err());
        c.mail.password.clear();
        c.weather.place.as_mut().unwrap().lat = f64::NAN;
        assert!(validate(&c).is_err());
    }
}
