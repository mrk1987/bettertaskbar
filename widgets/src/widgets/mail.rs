//! Unread rotator pill (IMAP or Microsoft 365): mail icon + rotating unread subject.

use crate::i18n::{tr, trf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{Config, MailCfg, SharedConfig};
use crate::icons::IconCache;
use crate::imap::Unread;
use crate::m365::Account;
use crate::widgets::calendar::{compact_width, two_lines_fixed};
use crate::widgets::{Update, Widget};

pub struct MailWidget {
    refresh: crate::widgets::RefreshRequest,
    cfg: SharedConfig,
    slot: u8,
    rx: Receiver<(Option<Source>, Update<Unread>)>,
    source: Option<Source>,
    unread: Option<Unread>,
    notice: Option<String>,
    index: usize,
    last_rotate: Instant,
    /// The subject on screen has been shown in full once.
    shown: bool,
}

#[derive(PartialEq)]
enum Source {
    Microsoft365(Account),
    Server(String, u16, String, String, String),
}

fn source(cfg: &MailCfg, m365: &Account) -> Source {
    if crate::m365::is_m365(&cfg.provider) {
        Source::Microsoft365(m365.clone())
    } else {
        Source::Server(
            cfg.host.clone(),
            cfg.port,
            cfg.security.clone(),
            cfg.username.clone(),
            cfg.password.clone(),
        )
    }
}

fn current_source(cfg: &SharedConfig, slot: u8) -> Option<Source> {
    let cfg = cfg.lock().unwrap();
    cfg.mail_for(slot)
        .map(|settings| source(settings, &cfg.m365_account(settings.m365_account)))
}

fn pick_slot(c: &Config, slot: u8) -> ((MailCfg, Account), u64, bool) {
    let mut settings = c.mail_for(slot).cloned().unwrap_or_default();
    let exists = c.mail_for(slot).is_some();
    // The display name and rotation interval only affect drawing.
    let refresh_secs = settings.refresh_secs;
    settings.rotate_secs = 0;
    settings.name.clear();
    let account = c.m365_account(settings.m365_account);
    let configured = if crate::m365::is_m365(&settings.provider) {
        account.cfg.signed_in()
    } else {
        !settings.username.is_empty()
    };
    ((settings, account), refresh_secs, exists && configured)
}

/// Unread mail from whichever source Mail is set to: IMAP or Microsoft 365.
pub fn fetch_unread(mail: &MailCfg, m365: &Account) -> Result<Unread, String> {
    if crate::m365::is_m365(&mail.provider) {
        crate::m365::unread(m365)
    } else {
        crate::imap::fetch(mail)
    }
}

fn fetch((cfg, m365): &(MailCfg, Account)) -> Result<(Unread, String), String> {
    let unread = fetch_unread(cfg, m365)?;
    let summary = format!("{} unread", unread.count);
    Ok((unread, summary))
}

impl MailWidget {
    pub fn new(cfg: SharedConfig, slot: u8) -> Self {
        let (tx, rx) = mpsc::channel();
        let refresh = crate::widgets::poll_with(
            crate::app::Kind::Mail(slot).key(),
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
        let source = current_source(&self.cfg, self.slot);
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
                    let m365 = self
                        .cfg
                        .lock()
                        .unwrap()
                        .mail_for(self.slot)
                        .is_some_and(|c| crate::m365::is_m365(&c.provider));
                    self.notice = Some(if m365 {
                        tr("Sign in to Microsoft 365 in the dashboard").into()
                    } else {
                        tr("Set mail login in widgets.json").into()
                    });
                }
            }
        }
        let rotate = self
            .cfg
            .lock()
            .unwrap()
            .mail_for(self.slot)
            .map_or(1, |c| c.rotate_secs.max(1));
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
            source: current_source(&cfg, 0),
            cfg,
            slot: 0,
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
    fn poll_and_default_url_follow_each_mail_slot() {
        use crate::app::Kind;
        let mut cfg = Config::default();
        cfg.mail.username = "proton".into();
        let slot = cfg.add_mail_slot().unwrap();
        cfg.mail_for_mut(slot).unwrap().provider = "m365".into();
        cfg.m365.client_id = "client".into();
        cfg.m365.account = "work".into();
        let (primary, _, configured) = pick_slot(&cfg, 0);
        assert!(configured);
        assert_eq!(primary.0.username, "proton");
        let (work, _, configured) = pick_slot(&cfg, slot);
        assert!(configured);
        assert_eq!(work.0.provider, "m365");
        assert_eq!(Kind::Mail(0).default_url(&cfg), "https://mail.proton.me");
        assert_eq!(
            Kind::Mail(slot).default_url(&cfg),
            "https://outlook.office.com/mail/"
        );
        assert_eq!(work.1.cfg.account, "work");
        cfg.set_m365(
            1,
            crate::config::M365Cfg {
                client_id: "client".into(),
                account: "other".into(),
                ..Default::default()
            },
        );
        cfg.mail_for_mut(slot).unwrap().m365_account = 1;
        assert_eq!(pick_slot(&cfg, slot).0 .1.cfg.account, "other");
        cfg.mail_for_mut(slot).unwrap().m365_account = 9;
        assert!(!pick_slot(&cfg, slot).2, "no such account");
        cfg.mail_for_mut(slot).unwrap().m365_account = 0;
        cfg.mail_for_mut(slot).unwrap().name = "Work".into();
        assert!(pick_slot(&cfg, slot).0 == work);
        cfg.mail_slots.remove(&slot);
        assert!(!pick_slot(&cfg, slot).2);
    }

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
        tx.send((current_source(&cfg, 0), Update::Data(data.clone())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_some());
        tx.send((current_source(&cfg, 0), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_some());

        tx.send((current_source(&cfg, 0), Update::Data(data)))
            .ok()
            .unwrap();
        cfg.lock().unwrap().m365.account = "second".into();
        tx.send((current_source(&cfg, 0), Update::Failed("offline".into())))
            .ok()
            .unwrap();
        widget.tick();
        assert!(widget.unread.is_none());
        assert_eq!(widget.notice.as_deref(), Some("offline"));
    }
}
