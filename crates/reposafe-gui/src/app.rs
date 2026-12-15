//! The window: a table of repos, a details pane and the actions on the selected repo.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, Theme, ThemeMode, WindowExt as _,
    button::{Button, ButtonVariants as _},
    clipboard::Clipboard,
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    switch::Switch,
    table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use reposafe_core::{
    Cancel, CheckOptions, Finding, FindingKind, Git, Level, Network, RepoLocation, RepoReport,
    ScanEvent, ScanOptions, Settings, WalkError, check_repo_with, settings,
};

use crate::launch;
use crate::repos::{Overall, RepoList, ScanState, Sort, SortKey};

/// What the app was started with.
#[derive(Debug, Clone, Default)]
pub struct Startup {
    /// `--config FILE`: read settings from this file instead of the default one.
    pub config: Option<PathBuf>,
    /// Folders given on the command line, which replace `roots` from the config.
    pub roots: Vec<PathBuf>,
    /// `--offline`: start with the offline toggle on.
    pub offline: bool,
    /// `--dark`: start in the dark theme.
    pub dark: bool,
}

impl Startup {
    pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Self, String> {
        let mut startup = Startup::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--config") => {
                    let file = args.next().ok_or("--config needs a file")?;
                    startup.config = Some(file.into());
                }
                Some("--offline") => startup.offline = true,
                Some("--dark") => startup.dark = true,
                Some("-h" | "--help") => {
                    return Err(
                        "usage: reposafe-gui [--config FILE] [--offline] [--dark] [ROOT...]".into(),
                    );
                }
                Some(flag) if flag.starts_with("--") => {
                    return Err(format!("unknown option {flag}"));
                }
                _ => startup.roots.push(arg.into()),
            }
        }
        Ok(startup)
    }
}

/// The table's rows, backed by the scan results.
pub struct RepoTable {
    pub list: RepoList,
}

const COL_VERDICT: usize = 0;
const COL_PATH: usize = 1;
const COL_BRANCH: usize = 2;

impl TableDelegate for RepoTable {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.list.rows().len()
    }

    fn column(&self, col: usize, _: &App) -> Column {
        match col {
            COL_VERDICT => Column::new("verdict", "Verdict")
                .width(px(130.))
                .descending(),
            COL_PATH => Column::new("path", "Path").width(px(380.)).sortable(),
            COL_BRANCH => Column::new("branch", "Branch").width(px(140.)).sortable(),
            _ => Column::new("findings", "Findings")
                .width(px(90.))
                .text_right()
                .sortable(),
        }
    }

    fn perform_sort(
        &mut self,
        col: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let key = match col {
            COL_VERDICT => SortKey::Verdict,
            COL_PATH => SortKey::Path,
            COL_BRANCH => SortKey::Branch,
            _ => SortKey::Findings,
        };
        self.list.set_sort(match sort {
            ColumnSort::Default => Sort::default(),
            ColumnSort::Ascending => Sort {
                key,
                descending: false,
            },
            ColumnSort::Descending => Sort {
                key,
                descending: true,
            },
        });
        cx.notify();
    }

    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        div().id(("repo-row", row))
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let report = self.list.row(row)?;
        Some(match col {
            COL_VERDICT => report.verdict.label().into(),
            COL_PATH => display_path(&report.path).into(),
            COL_BRANCH => branch_label(report).into(),
            _ => report.findings.len().to_string().into(),
        })
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(report) = self.list.row(row) else {
            return div().into_any_element();
        };
        match col {
            COL_VERDICT => verdict_badge(report.verdict, cx).into_any_element(),
            COL_PATH => div()
                .truncate()
                .child(display_path(&report.path))
                .into_any_element(),
            COL_BRANCH => div()
                .truncate()
                .when(report.branch.is_none(), |d| {
                    d.text_color(cx.theme().muted_foreground)
                })
                .child(branch_label(report))
                .into_any_element(),
            _ => div()
                .child(report.findings.len().to_string())
                .into_any_element(),
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = match self.list.state() {
            ScanState::Idle => "No scan yet. Add a folder to scan.",
            ScanState::Running => "Looking for repos…",
            _ if self.list.checked() > 0 => "No repo matches the filters.",
            _ => "No repos found.",
        };
        h_flex()
            .size_full()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(text)
    }
}

