use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use reposafe_core::fixture::{Fixture, TEST_LIMIT, git, within, write};
use serde_json::Value;

fn reposafe(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_reposafe"));
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env_remove("REPOSAFE_LOG");
    with_home(
        &mut cmd,
        &Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-home"),
    );
    cmd
}

/// Points every variable that names the home or config folder at `home`, so no test reads the
/// config file of whoever runs it.
fn with_home(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join("AppData/Roaming"));
}

fn default_config_file(home: &Path) -> PathBuf {
    let dir = if cfg!(windows) {
        home.join("AppData/Roaming")
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join(".config")
    };
    dir.join("reposafe/config.toml")
}

fn run(args: &[&str]) -> Output {
    reposafe(args).output().unwrap()
}

fn json(root: &Path) -> (Value, i32) {
    let out = run(&["--json", root.to_str().unwrap()]);
    let value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)));
    (value, out.status.code().unwrap())
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn all_safe_exits_0_and_lists_nothing_but_the_summary() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        fx.repo("a");
        fx.repo("b");
        let out = run(&[fx.scan_root.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let text = stdout(&out);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.starts_with("Scanned 2 repos in ")
                && text.contains("0 at risk, 0 not verified, 0 review, 0 acknowledged, 2 safe"),
            "{text}"
        );
    });
}

#[test]
fn all_flag_lists_safe_repos() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("a");
        let out = run(&["--all", fx.scan_root.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(0));
        assert!(
            stdout(&out).starts_with(&format!("{} (main): safe\n", repo.display())),
            "{}",
            stdout(&out)
        );
    });
}

#[test]
fn at_risk_exits_1_and_lists_findings_with_evidence_sorted_by_path() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let b = fx.repo("b");
        write(&b, "README.md", "edit\n");
        let a = fx.local_repo("a");
        fx.repo("c");
        let out = run(&[fx.scan_root.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1));
        let text = stdout(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], format!("{} (main): at risk", a.display()));
        assert!(lines[1].contains("noRemote") && lines[1].ends_with("$ git remote -v"));
        assert_eq!(lines[2], format!("{} (main): at risk", b.display()));
        assert!(lines[3].contains("1 file with unstaged changes  $ git diff --stat"));
        assert!(lines[4].starts_with("Scanned 3 repos"), "{text}");
        assert!(lines[4].contains("2 at risk") && lines[4].contains("1 safe"));
        assert_eq!(lines.len(), 5, "{text}");
    });
}

#[test]
fn json_report_shape() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let dirty = fx.repo("dirty");
        write(&dirty, "new.txt", "x");
        fx.repo("clean");
        let (report, code) = json(&fx.scan_root);
        assert_eq!(code, 1);
        assert_eq!(report["schemaVersion"], 1);
        assert_eq!(report["exitCode"], 1);
        assert_eq!(report["roots"][0], fx.scan_root.to_str().unwrap());
        assert_eq!(report["summary"]["repos"], 2);
        assert_eq!(report["summary"]["atRisk"], 1);
        assert_eq!(report["summary"]["safe"], 1);
        assert!(report["stats"]["gitCalls"].as_u64().unwrap() >= 5);

        let repos = report["repos"].as_array().unwrap();
        assert_eq!(
            repos[0]["path"],
            fx.scan_root.join("clean").to_str().unwrap()
        );
        assert_eq!(repos[0]["verdict"], "safe");
        assert_eq!(repos[0]["findings"], serde_json::json!([]));
        assert_eq!(repos[1]["kind"], "workTree");
        assert_eq!(repos[1]["branch"], "main");
        assert_eq!(repos[1]["verdict"], "atRisk");
        assert_eq!(
            repos[1]["findings"],
            serde_json::json!([{
                "kind": "untracked",
                "level": "atRisk",
                "message": "1 untracked file",
                "details": ["new.txt"],
                "evidence": "git status --untracked-files=all",
            }])
        );
    });
}

#[test]
fn dubious_ownership_is_at_risk_with_gits_full_message() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("theirs");
        // CI images may trust every folder with `safe.directory = *` in system or global config.
        let empty_config = fx.remotes.join("empty.gitconfig");
        fs::write(&empty_config, "").unwrap();
        let out = reposafe(&["--json", fx.scan_root.to_str().unwrap()])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_config)
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let finding = &report["repos"][0]["findings"][0];
        assert_eq!(finding["kind"], "unreadable");
        assert_eq!(finding["level"], "atRisk");
        let message = finding["message"].as_str().unwrap();
        assert!(message.contains("dubious ownership"), "{message}");
        assert!(message.contains("safe.directory"), "{message}");
        assert!(message.contains(&*repo.file_name().unwrap().to_string_lossy()));
    });
}

