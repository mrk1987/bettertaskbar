//! Next-event pill (CalDAV or Microsoft 365): calendar icon + "Now" / "Next" lines.

use crate::i18n::tr;
use std::sync::mpsc::{self, Receiver};

use eframe::egui;

use crate::caldav::Lines;
use crate::config::{CalendarCfg, Config, SharedConfig};
use crate::icons::IconCache;
use crate::m365::Account;
use crate::widgets::{Update, Widget};

pub struct CalendarWidget {
    refresh: crate::widgets::RefreshRequest,
    cfg: SharedConfig,
    slot: u8,
    rx: Receiver<(Option<Source>, Update<Lines>)>,
    source: Option<Source>,
    lines: Option<Lines>,
    /// Shown on the second line instead of "Next" while the server is failing
    /// or the widget is not set up.
    notice: Option<String>,
}

#[derive(PartialEq)]
enum Source {
    Microsoft365(Account),
    Server(String, u16, bool, String, String, String),
}

fn source(cfg: &CalendarCfg, m365: &Account) -> Source {
    if crate::m365::is_m365(&cfg.provider) {
        Source::Microsoft365(m365.clone())
    } else {
        Source::Server(
            cfg.host.clone(),
            cfg.port,
            cfg.tls,
            cfg.username.clone(),
            cfg.password.clone(),
            cfg.path.clone(),
        )
    }
}

fn current_source(cfg: &SharedConfig, slot: u8) -> Option<Source> {
    let cfg = cfg.lock().unwrap();
    cfg.calendar_for(slot)
        .map(|settings| source(settings, &cfg.m365_account(settings.m365_account)))
}

fn pick_slot(c: &Config, slot: u8) -> ((CalendarCfg, Account), u64, bool) {
    let mut settings = c.calendar_for(slot).cloned().unwrap_or_default();
    settings.name.clear();
    let exists = c.calendar_for(slot).is_some();
    let account = c.m365_account(settings.m365_account);
    let configured = if crate::m365::is_m365(&settings.provider) {
        account.cfg.signed_in()
    } else {
        !settings.username.is_empty()
    };
    (
        (settings.clone(), account),
        settings.refresh_secs,
        exists && configured,
    )
}

fn fetch((cfg, m365): &(CalendarCfg, Account)) -> Result<(Lines, String), String> {
    let f = crate::caldav::fetch_from(cfg, m365)?;
    let mut summary = format!(
        "{} calendars, {} events in the next 14 days",
        f.calendars, f.events
    );
    if f.bad_rules > 0 {
        summary.push_str(&format!(
            ", {} recurrence rules not understood",
            f.bad_rules
        ));
    }
    Ok((f.lines, summary))
}

impl CalendarWidget {
    pub fn new(cfg: SharedConfig, slot: u8) -> Self {
        let (tx, rx) = mpsc::channel();
        let refresh = crate::widgets::poll_with(
            crate::app::Kind::Calendar(slot).key(),
            cfg.clone(),
            move |(cfg, m365), update| tx.send((Some(source(cfg, m365)), update)).is_ok(),
            move |c| pick_slot(c, slot),
            fetch,
        );
        Self {
            refresh,
            source: current_source(&cfg, slot),
            cfg,
            slot,
            rx,
            lines: None,
            notice: Some(tr("Loading…").into()),
        }
    }
}

/// Two lines of text at most `width` wide. Text too long for it scrolls.
/// Returns whether both lines have been shown in full once.
pub(crate) fn two_lines(ui: &mut egui::Ui, a: &str, b: &str, width: f32) -> bool {
    ui.vertical(|ui| {
        ui.set_max_width(width);
        lines(ui, a, b)
    })
    .inner
}

/// Two lines of text exactly `width` wide, whatever they say, so the pill
/// keeps one size. Text too long for it scrolls.
pub(crate) fn two_lines_fixed(ui: &mut egui::Ui, a: &str, b: &str, width: f32) -> bool {
    ui.vertical(|ui| {
        ui.set_width(width);
        lines(ui, a, b)
    })
    .inner
}

fn lines(ui: &mut egui::Ui, a: &str, b: &str) -> bool {
    ui.spacing_mut().item_spacing = egui::vec2(0.0, 1.0);
    // Too long for the pill: scroll, so the whole text can be read.
    let first = crate::widgets::marquee::line(ui, egui::RichText::new(a).size(12.0), "first");
    let second =
        crate::widgets::marquee::line(ui, egui::RichText::new(b).size(11.0).weak(), "second");
    first && second
}