/// A path for display: control characters, such as newlines, are shown escaped.
pub fn display_path(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

fn count_of(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Names the Review and Acknowledged repos separately, leaving out a kind with none.
fn needs_review_title(review: usize, acknowledged: usize) -> String {
    let mut parts = Vec::new();
    if review > 0 {
        parts.push(format!("{} to review", count_of(review, "repo", "repos")));
    }
    if acknowledged > 0 {
        parts.push(format!(
            "{} acknowledged",
            count_of(acknowledged, "repo", "repos")
        ));
    }
    format!("Nothing at risk, but not all safe: {}", parts.join(", "))
}

fn branch_label(report: &RepoReport) -> String {
    match &report.branch {
        Some(branch) => branch.clone(),
        None => "(no branch)".into(),
    }
}

pub fn level_color(level: Level, cx: &App) -> Hsla {
    let theme = cx.theme();
    match level {
        Level::AtRisk => theme.danger,
        Level::NotVerified => theme.warning,
        Level::Review => theme.info,
        Level::Acknowledged => theme.muted_foreground,
        Level::Safe => theme.success,
    }
}

fn verdict_badge(level: Level, cx: &App) -> Div {
    let color = level_color(level, cx);
    h_flex()
        .gap_2()
        .child(div().size_2().flex_shrink_0().rounded_full().bg(color))
        .child(div().text_color(color).child(level.label()))
}

/// A running rescan. Dropping it, when it is cleared, replaced or the app closes, cancels its
/// git calls.
struct Rescan {
    cancel: Cancel,
    _task: Task<()>,
}

impl Drop for Rescan {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The main view.
pub struct ReposafeApp {
    table: Entity<TableState<RepoTable>>,
    filter: Entity<InputState>,
    git: Result<Git, String>,
    settings: Settings,
    /// Why the settings didn't load. Acknowledgements are then never saved anywhere.
    settings_error: Option<String>,
    /// Problems with the settings or the last action, shown until dismissed.
    errors: Vec<String>,
    roots: Vec<PathBuf>,
    /// Folders added with the folder picker, for this session only.
    added_roots: Vec<PathBuf>,
    offline: bool,
    scan_task: Option<Task<()>>,
    /// Stops the running scan's walk, queued server calls and running git.
    scan_cancel: Option<Cancel>,
    rescans: HashMap<PathBuf, Rescan>,
    selected: Option<PathBuf>,
    synced: u64,
    _subscriptions: Vec<Subscription>,
}

impl ReposafeApp {
    pub fn new(startup: Startup, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut errors = Vec::new();
        let mut settings_error = None;
        let settings = match Settings::load(startup.config.as_deref()) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::error!(%err, "couldn't load settings");
                errors.push(format!(
                    "Settings not loaded, using defaults. Acknowledging is off until this is fixed: {err}"
                ));
                settings_error = Some(err.to_string());
                Settings::default()
            }
        };
        let git = Git::detect().map_err(|err| {
            tracing::error!(%err, "git not usable");
            err.to_string()
        });
        let roots = if startup.roots.is_empty() {
            settings.roots.clone()
        } else {
            startup.roots.clone()
        };
        let list = RepoList::new(settings.acknowledge.clone());
        let table = cx.new(|cx| TableState::new(RepoTable { list }, window, cx).col_movable(false));
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter by path or branch"));

        let subscriptions = vec![
            cx.subscribe(&filter, |this, input, event, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    this.update_list(cx, |list| list.set_text_filter(&text));
                }
            }),
            // Sorting happens inside the table, so find the selected repo again after it.
            cx.observe(&table, |this, _, cx| this.sync_selection(cx)),
            cx.subscribe(&table, |this, table, event, cx| {
                if let TableEvent::SelectRow(row) = event {
                    this.selected = table
                        .read(cx)
                        .delegate()
                        .list
                        .row(*row)
                        .map(|r| r.path.clone());
                    cx.notify();
                }
            }),
        ];

        if startup.dark {
            Theme::change(ThemeMode::Dark, Some(window), cx);
        }

        let mut app = Self {
            table,
            filter,
            git,
            settings,
            settings_error,
            errors,
            roots,
            added_roots: Vec::new(),
            offline: startup.offline,
            scan_task: None,
            scan_cancel: None,
            rescans: HashMap::new(),
            selected: None,
            synced: 0,
            _subscriptions: subscriptions,
        };
        if !app.all_roots().is_empty() {
            app.start_scan(cx);
        }
        app
    }

    /// The scan results.
    pub fn repos<'a>(&self, cx: &'a App) -> &'a RepoList {
        &self.table.read(cx).delegate().list
    }

    pub fn table(&self) -> &Entity<TableState<RepoTable>> {
        &self.table
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    fn all_roots(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .chain(&self.added_roots)
            .cloned()
            .collect()
    }

    /// The file acknowledgements are written to: the one the settings came from, or the default
    /// file when there was none yet. Never another file when the settings didn't load.
    pub fn config_file(&self) -> Result<PathBuf, String> {
        if let Some(err) = &self.settings_error {
            return Err(format!(
                "Can't save acknowledgements: the settings didn't load. {err}"
            ));
        }
        self.settings.file.clone().or_else(settings::default_path).ok_or_else(|| {
            "No config file to write to: the OS doesn't name a config folder. Start reposafe-gui \
             with --config FILE."
                .into()
        })
    }

    fn update_list<R>(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut RepoList) -> R) -> R {
        let result = self.table.update(cx, |table, cx| {
            let result = f(&mut table.delegate_mut().list);
            cx.notify();
            result
        });
        self.sync_selection(cx);
        cx.notify();
        result
    }

    /// Keeps the selected repo selected after rows move.
    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        let selected = self.selected.clone();
        self.table.update(cx, |table, cx| {
            let list = &table.delegate().list;
            if list.generation() == self.synced {
                return;
            }
            self.synced = list.generation();
            match selected.as_deref().and_then(|p| list.row_of(p)) {
                Some(row) if table.selected_row() != Some(row) => table.set_selected_row(row, cx),
                Some(_) => {}
                None if table.selected_row().is_some() => table.clear_selection(cx),
                None => {}
            }
        });
    }

    fn check_options(&self) -> CheckOptions {
        CheckOptions {
            walk: self.settings.walk_options(),
            ignored_files: self.settings.ignored_files_options(),
        }
    }

    fn network_options(&self) -> reposafe_core::NetworkOptions {
        let mut options = self.settings.network_options();
        options.offline = self.offline;
        options
    }

    /// Starts a new scan, cancelling one that is running.
    pub fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.stop_scan();
        self.rescans.clear();
        let git = match &self.git {
            Ok(git) => git.clone(),
            Err(err) => {
                let message = format!("Can't scan: {err}");
                if !self.errors.contains(&message) {
                    self.errors.push(message);
                }
                cx.notify();
                return;
            }
        };
        let mut roots = Vec::new();
        let mut problems = Vec::new();
        for root in self.all_roots() {
            match dunce::canonicalize(&root) {
                Ok(path) if path.is_dir() => roots.push(path),
                Ok(_) => problems.push(WalkError {
                    path: Some(root.clone()),
                    message: format!("{} is not a folder", root.display()),
                }),
                Err(err) => problems.push(WalkError {
                    path: Some(root.clone()),
                    message: format!("can't scan {}: {err}", root.display()),
                }),
            }
        }
        roots.sort();
        roots.dedup();
        tracing::info!(?roots, offline = self.offline, "starting scan");
        let options = ScanOptions {
            roots: roots.clone(),
            walk: self.settings.walk_options(),
            workers: 0,
            ignored_files: self.settings.ignored_files_options(),
            network: self.network_options(),
        };
        self.update_list(cx, |list| {
            list.start_scan();
            for problem in problems {
                list.apply(ScanEvent::WalkError(problem));
            }
            if roots.is_empty() {
                list.finish_scan();
            }
        });
        if roots.is_empty() {
            return;
        }
        let cancel = Cancel::new();
        self.scan_cancel = Some(cancel.clone());
        let events = reposafe_core::scan(git.with_cancel(cancel), options);
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let rx = events.clone();
                let batch = cx
                    .background_executor()
                    .spawn(async move { next_batch(&rx) })
                    .await;
                let done = batch.is_none();
                let alive = this.update(cx, |this, cx| {
                    this.update_list(cx, |list| match batch {
                        Some(events) => events.into_iter().for_each(|e| list.apply(e)),
                        None => list.finish_scan(),
                    });
                    if done {
                        tracing::info!("scan finished");
                        this.scan_task = None;
                        this.scan_cancel = None;
                    }
                });
                if done || alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// Stops the running scan; what it found so far stays, marked incomplete.
    pub fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        self.stop_scan();
        self.update_list(cx, RepoList::cancel_scan);
    }

    fn stop_scan(&mut self) {
        if let Some(cancel) = self.scan_cancel.take() {
            tracing::info!("scan cancelled");
            cancel.cancel();
        }
        self.scan_task = None;
    }

    /// Checks one repo again in the background and replaces its row.
    pub fn rescan(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Ok(git) = self.git.clone() else {
            return;
        };
        let Some(kind) = self.repos(cx).report(&path).map(|r| r.kind) else {
            return;
        };
        let location = RepoLocation {
            path: path.clone(),
            kind,
        };
        let check = self.check_options();
        let network = self.network_options();
        tracing::info!(repo = %path.display(), "rescanning");
        self.update_list(cx, |list| list.start_rescan(&path));
        let key = path.clone();
        // Its own thread, like a scan's, so a slow server never holds up the app's executor.
        let cancel = Cancel::new();
        let git = git.with_cancel(cancel.clone());
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let network = Network::new(git.clone(), network);
            let _ = tx.send(check_repo_with(&git, &network, location, &check));
        });
        let task = cx.spawn(async move |this, cx| {
            loop {
                let rx = rx.clone();
                let report = cx
                    .background_executor()
                    .spawn(async move { rx.recv_timeout(Duration::from_millis(100)) })
                    .await;
                let report = match report {
                    Ok(report) => report,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        tracing::error!(repo = %path.display(), "rescan thread ended without a report");
                        return;
                    }
                };
                let _ = this.update(cx, |this, cx| {
                    this.rescans.remove(&path);
                    this.update_list(cx, |list| list.finish_rescan(report));
                });
                return;
            }
        });
        self.rescans.insert(
            key,
            Rescan {
                cancel,
                _task: task,
            },
        );
        cx.notify();
    }

    /// Records the user's reason for accepting `kind` findings on `repo` in the config file.
    pub fn acknowledge(
        &mut self,
        repo: &Path,
        kind: FindingKind,
        reason: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let config = self.config_file()?;
        self.update_list(cx, |list| list.acknowledge(&config, repo, kind, reason))
    }

    fn show_error(&mut self, message: String, cx: &mut Context<Self>) {
        tracing::warn!(%message, "action failed");
        self.errors.push(message);
        cx.notify();
    }

    fn open_folder(&mut self, path: &Path, cx: &mut Context<Self>) {
        let result = launch::open_folder(path, &launch::Env::current())
            .and_then(|l| launch::spawn_first(std::slice::from_ref(&l)));
        if let Err(err) = result {
            self.show_error(err, cx);
        }
    }

    fn open_terminal(&mut self, path: &Path, cx: &mut Context<Self>) {
        let result = launch::terminals(path, &launch::Env::current())
            .and_then(|found| launch::spawn_first(&found.launches).map(|()| found.note));
        match result {
            Ok(Some(note)) => self.show_error(note, cx),
            Ok(None) => {}
            Err(err) => self.show_error(err, cx),
        }
    }

    fn add_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Scan".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    this.added_roots.extend(paths);
                    this.start_scan(cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    this.show_error(format!("Couldn't open the folder picker: {err}"), cx)
                }
                Err(_) => this.show_error("The folder picker closed unexpectedly".into(), cx),
            });
        })
        .detach();
    }

    fn open_acknowledge(
        &mut self,
        repo: PathBuf,
        finding: &Finding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let kind = finding.kind;
        let reason =
            cx.new(|cx| InputState::new(window, cx).placeholder("Why is it fine to lose this?"));
        let form = cx.new(|_| AckForm {
            repo: repo.clone(),
            kind,
            message: finding.message.clone(),
            reason: reason.clone(),
            error: None,
        });
        let app = cx.entity().downgrade();
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                reason.read(cx).focus_handle(cx).focus(window, cx);
            }
            let app = app.clone();
            let form_for_ok = form.clone();
            dialog
                .title(format!("Acknowledge “{kind}”"))
                .w(px(520.))
                .child(form.clone())
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("ack-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("ack-confirm")
                                .primary()
                                .label("Acknowledge")
                                .on_click(move |_, window, cx| {
                                    let (repo, kind, text) = {
                                        let form = form_for_ok.read(cx);
                                        (
                                            form.repo.clone(),
                                            form.kind,
                                            form.reason.read(cx).value().to_string(),
                                        )
                                    };
                                    let result = app
                                        .update(cx, |app, cx| {
                                            app.acknowledge(&repo, kind, &text, cx)
                                        })
                                        .unwrap_or_else(|_| Err("The window closed".into()));
                                    match result {
                                        Ok(()) => window.close_dialog(cx),
                                        Err(err) => form_for_ok.update(cx, |form, cx| {
                                            form.error = Some(err);
                                            cx.notify();
                                        }),
                                    }
                                }),
                        ),
                )
        });
    }

    fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let running = self.repos(cx).state() == ScanState::Running;
        let dark = cx.theme().is_dark();
        let roots = self.all_roots();
        let roots_text = if roots.is_empty() {
            "No folders to scan".to_string()
        } else {
            roots
                .iter()
                .map(|r| display_path(r))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let config_text = match self.config_file() {
            Ok(file) => format!("Config: {}", display_path(&file)),
            Err(_) if self.settings_error.is_some() => "Config didn't load".into(),
            Err(_) => "No config file".into(),
        };
        h_flex()
            .id("header")
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("reposafe"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{roots_text}  —  {config_text}")),
                    ),
            )
            .child(
                Button::new("add-folder")
                    .small()
                    .icon(IconName::FolderOpen)
                    .label("Add folder…")
                    .on_click(cx.listener(|this, _, _, cx| this.add_folder(cx))),
            )
            .child(
                Switch::new("offline")
                    .label("Offline")
                    .checked(self.offline)
                    .tooltip("Don't ask servers; remote checks become not verified")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.offline = *checked;
                        if this.repos(cx).state() != ScanState::Idle {
                            this.start_scan(cx);
                        }
                        cx.notify();
                    })),
            )
            .child(if running {
                Button::new("cancel-scan")
                    .small()
                    .danger()
                    .icon(IconName::CircleX)
                    .label("Cancel scan")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_scan(cx)))
            } else {
                Button::new("scan")
                    .small()
                    .primary()
                    .icon(IconName::RefreshCw)
                    .label("Scan")
                    .disabled(roots.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.start_scan(cx)))
            })
            .child(
                Button::new("theme")
                    .small()
                    .ghost()
                    .icon(if dark { IconName::Sun } else { IconName::Moon })
                    .tooltip(if dark { "Light theme" } else { "Dark theme" })
                    .on_click(|_, window, cx| {
                        let mode = if cx.theme().is_dark() {
                            ThemeMode::Light
                        } else {
                            ThemeMode::Dark
                        };
                        Theme::change(mode, Some(window), cx);
                    }),
            )
            .into_any_element()
    }

    fn render_summary(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let list = self.repos(cx);
        let filter = list.verdict_filter().clone();
        let chips: Vec<_> = Level::ALL_WORST_FIRST
            .iter()
            .map(|&level| {
                let count = list.count(level);
                let color = level_color(level, cx);
                let on = filter.contains(&level);
                let label = format!("{count} {}", level.label());
                h_flex()
                    .id(SharedString::from(format!(
                        "verdict-{}",
                        level.label().replace(' ', "-")
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(label.clone()))
                    .test_support()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .border_color(if on { color } else { cx.theme().border })
                    .when(on, |d| d.bg(color.opacity(0.15)))
                    .child(div().size_2().flex_shrink_0().rounded_full().bg(color))
                    .child(div().text_sm().child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_list(cx, |list| list.toggle_verdict(level));
                    }))
            })
            .collect();
        h_flex()
            .gap_2()
            .px_4()
            .py_2()
            .flex_wrap()
            .children(chips)
            .when(!filter.is_empty(), |d| {
                d.child(
                    Button::new("clear-verdicts")
                        .xsmall()
                        .ghost()
                        .label("Show all")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.update_list(cx, RepoList::clear_verdicts);
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(list.row_count_label()),
            )
            .child(
                div().w(px(260.)).child(
                    Input::new(&self.filter)
                        .small()
                        .cleanable(true)
                        .id("filter")
                        .aria_label("Filter by path or branch"),
                ),
            )
            .into_any_element()
    }

    /// The scan's overall answer, plus anything that makes it untrustworthy.
    fn render_status(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let list = self.repos(cx);
        let theme = cx.theme();
        let (color, title, body): (Hsla, String, Vec<String>) = match list.overall() {
            Overall::Idle => (
                theme.muted_foreground,
                "No scan yet".into(),
                vec!["Add a folder, or set `roots` in the config file.".into()],
            ),
            Overall::Scanning => (
                theme.info,
                format!(
                    "Scanning: {} repos found, {} checked",
                    list.found(),
                    list.checked()
                ),
                vec![],
            ),
            Overall::Cancelled => (
                theme.warning,
                "Scan cancelled: results are incomplete".into(),
                vec![format!(
                    "Checked {} of the {} repos found before stopping. Repos not shown here may hold work. Scan again before wiping this disk.",
                    list.checked(),
                    list.found()
                )],
            ),
            Overall::Incomplete(missing) => (
                theme.danger,
                format!(
                    "Scan incomplete: {} found but never checked",
                    count_of(missing.len(), "repo", "repos")
                ),
                std::iter::once(
                    "reposafe can't tell whether these are safe. Treat them as at risk:".into(),
                )
                .chain(missing.iter().map(|p| display_path(p)))
                .collect(),
            ),
            Overall::Rescanning(n) => (
                theme.info,
                format!("Checking {} again…", count_of(n, "repo", "repos")),
                vec!["The answer may change until the check ends.".into()],
            ),
            Overall::AtRisk => (
                theme.danger,
                format!(
                    "{} work that exists only on this disk",
                    count_of(list.count(Level::AtRisk), "repo holds", "repos hold")
                ),
                vec![],
            ),
            Overall::NotVerified => (
                theme.warning,
                "Nothing proven at risk, but not everything could be checked".into(),
                vec![],
            ),
            Overall::NeedsReview {
                review,
                acknowledged,
            } => (
                theme.info,
                needs_review_title(review, acknowledged),
                vec![
                    "Review: files you may want, such as ignored files. Acknowledged: findings you accepted in the config.".into(),
                ],
            ),
            Overall::Safe => (
                theme.success,
                format!(
                    "All {} safe to lose",
                    count_of(list.checked(), "repo is", "repos are")
                ),
                vec![],
            ),
        };
        let walk_errors = list.walk_errors().to_vec();
        let skipped = list.skipped().to_vec();
        let errors = self.errors.clone();
        v_flex()
            .gap_2()
            .px_4()
            .child(
                v_flex()
                    .id("status")
                    .role(Role::Status)
                    .aria_label(SharedString::from(title.clone()))
                    .test_support()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(color)
                    .bg(color.opacity(0.12))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_color(color)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .children(body.into_iter().map(|line| div().text_sm().child(line))),
            )
            .when(!walk_errors.is_empty(), |d| {
                let warning = cx.theme().warning;
                d.child(
                    v_flex()
                        .id("walk-errors")
                        .role(Role::Alert)
                        .aria_label(SharedString::from(format!(
                            "{} couldn't be read",
                            count_of(walk_errors.len(), "folder", "folders")
                        )))
                        .test_support()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(warning)
                        .bg(warning.opacity(0.12))
                        .child(
                            div()
                                .text_color(warning)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!(
                                    "{} couldn't be read, so repos inside weren't checked",
                                    count_of(walk_errors.len(), "folder", "folders")
                                )),
                        )
                        .children(
                            walk_errors.iter().map(|e| {
                                div().text_sm().child(display_path(Path::new(&e.message)))
                            }),
                        ),
                )
            })
            .when(!skipped.is_empty(), |d| {
                let muted = cx.theme().muted_foreground;
                let title = format!(
                    "{} skipped by your config, so repos inside weren't checked",
                    count_of(skipped.len(), "folder", "folders")
                );
                d.child(
                    v_flex()
                        .id("skipped")
                        .role(Role::Note)
                        .aria_label(SharedString::from(title.clone()))
                        .test_support()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .text_color(muted)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .children(
                            skipped
                                .iter()
                                .map(|p| div().text_sm().child(display_path(p))),
                        ),
                )
            })
            .when(!errors.is_empty(), |d| {
                let danger = cx.theme().danger;
                d.child(
                    h_flex()
                        .id("errors")
                        .role(Role::Alert)
                        .test_support()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(danger)
                        .bg(danger.opacity(0.12))
                        .child(
                            v_flex()
                                .flex_1()
                                .children(errors.iter().map(|e| div().text_sm().child(e.clone()))),
                        )
                        .child(
                            Button::new("dismiss-errors")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.errors.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_details(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let report = self
            .selected
            .as_deref()
            .and_then(|p| self.repos(cx).report(p))
            .cloned();
        let Some(report) = report else {
            return v_flex()
                .size_full()
                .justify_center()
                .items_center()
                .text_color(cx.theme().muted_foreground)
                .child("Select a repo to see its findings")
                .into_any_element();
        };
        let _ = window;
        let path = report.path.clone();
        let rescanning = self.repos(cx).is_rescanning(&path);
        let muted = cx.theme().muted_foreground;
        let actions = h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("open-folder")
                    .small()
                    .outline()
                    .icon(IconName::Folder)
                    .label("Open folder")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| this.open_folder(&path, cx)
                    })),
            )
            .child(
                Button::new("open-terminal")
                    .small()
                    .outline()
                    .icon(IconName::SquareTerminal)
                    .label("Open terminal")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| this.open_terminal(&path, cx)
                    })),
            )
            .child(
                Button::new("rescan-repo")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(if rescanning {
                        "Rescanning…"
                    } else {
                        "Rescan"
                    })
                    .loading(rescanning)
                    .disabled(self.repos(cx).state() == ScanState::Running)
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| this.rescan(path.clone(), cx)
                    })),
            );

        let findings: Vec<AnyElement> = report
            .findings
            .iter()
            .enumerate()
            .map(|(ix, finding)| {
                self.render_finding(ix, &path, finding, cx)
                    .into_any_element()
            })
            .collect();

        v_flex()
            .id("details")
            .size_full()
            .p_4()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(verdict_badge(report.verdict, cx))
                    .child(
                        div()
                            .id("details-path")
                            .aria_label(SharedString::from(display_path(&path)))
                            .test_support()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(display_path(&path)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(format!("Branch: {}", branch_label(&report))),
                    ),
            )
            .child(actions)
            .when(report.findings.is_empty(), |d| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("No findings: everything is pushed."),
                )
            })
            .children(findings)
            .overflow_y_scrollbar()
            .into_any_element()
    }

    fn render_finding(
        &mut self,
        ix: usize,
        path: &Path,
        finding: &Finding,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let level = finding.effective_level();
        let color = level_color(level, cx);
        let muted = cx.theme().muted_foreground;
        let acknowledged = finding.acknowledged.clone();
        v_flex()
            .id(("finding", ix))
            .gap_1()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .child(verdict_badge(level, cx))
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(finding.kind.as_str()),
                    )
                    .child(div().flex_1())
                    .when(acknowledged.is_none(), |d| {
                        let finding = finding.clone();
                        let path = path.to_path_buf();
                        d.child(
                            Button::new(SharedString::from(format!(
                                "acknowledge-{}",
                                finding.kind
                            )))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Check)
                            .label("Acknowledge…")
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.open_acknowledge(path.clone(), &finding, window, cx)
                                },
                            )),
                        )
                    }),
            )
            .child(
                div()
                    .text_color(color.opacity(1.))
                    .child(finding.message.clone()),
            )
            .when(!finding.details.is_empty(), |d| {
                d.child(
                    v_flex().pl_3().children(
                        finding
                            .details
                            .iter()
                            .map(|line| div().text_sm().text_color(muted).child(line.clone())),
                    ),
                )
            })
            .when_some(finding.evidence.clone(), |d, evidence| {
                d.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(cx.theme().muted)
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(format!("$ {evidence}")),
                        )
                        .child(
                            Clipboard::new(("copy-evidence", ix))
                                .value(evidence)
                                .tooltip("Copy command"),
                        ),
                )
            })
            .when_some(acknowledged, |d, reason| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(format!("Acknowledged: {reason}")),
                )
            })
            .into_any_element()
    }
}