#[test]
fn unreadable_folder_alone_exits_2() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        fx.repo("ok");
        let blocked = fx.scan_root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        if !make_unreadable(&blocked) {
            return;
        }
        let (report, code) = json(&fx.scan_root);
        restore(&blocked);
        assert_eq!(code, 2, "{report:#}");
        assert_eq!(report["summary"]["walkErrors"], 1);
        assert_eq!(report["walkErrors"][0]["path"], blocked.to_str().unwrap());
    });
}

#[cfg(unix)]
fn make_unreadable(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads everything, so the test can't apply there.
    fs::read_dir(dir).is_err()
}

#[cfg(unix)]
fn restore(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
fn make_unreadable(_: &Path) -> bool {
    false
}

#[cfg(not(unix))]
fn restore(_: &Path) {}

#[test]
fn missing_root_exits_3() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let out = run(&[fx.scan_root.join("nope").to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&out.stderr).contains("can't scan"));
    });
}

#[test]
fn usage_errors_exit_3() {
    within(TEST_LIMIT, || {
        assert_eq!(run(&[]).status.code(), Some(3));
        assert_eq!(run(&["--bogus", "."]).status.code(), Some(3));
        assert_eq!(run(&["--help"]).status.code(), Some(0));
    });
}

#[cfg(unix)]
#[test]
fn git_older_than_2_30_exits_3() {
    within(TEST_LIMIT, || {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new();
        let bin = fx.remotes.join("bin");
        fs::create_dir(&bin).unwrap();
        let fake = bin.join("git");
        fs::write(&fake, "#!/bin/sh\necho 'git version 2.29.2'\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let out = reposafe(&[fx.scan_root.to_str().unwrap()])
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("Git 2.29.2 is too old"), "{stderr}");
    });
}

#[test]
fn verbose_logs_failed_git_calls_with_arguments_and_stderr() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("corrupt");
        fs::write(repo.join(".git/index"), "garbage").unwrap();
        let out = run(&["-v", fx.scan_root.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = stderr
            .lines()
            .find(|l| l.contains("git call failed"))
            .unwrap_or_else(|| panic!("{stderr}"));
        assert!(line.contains("status --porcelain=v2"), "{line}");
        assert!(line.contains("index file"), "{line}");
    });
}

#[test]
fn nested_and_worktree_repos_are_reported_separately() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let outer = fx.repo("outer");
        let inner = fx.local_repo("outer/inner");
        let worktree = fx.scan_root.join("outer-wt");
        git(
            &outer,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt",
                worktree.to_str().unwrap(),
            ],
        );
        write(&worktree, "wip.txt", "x");
        let (report, _) = json(&fx.scan_root);
        let verdicts: Vec<(String, String, String)> = report["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["path"].as_str().unwrap().to_string(),
                    r["kind"].as_str().unwrap().to_string(),
                    r["verdict"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let s = |p: &Path| p.to_str().unwrap().to_string();
        assert_eq!(
            verdicts,
            vec![
                (s(&outer), "workTree".into(), "safe".into()),
                (s(&inner), "workTree".into(), "atRisk".into()),
                (s(&worktree), "gitFile".into(), "atRisk".into()),
            ]
        );
    });
}

