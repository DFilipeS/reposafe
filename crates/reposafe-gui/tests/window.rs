//! Drives the real window over a scan of fixture repos.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::base::Root;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, px, size};
use reposafe_core::fixture::{Fixture, Hang, git, write};
use reposafe_core::{FindingKind, Level, Settings};
use reposafe_gui::app::{ReposafeApp, Startup};
use reposafe_gui::repos::ScanState;

fn open(cx: &mut TestAppContext, startup: Startup) -> (WindowHandle<Root>, Entity<ReposafeApp>) {
    cx.update(gpui_kit::init);
    let mut app = None;
    let window = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
        let view = cx.new(|cx| ReposafeApp::new(startup, window, cx));
        app = Some(view.clone());
        Root::new(view, window, cx)
    });
    (window, app.unwrap())
}

/// One interaction, with its effects run and a fresh frame drawn before the next.
fn step(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    f: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
) {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        f(window, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn paths(app: &Entity<ReposafeApp>, cx: &mut TestAppContext) -> Vec<String> {
    app.read_with(cx, |app, cx| {
        app.repos(cx)
            .rows()
            .map(|r| r.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    })
}

async fn scanned(cx: &mut TestAppContext, window: WindowHandle<Root>, app: &Entity<ReposafeApp>) {
    let app = app.clone();
    cx.wait_for(window.into(), Duration::from_secs(60), move |_, cx| {
        let list = app.read(cx).repos(cx);
        list.state() == ScanState::Finished && list.rows().all(|r| !list.is_rescanning(&r.path))
    })
    .await;
}

fn status(cx: &mut TestAppContext, window: WindowHandle<Root>) -> String {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window
            .find("status")
            .label()
            .map(|l| l.to_string())
            .unwrap()
    })
    .unwrap()
}

fn first_path(app: &Entity<ReposafeApp>, cx: &mut TestAppContext) -> PathBuf {
    app.read_with(cx, |app, cx| app.repos(cx).row(0).unwrap().path.clone())
}

fn empty_config(fx: &Fixture) -> PathBuf {
    let config = fx.remotes.join("config.toml");
    std::fs::write(&config, "").unwrap();
    config
}

/// Waits in real time, for work running on the scan's own threads.
fn until(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
async fn filters_selects_and_acknowledges_through_the_window(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.repo("clean");
    let dirty = fx.repo("dirty");
    write(&dirty, "notes.txt", "only here\n");
    let config = fx.remotes.join("config.toml");
    std::fs::write(&config, "# my settings\n").unwrap();

    let (window, app) = open(
        cx,
        Startup {
            config: Some(config.clone()),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    let app_for_wait = app.clone();
    cx.wait_for(window.into(), Duration::from_secs(60), move |_, cx| {
        app_for_wait.read(cx).repos(cx).state() == ScanState::Finished
    })
    .await;

    assert_eq!(paths(&app, cx), ["dirty", "clean"], "at risk first");
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("status").label(),
            Some("1 repo holds work that exists only on this disk")
        );

        window.click("verdict-safe", cx);
    })
    .unwrap();
    assert_eq!(paths(&app, cx), ["clean"]);

    cx.update_window(window.into(), |_, window, cx| {
        window.click("verdict-safe", cx);
        window.click("filter", cx);
        window.input("DIRT", cx);
    })
    .unwrap();
    assert_eq!(paths(&app, cx), ["dirty"]);

    step(cx, window, |window, cx| {
        window.click(("repo-row", 0usize), cx)
    });
    step(cx, window, |window, cx| {
        assert_eq!(
            window.find("details-path").label(),
            Some(dirty.to_string_lossy().as_ref())
        );
        window.click("acknowledge-untracked", cx);
    });
    step(cx, window, |window, cx| window.click("ack-confirm", cx));
    step(cx, window, |window, cx| {
        assert_eq!(
            window.find("ack-error").label(),
            Some("an acknowledgement needs a reason"),
            "an empty reason is refused"
        );
        window.click("ack-reason", cx);
        window.input("scratch notes", cx);
    });
    step(cx, window, |window, cx| window.click("ack-confirm", cx));
    step(cx, window, |window, _| {
        assert!(window.try_find("ack-error").is_none(), "the dialog closed");
    });

    let verdict = app.read_with(cx, |app, cx| app.repos(cx).report(&dirty).unwrap().verdict);
    assert_eq!(verdict, Level::Acknowledged, "the row updates at once");
    let saved = Settings::load(Some(&config)).unwrap();
    assert_eq!(saved.acknowledge.len(), 1);
    assert_eq!(saved.acknowledge[0].kinds, [FindingKind::Untracked]);
    assert_eq!(saved.acknowledge[0].reason, "scratch notes");
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .starts_with("# my settings\n")
    );
}

