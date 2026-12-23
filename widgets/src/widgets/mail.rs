//! Unread rotator pill (IMAP or Microsoft 365): mail icon + rotating unread subject.

use crate::i18n::{tr, trf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{Config, M365Cfg, MailCfg, SharedConfig};
use crate::icons::IconCache;
use crate::imap::Unread;
use crate::widgets::calendar::{compact_width, two_lines_fixed};
use crate::widgets::{Update, Widget};

pub struct MailWidget {
    refresh: crate::widgets::RefreshRequest,
    cfg: SharedConfig,
    rx: Receiver<(Source, Update<Unread>)>,
    source: Source,
    unread: Option<Unread>,
    notice: Option<String>,
    index: usize,
    last_rotate: Instant,
    /// The subject on screen has been shown in full once.
    shown: bool,
}

#[derive(PartialEq)]
enum Source {
    Microsoft365(M365Cfg),
    Server(String, u16, String, String),
}

fn source(cfg: &MailCfg, m365: &M365Cfg) -> Source {
    if crate::m365::is_m365(&cfg.provider) {
        Source::Microsoft365(m365.clone())
    } else {
        Source::Server(
            cfg.host.clone(),
            cfg.port,
            cfg.security.clone(),
            cfg.username.clone(),
        )
    }
}

fn current_source(cfg: &SharedConfig) -> Source {
    let cfg = cfg.lock().unwrap();
    source(&cfg.mail, &cfg.m365)
}

fn pick(c: &Config) -> ((MailCfg, M365Cfg), u64, bool) {
    // rotate_secs only affects drawing; changing it must not trigger a fetch.
    let mut settings = c.mail.clone();
    settings.rotate_secs = 0;
    let configured = if crate::m365::is_m365(&c.mail.provider) {
        c.m365.signed_in()
    } else {
        !c.mail.username.is_empty()
    };
    ((settings, c.m365.clone()), c.mail.refresh_secs, configured)
}

/// Unread mail from whichever source Mail is set to: IMAP or Microsoft 365.
pub fn fetch_unread(mail: &MailCfg, m365: &M365Cfg) -> Result<Unread, String> {
    if crate::m365::is_m365(&mail.provider) {
        crate::m365::unread(m365)
    } else {
        crate::imap::fetch(mail)
    }
}

fn fetch((cfg, m365): &(MailCfg, M365Cfg)) -> Result<(Unread, String), String> {
    let unread = fetch_unread(cfg, m365)?;
    let summary = format!("{} unread", unread.count);
    Ok((unread, summary))
}

impl MailWidget {
    pub fn new(cfg: SharedConfig) -> Self {
        let (tx, rx) = mpsc::channel();
        let refresh = crate::widgets::poll_with(
            "mail",
            cfg.clone(),
            move |(cfg, m365), update| tx.send((source(cfg, m365), update)).is_ok(),
            pick,
            fetch,
        );
        Self {
            refresh,
            source: current_source(&cfg),
            cfg,
            rx,
            unread: None,
            notice: Some(tr("Loading…").into()),
            index: 0,
            last_rotate: Instant::now(),
            shown: true,
        }
    }
}

impl Widget for MailWidget {
    /// The minimum; the pill is as wide as its tile and `compact_width`.
    fn size(&self) -> (f32, f32) {
        (48.0, 48.0)
    }

    fn refresh(&mut self) {
        self.refresh.request();
        self.notice = Some(tr("Refresh requested…").into());
    }

    fn values(&self) -> crate::theme::Values {
        let count = self.unread.as_ref().map(|u| u.count).unwrap_or(0);
        let primary = self
            .unread
            .as_ref()
            .and_then(|u| u.subjects.get(self.index))
            .cloned()
            .unwrap_or_else(|| tr("No unread mail").into());
        [
            ("icon".into(), crate::builtin_icons::Icon::Mail.key().into()),
            ("primary".into(), primary),
            (
                "secondary".into(),
                self.notice
                    .clone()
                    .unwrap_or_else(|| trf("{count} unread", &[("count", &count)])),
            ),
            ("count".into(), count.to_string()),
        ]
        .into_iter()
        .collect()
    }
    fn tick(&mut self) {
        let source = current_source(&self.cfg);
        if source != self.source {
            self.source = source;
            self.unread = None;
            self.notice = Some(tr("Loading…").into());
        }
        while let Ok((source, update)) = self.rx.try_recv() {
            if source != self.source {
                continue;
            }
            match update {
                Update::Data(unread) => {
                    // Keep the place in the rotation unless the list changed.
                    if self.unread.as_ref() != Some(&unread) {
                        self.index = 0;
                        self.last_rotate = Instant::now();
                    }
                    self.unread = Some(unread);
                    self.notice = None;
                }
                Update::Failed(reason) => self.notice = Some(reason),
                Update::Unconfigured => {
                    self.unread = None;
                    let m365 = crate::m365::is_m365(&self.cfg.lock().unwrap().mail.provider);
                    self.notice = Some(if m365 {
                        tr("Sign in to Microsoft 365 in the dashboard").into()
                    } else {
                        tr("Set mail login in widgets.json").into()
                    });
                }
            }
        }
        let rotate = self.cfg.lock().unwrap().mail.rotate_secs.max(1);
        let subjects = self.unread.as_ref().map(|u| u.subjects.len()).unwrap_or(0);
        // A subject too long for the pill scrolls past once before the next.
        if subjects > 0 && self.shown && self.last_rotate.elapsed() >= Duration::from_secs(rotate) {
            self.index = (self.index + 1) % subjects;
            self.last_rotate = Instant::now();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _icons: &mut IconCache) {
        let subjects = self.unread.as_ref().map(|u| u.subjects.len()).unwrap_or(0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 2.0);
            crate::builtin_icons::tile(ui, crate::builtin_icons::Icon::Mail);
            let subject = self.unread.as_ref().and_then(|u| {
                u.subjects
                    .get(self.index.min(subjects.saturating_sub(1)))
                    .cloned()
            });
            let (first, second) = match (&self.notice, &self.unread) {
                (Some(notice), _) => (subject.unwrap_or_else(|| tr("Mail").into()), notice.clone()),
                (None, Some(u)) if u.count > 0 => (
                    subject.unwrap_or_else(|| tr("Unread mail").into()),
                    trf("{count} unread", &[("count", &u.count)]),
                ),
                (None, _) => (tr("No unread mail").into(), tr("Inbox").into()),
            };
            self.shown = two_lines_fixed(ui, &first, &second, compact_width(ui));
        });
    }
}