#[test]
fn repo_with_only_ignored_files_exits_0_and_is_listed_for_review() {
    let fx = Fixture::new();
    let repo = fx.repo("secrets");
    write(&repo, ".gitignore", ".env\nnode_modules/\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    git(&repo, &["push", "-q"]);
    write(&repo, ".env", "SECRET=1\n");
    write(&repo, "node_modules/a/index.js", "x");
    fx.repo("clean");
    let out = run(&[fx.scan_root.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("{} (main): review", repo.display()));
    assert!(
        lines[1].contains("ignoredFiles")
            && lines[1].contains("1 ignored path that may not be rebuildable")
            && lines[1].ends_with("$ git status --ignored=matching"),
        "{text}"
    );
    assert!(
        lines[2].starts_with("Scanned 2 repos")
            && lines[2].contains("0 at risk, 0 not verified, 1 review, 0 acknowledged, 1 safe"),
        "{text}"
    );
    assert_eq!(lines.len(), 3, "{text}");
}

#[test]
fn rebuildable_flag_adds_patterns_to_the_built_in_list() {
    let fx = Fixture::new();
    let repo = fx.repo("local");
    write(&repo, ".gitignore", ".env\n*.sqlite\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    git(&repo, &["push", "-q"]);
    write(&repo, ".env", "SECRET=1\n");
    write(&repo, "app.sqlite", "x");
    let root = fx.scan_root.to_str().unwrap();

    let (report, code) = json(&fx.scan_root);
    assert_eq!(code, 0);
    assert_eq!(
        report["repos"][0]["findings"][0]["details"],
        serde_json::json!([".env", "app.sqlite"])
    );

    let out = run(&["--json", "--rebuildable", "*.sqlite", root]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["repos"][0]["findings"][0]["details"],
        serde_json::json!([".env"])
    );

    let out = run(&[
        "--json",
        "--rebuildable",
        "*.sqlite",
        "--rebuildable",
        ".env",
        root,
    ]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["repos"][0]["verdict"], "safe");
}

fn config(fx: &Fixture, text: &str) -> PathBuf {
    let file = fx.remotes.join("config.toml");
    fs::write(&file, text).unwrap();
    file
}

/// Single quotes are TOML literal strings, so Windows paths need no escaping.
fn q(path: &Path) -> String {
    format!("'{}'", path.display())
}

fn scan(args: &[&str]) -> (Value, i32, String) {
    let out = run(&[&["--json"], args].concat());
    let value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {out:?}"));
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (value, out.status.code().unwrap(), stderr)
}

fn repo_paths(report: &Value) -> Vec<String> {
    report["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn roots_come_from_the_config_and_the_command_line_wins() {
    let fx = Fixture::new();
    fx.repo("a");
    let file = config(&fx, &format!("roots = [{}]\n", q(&fx.scan_root)));
    let file = file.to_str().unwrap();
    let (report, code, _) = scan(&["--config", file]);
    assert_eq!((code, &report["summary"]["repos"]), (0, &1.into()));
    assert_eq!(report["roots"][0], fx.scan_root.to_str().unwrap());

    let other = Fixture::new();
    other.repo("x");
    other.repo("y");
    let other_root = other.scan_root.to_str().unwrap();
    let (report, _, _) = scan(&["--config", file, other_root]);
    assert_eq!(report["summary"]["repos"], 2);

    let missing = config(&fx, "roots = ['/definitely/not/here']\n");
    let (_, code, stderr) = scan(&["--config", missing.to_str().unwrap(), other_root]);
    assert_eq!(code, 0, "the flag replaces the file's roots: {stderr}");
}

#[test]
fn no_roots_anywhere_exits_3_and_says_where_to_set_them() {
    let fx = Fixture::new();
    let file = config(&fx, "");
    let out = run(&["--config", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no folders to scan") && stderr.contains("roots"),
        "{stderr}"
    );
}

#[test]
fn the_config_in_the_os_folder_is_used_and_tilde_means_home() {
    let fx = Fixture::new();
    fx.repo("a");
    // The fixture's scan folder is `<base>/scan`, so `~/scan` is it when home is `<base>`.
    let home = fx.scan_root.parent().unwrap().to_path_buf();
    let file = default_config_file(&home);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "roots = ['~/scan']\n").unwrap();
    let mut cmd = reposafe(&["--json"]);
    with_home(&mut cmd, &home);
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["roots"][0], fx.scan_root.to_str().unwrap());
    assert_eq!(report["summary"]["repos"], 1);
}

#[test]
fn a_broken_or_unknown_setting_exits_3_with_file_line_and_key() {
    let fx = Fixture::new();
    let root = fx.scan_root.to_str().unwrap();
    let file = config(&fx, "roots = []\n\n[walk]\nskpi = []\n");
    let out = run(&["--config", file.to_str().unwrap(), root]);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("{}:4:", file.display())) && stderr.contains("walk.skpi"),
        "{stderr}"
    );

    let out = run(&[
        "--config",
        fx.remotes.join("nope.toml").to_str().unwrap(),
        root,
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("can't read"));
}

#[test]
fn walk_skip_ignores_the_folder_and_the_report_lists_it() {
    let fx = Fixture::new();
    let dropbox = fx.repo("Dropbox/x");
    let cached = fx.repo("node_modules/y");
    let plain = fx.repo("plain");
    let root = fx.scan_root.to_str().unwrap();
    let scan_with = |text: &str| {
        let file = config(&fx, text);
        let (report, code, stderr) = scan(&["--config", file.to_str().unwrap(), root]);
        assert_eq!(code, 0, "{stderr}");
        report
    };
    let paths = |ps: &[&PathBuf]| -> Vec<String> {
        ps.iter().map(|p| p.to_str().unwrap().to_string()).collect()
    };

    let report = scan_with("");
    assert_eq!(repo_paths(&report), paths(&[&dropbox, &cached, &plain]));
    assert_eq!(report["skippedFolders"], serde_json::json!([]));

    let report = scan_with("[walk]\nskip = ['Dropbox', 'node_modules']");
    assert_eq!(repo_paths(&report), paths(&[&plain]));
    let skipped = [
        fx.scan_root.join("Dropbox"),
        fx.scan_root.join("node_modules"),
    ];
    assert_eq!(
        report["skippedFolders"],
        serde_json::json!(paths(&[&skipped[0], &skipped[1]]))
    );
    assert_eq!(report["summary"]["skippedFolders"], 2);

    let file = config(&fx, "[walk]\nskip = ['Dropbox']");
    let out = run(&["--config", file.to_str().unwrap(), root]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains(&format!("skipped by config {}\n", skipped[0].display()))
            && text
                .lines()
                .last()
                .unwrap()
                .ends_with("; 1 folder skipped by config"),
        "{text}"
    );
}

fn acknowledging(fx: &Fixture, repo: &Path, findings: &str) -> String {
    let file = config(
        fx,
        &format!(
            "[[acknowledge]]\npath = {}\nfindings = {findings}\nreason = 'review only'\n",
            q(repo)
        ),
    );
    file.to_str().unwrap().to_string()
}

#[test]
fn an_acknowledged_repo_exits_0_but_is_still_listed_with_its_reason() {
    let fx = Fixture::new();
    let repo = fx.local_repo("clone");
    let file = acknowledging(&fx, &repo, "['noRemote']");
    let root = fx.scan_root.to_str().unwrap();

    let out = run(&["--config", &file, root]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains(&format!("{} (main): acknowledged", repo.display())),
        "{text}"
    );
    assert!(text.contains("acknowledged: review only"), "{text}");
    assert!(text.contains("1 acknowledged"), "{text}");

    let (report, code, _) = scan(&["--config", &file, root]);
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["acknowledged"], 1);
    assert_eq!(report["summary"]["atRisk"], 0);
    assert_eq!(report["repos"][0]["verdict"], "acknowledged");
    assert_eq!(report["repos"][0]["findings"][0]["kind"], "noRemote");
    assert_eq!(
        report["repos"][0]["findings"][0]["acknowledged"],
        "review only"
    );
}

#[test]
fn a_new_finding_kind_on_an_acknowledged_repo_still_exits_1() {
    let fx = Fixture::new();
    let repo = fx.local_repo("clone");
    write(&repo, "new.txt", "x");
    let file = acknowledging(&fx, &repo, "['noRemote']");
    let (report, code, _) = scan(&["--config", &file, fx.scan_root.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert_eq!(report["repos"][0]["verdict"], "atRisk");
    let findings = report["repos"][0]["findings"].as_array().unwrap();
    let ack =
        |kind: &str| findings.iter().find(|f| f["kind"] == kind).unwrap()["acknowledged"].clone();
    assert_eq!(ack("noRemote"), "review only");
    assert_eq!(ack("untracked"), Value::Null);
}

#[test]
fn an_entry_that_matches_no_repo_warns_on_stderr_and_changes_nothing() {
    let fx = Fixture::new();
    fx.repo("a");
    let gone = fx.scan_root.join("gone");
    let file = acknowledging(&fx, &gone, "['all']");
    let (report, code, stderr) = scan(&["--config", &file, fx.scan_root.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(
        stderr.contains("warning") && stderr.contains(&gone.display().to_string()),
        "{stderr}"
    );
    assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
}

#[test]
fn unreadable_is_acknowledged_only_when_named() {
    let fx = Fixture::new();
    let repo = fx.repo("theirs");
    let empty_config = fx.remotes.join("empty.gitconfig");
    fs::write(&empty_config, "").unwrap();
    let run_with = |findings: &str| {
        let file = acknowledging(&fx, &repo, findings);
        reposafe(&["--config", &file, fx.scan_root.to_str().unwrap()])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_config)
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(run_with("['all']"), Some(1));
    assert_eq!(run_with("['all', 'unreadable']"), Some(0));
}

#[test]
fn ignored_files_settings_extend_or_replace_the_rebuildable_list() {
    let fx = Fixture::new();
    let repo = fx.repo("local");
    write(&repo, ".gitignore", ".env\n*.sqlite\nnode_modules/\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    git(&repo, &["push", "-q"]);
    write(&repo, ".env", "SECRET=1\n");
    write(&repo, "app.sqlite", "x");
    write(&repo, "node_modules/a/index.js", "x");
    let root = fx.scan_root.to_str().unwrap();
    let details = |text: &str| {
        let file = config(&fx, text);
        let (report, code, stderr) = scan(&["--config", file.to_str().unwrap(), root]);
        assert_eq!(code, 0, "{stderr}");
        report["repos"][0]["findings"][0]["details"].clone()
    };
    assert_eq!(
        details("[ignored_files]\nrebuildable = ['*.sqlite']"),
        serde_json::json!([".env"])
    );
    assert_eq!(
        details("[ignored_files]\nreplace = true\nrebuildable = ['*.sqlite']"),
        serde_json::json!([".env", "node_modules/"])
    );
}

#[test]
fn finding_messages_line_up_when_kind_names_are_long() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    write(&repo, "a.txt", "a");
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "local"]);
    write(&repo, "b.txt", "b");
    let out = run(&[fx.scan_root.to_str().unwrap()]);
    let text = stdout(&out);
    let starts: Vec<usize> = ["untracked", "unpushedCommits"]
        .iter()
        .map(|kind| {
            let line = text.lines().find(|l| l.contains(kind)).unwrap();
            let after_kind = line.find(kind).unwrap() + kind.len();
            after_kind + line[after_kind..].len() - line[after_kind..].trim_start().len()
        })
        .collect();
    assert_eq!(starts[0], starts[1], "{text}");
}

fn scan_code(args: &[&str], root: &Path) -> (i32, String) {
    let mut all = args.to_vec();
    all.push(root.to_str().unwrap());
    let out = run(&all);
    (out.status.code().unwrap(), stdout(&out))
}

#[test]
fn online_results_and_their_exit_codes() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let safe = fx.repo("safe/app");
        let (code, text) = scan_code(&[], &fx.scan_root.join("safe"));
        assert_eq!(code, 0, "{text}");

        let (code, text) = scan_code(&["--offline"], &fx.scan_root.join("safe"));
        assert_eq!(code, 2, "{text}");
        assert!(text.contains("offline"), "{text}");
        let out = run(&["--offline", "--json", safe.to_str().unwrap()]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["offline"], true);
        assert_eq!(report["repos"][0]["findings"][0]["kind"], "offline");

        let behind = fx.repo("behind/app");
        let colleague = fx.remotes.join("colleague");
        git(
            &fx.remotes,
            &[
                "clone",
                "-q",
                fx.remotes.join("behind_app.git").to_str().unwrap(),
                colleague.to_str().unwrap(),
            ],
        );
        write(&colleague, "theirs.txt", "x");
        git(&colleague, &["add", "."]);
        git(&colleague, &["commit", "-q", "-m", "theirs"]);
        git(&colleague, &["push", "-q"]);
        write(&behind, "mine.txt", "x");
        git(&behind, &["add", "."]);
        git(&behind, &["commit", "-q", "-m", "mine"]);
        let (code, text) = scan_code(&[], &fx.scan_root.join("behind"));
        assert_eq!(code, 2, "{text}");
        assert!(text.contains("serverCommitsMissing"), "{text}");

        let gone = fx.repo("gone/app");
        git(
            &gone,
            &[
                "remote",
                "set-url",
                "origin",
                &reposafe_core::fixture::refused_url(),
            ],
        );
        let (code, text) = scan_code(&[], &fx.scan_root.join("gone"));
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Remote origin can't be reached"), "{text}");
    });
}

