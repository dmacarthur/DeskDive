use super::*;
use crate::{
    config::{
        ProbeStage, ProbeStatus, ProviderProbeResult, default_config_dir,
        persist::save_runtime_settings_patch,
    },
    control::SessionResetOutcome,
    overlay::{HudOptions, companion::SkinCatalog},
};
use crossterm::event::{self, Event, KeyEventKind, KeyModifiers};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    Check,
    Auth,
    StartDaemon,
    Request(IpcRequest),
    Probe { name: String, role: Option<String> },
}
const ANCHORS: [HudAnchor; 6] = [
    HudAnchor::TopLeft,
    HudAnchor::TopRight,
    HudAnchor::MiddleLeft,
    HudAnchor::MiddleRight,
    HudAnchor::BottomLeft,
    HudAnchor::BottomRight,
];
const STYLES: [HudStyle; 3] = [HudStyle::Pill, HudStyle::Companion, HudStyle::TrayOnly];
const PREFERENCES: [Hint; 9] = [
    ("l", K::PanelLanguage),
    ("v", K::HudStyle),
    ("m", K::PanelMode),
    ("c", K::PanelPacing),
    ("k", K::PanelSkin),
    ("a", K::HudAnchor),
    ("g", K::TabMemory),
    ("h", K::TabDiagnostics),
    ("x", K::PanelResetSession),
];
impl Console {
    pub fn open(path: &Path, root: &Path, cfg: AppConfig, hud: &HudOptions) -> Self {
        let skins = SkinCatalog::new(root).and_then(|c| c.list_skins());
        let mut app = Self {
            display: Display::detect(),
            settings: RuntimeSettings {
                locale: hud.locale,
                mode: cfg.control.execution_mode,
                pacing: cfg.control.pacing,
                motion_trail: cfg.ui.motion_trail,
                skin: hud.skin.clone(),
                hud_anchor: hud.anchor,
                hud_style: hud.style,
                ..Default::default()
            },
            profile: cfg.memory.profile.clone(),
            system: System {
                skins_error: skins.is_err(),
                ..Default::default()
            },
            skins: skins.unwrap_or_else(|_| vec![SkinId::default()]),
            ..Default::default()
        };
        app.models.path = path.into();
        app.models.store = Some(EnvFileStore::new(root.join("env")));
        app.models.set_config(cfg);
        app
    }
    fn preferences(&self) -> Vec<Hint> {
        PREFERENCES
            .into_iter()
            .filter(|(_, k)| {
                self.settings.hud_style == HudStyle::Companion
                    || !matches!(k, K::PanelSkin | K::HudAnchor)
            })
            .collect()
    }
    fn options(&self, key: K) -> (Vec<String>, usize) {
        let ui = self.ui();
        let t = |k| ui.text(k).to_owned();
        let s = &self.settings;
        match key {
            K::PanelLanguage => (
                Locale::ALL.map(|v| ui.language(v).to_owned()).into(),
                index(&Locale::ALL, &s.locale),
            ),
            K::HudStyle => (
                [K::HudPill, K::HudCompanion, K::PanelTrayOnly]
                    .map(t)
                    .into(),
                index(&STYLES, &s.hud_style),
            ),
            K::PanelMode => (
                MODES.map(|v| t(mode_keys(v).0)).into(),
                index(&MODES, &s.mode),
            ),
            K::PanelPacing => (
                PACING.map(|v| t(pacing_key(v))).into(),
                index(&PACING, &s.pacing),
            ),
            K::HudAnchor => (
                [
                    K::HudTopLeft,
                    K::HudTopRight,
                    K::HudMiddleLeft,
                    K::HudMiddleRight,
                    K::HudBottomLeft,
                    K::HudBottomRight,
                ]
                .map(t)
                .into(),
                index(&ANCHORS, &s.hud_anchor),
            ),
            K::PanelSkin => (
                self.skins
                    .iter()
                    .map(|id| {
                        if *id == SkinId::default() {
                            t(K::PanelSkinDefault)
                        } else {
                            ui.safe(id.as_str())
                        }
                    })
                    .collect(),
                index(&self.skins, &s.skin),
            ),
            _ => (vec![], 0),
        }
    }
    pub(super) fn picker(&self, page: &mut Page, key: K, i: usize) {
        let (mut options, current) = self.options(key);
        for (j, value) in options.iter_mut().enumerate() {
            if j == current {
                value.insert_str(0, "[x] ")
            } else {
                value.insert_str(0, "[ ] ")
            }
        }
        page.body = Rows::new(page.width);
        page.menu(key, options, i);
        if key == K::PanelMode {
            page.body.blank();
            page.body.push(page.ui.text(mode_keys(MODES[i]).1));
            if self.connection == Connection::Connected && MODES[i] < self.settings.mode {
                page.notice = page.ui.text(K::TuiModeLocalOnly).into()
            }
        }
    }
    pub(super) fn system<'a>(&'a self, page: &mut Page, base: &'a Scroll) -> &'a Scroll {
        let ui = page.ui;
        let t = |k| ui.text(k);
        let sys = &self.system;
        if let Some((k, i)) = sys.picker {
            self.picker(page, k, i);
            return &sys.scroll;
        }
        let b = &mut page.body;
        b.heading(t(match sys.page {
            SystemPage::Preferences => K::TabSettings,
            SystemPage::Memory => K::TabMemory,
            SystemPage::Diagnostics => K::TabDiagnostics,
        }));
        b.blank();
        match sys.page {
            SystemPage::Preferences => {
                for (i, (key, k)) in self.preferences().into_iter().enumerate() {
                    let (values, current) = self.options(k);
                    if matches!(k, K::TabMemory | K::TabDiagnostics) {
                        b.blank()
                    }
                    let mut label = format!("{key}   {}", t(k));
                    if let Some(value) = values.get(current) {
                        label.push_str(
                            &" ".repeat(
                                b.width
                                    .saturating_sub(label.width() + value.width() + 2)
                                    .max(2),
                            ),
                        );
                        label.push_str(value)
                    }
                    b.item(i == sys.selected, label);
                    if k == K::PanelSkin && !self.skins.contains(&self.settings.skin) {
                        b.push(format!(
                            "{}   {}",
                            ui.safe(self.settings.skin.as_str()),
                            t(K::SkinUnavailable)
                        ))
                    }
                }
                if sys.skins_error {
                    b.blank();
                    b.push(t(K::SkinDiscoveryFailed))
                }
                if self.status.is_some() && self.connection != Connection::Connected {
                    page.notice = t(K::LiveStale).into()
                }
                page.hints.extend([SELECT, ("h", K::SelfCheckBtn)]);
                return base;
            }
            SystemPage::Memory => {
                b.push(format!(
                    "{}    {}",
                    t(K::TuiMemoryProfile),
                    self.profile.as_str()
                ));
                b.blank();
                if self.connection != Connection::Connected {
                    page.notice = t(K::LiveNeedsDaemon).into()
                }
                if sys.forget {
                    if let Some(entry) = self.entries.get(sys.entry) {
                        b.push(ui.safe(entry))
                    }
                    b.item(!sys.confirm, t(K::Cancel));
                    b.item(sys.confirm, t(K::TuiMemoryForget));
                    page.hints.extend([SELECT, BACK]);
                } else {
                    if self.entries.is_empty() {
                        b.push(t(K::TuiMemoryEmpty))
                    }
                    for (i, entry) in self.entries.iter().enumerate() {
                        b.item(sys.entry == i && sys.editing.is_none(), ui.safe(entry))
                    }
                    if let Some(e) = &sys.editing {
                        b.field(true, t(K::TuiMemoryAdd), "", Some(e), false, ui);
                        page.hints.extend(EDIT_KEYS)
                    } else {
                        page.hints.extend([
                            BACK,
                            ("+", K::TuiMemoryAdd),
                            ("-", K::TuiMemoryForget),
                            ("r", K::TuiMemoryReload),
                        ])
                    }
                }
            }
            SystemPage::Diagnostics => {
                for (key, k) in [("h", K::SelfCheckBtn), ("a", K::TuiDoctorAuth)] {
                    b.push(format!("[{key}] {}", t(k)))
                }
                b.blank();
                for line in sys.checks.lines(ui) {
                    b.push(line)
                }
                page.hints.push(BACK)
            }
        }
        &sys.scroll
    }
    pub fn paste(&mut self, text: &str) {
        match self.tab {
            Tab::Models => self.models.paste(text),
            Tab::System => {
                if let Some(editor) = &mut self.system.editing {
                    editor.insert(text)
                }
            }
            _ => {}
        }
    }
    pub fn handle(&mut self, key: KeyCode) -> Action {
        self.notice = None;
        let ui = self.ui();
        let scroll = &self.scroll[self.tab as usize];
        let page = scroll.page.get().max(1);
        if self.root() {
            match key {
                Char('q') => return Action::Quit,
                Char(n @ '1'..='4') => {
                    self.tab = Tab::ALL[n as usize - '1' as usize];
                    return Action::None;
                }
                KeyCode::Tab | BackTab => {
                    self.tab =
                        Tab::ALL[(self.tab as usize + if key == BackTab { 3 } else { 1 }) % 4];
                    return Action::None;
                }
                _ => {}
            }
        }
        if let Some((k, mut i)) = self.system.picker {
            if key == Esc {
                self.system.picker = None
            } else if key == Enter {
                let mut patch = RuntimeSettingsPatch::default();
                match k {
                    K::PanelLanguage => patch.locale = Some(Locale::ALL[i]),
                    K::PanelMode
                        if self.connection == Connection::Connected
                            && MODES[i] < self.settings.mode =>
                    {
                        self.notice = Some(K::TuiModeLocalOnly);
                        return Action::None;
                    }
                    K::PanelMode => patch.mode = Some(MODES[i]),
                    K::PanelPacing => patch.pacing = Some(PACING[i]),
                    K::HudStyle => patch.hud_style = Some(STYLES[i]),
                    K::HudAnchor => patch.hud_anchor = Some(ANCHORS[i]),
                    K::PanelSkin => patch.skin = self.skins.get(i).cloned(),
                    _ => {}
                }
                self.system.picker = None;
                match self.connection {
                    Connection::Connected => {
                        return Action::Request(IpcRequest::UpdateSettings(patch));
                    }
                    Connection::Stopped => self.offline_patch(patch),
                    _ => self.notice = Some(K::TuiUnavailable),
                }
            } else {
                navigate(key, &mut i, self.options(k).0.len(), page);
                self.system.picker = Some((k, i))
            }
            return Action::None;
        }
        match self.tab {
            Tab::Models => match self.models.handle(key, ui, page, &mut self.notice) {
                Ok(action) => {
                    if self.notice == Some(K::TuiSaved) && self.connection == Connection::Connected
                    {
                        self.notice = Some(K::ModelsNextStart)
                    }
                    return action;
                }
                Err(k) => self.notice = Some(k),
            },
            Tab::Live => match self.connection {
                Connection::Stopped if key == Char('s') => {
                    self.connection = Connection::Starting;
                    return Action::StartDaemon;
                }
                Connection::Unavailable(_) if key == Char('r') => {
                    return Action::Request(IpcRequest::Status);
                }
                Connection::Connected => {
                    let paused = self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.session.state == SessionState::Paused);
                    match key {
                        Char('p') if !paused => return Action::Request(IpcRequest::Pause),
                        Char('r') if paused => return Action::Request(IpcRequest::Resume),
                        Char('u') => {
                            return Action::Request(IpcRequest::UpdateSettings(
                                RuntimeSettingsPatch {
                                    muted: Some(!self.settings.muted),
                                    ..Default::default()
                                },
                            ));
                        }
                        Char('x') => return Action::Request(IpcRequest::Stop),
                        Char('m' | 'c') => {
                            let k = if key == Char('m') {
                                K::PanelMode
                            } else {
                                K::PanelPacing
                            };
                            self.system.picker = Some((k, self.options(k).1))
                        }
                        _ => scroll.by(key),
                    }
                }
                _ => scroll.by(key),
            },
            Tab::Activity => {
                let a = &mut self.activity;
                match key {
                    Char('h') | Esc => {
                        a.usage = false;
                        a.detail = false;
                    }
                    Char('u') => {
                        a.usage = true;
                        a.detail = false;
                    }
                    _ if a.usage => a.usage_scroll.by(key),
                    Enter if !self.history.is_empty() => {
                        a.detail = true;
                        a.detail_scroll.top.set(0);
                    }
                    Char('r') => {
                        if let Some(r) = self.history.get(a.selected) {
                            if !r
                                .steps
                                .steps()
                                .iter()
                                .any(|s| s.descriptor != HistoryDescriptor::NonSpatial)
                            {
                                self.notice = Some(K::ActivityNoGeometry)
                            } else if self.connection != Connection::Connected {
                                self.notice = Some(K::LiveNeedsDaemon)
                            } else if self.status.as_ref().is_some_and(|s| {
                                s.permission_pending
                                    || !matches!(
                                        s.session.state,
                                        SessionState::Ready
                                            | SessionState::Listening
                                            | SessionState::Paused
                                    )
                            }) {
                                self.notice = Some(K::PanelReplayBusy)
                            } else {
                                return Action::Request(IpcRequest::ReplayHistory {
                                    session_id: r.session_id,
                                    timestamp_ms: Some(r.timestamp_ms),
                                });
                            }
                        }
                    }
                    _ if a.detail => a.detail_scroll.by(key),
                    _ => {
                        navigate(key, &mut a.selected, self.history.len(), page);
                    }
                }
            }
            Tab::System => return self.system_key(key, page),
        }
        Action::None
    }
    fn offline_patch(&mut self, patch: RuntimeSettingsPatch) {
        let path = &self.models.path;
        let valid = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.parse().ok())
            .as_ref()
            .is_some_and(crate::config::is_v1);
        if !valid {
            self.notice = Some(K::TuiMigrationRequired);
            return;
        }
        if save_runtime_settings_patch(path, &patch).is_err() {
            self.notice = Some(K::TuiSaveFailed);
            return;
        }
        let s = &mut self.settings;
        s.locale = patch.locale.unwrap_or(s.locale);
        s.mode = patch.mode.unwrap_or(s.mode);
        s.pacing = patch.pacing.unwrap_or(s.pacing);
        s.hud_anchor = patch.hud_anchor.unwrap_or(s.hud_anchor);
        s.hud_style = patch.hud_style.unwrap_or(s.hud_style);
        if let Some(skin) = patch.skin {
            s.skin = skin
        }
        self.notice = Some(K::TuiSaved)
    }
    fn system_key(&mut self, k: KeyCode, page: usize) -> Action {
        let connected = self.connection == Connection::Connected;
        let prefs = self.preferences();
        let sys = &mut self.system;
        if let Some(e) = &mut sys.editing {
            match k {
                Esc => sys.editing = None,
                Enter if connected && !e.value.trim().is_empty() => {
                    return Action::Request(IpcRequest::MemoryAppend {
                        profile: Some(self.profile.clone()),
                        entry: e.value.clone(),
                    });
                }
                _ => e.key(k),
            }
        } else if sys.forget {
            match k {
                Esc => sys.forget = false,
                Up | Down | Left | Right | KeyCode::Tab | BackTab => sys.confirm = !sys.confirm,
                Enter => {
                    sys.forget = false;
                    if connected && sys.confirm && self.memory_revision.is_some() {
                        return Action::Request(IpcRequest::MemoryForget {
                            profile: Some(self.profile.clone()),
                            revision: self.memory_revision,
                            index: sys.entry,
                        });
                    }
                }
                _ => {}
            }
        } else if k == Esc {
            sys.page = SystemPage::Preferences
        } else if sys.page == SystemPage::Memory {
            if connected {
                match k {
                    Char('+') => sys.editing = Some(Editor::default()),
                    Char('-') if !self.entries.is_empty() => {
                        sys.forget = true;
                        sys.confirm = false
                    }
                    Char('r') => return Action::Request(IpcRequest::MemoryReload),
                    _ => {
                        navigate(k, &mut sys.entry, self.entries.len(), page);
                    }
                }
            }
        } else if k == Char('h') || sys.page == SystemPage::Diagnostics {
            sys.page = SystemPage::Diagnostics;
            if !sys.checks.running && matches!(k, Char('h' | 'a')) {
                sys.checks = Checks {
                    running: true,
                    ..Default::default()
                };
                return if k == Char('h') {
                    Action::Check
                } else {
                    Action::Auth
                };
            }
            sys.scroll.by(k)
        } else if !navigate(k, &mut sys.selected, prefs.len(), page) {
            let pref = if k == Enter {
                prefs.get(sys.selected)
            } else {
                prefs
                    .iter()
                    .find(|(c, _)| k == Char(c.chars().next().unwrap()))
            };
            if let Some(&(_, key)) = pref {
                match key {
                    K::TabMemory => {
                        sys.page = SystemPage::Memory;
                        if connected {
                            return Action::Request(IpcRequest::MemoryRead {
                                profile: Some(self.profile.clone()),
                            });
                        }
                    }
                    K::TabDiagnostics => sys.page = SystemPage::Diagnostics,
                    K::PanelResetSession if connected => {
                        return Action::Request(IpcRequest::ResetSession);
                    }
                    K::PanelResetSession => self.notice = Some(K::LiveNeedsDaemon),
                    _ => self.system.picker = Some((key, self.options(key).1)),
                }
            }
        }
        Action::None
    }
    fn activity_refresh(&mut self, ledger: &JsonlLedger) {
        if self.tab == Tab::Activity {
            match ledger.usage_summary(1) {
                Ok(summary) => {
                    self.usage = summary;
                    self.activity.usage_error = false
                }
                Err(_) => self.activity.usage_error = true,
            }
        }
        if matches!(self.tab, Tab::Live | Tab::Activity) {
            match ledger.history_records(7) {
                Ok(mut records) => {
                    records.sort_by_key(|r| std::cmp::Reverse(r.timestamp_ms));
                    self.activity.history_error = false;
                    let previous = self.history.get(self.activity.selected);
                    let same = previous.and_then(|old| {
                        records.iter().position(|r| {
                            r.session_id == old.session_id && r.timestamp_ms == old.timestamp_ms
                        })
                    });
                    if same.is_none() {
                        self.activity.detail = false
                    }
                    self.activity.selected = same.unwrap_or_default();
                    self.history = records;
                }
                Err(_) => {
                    self.activity.history_error = true;
                    self.history.clear();
                    self.activity.detail = false
                }
            }
        }
    }
    pub fn receive(&mut self, request: &IpcRequest, result: io::Result<IpcResponse>) {
        let status = *request == IpcRequest::Status;
        let failure = match result {
            Ok(IpcResponse::Status(mut data)) if status => {
                if self
                    .status
                    .as_ref()
                    .is_some_and(|old| old.instance == data.instance)
                    && data.settings.revision < self.settings.revision
                {
                    data.settings = self.settings.clone()
                }
                self.settings = data.settings.clone();
                self.status = Some(data);
                self.connection = Connection::Connected;
                self.system.selected = self.system.selected.min(self.preferences().len() - 1);
                return;
            }
            Ok(IpcResponse::Busy { .. }) => K::TuiBusy,
            Ok(IpcResponse::Error { code, .. }) => match code.as_str() {
                "session_busy" | "busy" => K::TuiBusy,
                "local_mode_change_required" => K::TuiModeLocalOnly,
                "revision_conflict" => K::TuiMemoryConflict,
                "invalid_data" => K::TuiMemoryRejected,
                "history_not_found" => K::ActivityTraceMissing,
                "history_unavailable" => K::ActivityLedgerError,
                "replay_unavailable" => K::ActivityReplayUnavailable,
                "display_missing" => K::CheckDisplayMissing,
                "permission_denied" => K::TuiPermissionDenied,
                _ => K::TuiUnavailable,
            },
            Err(e) => match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused if status => {
                    if self.connection != Connection::Starting {
                        self.connection = Connection::Stopped
                    }
                    return;
                }
                io::ErrorKind::TimedOut => K::TuiTimedOut,
                io::ErrorKind::PermissionDenied => K::TuiPermissionDenied,
                io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy => K::TuiBusy,
                _ if cfg!(windows) && e.raw_os_error() == Some(231) => K::TuiBusy,
                _ => K::TuiUnavailable,
            },
            _ if status => K::TuiUnavailable,
            Ok(IpcResponse::Settings(settings)) => {
                if settings.revision >= self.settings.revision {
                    self.settings = settings
                }
                self.notice = Some(K::TuiSaved);
                return;
            }
            Ok(IpcResponse::Memory {
                profile,
                revision,
                entries,
            }) => {
                self.profile = profile;
                self.memory_revision = Some(revision);
                self.system.entry = self.system.entry.min(entries.len().saturating_sub(1));
                self.entries = entries;
                if matches!(request, IpcRequest::MemoryAppend { .. }) {
                    self.system.editing = None
                }
                return;
            }
            Ok(IpcResponse::Reset(SessionResetOutcome::Reset { .. })) => K::TuiResetDone,
            Ok(IpcResponse::Reset(_)) => K::TuiResetBlocked,
            Ok(IpcResponse::Accepted) if matches!(request, IpcRequest::ReplayHistory { .. }) => {
                K::ReplayHint
            }
            Ok(IpcResponse::Accepted) => return,
            _ => K::TuiUnavailable,
        };
        if status {
            self.connection = Connection::Unavailable(failure)
        } else {
            self.notice = Some(failure)
        }
    }
    pub async fn send(&mut self, ipc: &dyn DaemonIpc, request: IpcRequest) -> io::Result<()> {
        self.receive(&request, ipc.request(request.clone()).await);
        Ok(())
    }
}