#[cfg(test)]
impl MailWidget {
    /// Fixed sample data for the README banner (`single.rs`, `readme_banner`):
    /// no thread, no network, nothing from the user's own accounts.
    pub fn sample(cfg: SharedConfig) -> Self {
        Self {
            refresh: Default::default(),
            source: current_source(&cfg),
            cfg,
            rx: mpsc::channel().1,
            unread: Some(Unread {
                count: 0,
                subjects: Vec::new(),
            }),
            notice: None,
            index: 0,
            last_rotate: Instant::now(),
            shown: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_change_discards_old_mail_updates() {
        let cfg = SharedConfig::default();
        {
            let mut cfg = cfg.lock().unwrap();
            cfg.mail.provider = "m365".into();
            cfg.m365.account = "first".into();
        }
        let mut widget = MailWidget::sample(cfg.clone());
        let (tx, rx) = mpsc::channel();
        widget.rx = rx;
        let data: Unread = Unread {
            count: 1,
            subjects: vec!["old subject".into()],
        };
        tx.send((current_source(&cfg), Update::Data(data.clone())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_some());
        tx.send((current_source(&cfg), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_some());

        tx.send((current_source(&cfg), Update::Data(data)))
            .ok()
            .unwrap();
        cfg.lock().unwrap().m365.account = "second".into();
        tx.send((current_source(&cfg), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_none());
        assert_eq!(widget.notice.as_deref(), Some("offline"));
    }
}