#[test]
fn network_flags_set_the_timeout_and_reject_zero() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("slow");
        let hang = reposafe_core::fixture::Hang::new();
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                &format!("{}slow.git", hang.base),
            ],
        );
        let start = std::time::Instant::now();
        let (code, text) = scan_code(
            &["--network-timeout", "1", "--per-host-limit", "1"],
            &fx.scan_root,
        );
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("timed out after 1s"), "{text}");
        assert!(start.elapsed() < std::time::Duration::from_secs(8));
        for bad in [
            ["--network-timeout", "0"],
            ["--network-timeout", "100000"],
            ["--network-timeout", "1e19"],
            ["--network-timeout", "inf"],
            ["--per-host-limit", "0"],
        ] {
            assert_eq!(scan_code(&bad, &fx.scan_root).0, 3, "{bad:?}");
        }
    });
}

#[cfg(unix)]
#[test]
fn ssh_keeps_your_command_and_never_prompts() {
    within(TEST_LIMIT, || {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new();
        let repo = fx.repo("over-ssh");
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "ssh://git@example.invalid/x.git",
            ],
        );
        let log = fx.remotes.join("ssh.log");
        let fake = fx.remotes.join("my-ssh");
        fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"args: $*\" >> '{0}'\necho \"prompt: $GIT_TERMINAL_PROMPT\" >> '{0}'\nexit 255\n",
            log.display()
        ),
    )
    .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let out = reposafe(&[fx.scan_root.to_str().unwrap()])
            .env(
                "GIT_SSH_COMMAND",
                format!("{} -F /dev/null", fake.display()),
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let log = fs::read_to_string(&log).unwrap();
        assert!(
            log.contains("args: -F /dev/null -o BatchMode=yes")
                && log.contains("git@example.invalid"),
            "{log}"
        );
        assert!(log.contains("prompt: 0"), "{log}");
    });
}