fn command(path: Option<&Path>, hud: &HudOptions, session: Option<&str>) -> io::Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.stdin(Stdio::null()).kill_on_drop(true).args([
        "--json",
        "--locale",
        hud.locale.tag(),
        "--hud-top-offset",
        &hud.top_offset.to_string(),
        "--skin",
        hud.skin.as_str(),
    ]);
    for (key, value) in [
        ("--hud-anchor", serde_json::to_value(hud.anchor)?),
        ("--hud-style", serde_json::to_value(hud.style)?),
    ] {
        if let Some(s) = value.as_str() {
            cmd.args([key, s]);
        }
    }
    if let Some(scale) = hud.scale {
        cmd.args(["--hud-scale", &scale.to_string()]);
    }
    if !hud.capture_exclusion {
        cmd.arg("--no-capture-exclusion");
    }
    if let Some(session) = session {
        cmd.args(["--session", session]);
    }
    if let Some(path) = path {
        cmd.arg("--config").arg(path);
    }
    Ok(cmd)
}
async fn process(mut cmd: Command, action: &Action) -> Result<serde_json::Value, K> {
    match action {
        Action::Auth => {
            cmd.args(["doctor", "--auth"]);
        }
        Action::Check => {
            cmd.arg("self-check");
        }
        Action::StartDaemon => {
            cmd.args(["daemon", "start"]);
        }
        Action::Probe { name, role } => {
            cmd.args(["provider", "test", name]);
            if let Some(role) = role {
                cmd.args(["--role", role]);
            }
        }
        _ => unreachable!(),
    }
    let output = if *action == Action::StartDaemon {
        // The launcher owns the platform consent / readiness deadline.
        cmd.output().await
    } else {
        timeout(Duration::from_secs(15), cmd.output())
            .await
            .map_err(|_| K::TuiTimedOut)?
    }
    .map_err(|_| K::TuiUnavailable)?;
    let result = serde_json::from_slice::<serde_json::Value>(&output.stdout);
    if output.status.success()
        || matches!(action, Action::Probe { .. } | Action::Auth) && result.is_ok()
    {
        let mut data = result.map_err(|_| K::TuiUnavailable)?;
        if let Some(value) = data.get_mut("result").filter(|v| v.is_object()) {
            return Ok(value.take());
        }
        return Ok(data);
    }
    Err(match output.status.code() {
        Some(3) => K::LiveNeedsModel,
        Some(4) => K::CheckDesktopAccess,
        Some(5) => K::TuiBusy,
        _ if *action == Action::StartDaemon => K::LiveStartFailed,
        _ => K::CheckUnavailable,
    })
}
type Output = Result<serde_json::Value, K>;
fn decode_probe(output: Output) -> ProviderProbeResult {
    let stage = if output == Err(K::TuiTimedOut) {
        ProbeStage::Timeout
    } else {
        ProbeStage::Endpoint
    };
    output
        .ok()
        .and_then(|data| serde_json::from_value(data).ok())
        .unwrap_or(ProviderProbeResult {
            status: ProbeStatus::Failed,
            stage,
            latency_ms: None,
            http_status: None,
        })
}

