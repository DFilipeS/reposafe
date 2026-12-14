use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use reposafe_core::fixture::{Fixture, git, write};
use serde_json::Value;

fn reposafe(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_reposafe"));
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env_remove("REPOSAFE_LOG");
    cmd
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
}

#[test]
fn all_flag_lists_safe_repos() {
    let fx = Fixture::new();
    let repo = fx.repo("a");
    let out = run(&["--all", fx.scan_root.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).starts_with(&format!("{} (main): safe\n", repo.display())),
        "{}",
        stdout(&out)
    );
}

#[test]
fn at_risk_exits_1_and_lists_findings_with_evidence_sorted_by_path() {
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
}

#[test]
fn json_report_shape() {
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
}

#[test]
fn dubious_ownership_is_at_risk_with_gits_full_message() {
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
}

#[test]
fn unreadable_folder_alone_exits_2() {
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
    let fx = Fixture::new();
    let out = run(&[fx.scan_root.join("nope").to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("can't scan"));
}

#[test]
fn usage_errors_exit_3() {
    assert_eq!(run(&[]).status.code(), Some(3));
    assert_eq!(run(&["--bogus", "."]).status.code(), Some(3));
    assert_eq!(run(&["--help"]).status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn git_older_than_2_30_exits_3() {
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
}

#[test]
fn verbose_logs_failed_git_calls_with_arguments_and_stderr() {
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
}

#[test]
fn nested_and_worktree_repos_are_reported_separately() {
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
