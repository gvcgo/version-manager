//! Interactive terminal UI with a lazygit-style two-pane layout.
//!
//! The sidebar lists functional areas (`Plugins`, `Local SDKs`); the right pane renders the
//! active list or a drilled-down view (available versions / installed versions). Navigation
//! follows vim habits (`j`/`k`, `gg`/`G`, `Ctrl-d`/`Ctrl-u`, `/`, `h`/`l`, `q`).
//!
//! Data and actions reuse the CLI helpers (`plugin_rows`, `search_versions`,
//! `installed_versions_all`, `build_install_request`, `uninstall_spec`) so the TUI and the
//! plain commands stay on the same code paths.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, IsTerminal};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Wrap,
};

use vmr_core::envs;
use vmr_core::progress::ProgressEvent;
use vmr_installer::{common, finder, installer as ins, pixi_env};

const SIDEBAR_WIDTH: u16 = 32;
const MIN_WIDTH: u16 = 60;
const MIN_HEIGHT: u16 = 14;
const MAX_PROGRESS_LINES: usize = 3;

#[derive(Clone)]
struct PluginInfo {
    plugin_name: String,
    sdk_name: String,
    plugin_version: String,
    homepage: String,
}

impl From<vmr_app::PluginRow> for PluginInfo {
    fn from(row: vmr_app::PluginRow) -> Self {
        Self {
            plugin_name: row.plugin_name,
            sdk_name: row.sdk_name,
            plugin_version: row.plugin_version,
            homepage: row.homepage,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Area {
    Plugins,
    Local,
}

impl Area {
    const ALL: [Area; 2] = [Area::Plugins, Area::Local];

    fn index(self) -> usize {
        match self {
            Area::Plugins => 0,
            Area::Local => 1,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Area::Plugins => "Plugins",
            Area::Local => "Local SDKs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sidebar,
    Content,
}

#[derive(Clone, Copy)]
enum Mode {
    Global,
    Session,
    Lock,
}

struct AvailableDetail {
    plugin: PluginInfo,
    versions: Vec<vmr_app::VersionRow>,
    installed: HashSet<String>,
    current: Option<String>,
    error: Option<String>,
    state: TableState,
}

struct InstalledDetail {
    sdk: String,
    label: String,
    versions: Vec<String>,
    current: Option<String>,
    state: TableState,
}

enum Detail {
    None,
    Available(AvailableDetail),
    Installed(InstalledDetail),
}

enum Status {
    Idle,
    Info(String),
    Error(String),
}

struct ConfirmUninstall {
    spec: String,
}

enum Effect {
    Install {
        spec: String,
        pixi: bool,
        mode: Mode,
    },
    Uninstall {
        spec: String,
    },
    ClearCache {
        plugin: String,
        version: Option<String>,
    },
    RefreshPlugins,
    LoadVersions {
        plugin: PluginInfo,
        no_cache: bool,
    },
}

enum EffectOutcome {
    Message(Result<String, String>),
    Plugins(Result<Vec<PluginInfo>, String>),
    Versions {
        plugin: PluginInfo,
        result: Result<Vec<vmr_app::VersionRow>, String>,
    },
    RunSession,
}

impl Effect {
    fn busy_label(&self) -> String {
        match self {
            Effect::Install { spec, mode, .. } => match mode {
                Mode::Global => format!("installing {spec}"),
                Mode::Session => format!("installing {spec} (session)"),
                Mode::Lock => format!("installing {spec} (lock)"),
            },
            Effect::Uninstall { spec } => format!("uninstalling {spec}"),
            Effect::ClearCache { plugin, .. } => format!("clearing cache for {plugin}"),
            Effect::RefreshPlugins => "updating plugins".to_string(),
            Effect::LoadVersions { plugin, .. } => {
                format!("loading versions for {}", plugin.plugin_name)
            }
        }
    }
}

struct EffectDone {
    effect: Effect,
    outcome: EffectOutcome,
}

struct ProgressItem {
    label: String,
    total: Option<u64>,
    pos: u64,
}

struct TableRow {
    cells: Vec<String>,
    style: Option<Style>,
}

struct ContentData {
    title: String,
    header: Vec<&'static str>,
    widths: Vec<Constraint>,
    rows: Vec<TableRow>,
    placeholder: Option<String>,
}

struct App {
    plugins: Vec<PluginInfo>,
    local: Vec<vmr_app::SdkVersions>,
    area: Area,
    focus: Focus,
    detail: Detail,
    root_state: TableState,
    filter: String,
    filter_editing: bool,
    pending_g: bool,
    status: Status,
    confirm: Option<ConfirmUninstall>,
    show_help: bool,
    should_quit: bool,
    exit_to_session: bool,
    page_size: usize,
    busy: Option<String>,
    progress: BTreeMap<u64, ProgressItem>,
    tick: usize,
    worker_tx: Sender<EffectDone>,
    worker_rx: Receiver<EffectDone>,
    progress_rx: Receiver<ProgressEvent>,
}

impl App {
    fn new(
        plugins: Vec<PluginInfo>,
        local: Vec<vmr_app::SdkVersions>,
        progress_rx: Receiver<ProgressEvent>,
    ) -> Self {
        let area = if plugins.is_empty() && !local.is_empty() {
            Area::Local
        } else {
            Area::Plugins
        };
        let mut root_state = TableState::default();
        root_state.select(Some(0));
        let (worker_tx, worker_rx) = mpsc::channel();
        Self {
            plugins,
            local,
            area,
            focus: Focus::Content,
            detail: Detail::None,
            root_state,
            filter: String::new(),
            filter_editing: false,
            pending_g: false,
            status: Status::Idle,
            confirm: None,
            show_help: false,
            should_quit: false,
            exit_to_session: false,
            page_size: 10,
            busy: None,
            progress: BTreeMap::new(),
            tick: 0,
            worker_tx,
            worker_rx,
            progress_rx,
        }
    }

    fn set_info(&mut self, message: impl Into<String>) {
        self.status = Status::Info(message.into());
    }

    fn set_error(&mut self, message: impl Into<String>) {
        self.status = Status::Error(message.into());
    }

    fn handle_progress(&mut self, event: ProgressEvent) {
        match event {
            ProgressEvent::Start { id, label, total } => {
                self.progress.insert(
                    id,
                    ProgressItem {
                        label,
                        total,
                        pos: 0,
                    },
                );
            }
            ProgressEvent::Update { id, pos, total } => {
                if let Some(item) = self.progress.get_mut(&id) {
                    item.pos = pos;
                    if total.is_some() {
                        item.total = total;
                    }
                }
            }
            ProgressEvent::Message { id, label } => {
                if let Some(item) = self.progress.get_mut(&id) {
                    item.label = label;
                }
            }
            ProgressEvent::Finish { id } => {
                self.progress.remove(&id);
            }
        }
    }

    fn start_effect(&mut self, effect: Effect) {
        if self.busy.is_some() {
            self.set_info("operation in progress...");
            return;
        }
        if matches!(effect, Effect::ClearCache { .. }) {
            let outcome = run_effect(&effect);
            self.apply_outcome(effect, outcome);
            return;
        }
        self.busy = Some(effect.busy_label());
        self.status = Status::Idle;
        let tx = self.worker_tx.clone();
        std::thread::spawn(move || {
            let outcome = run_effect(&effect);
            let _ = tx.send(EffectDone { effect, outcome });
        });
    }

    fn apply_done(&mut self, done: EffectDone) {
        self.busy = None;
        self.progress.clear();
        if matches!(done.outcome, EffectOutcome::RunSession) {
            self.exit_to_session = true;
            return;
        }
        self.apply_outcome(done.effect, done.outcome);
    }

    fn table_state(&self) -> &TableState {
        match &self.detail {
            Detail::Available(d) => &d.state,
            Detail::Installed(d) => &d.state,
            Detail::None => &self.root_state,
        }
    }

    fn table_state_mut(&mut self) -> &mut TableState {
        match &mut self.detail {
            Detail::Available(d) => &mut d.state,
            Detail::Installed(d) => &mut d.state,
            Detail::None => &mut self.root_state,
        }
    }

    fn selected_index(&self) -> usize {
        self.table_state().selected().unwrap_or(0)
    }

    fn set_selected_index(&mut self, index: usize) {
        let len = self.content_len();
        if len == 0 {
            self.table_state_mut().select(None);
        } else {
            self.table_state_mut().select(Some(index.min(len - 1)));
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.content_len();
        if len == 0 {
            self.table_state_mut().select(None);
        } else {
            let current = self.selected_index().min(len - 1);
            self.table_state_mut().select(Some(current));
        }
    }

    fn reset_content(&mut self) {
        self.filter.clear();
        self.filter_editing = false;
        let mut state = TableState::default();
        state.select(Some(0));
        self.root_state = state;
        self.pending_g = false;
    }

    fn matches_filter(&self, fields: &[&str]) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let needle = self.filter.to_lowercase();
        fields
            .iter()
            .any(|field| field.to_lowercase().contains(&needle))
    }

    fn filtered_plugin_indices(&self) -> Vec<usize> {
        self.plugins
            .iter()
            .enumerate()
            .filter(|(_, p)| self.matches_filter(&[&p.plugin_name, &p.sdk_name, &p.plugin_version]))
            .map(|(i, _)| i)
            .collect()
    }

    fn filtered_local_indices(&self) -> Vec<usize> {
        self.local
            .iter()
            .enumerate()
            .filter(|(_, s)| self.matches_filter(&[&s.sdk, &s.label]))
            .map(|(i, _)| i)
            .collect()
    }

    fn filtered_available_indices(&self, detail: &AvailableDetail) -> Vec<usize> {
        detail
            .versions
            .iter()
            .enumerate()
            .filter(|(_, v)| self.matches_filter(&[&v.version, &v.installer]))
            .map(|(i, _)| i)
            .collect()
    }

    fn filtered_installed_indices(&self, detail: &InstalledDetail) -> Vec<usize> {
        detail
            .versions
            .iter()
            .enumerate()
            .filter(|(_, v)| self.matches_filter(&[v]))
            .map(|(i, _)| i)
            .collect()
    }

    fn content_len(&self) -> usize {
        match &self.detail {
            Detail::Available(d) => self.filtered_available_indices(d).len(),
            Detail::Installed(d) => self.filtered_installed_indices(d).len(),
            Detail::None => match self.area {
                Area::Plugins => self.filtered_plugin_indices().len(),
                Area::Local => self.filtered_local_indices().len(),
            },
        }
    }

    fn selected_plugin_index(&self) -> Option<usize> {
        let indices = self.filtered_plugin_indices();
        indices.get(self.selected_index()).copied()
    }

    fn selected_plugin(&self) -> Option<&PluginInfo> {
        self.selected_plugin_index()
            .and_then(|i| self.plugins.get(i))
    }

    fn selected_local_index(&self) -> Option<usize> {
        let indices = self.filtered_local_indices();
        indices.get(self.selected_index()).copied()
    }

    fn selected_local(&self) -> Option<&vmr_app::SdkVersions> {
        self.selected_local_index().and_then(|i| self.local.get(i))
    }

    fn selected_available_version(&self) -> Option<String> {
        let Detail::Available(detail) = &self.detail else {
            return None;
        };
        let indices = self.filtered_available_indices(detail);
        let index = indices.get(self.selected_index()).copied()?;
        detail.versions.get(index).map(|row| row.version.clone())
    }

    fn selected_installed_version(&self) -> Option<String> {
        let Detail::Installed(detail) = &self.detail else {
            return None;
        };
        let indices = self.filtered_installed_indices(detail);
        let index = indices.get(self.selected_index()).copied()?;
        detail.versions.get(index).cloned()
    }

    fn set_area(&mut self, area: Area) {
        if self.area == area {
            return;
        }
        self.area = area;
        self.detail = Detail::None;
        self.reset_content();
        self.status = Status::Idle;
    }

    fn move_selection(&mut self, delta: isize) {
        if self.focus == Focus::Sidebar {
            let current = self.area.index() as isize;
            let next = (current + delta).clamp(0, Area::ALL.len() as isize - 1) as usize;
            self.set_area(Area::ALL[next]);
            return;
        }
        let len = self.content_len();
        if len == 0 {
            self.set_selected_index(0);
            return;
        }
        let current = self.selected_index();
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            (current + delta as usize).min(len - 1)
        };
        self.set_selected_index(next);
    }

    fn jump_top(&mut self) {
        if self.focus == Focus::Sidebar {
            self.set_area(Area::Plugins);
        } else {
            self.set_selected_index(0);
        }
    }

    fn jump_bottom(&mut self) {
        if self.focus == Focus::Sidebar {
            self.set_area(Area::Local);
        } else {
            let len = self.content_len();
            if len > 0 {
                self.set_selected_index(len - 1);
            }
        }
    }

    fn back(&mut self) {
        if self.filter_editing {
            self.filter_editing = false;
            return;
        }
        if !self.filter.is_empty() {
            self.filter.clear();
            self.clamp_selection();
            return;
        }
        if self.focus == Focus::Content && !matches!(self.detail, Detail::None) {
            self.detail = Detail::None;
            self.reset_content();
            return;
        }
        self.focus = Focus::Sidebar;
    }

    fn focus_content(&mut self) {
        self.focus = Focus::Content;
        self.clamp_selection();
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Sidebar => Focus::Content,
            Focus::Content => Focus::Sidebar,
        };
    }

    fn start_filter(&mut self) {
        self.focus = Focus::Content;
        self.filter.clear();
        self.filter_editing = true;
        self.clamp_selection();
    }

    fn open_selected(&mut self) -> Option<Effect> {
        match self.area {
            Area::Plugins => {
                let plugin = self.selected_plugin().cloned()?;
                Some(Effect::LoadVersions {
                    plugin,
                    no_cache: false,
                })
            }
            Area::Local => {
                let local = self.selected_local().cloned()?;
                let mut state = TableState::default();
                state.select(Some(0));
                self.detail = Detail::Installed(InstalledDetail {
                    sdk: local.sdk,
                    label: local.label,
                    versions: local.versions,
                    current: local.current,
                    state,
                });
                self.filter.clear();
                self.filter_editing = false;
                self.focus = Focus::Content;
                self.status = Status::Idle;
                None
            }
        }
    }

    fn show_versions(
        &mut self,
        plugin: PluginInfo,
        result: Result<Vec<vmr_app::VersionRow>, String>,
    ) {
        let info = finder::find_all(&plugin.sdk_name, &plugin.plugin_name);
        let (versions, error, status) = match result {
            Ok(versions) => {
                let count = versions.len();
                let status = if count == 0 {
                    Status::Info(format!("no versions found for {}", plugin.plugin_name))
                } else {
                    Status::Info(format!(
                        "loaded {count} versions for {}",
                        plugin.plugin_name
                    ))
                };
                (versions, None, status)
            }
            Err(error) => {
                let status = Status::Error(error.clone());
                (Vec::new(), Some(error), status)
            }
        };
        let mut state = TableState::default();
        state.select(Some(0));
        self.detail = Detail::Available(AvailableDetail {
            plugin,
            versions,
            installed: info.installed.into_iter().collect(),
            current: info.current,
            error,
            state,
        });
        self.filter.clear();
        self.filter_editing = false;
        self.focus = Focus::Content;
        self.status = status;
    }

    fn install_effect(&self, mode: Mode) -> Option<Effect> {
        let Detail::Available(detail) = &self.detail else {
            return None;
        };
        let version = self.selected_available_version()?;
        Some(Effect::Install {
            spec: format!("{}@{}", detail.plugin.sdk_name, version),
            pixi: false,
            mode,
        })
    }

    fn activate_effect(&self, mode: Mode) -> Option<Effect> {
        let Detail::Installed(detail) = &self.detail else {
            return None;
        };
        let version = self.selected_installed_version()?;
        let pixi = vmr_app::find_plugin_for(&detail.sdk).is_none()
            || pixi_env::is_pixi_prefix(&common::install_dir(&detail.sdk, &detail.label, &version));
        Some(Effect::Install {
            spec: format!("{}@{}", detail.sdk, version),
            pixi,
            mode,
        })
    }

    fn primary_action(&mut self) -> Option<Effect> {
        if self.focus == Focus::Sidebar {
            self.focus_content();
            return None;
        }
        match &self.detail {
            Detail::None => self.open_selected(),
            Detail::Available(_) => self.install_effect(Mode::Global),
            Detail::Installed(_) => self.activate_effect(Mode::Global),
        }
    }

    fn confirm_uninstall(&mut self) {
        let Detail::Installed(detail) = &self.detail else {
            return;
        };
        let Some(version) = self.selected_installed_version() else {
            return;
        };
        let spec = format!("{}@{}", detail.sdk, version);
        self.confirm = Some(ConfirmUninstall { spec: spec.clone() });
        self.status = Status::Info(format!("uninstall {spec}? (y/N)"));
    }

    fn refresh_local(&mut self) {
        self.local = vmr_app::installed_versions_all();
        self.clamp_selection();
        self.set_info("local SDKs refreshed");
    }

    fn refresh_installed_detail(&mut self) {
        let sdk = match &self.detail {
            Detail::Installed(detail) => detail.sdk.clone(),
            _ => return,
        };
        let info = vmr_app::sdk_versions(&sdk);
        let mut close = false;
        if let Detail::Installed(detail) = &mut self.detail {
            detail.label = info.label;
            detail.versions = info.versions;
            detail.current = info.current;
            if detail.versions.is_empty() {
                close = true;
            }
        }
        if close {
            self.detail = Detail::None;
            self.reset_content();
        }
        self.local = vmr_app::installed_versions_all();
        self.clamp_selection();
        self.set_info(format!("refreshed installed versions for {sdk}"));
    }

    fn refresh_after_mutation(&mut self, effect: &Effect) {
        if matches!(effect, Effect::ClearCache { .. }) {
            return;
        }
        self.local = vmr_app::installed_versions_all();
        let mut close_installed = false;
        match &mut self.detail {
            Detail::Available(detail) => {
                let info = finder::find_all(&detail.plugin.sdk_name, &detail.plugin.plugin_name);
                detail.installed = info.installed.into_iter().collect();
                detail.current = info.current;
            }
            Detail::Installed(detail) => {
                let info = vmr_app::sdk_versions(&detail.sdk);
                detail.label = info.label;
                detail.versions = info.versions;
                detail.current = info.current;
                if detail.versions.is_empty() {
                    close_installed = true;
                }
            }
            Detail::None => {}
        }
        if close_installed {
            self.detail = Detail::None;
            self.reset_content();
        }
        self.clamp_selection();
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return None;
        }
        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?')
            ) {
                self.show_help = false;
            }
            return None;
        }
        if self.confirm.is_some() {
            let confirm = self.confirm.take().expect("checked above");
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return Some(Effect::Uninstall { spec: confirm.spec });
            }
            self.set_info("cancelled");
            return None;
        }
        if self.filter_editing {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.push(c);
                    self.set_selected_index(0);
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.set_selected_index(0);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.clear();
                    self.set_selected_index(0);
                }
                KeyCode::Enter => {
                    self.filter_editing = false;
                    self.clamp_selection();
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filter_editing = false;
                    self.clamp_selection();
                }
                _ => {}
            }
            return None;
        }

        if self.busy.is_some()
            && matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char('i' | 'u' | 's' | 'L' | 'd' | 'c' | 'R' | 'q')
            )
        {
            self.set_info("operation in progress...");
            return None;
        }

        if self.pending_g {
            self.pending_g = false;
            if matches!(key.code, KeyCode::Char('g')) {
                self.jump_top();
                return None;
            }
        }
        if matches!(key.code, KeyCode::Char('g')) {
            self.pending_g = true;
            return None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('d') if ctrl => self.move_selection(self.page_size as isize),
            KeyCode::Char('u') if ctrl => self.move_selection(-(self.page_size as isize)),
            KeyCode::Char('f') if ctrl => self.move_selection(self.page_size as isize),
            KeyCode::Char('b') if ctrl => self.move_selection(-(self.page_size as isize)),
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('G') | KeyCode::End => self.jump_bottom(),
            KeyCode::Char('h') | KeyCode::Left => self.back(),
            KeyCode::Char('l') | KeyCode::Right => self.focus_content(),
            KeyCode::Tab | KeyCode::BackTab => self.toggle_focus(),
            KeyCode::Char('/') => self.start_filter(),
            KeyCode::Esc => self.back(),
            KeyCode::Enter => return self.primary_action(),
            KeyCode::Char('i') => {
                if let Some(effect) = self.install_effect(Mode::Global) {
                    return Some(effect);
                }
            }
            KeyCode::Char('u') => {
                if let Some(effect) = self.activate_effect(Mode::Global) {
                    return Some(effect);
                }
            }
            KeyCode::Char('s') => {
                let effect = match &self.detail {
                    Detail::Available(_) => self.install_effect(Mode::Session),
                    Detail::Installed(_) => self.activate_effect(Mode::Session),
                    Detail::None => None,
                };
                if effect.is_some() {
                    return effect;
                }
            }
            KeyCode::Char('L') => {
                let effect = match &self.detail {
                    Detail::Available(_) => self.install_effect(Mode::Lock),
                    Detail::Installed(_) => self.activate_effect(Mode::Lock),
                    Detail::None => None,
                };
                if effect.is_some() {
                    return effect;
                }
            }
            KeyCode::Char('d') => {
                if matches!(self.detail, Detail::Installed(_)) {
                    self.confirm_uninstall();
                }
            }
            KeyCode::Char('c') => match &self.detail {
                Detail::Installed(detail) => {
                    if let Some(version) = self.selected_installed_version() {
                        return Some(Effect::ClearCache {
                            plugin: detail.label.clone(),
                            version: Some(version),
                        });
                    }
                }
                Detail::None if self.area == Area::Plugins => {
                    if let Some(plugin) = self.selected_plugin() {
                        return Some(Effect::ClearCache {
                            plugin: plugin.plugin_name.clone(),
                            version: None,
                        });
                    }
                }
                _ => {}
            },
            KeyCode::Char('R') => match &self.detail {
                Detail::Available(detail) => {
                    return Some(Effect::LoadVersions {
                        plugin: detail.plugin.clone(),
                        no_cache: true,
                    });
                }
                Detail::Installed(_) => self.refresh_installed_detail(),
                Detail::None if self.area == Area::Plugins => {
                    return Some(Effect::RefreshPlugins);
                }
                Detail::None => self.refresh_local(),
            },
            _ => {}
        }
        None
    }

    fn apply_outcome(&mut self, effect: Effect, outcome: EffectOutcome) {
        match outcome {
            EffectOutcome::Message(Ok(message)) => {
                self.set_info(message);
                self.refresh_after_mutation(&effect);
            }
            EffectOutcome::Message(Err(error)) => self.set_error(error),
            EffectOutcome::Plugins(Ok(plugins)) => {
                self.plugins = plugins;
                self.set_info(format!("plugins refreshed ({} loaded)", self.plugins.len()));
                self.clamp_selection();
            }
            EffectOutcome::Plugins(Err(error)) => self.set_error(error),
            EffectOutcome::Versions { plugin, result } => self.show_versions(plugin, result),
            EffectOutcome::RunSession => {
                self.exit_to_session = true;
            }
        }
    }

    fn spinner_frame(&self) -> &'static str {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        FRAMES[self.tick % FRAMES.len()]
    }

    fn progress_lines(&self) -> Vec<Line<'static>> {
        if self.progress.is_empty() {
            return match &self.busy {
                Some(label) => vec![progress_line(self.spinner_frame(), label, None, 0)],
                None => Vec::new(),
            };
        }
        let mut lines = self
            .progress
            .values()
            .take(MAX_PROGRESS_LINES)
            .map(|item| progress_line(self.spinner_frame(), &item.label, item.total, item.pos))
            .collect::<Vec<_>>();
        let remaining = self.progress.len().saturating_sub(MAX_PROGRESS_LINES);
        if remaining > 0 {
            lines.push(Line::from(Span::styled(
                format!("  … +{remaining} more active task(s)"),
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines
    }

    fn draw_progress(&self, frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
        let block = Block::default()
            .title(" Progress ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            let message = format!(
                "terminal too small\nneed at least {MIN_WIDTH}x{MIN_HEIGHT}, current {}x{}",
                area.width, area.height
            );
            frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: true }), area);
            return;
        }

        let progress_lines = self.progress_lines();
        let progress_height = if progress_lines.is_empty() {
            0
        } else {
            progress_lines.len() as u16 + 2
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(progress_height),
                Constraint::Length(3),
            ])
            .split(area);
        let main_area = chunks[0];
        let progress_area = chunks[1];
        let footer_area = chunks[2];

        let sidebar_width = SIDEBAR_WIDTH.min(main_area.width.saturating_sub(20));
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_width), Constraint::Min(0)])
            .split(main_area);
        let sidebar_area = columns[0];
        let content_area = columns[1];

        let sidebar_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(0)])
            .split(sidebar_area);
        self.draw_areas(frame, sidebar_rows[0]);
        self.draw_info(frame, sidebar_rows[1]);
        self.draw_content(frame, content_area);
        if !progress_lines.is_empty() {
            self.draw_progress(frame, progress_area, progress_lines);
        }
        self.draw_footer(frame, footer_area);

        if self.show_help {
            self.draw_help(frame, area);
        }
    }

    fn draw_areas(&self, frame: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = Area::ALL
            .iter()
            .map(|area| {
                let count = match area {
                    Area::Plugins => self.plugins.len(),
                    Area::Local => self.local.len(),
                };
                let line = Line::from(vec![
                    Span::raw(area.title()),
                    Span::styled(format!("{count:>4}"), Style::default().fg(Color::DarkGray)),
                ]);
                ListItem::new(line)
            })
            .collect();
        let mut state = ListState::default();
        state.select(Some(self.area.index()));
        let highlight = if self.focus == Focus::Sidebar {
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        };
        let border = if self.focus == Focus::Sidebar {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let list = List::new(items)
            .block(
                Block::default()
                    .title(" Areas ")
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(border)),
            )
            .highlight_style(highlight);
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn info_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        match self.area {
            Area::Plugins => {
                let plugin = match &self.detail {
                    Detail::Available(detail) => Some(&detail.plugin),
                    _ => self.selected_plugin(),
                };
                if let Some(plugin) = plugin {
                    lines.push(info_line("Plugin", &plugin.plugin_name));
                    lines.push(info_line("SDK", &plugin.sdk_name));
                    lines.push(info_line("Version", &plugin.plugin_version));
                    lines.push(info_line("Home", &plugin.homepage));
                } else {
                    lines.push(Line::from("(no plugin selected)"));
                }
            }
            Area::Local => match &self.detail {
                Detail::Installed(detail) => {
                    lines.push(info_line("SDK", &detail.sdk));
                    lines.push(info_line("Plugin", &detail.label));
                    lines.push(info_line("Installed", &detail.versions.len().to_string()));
                    lines.push(info_line(
                        "Current",
                        detail.current.as_deref().unwrap_or("-"),
                    ));
                }
                _ => {
                    if let Some(local) = self.selected_local() {
                        lines.push(info_line("SDK", &local.sdk));
                        lines.push(info_line("Plugin", &local.label));
                        lines.push(info_line("Installed", &local.versions.len().to_string()));
                        lines.push(info_line(
                            "Current",
                            local.current.as_deref().unwrap_or("-"),
                        ));
                    } else {
                        lines.push(Line::from("(no SDK installed)"));
                    }
                }
            },
        }
        lines
    }

    fn draw_info(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(" Info ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let paragraph = Paragraph::new(self.info_lines())
            .block(block)
            .wrap(Wrap { trim: true });
        frame.render_widget(paragraph, area);
    }

    fn build_content_data(&self) -> ContentData {
        match (&self.detail, self.area) {
            (Detail::Available(detail), _) => {
                let indices = self.filtered_available_indices(detail);
                let total = detail.versions.len();
                let title = format!(
                    " Plugins › {} — available versions ({}/{}) ",
                    detail.plugin.plugin_name,
                    indices.len(),
                    total
                );
                let mut rows = Vec::new();
                for index in &indices {
                    let row = &detail.versions[*index];
                    let status = if detail.current.as_deref() == Some(row.version.as_str()) {
                        "current"
                    } else if detail.installed.contains(&row.version) {
                        "installed"
                    } else {
                        ""
                    };
                    let style = if status == "current" {
                        Some(Style::default().fg(Color::Green))
                    } else if status == "installed" {
                        Some(Style::default().fg(Color::Yellow))
                    } else {
                        None
                    };
                    rows.push(TableRow {
                        cells: vec![
                            row.version.clone(),
                            row.installer.clone(),
                            format!("{}/{}", row.os, row.arch),
                            status.to_string(),
                        ],
                        style,
                    });
                }
                let placeholder = if let Some(error) = &detail.error {
                    Some(format!("Error: {error}"))
                } else if detail.versions.is_empty() {
                    Some(format!(
                        "No versions found for {} on this platform.",
                        detail.plugin.sdk_name
                    ))
                } else if rows.is_empty() {
                    Some(format!("No versions match filter \"{}\".", self.filter))
                } else {
                    None
                };
                ContentData {
                    title,
                    header: vec!["VERSION", "INSTALLER", "OS/ARCH", "STATUS"],
                    widths: vec![
                        Constraint::Length(24),
                        Constraint::Length(11),
                        Constraint::Length(15),
                        Constraint::Min(0),
                    ],
                    rows,
                    placeholder,
                }
            }
            (Detail::Installed(detail), _) => {
                let indices = self.filtered_installed_indices(detail);
                let title = format!(
                    " Local SDKs › {} — installed versions ({}/{}) ",
                    detail.sdk,
                    indices.len(),
                    detail.versions.len()
                );
                let rows = indices
                    .iter()
                    .map(|index| {
                        let version = &detail.versions[*index];
                        let current = detail.current.as_deref() == Some(version.as_str());
                        TableRow {
                            cells: vec![
                                version.clone(),
                                if current { "current" } else { "" }.to_string(),
                            ],
                            style: current.then_some(Style::default().fg(Color::Green)),
                        }
                    })
                    .collect::<Vec<_>>();
                let placeholder = if rows.is_empty() && !detail.versions.is_empty() {
                    Some(format!("No versions match filter \"{}\".", self.filter))
                } else if rows.is_empty() {
                    Some(format!("No versions installed for {}.", detail.sdk))
                } else {
                    None
                };
                ContentData {
                    title,
                    header: vec!["VERSION", "STATUS"],
                    widths: vec![Constraint::Length(28), Constraint::Min(0)],
                    rows,
                    placeholder,
                }
            }
            (Detail::None, Area::Plugins) => {
                let indices = self.filtered_plugin_indices();
                let title = format!(" Plugins ({}/{}) ", indices.len(), self.plugins.len());
                let rows = indices
                    .iter()
                    .map(|index| {
                        let plugin = &self.plugins[*index];
                        TableRow {
                            cells: vec![
                                plugin.plugin_name.clone(),
                                plugin.sdk_name.clone(),
                                plugin.plugin_version.clone(),
                                plugin.homepage.clone(),
                            ],
                            style: None,
                        }
                    })
                    .collect::<Vec<_>>();
                let placeholder = if rows.is_empty() && !self.plugins.is_empty() {
                    Some(format!("No plugins match filter \"{}\".", self.filter))
                } else if rows.is_empty() {
                    Some("No plugins found. Press R to update plugins.".to_string())
                } else {
                    None
                };
                ContentData {
                    title,
                    header: vec!["PLUGIN", "SDK", "VERSION", "HOMEPAGE"],
                    widths: vec![
                        Constraint::Length(22),
                        Constraint::Length(16),
                        Constraint::Length(10),
                        Constraint::Min(0),
                    ],
                    rows,
                    placeholder,
                }
            }
            (Detail::None, Area::Local) => {
                let indices = self.filtered_local_indices();
                let title = format!(" Local SDKs ({}/{}) ", indices.len(), self.local.len());
                let rows = indices
                    .iter()
                    .map(|index| {
                        let local = &self.local[*index];
                        TableRow {
                            cells: vec![
                                local.sdk.clone(),
                                local.label.clone(),
                                local.versions.len().to_string(),
                                local.current.clone().unwrap_or_else(|| "-".to_string()),
                            ],
                            style: None,
                        }
                    })
                    .collect::<Vec<_>>();
                let placeholder = if rows.is_empty() && !self.local.is_empty() {
                    Some(format!("No SDKs match filter \"{}\".", self.filter))
                } else if rows.is_empty() {
                    Some("No SDKs installed.".to_string())
                } else {
                    None
                };
                ContentData {
                    title,
                    header: vec!["SDK", "PLUGIN", "VERSIONS", "CURRENT"],
                    widths: vec![
                        Constraint::Length(18),
                        Constraint::Length(18),
                        Constraint::Length(10),
                        Constraint::Min(0),
                    ],
                    rows,
                    placeholder,
                }
            }
        }
    }

    fn draw_content(&mut self, frame: &mut Frame, area: Rect) {
        let data = self.build_content_data();
        let page_size = area.height.saturating_sub(4) as usize;
        self.page_size = page_size.max(1);

        let border_title = if self.filter.is_empty() {
            data.title
        } else {
            format!("{} filter=\"{}\"", data.title.trim_end(), self.filter)
        };
        let border_color = if self.focus == Focus::Content {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let block = Block::default()
            .title(format!("{border_title} "))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if let Some(placeholder) = data.placeholder {
            let color = if placeholder.starts_with("Error:") {
                Color::Red
            } else {
                Color::DarkGray
            };
            let paragraph = Paragraph::new(placeholder)
                .style(Style::default().fg(color))
                .wrap(Wrap { trim: true });
            frame.render_widget(paragraph, inner);
            return;
        }

        let header = Row::new(
            data.header
                .iter()
                .map(|cell| Cell::from(*cell))
                .collect::<Vec<_>>(),
        )
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
        let rows = data
            .rows
            .into_iter()
            .map(|row| {
                let style = row.style.unwrap_or_default();
                Row::new(row.cells).style(style)
            })
            .collect::<Vec<_>>();
        let table = Table::new(rows, data.widths)
            .header(header)
            .column_spacing(1)
            .highlight_symbol("▶ ")
            .row_highlight_style(
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            );
        let state = self.table_state_mut();
        frame.render_stateful_widget(table, inner, state);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let status_line = if let Some(confirm) = &self.confirm {
            Line::from(Span::styled(
                format!(
                    "Uninstall {}? Press y to confirm, any other key cancels.",
                    confirm.spec
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
        } else if self.filter_editing {
            Line::from(vec![
                Span::styled(
                    "Filter: ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(self.filter.clone()),
                Span::styled("█", Style::default().fg(Color::Cyan)),
            ])
        } else {
            match &self.status {
                Status::Idle => Line::from(""),
                Status::Info(message) => Line::from(Span::styled(
                    message.clone(),
                    Style::default().fg(Color::Green),
                )),
                Status::Error(message) => Line::from(Span::styled(
                    format!("Error: {message}"),
                    Style::default().fg(Color::Red),
                )),
            }
        };
        let hints = Line::from(Span::styled(
            self.hints(),
            Style::default().fg(Color::DarkGray),
        ));
        let footer = Paragraph::new(vec![status_line, hints]).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
        frame.render_widget(footer, area);
    }

    fn hints(&self) -> String {
        if self.show_help {
            return "?/esc close help".to_string();
        }
        if self.focus == Focus::Sidebar {
            return "j/k area  l/enter content  R refresh  ? help  q quit".to_string();
        }
        match &self.detail {
            Detail::Available(_) => {
                "j/k move  / filter  enter/i install  s session  L lock  R refresh  h back  ? help  q quit".to_string()
            }
            Detail::Installed(_) => {
                "j/k move  / filter  enter/u use  s session  L lock  d uninstall  c cache  R reload  h back  ? help  q quit".to_string()
            }
            Detail::None => match self.area {
                Area::Plugins => {
                    "j/k move  / filter  enter open  R update  c clear cache  h areas  ? help  q quit".to_string()
                }
                Area::Local => {
                    "j/k move  / filter  enter open  R reload  h areas  ? help  q quit".to_string()
                }
            },
        }
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let width = 74.min(area.width.saturating_sub(2));
        let height = 22.min(area.height.saturating_sub(2));
        let popup = Rect::new(
            area.x + (area.width.saturating_sub(width)) / 2,
            area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        let lines = vec![
            help_line("Navigation", ""),
            help_line("j/k, ↓/↑", "move down/up"),
            help_line("gg / G", "go to top / bottom"),
            help_line("Ctrl-d/u", "half page down/up"),
            help_line("Ctrl-f/b", "page down/up"),
            help_line("h/l, ←/→", "back/areas or focus content"),
            help_line("Tab", "switch focus between sidebar and content"),
            help_line("Enter", "open list or install/activate selected version"),
            help_line("/", "filter the current list"),
            help_line("Esc", "clear filter / go back / close help"),
            help_line("q", "quit"),
            help_line("", ""),
            help_line("Actions", ""),
            help_line("i", "install selected available version globally"),
            help_line("s / L", "use in session / lock for current project"),
            help_line("u", "activate selected installed version globally"),
            help_line("d", "uninstall selected installed version (confirm with y)"),
            help_line("c", "clear cached files"),
            help_line("R", "refresh list (plugins update / recrawl versions)"),
        ];
        let block = Block::default()
            .title(" Keybindings ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan));
        let paragraph = Paragraph::new(lines).block(block);
        frame.render_widget(paragraph, popup);
    }
}

fn info_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label}: "), Style::default().fg(Color::DarkGray)),
        Span::raw(value.to_string()),
    ])
}

fn help_line(key: &str, description: &str) -> Line<'static> {
    if description.is_empty() {
        Line::from(Span::styled(
            key.to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(vec![
            Span::styled(format!("  {key:<12}"), Style::default().fg(Color::Cyan)),
            Span::raw(description.to_string()),
        ])
    }
}

fn clear_cache(plugin: &str, version: Option<&str>) {
    finder::delete_cached_files(plugin, version);
    if version.is_none() {
        let cache = vmr_core::paths::cache_dir();
        let _ = std::fs::remove_file(cache.join(plugin).join(format!("{plugin}.versions.json")));
    }
}

fn install_effect(spec: &str, pixi: bool, mode: Mode) -> EffectOutcome {
    let req = match vmr_app::build_install_request(
        spec,
        matches!(mode, Mode::Session),
        matches!(mode, Mode::Lock),
        pixi,
    ) {
        Ok(req) => req,
        Err(error) => return EffectOutcome::Message(Err(error)),
    };
    let label = format!("{} {}", req.plugin_name, req.version_name);
    match ins::install(&req) {
        Ok(ins::Action::Done) => EffectOutcome::Message(Ok(format!("{label} is now active"))),
        Ok(ins::Action::RunSession) => EffectOutcome::RunSession,
        Err(error) => EffectOutcome::Message(Err(error)),
    }
}

fn run_effect(effect: &Effect) -> EffectOutcome {
    match effect {
        Effect::Install { spec, pixi, mode } => install_effect(spec, *pixi, *mode),
        Effect::Uninstall { spec } => EffectOutcome::Message(vmr_app::uninstall_spec(spec)),
        Effect::ClearCache { plugin, version } => {
            clear_cache(plugin, version.as_deref());
            let label = match version {
                Some(version) => format!("{plugin} {version}"),
                None => plugin.clone(),
            };
            EffectOutcome::Message(Ok(format!("cleared cached files for {label}")))
        }
        Effect::RefreshPlugins => {
            let result = vmr_app::plugin_rows(true)
                .map(|rows| rows.into_iter().map(PluginInfo::from).collect::<Vec<_>>());
            EffectOutcome::Plugins(result)
        }
        Effect::LoadVersions { plugin, no_cache } => {
            let result = vmr_app::search_versions(&plugin.sdk_name, false, *no_cache);
            EffectOutcome::Versions {
                plugin: plugin.clone(),
                result,
            }
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn progress_line(spinner: &str, label: &str, total: Option<u64>, pos: u64) -> Line<'static> {
    let mut spans = vec![
        Span::styled(format!("{spinner} "), Style::default().fg(Color::Cyan)),
        Span::styled(label.to_string(), Style::default().fg(Color::White)),
    ];
    match total {
        Some(total) if total > 0 => {
            let bounded = pos.min(total) as u128;
            let total = total as u128;
            let width = 24usize;
            let filled = (bounded * width as u128 / total) as usize;
            let percent = (bounded * 100 / total) as u64;
            let bar = format!(
                "{}{}",
                "█".repeat(filled.min(width)),
                "░".repeat(width.saturating_sub(filled))
            );
            spans.push(Span::styled("  [", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(bar, Style::default().fg(Color::Cyan)));
            spans.push(Span::styled("]", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!(" {percent:>3}%  "),
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!(
                    "{} / {}",
                    format_bytes(pos.min(total as u64)),
                    format_bytes(total as u64)
                ),
                Style::default().fg(Color::DarkGray),
            ));
        }
        _ if pos > 0 => {
            spans.push(Span::styled(
                format!("  {}", format_bytes(pos)),
                Style::default().fg(Color::DarkGray),
            ));
        }
        _ => {}
    }
    Line::from(spans)
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("cannot enable raw mode: {e}"))?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("cannot enter alternate screen: {error}"));
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }
}

/// Runs the interactive TUI until the user quits.
pub fn run() -> Result<(), String> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return Err("vmr tui requires an interactive terminal".to_string());
    }

    // Load the initial lists before taking over the screen.
    let (plugins, plugins_error) = match vmr_app::plugin_rows(false) {
        Ok(rows) => (
            rows.into_iter().map(PluginInfo::from).collect::<Vec<_>>(),
            None,
        ),
        Err(error) => (Vec::new(), Some(error)),
    };
    let local = vmr_app::installed_versions_all();
    let (progress_tx, progress_rx) = mpsc::channel();
    let progress_guard = vmr_core::progress::install_sink(progress_tx);
    let mut app = App::new(plugins, local, progress_rx);
    if let Some(error) = plugins_error {
        app.set_error(error);
    }

    let guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;
    terminal.clear().map_err(|e| e.to_string())?;

    loop {
        while let Ok(done) = app.worker_rx.try_recv() {
            app.apply_done(done);
        }
        while let Ok(event) = app.progress_rx.try_recv() {
            app.handle_progress(event);
        }
        app.tick = app.tick.wrapping_add(1);
        terminal
            .draw(|frame| app.draw(frame))
            .map_err(|e| e.to_string())?;
        if app.should_quit || app.exit_to_session {
            break;
        }
        if event::poll(Duration::from_millis(80)).map_err(|e| e.to_string())? {
            let event = event::read().map_err(|e| e.to_string())?;
            if let Event::Key(key) = event
                && let Some(effect) = app.handle_key(key)
            {
                app.start_effect(effect);
            }
        }
    }
    let run_session = app.exit_to_session;
    drop(terminal);
    drop(guard);
    drop(progress_guard);
    if run_session {
        unsafe {
            std::env::remove_var(envs::SESSION_PROJECT);
            std::env::remove_var(envs::SESSION_ACTIVE);
        }
        std::process::exit(vmr_pty::run_terminal());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(plugins: Vec<PluginInfo>, local: Vec<vmr_app::SdkVersions>) -> App {
        let (_tx, progress_rx) = mpsc::channel();
        App::new(plugins, local, progress_rx)
    }

    fn plugin(name: &str, sdk: &str) -> PluginInfo {
        PluginInfo {
            plugin_name: name.to_string(),
            sdk_name: sdk.to_string(),
            plugin_version: "1.0".to_string(),
            homepage: String::new(),
        }
    }

    #[test]
    fn vim_movement_and_filter_narrow_the_plugin_list() {
        let mut app = test_app(
            vec![
                plugin("go", "go"),
                plugin("node", "node"),
                plugin("zig", "zig"),
            ],
            Vec::new(),
        );
        assert_eq!(
            app.selected_plugin().map(|p| p.sdk_name.as_str()),
            Some("go")
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(
            app.selected_plugin().map(|p| p.sdk_name.as_str()),
            Some("node")
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert_eq!(
            app.selected_plugin().map(|p| p.sdk_name.as_str()),
            Some("zig")
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(
            app.selected_plugin().map(|p| p.sdk_name.as_str()),
            Some("go")
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "od".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.filtered_plugin_indices(), vec![1]);
        assert_eq!(
            app.selected_plugin().map(|p| p.sdk_name.as_str()),
            Some("node")
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.filter.is_empty());
        assert_eq!(app.content_len(), 3);
    }

    #[test]
    fn sidebar_switches_areas_and_focus() {
        let mut app = test_app(vec![plugin("go", "go")], Vec::new());
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sidebar);
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.area, Area::Local);
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Content);
    }

    #[test]
    fn help_toggles_with_question_mark_and_esc() {
        let mut app = test_app(vec![plugin("go", "go")], Vec::new());
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(app.show_help);
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(app.show_help);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.show_help);
    }

    #[test]
    fn progress_events_render_and_clear_progress_lines() {
        let (_tx, progress_rx) = mpsc::channel();
        let mut app = App::new(Vec::new(), Vec::new(), progress_rx);
        app.handle_progress(ProgressEvent::Start {
            id: 7,
            label: "downloading x".to_string(),
            total: Some(100),
        });
        app.handle_progress(ProgressEvent::Update {
            id: 7,
            pos: 50,
            total: Some(100),
        });
        let lines = app.progress_lines();
        assert_eq!(lines.len(), 1);
        let text: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("downloading x"));
        assert!(text.contains("50%"));

        app.handle_progress(ProgressEvent::Finish { id: 7 });
        assert!(app.progress.is_empty());
        assert!(app.progress_lines().is_empty());

        app.busy = Some("installing go@1.0".to_string());
        let lines = app.progress_lines();
        assert_eq!(lines.len(), 1);
        let text: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("installing go@1.0"));
    }

    #[test]
    fn uninstall_requires_confirmation() {
        let mut app = test_app(
            Vec::new(),
            vec![vmr_app::SdkVersions {
                sdk: "go".to_string(),
                label: "go".to_string(),
                versions: vec!["1.22.0".to_string()],
                current: Some("1.22.0".to_string()),
            }],
        );
        app.area = Area::Local;
        let _ = app.open_selected();
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(app.confirm.is_some());
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
                .is_none()
        );
        assert!(app.confirm.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let effect = app
            .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .expect("confirmation returns uninstall effect");
        assert!(matches!(
            effect,
            Effect::Uninstall { spec } if spec == "go@1.22.0"
        ));
    }
}