#[gpui_kit::test]
async fn an_unreadable_root_is_never_shown_as_safe(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.repo("clean");
    let config = fx.remotes.join("config.toml");
    std::fs::write(&config, "").unwrap();
    let missing = fx.scan_root.join("missing");
    let (window, app) = open(
        cx,
        Startup {
            config: Some(config),
            roots: vec![fx.scan_root.clone(), missing],
            ..Startup::default()
        },
    );
    let app_for_wait = app.clone();
    cx.wait_for(window.into(), Duration::from_secs(60), move |_, cx| {
        app_for_wait.read(cx).repos(cx).state() == ScanState::Finished
    })
    .await;
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("status").label(),
            Some("Nothing proven at risk, but not everything could be checked")
        );
        assert_eq!(
            window.find("walk-errors").label(),
            Some("1 folder couldn't be read")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
async fn the_selected_repo_stays_selected_when_the_table_is_sorted(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let dirty = fx.repo("a-dirty");
    write(&dirty, "notes.txt", "only here\n");
    fx.repo("b-clean");
    let (window, app) = open(
        cx,
        Startup {
            config: Some(empty_config(&fx)),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    scanned(cx, window, &app).await;
    assert_eq!(paths(&app, cx), ["a-dirty", "b-clean"]);
    step(cx, window, |window, cx| {
        window.click(("repo-row", 0usize), cx)
    });
    step(cx, window, |window, cx| {
        window.click(("icon-sort", 1usize), cx)
    });
    assert_eq!(paths(&app, cx), ["b-clean", "a-dirty"], "path, descending");
    let (row, selected) = app.read_with(cx, |app, cx| {
        (
            app.table().read(cx).selected_row(),
            app.selected().map(|p| p.file_name().unwrap().to_owned()),
        )
    });
    assert_eq!(selected.as_deref(), Some("a-dirty".as_ref()));
    assert_eq!(
        row,
        Some(1),
        "the table highlights the same repo after sorting"
    );
}

#[gpui_kit::test]
async fn a_config_that_did_not_load_blocks_acknowledging(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let dirty = fx.repo("dirty");
    write(&dirty, "notes.txt", "only here\n");
    let missing = fx.remotes.join("missing.toml");
    let (window, app) = open(
        cx,
        Startup {
            config: Some(missing.clone()),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    scanned(cx, window, &app).await;
    let repo = first_path(&app, cx);
    let err = app
        .update(cx, |app, cx| {
            app.acknowledge(&repo, FindingKind::Untracked, "fine", cx)
        })
        .unwrap_err();
    assert!(err.contains("missing.toml"), "{err}");
    assert!(!missing.exists());
    app.read_with(cx, |app, cx| {
        assert_eq!(app.repos(cx).report(&repo).unwrap().verdict, Level::AtRisk);
        assert!(app.errors().iter().any(|e| e.contains("missing.toml")));
        assert!(app.config_file().is_err());
    });
}

#[gpui_kit::test]
async fn the_answer_waits_while_a_repo_is_checked_again(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.repo("app");
    let (window, app) = open(
        cx,
        Startup {
            config: Some(empty_config(&fx)),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    scanned(cx, window, &app).await;
    let before = status(cx, window);
    let repo = first_path(&app, cx);
    cx.update_window(window.into(), |_, window, cx| {
        app.update(cx, |app, cx| app.rescan(repo, cx));
        window.render_frame(cx);
        assert_eq!(
            window
                .find("status")
                .label()
                .map(|l| l.to_string())
                .as_deref(),
            Some("Checking 1 repo again…")
        );
    })
    .unwrap();
    scanned(cx, window, &app).await;
    assert_eq!(status(cx, window), before);
}

#[gpui_kit::test]
async fn a_rescan_after_a_new_worktree_asks_for_a_full_scan(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let (window, app) = open(
        cx,
        Startup {
            config: Some(empty_config(&fx)),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    scanned(cx, window, &app).await;
    let elsewhere = fx.remotes.join("app-wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            elsewhere.to_str().unwrap(),
        ],
    );
    let path = first_path(&app, cx);
    app.update(cx, |app, cx| app.rescan(path.clone(), cx));
    scanned(cx, window, &app).await;
    let report = app.read_with(cx, |app, cx| app.repos(cx).report(&path).unwrap().clone());
    assert_eq!(report.verdict, Level::NotVerified, "{report:?}");
    assert!(report.findings[0].message.contains("full scan"));
}

#[gpui_kit::test]
async fn cancel_ends_the_scans_server_calls(cx: &mut TestAppContext) {
    let hang = Hang::new();
    let fx = Fixture::new();
    let repo = fx.repo("app");
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("{}app.git", hang.base),
        ],
    );
    let config = fx.remotes.join("config.toml");
    std::fs::write(&config, "[network]\ntimeout_secs = 120\n").unwrap();
    let (window, _app) = open(
        cx,
        Startup {
            config: Some(config),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    until(Duration::from_secs(60), "ls-remote never started", || {
        hang.open_now() > 0
    });
    step(cx, window, |window, cx| window.click("cancel-scan", cx));
    until(
        Duration::from_secs(10),
        "ls-remote kept running after Cancel",
        || hang.open_now() == 0,
    );
}

#[gpui_kit::test]
async fn a_new_scan_ends_a_rescans_server_calls(cx: &mut TestAppContext) {
    let hang = Hang::new();
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let config = fx.remotes.join("config.toml");
    std::fs::write(&config, "[network]\ntimeout_secs = 120\n").unwrap();
    let (window, app) = open(
        cx,
        Startup {
            config: Some(config),
            roots: vec![fx.scan_root.clone()],
            ..Startup::default()
        },
    );
    scanned(cx, window, &app).await;
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("{}app.git", hang.base),
        ],
    );
    let path = first_path(&app, cx);
    // No waiting on the app's tasks from here: the rescan blocks on the silent server.
    cx.update_window(window.into(), |_, _, cx| {
        app.update(cx, |app, cx| app.rescan(path, cx))
    })
    .unwrap();
    until(
        Duration::from_secs(60),
        "the rescan's ls-remote never started",
        || hang.open_now() > 0,
    );
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("offline", cx);
    })
    .unwrap();
    until(
        Duration::from_secs(10),
        "the rescan's ls-remote kept running after switching to offline",
        || hang.open_now() == 0,
    );
}