impl Checks {
    fn finish(&mut self, auth: bool, output: Output) {
        self.running = false;
        let data = match output {
            Ok(data) => data,
            Err(k) => {
                self.error = Some(k);
                return;
            }
        };
        if auth {
            if let Some(checks) = data["checks"].as_array().filter(|c| !c.is_empty()) {
                self.auth = Some(
                    if let Some(failed) = checks.iter().find(|c| c["ok"] != true) {
                        Err(failed["name"].as_str().unwrap_or_default().into())
                    } else {
                        Ok(checks.len())
                    },
                )
            } else {
                self.error = Some(K::CheckUnavailable)
            }
        } else if let Ok(report) = serde_json::from_value::<HudSelfCheck>(data) {
            self.report = Some(report);
            #[cfg(target_os = "linux")]
            if let crate::session::Outcome::Ready { control, .. } = crate::session::resolve()
                && control.backend == crate::session::Session::Wayland
            {
                self.error = Some(K::CheckWaylandLimited)
            }
        } else {
            self.error = Some(K::CheckUnavailable)
        }
    }
}
struct Restore {
    paste: bool,
}
impl Restore {
    fn restore(&self) {
        if self.paste {
            let _ = crossterm::execute!(io::stdout(), event::DisableBracketedPaste);
        }
        ratatui::restore()
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        self.restore()
    }
}
fn input() -> tokio::sync::mpsc::Receiver<io::Result<Event>> {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::task::spawn_blocking(move || {
        while !tx.is_closed() {
            let event = match event::poll(Duration::from_millis(100)) {
                Ok(false) => continue,
                Ok(true) => event::read(),
                Err(e) => Err(e),
            };
            let failed = event.is_err();
            if tx.blocking_send(event).is_err() || failed {
                break;
            }
        }
    });
    rx
}
fn key(event: Event, paste: impl FnOnce(&str), restore: &Restore) -> Option<KeyCode> {
    if let Event::Paste(value) = event {
        paste(&value);
        return None;
    }
    if let Event::Key(k) = event
        && matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat)
    {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == Char('c') {
            restore.restore();
            std::process::exit(130);
        }
        return Some(k.code);
    }
    None
}