#[test]
fn network_settings_come_from_the_config_and_flags_win() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("slow");
        let hang = reposafe_core::fixture::Hang::new();
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                &format!("{}slow.git", hang.base),
            ],
        );
        let root = fx.scan_root.to_str().unwrap();
        let file = config(&fx, "[network]\ntimeout_secs = 1\nper_host_limit = 1\n");
        let file = file.to_str().unwrap();

        let start = std::time::Instant::now();
        let out = run(&["--config", file, root]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(stdout(&out).contains("timed out after 1s"), "{out:?}");
        assert!(start.elapsed() < std::time::Duration::from_secs(10));

        let out = run(&["--config", file, "--network-timeout", "2", root]);
        assert!(stdout(&out).contains("timed out after 2s"), "{out:?}");

        let huge = config(&fx, "[network]\ntimeout_secs = 18446744073709551615\n");
        let out = run(&["--config", huge.to_str().unwrap(), root]);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
    });
}

#[test]
fn acknowledgements_cover_online_findings_and_offline() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let root = fx.scan_root.to_str().unwrap();

        let file = acknowledging(&fx, &repo, "['offline']");
        let (report, code, _) = scan(&["--config", &file, "--offline", root]);
        assert_eq!(code, 0, "{report:#}");
        assert_eq!(report["summary"]["acknowledged"], 1);

        git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                &reposafe_core::fixture::refused_url(),
            ],
        );
        let file = acknowledging(&fx, &repo, "['remoteUnreachable', 'unpushedCommits']");
        let (report, code, _) = scan(&["--config", &file, root]);
        assert_eq!(code, 0, "{report:#}");
        assert_eq!(report["repos"][0]["verdict"], "acknowledged");
    });
}