/// Up to a few hundred events, or `None` once the scan has ended.
fn next_batch(events: &Receiver<ScanEvent>) -> Option<Vec<ScanEvent>> {
    match events.recv_timeout(Duration::from_millis(100)) {
        Ok(first) => {
            let mut batch = vec![first];
            batch.extend(events.try_iter().take(500));
            Some(batch)
        }
        Err(RecvTimeoutError::Timeout) => Some(Vec::new()),
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

impl Render for ReposafeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let summary = self.render_summary(cx);
        let status = self.render_status(cx);
        let details = self.render_details(window, cx);
        v_flex()
            .id("reposafe")
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(header)
            .child(summary)
            .child(status)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .gap_4()
                    .child(
                        div().flex_1().min_w_0().h_full().child(
                            DataTable::new(&self.table)
                                .stripe(true)
                                .accessibility_label("Repos"),
                        ),
                    )
                    .child(
                        div()
                            .w(px(440.))
                            .h_full()
                            .min_h_0()
                            .overflow_hidden()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(details),
                    ),
            )
    }
}

/// The body of the acknowledge dialog.
struct AckForm {
    repo: PathBuf,
    kind: FindingKind,
    message: String,
    reason: Entity<InputState>,
    error: Option<String>,
}

impl Render for AckForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .child(format!("Repo: {}", display_path(&self.repo))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.message.clone()),
            )
            .child(div().text_sm().child(format!(
                "reposafe will stop counting “{}” findings on this repo as a risk. They still show as acknowledged. The reason is saved in your config file.",
                self.kind
            )))
            .child(
                Input::new(&self.reason)
                    .id("ack-reason")
                    .aria_label("Reason"),
            )
            .when_some(self.error.clone(), |d, error| {
                d.child(
                    div()
                        .id("ack-error")
                        .role(Role::Alert)
                        .aria_label(SharedString::from(error.clone()))
                        .test_support()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
    }
}