pub async fn run(
    path: &Path,
    hud: HudOptions,
    ipc: &dyn DaemonIpc,
    ledger: &JsonlLedger,
) -> Result<(), Error> {
    run_with_session(path, hud, None, ipc, ledger).await
}
enum Reply {
    Ipc(IpcRequest, io::Result<IpcResponse>, Option<uuid::Uuid>),
    Process(Action, Output),
}
pub async fn run_with_session(
    path: &Path,
    mut hud: HudOptions,
    session: Option<String>,
    ipc: &dyn DaemonIpc,
    ledger: &JsonlLedger,
) -> Result<(), Error> {
    let root = default_config_dir().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let display = Display::detect();
    let config = detect_config(path).map_err(|e| {
        let ui = display.ui(hud.locale);
        ui.text(if e.kind() == io::ErrorKind::InvalidData {
            K::TuiInvalidConfig
        } else {
            K::TuiConfigUnreadable
        })
        .replace("{path}", &ui.safe(&path.to_string_lossy()))
    })?;
    let mut terminal = ratatui::try_init()?;
    let restore = Restore {
        paste: !display.ascii,
    };
    if restore.paste {
        crossterm::execute!(io::stdout(), event::EnableBracketedPaste)?;
    }
    let mut events = input();
    let cfg = if let Some(cfg) = config {
        cfg
    } else {
        let mut wizard = Wizard::new(&root);
        wizard.locale = hud.locale;
        let mut checks = FuturesUnordered::new();
        loop {
            terminal.draw(|frame| wizard.render(frame, ""))?;
            tokio::select! {
                Some(event)=events.recv()=>{
                    let Some(k)=key(event?,|s|wizard.paste(s),&restore) else{continue};
                    match wizard.handle(k){
                        WizardAction::Continue=>{}
                        WizardAction::Quit=>return Ok(()),
                        WizardAction::SelfCheck=>{
                            hud.locale=wizard.locale;
                            checks.push(process(command(None,&hud,session.as_deref())?,&Action::Check))
                        }
                        WizardAction::Save=>match wizard.save(path,&EnvFileStore::new(root.join("env"))){
                            Ok(cfg)=>{hud.locale=wizard.locale;break cfg}
                            Err(error)=>{
                                wizard.step=Step::Model;
                                wizard.notice=Some(if error.downcast_ref::<io::Error>().is_some_and(|e|e.kind()==io::ErrorKind::AlreadyExists){K::SetupConflict}else{K::TuiSaveFailed});
                            }
                        }
                    }
                }
                Some(result)=checks.next(),if !checks.is_empty()=>wizard.checks.finish(false,result),
            }
        }
    };
    let mut app = Console::open(path, &root, cfg, &hud);
    let mut jobs = FuturesUnordered::new();
    let mut status_in_flight = false;
    let mut refresh = true;
    let period = Duration::from_secs(1);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut start_pid = None;
    loop {
        if refresh && !status_in_flight {
            refresh = false;
            status_in_flight = true;
            jobs.push(
                async {
                    Reply::Ipc(
                        IpcRequest::Status,
                        ipc.request(IpcRequest::Status).await,
                        None,
                    )
                }
                .boxed(),
            );
            app.activity_refresh(ledger);
        }
        terminal.draw(|f| app.render(f))?;
        tokio::select! {
            _=timer.tick()=>refresh=true,
            Some(event)=events.recv()=>{
                let Some(k)=key(event?,|s|app.paste(s),&restore) else{continue};
                let old=app.tab;
                let action=app.handle(k);
                if app.tab!=old{app.activity_refresh(ledger)}
                match action{
                    Action::Quit=>return Ok(()),
                    Action::None=>{}
                    Action::Request(IpcRequest::Status)=>refresh=true,
                    Action::Request(req)=>{
                        let instance=app.status.as_ref().and_then(|s|s.instance.as_ref().map(|i|i.nonce));
                        jobs.push(async move {let reply=ipc.request(req.clone()).await;Reply::Ipc(req,reply,instance)}.boxed())
                    }
                    _=>{
                        hud.locale=app.settings.locale;hud.anchor=app.settings.hud_anchor;
                        hud.style=app.settings.hud_style;hud.skin=app.settings.skin.clone();
                        let cmd=command(Some(path),&hud,session.as_deref())?;
                        jobs.push(async move{let result=process(cmd,&action).await;Reply::Process(action,result)}.boxed())
                    }
                }
            }
            Some(reply)=jobs.next(),if !jobs.is_empty()=>match reply{
                Reply::Ipc(req,result,instance)=>{
                    if req==IpcRequest::Status{
                        status_in_flight=false;
                        if app.connection==Connection::Starting{
                            if start_pid.is_none(){continue}
                            if let Ok(IpcResponse::Status(data))=&result && data.instance.as_ref().map(|i|i.pid)!=start_pid{
                                app.connection=Connection::Unavailable(K::TuiBusy);continue
                            }
                            app.connection=Connection::Checking;
                            start_pid=None;
                        }
                    }else{
                        refresh=true;
                        if instance!=app.status.as_ref().and_then(|s|s.instance.as_ref().map(|i|i.nonce)){continue}
                    }
                    app.receive(&req,result);
                }
                Reply::Process(action,result)=>match action{
                    Action::StartDaemon=>{
                        refresh=true;
                        start_pid=result.as_ref().ok().and_then(|value|value["pid"].as_u64()).and_then(|pid|u32::try_from(pid).ok());
                        if start_pid.is_none(){app.connection=Connection::Checking;app.notice=Some(result.err().unwrap_or(K::LiveStartFailed))}
                    }
                    Action::Probe{name,role}=>{
                        app.models.probe_result(name,role,decode_probe(result));
                    }
                    _=>app.system.checks.finish(action==Action::Auth,result),
                }
            },
        }
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn probe_subprocess_passes_only_route_selectors_and_decodes_failure_latency() {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"
       [ "$#" = 5 ] && [ "$1" = provider ] && [ "$2" = test ] &&
       [ "$3" = studio ] && [ "$4" = --role ] && [ "$5" = motor ] || exit 2
       echo 'untrusted endpoint response' >&2
       echo '{"status":"auth_required","stage":"http","http_status":401,"latency_ms":17}'
       exit 4
    "#,
        "deskdive",
    ]);
    let cfg=AppConfig::from_toml_str("version=1\n[routing]\nmotor='studio'\n[providers.studio]\nkind='openai-grounding'\nmodel='local'").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut app = Console::open(
        &dir.path().join("settings.toml"),
        dir.path(),
        cfg,
        &HudOptions::default(),
    );
    app.display = Display::default();
    for key in [Char('2'), Home, Down, Down, Down, Down] {
        app.handle(key);
    }
    let action = app.handle(Char('t'));
    assert_ne!(app.handle(Char('t')), action);
    let result = decode_probe(process(cmd, &action).await);
    assert_eq!(result.status, ProbeStatus::AuthRequired);
    assert_eq!(result.latency_ms, Some(17));
    let Action::Probe { name, role } = action else {
        panic!()
    };
    app.handle(Home);
    app.models.probe_result(name, role, result);
    let mut page = Page::new(app.ui(), 60);
    app.models.render(&mut page, &app.scroll[1]);
    assert!(!page.notice.contains("17 ms"));
    for _ in 0..4 {
        app.handle(Down);
    }
    app.models.render(&mut page, &app.scroll[1]);
    assert!(
        page.notice.contains("17 ms") && page.notice.contains(app.ui().text(K::ProbeAuthRequired))
    );
    assert!(!page.notice.contains("untrusted"));
}