#[test]
fn a_url_your_config_would_rewrite_again_outside_the_repo_is_at_risk() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let server = reposafe_core::fixture::server();
        // A decoy server that has the commit git push never sends to the real one.
        let decoys = fx.remotes.join("decoy");
        fs::create_dir_all(&decoys).unwrap();
        let decoy = decoys.join("app.git");
        git(
            &fx.remotes,
            &["init", "-q", "--bare", decoy.to_str().unwrap()],
        );
        write(&repo, "mine.txt", "mine");
        git(&repo, &["add", "mine.txt"]);
        git(&repo, &["commit", "-q", "-m", "mine"]);
        git(&repo, &["push", "-q", decoy.to_str().unwrap(), "main"]);
        git(&repo, &["remote", "set-url", "origin", "alias:app.git"]);
        // Git rewrites a URL once: in the repo `alias:` points at the real server, but asked
        // about the real server's URL elsewhere, Git rewrites it again to the decoy.
        let real = format!("{}/", server.url(&fx.remotes));
        let config = fx.remotes.join("global.gitconfig");
        fs::write(
            &config,
            format!(
                "[url \"{real}\"]\n\tinsteadOf = alias:\n[url \"{}/\"]\n\tinsteadOf = {real}\n",
                server.url(&decoys)
            ),
        )
        .unwrap();
        let out = reposafe(&[fx.scan_root.to_str().unwrap()])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .output()
            .unwrap();
        let text = stdout(&out);
        assert_eq!(out.status.code(), Some(1), "{text}");
        assert!(text.contains("rewrites"), "{text}");
    });
}