/// The text width of the compact Mail and Calendar pills: just room for
/// tr("No unread mail"), so the two pills are the same size and anything longer
/// scrolls.
pub(crate) fn compact_width(ui: &egui::Ui) -> f32 {
    ui.ctx()
        .fonts_mut(|f| {
            f.layout_no_wrap(
                tr("No unread mail").into(),
                egui::FontId::proportional(12.0),
                egui::Color32::WHITE,
            )
            .size()
            .x
        })
        .ceil()
}

impl Widget for CalendarWidget {
    /// The minimum; the pill is as wide as its tile and `compact_width`.
    fn size(&self) -> (f32, f32) {
        (48.0, 48.0)
    }

    fn refresh(&mut self) {
        self.refresh.request();
        self.notice = Some(tr("Refresh requested…").into());
    }

    fn values(&self) -> crate::theme::Values {
        let lines = self.lines.clone().unwrap_or_default();
        [
            (
                "icon".into(),
                crate::builtin_icons::Icon::Calendar.key().into(),
            ),
            (
                "primary".into(),
                lines
                    .now
                    .clone()
                    .or(lines.next.clone())
                    .unwrap_or_else(|| tr("No upcoming events").into()),
            ),
            (
                "secondary".into(),
                self.notice
                    .clone()
                    .or(if lines.now.is_some() {
                        lines.next
                    } else {
                        Some(tr("Free now").into())
                    })
                    .unwrap_or_default(),
            ),
        ]
        .into_iter()
        .collect()
    }
    fn tick(&mut self) {
        let source = current_source(&self.cfg, self.slot);
        if source != self.source {
            self.source = source;
            self.lines = None;
            self.notice = Some(tr("Loading…").into());
        }
        while let Ok((source, update)) = self.rx.try_recv() {
            if source != self.source {
                continue;
            }
            match update {
                Update::Data(lines) => {
                    self.lines = Some(lines);
                    self.notice = None;
                }
                // Keep the last known lines on screen; they are usually still right.
                Update::Failed(reason) => self.notice = Some(reason),
                Update::Unconfigured => {
                    self.lines = None;
                    let m365 = self
                        .cfg
                        .lock()
                        .unwrap()
                        .calendar_for(self.slot)
                        .is_some_and(|c| crate::m365::is_m365(&c.provider));
                    self.notice = Some(if m365 {
                        tr("Sign in to Microsoft 365 in the dashboard").into()
                    } else {
                        tr("Set calendar login in widgets.json").into()
                    });
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _icons: &mut IconCache) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 2.0);
            crate::builtin_icons::tile(ui, crate::builtin_icons::Icon::Calendar);
            let lines = self.lines.clone().unwrap_or_default();
            let (first, second) = match (&self.notice, lines.now, lines.next) {
                (Some(notice), now, next) => (
                    now.or(next).unwrap_or_else(|| tr("Calendar").into()),
                    notice.clone(),
                ),
                (None, Some(now), next) => {
                    (now, next.unwrap_or_else(|| tr("Nothing after this").into()))
                }
                // Nothing on right now: lead with what comes next.
                (None, None, Some(next)) => (next, tr("Free now").into()),
                (None, None, None) => (tr("No upcoming events").into(), tr("Next 14 days").into()),
            };
            two_lines_fixed(ui, &first, &second, compact_width(ui));
        });
    }
}

#[cfg(test)]
impl CalendarWidget {
    /// Fixed sample data for the README banner (`single.rs`, `readme_banner`):
    /// no thread, no network, nothing from the user's own accounts.
    pub fn sample(cfg: SharedConfig) -> Self {
        Self {
            refresh: Default::default(),
            source: current_source(&cfg, 0),
            cfg,
            slot: 0,
            rx: mpsc::channel().1,
            lines: Some(Lines {
                now: None,
                next: Some("Next: Lunch · 12:00".into()),
            }),
            notice: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_change_discards_old_calendar_updates() {
        let cfg = SharedConfig::default();
        {
            let mut cfg = cfg.lock().unwrap();
            cfg.calendar.provider = "m365".into();
            cfg.m365.account = "first".into();
        }
        let mut widget = CalendarWidget::sample(cfg.clone());
        let (tx, rx) = mpsc::channel();
        widget.rx = rx;
        let data: Lines = Lines {
            now: Some("old event".into()),
            next: None,
        };
        tx.send((current_source(&cfg, 0), Update::Data(data.clone())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.lines.is_some());
        tx.send((current_source(&cfg, 0), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.lines.is_some());

        tx.send((current_source(&cfg, 0), Update::Data(data)))
            .ok()
            .unwrap();
        cfg.lock().unwrap().m365.account = "second".into();
        tx.send((current_source(&cfg, 0), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.lines.is_none());
        assert_eq!(widget.notice.as_deref(), Some("offline"));
    }
}
