use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reposafe_core::fixture::{Fixture, Hang, TEST_LIMIT, git, refused_url, server, within, write};
use reposafe_core::{
    Finding, FindingKind, Git, Level, Network, NetworkOptions, RepoKind, RepoLocation, RepoReport,
    ScanEvent, ScanOptions, check_repo, scan,
};

fn check_with(path: &Path, options: NetworkOptions) -> RepoReport {
    let git = Git::detect().unwrap();
    check_repo(
        &git,
        &Network::new(git.clone(), options),
        RepoLocation {
            path: path.to_path_buf(),
            kind: RepoKind::WorkTree,
        },
    )
}

fn check(path: &Path) -> RepoReport {
    check_with(path, NetworkOptions::default())
}

fn offline() -> NetworkOptions {
    NetworkOptions {
        offline: true,
        ..NetworkOptions::default()
    }
}

fn summary(report: &RepoReport) -> Vec<(FindingKind, Level)> {
    report.findings.iter().map(|f| (f.kind, f.level)).collect()
}

fn finding(report: &RepoReport, kind: FindingKind) -> &Finding {
    report
        .findings
        .iter()
        .find(|f| f.kind == kind)
        .unwrap_or_else(|| panic!("no {kind} finding in {:#?}", report.findings))
}

fn commit(repo: &Path, file: &str) {
    write(repo, file, file);
    git(repo, &["add", file]);
    git(repo, &["commit", "-q", "-m", file]);
}

/// Another clone of `bare` outside the scanned folder, as a colleague's machine.
fn other_clone(fx: &Fixture, bare: &Path, name: &str) -> PathBuf {
    let path = fx.remotes.join(name);
    git(
        &fx.remotes,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            path.to_str().unwrap(),
        ],
    );
    path
}

#[test]
fn pushed_repo_is_safe_online() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        git(&repo, &["tag", "-a", "-m", "release", "v1"]);
        git(&repo, &["push", "-q", "origin", "v1"]);
        let report = check(&repo);
        assert_eq!(report.findings, vec![]);
        assert_eq!(report.verdict, Level::Safe);
    });
}

#[test]
fn branch_deleted_on_the_server_counts_as_unpushed_despite_its_stale_remote_ref() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        git(&repo, &["checkout", "-q", "-b", "feature"]);
        commit(&repo, "f.txt");
        git(&repo, &["push", "-q", "-u", "origin", "feature"]);
        git(&repo, &["checkout", "-q", "main"]);
        git(&fx.remotes.join("app.git"), &["branch", "-D", "feature"]);
        assert!(git(&repo, &["branch", "-r"]).contains("origin/feature"));

        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedCommits, Level::AtRisk)]
        );
        let f = finding(&report, FindingKind::UnpushedCommits);
        assert_eq!(f.message, "1 commit on branch feature that no remote has");
        assert_eq!(f.details, vec!["feature"]);
        // Without a fetch, the stale origin/feature would hide the commit from this command.
        assert_eq!(
            f.evidence.as_deref(),
            Some("git fetch --prune && git log --oneline feature --not --remotes")
        );

        let offline = check_with(&repo, offline());
        assert_eq!(
            summary(&offline),
            vec![(FindingKind::Offline, Level::NotVerified)]
        );
    });
}

#[test]
fn force_pushed_branch_whose_new_tip_is_on_disk_counts_as_unpushed() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        commit(&repo, "mine.txt");
        git(&repo, &["push", "-q"]);
        git(&repo, &["branch", "rewritten", "main~1"]);
        git(
            &fx.remotes.join("app.git"),
            &[
                "update-ref",
                "refs/heads/main",
                git(&repo, &["rev-parse", "rewritten"]).trim(),
            ],
        );
        git(&repo, &["branch", "-D", "rewritten"]);
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedCommits, Level::AtRisk)]
        );
    });
}

#[test]
fn server_tip_missing_locally_makes_unpushed_commits_not_verified() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let colleague = other_clone(&fx, &fx.remotes.join("app.git"), "colleague");
        commit(&colleague, "theirs.txt");
        git(&colleague, &["push", "-q"]);
        commit(&repo, "mine.txt");

        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::ServerCommitsMissing, Level::NotVerified)]
        );
        let f = finding(&report, FindingKind::ServerCommitsMissing);
        assert_eq!(f.details, vec!["main"]);
        assert!(f.message.contains("run `git fetch`"), "{}", f.message);
        assert_eq!(f.evidence.as_deref(), Some("git fetch"));
        assert_eq!(report.verdict, Level::NotVerified);
    });
}

#[test]
fn server_tip_missing_locally_doesnt_matter_when_every_local_tip_is_on_the_server() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        git(&repo, &["push", "-q", "origin", "main:old"]);
        let colleague = other_clone(&fx, &fx.remotes.join("app.git"), "colleague");
        commit(&colleague, "theirs.txt");
        git(&colleague, &["push", "-q"]);
        git(&repo, &["checkout", "-q", "-b", "old"]);
        git(&repo, &["branch", "-D", "main"]);
        assert_eq!(check(&repo).findings, vec![]);
    });
}

#[test]
fn annotated_tag_missing_on_the_server_is_unpushed_even_on_a_pushed_commit() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        git(&repo, &["tag", "-a", "-m", "release", "v1"]);
        git(&repo, &["tag", "light"]);
        git(&repo, &["push", "-q", "origin", "light"]);
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedTags, Level::AtRisk)]
        );
        assert_eq!(
            finding(&report, FindingKind::UnpushedTags).details,
            vec!["v1 (not on the server)"]
        );

        // The server has a different tag object under the same name.
        git(&repo, &["push", "-q", "origin", "v1"]);
        git(&repo, &["tag", "-f", "-a", "-m", "re-tagged", "v1"]);
        assert_eq!(
            summary(&check(&repo)),
            vec![(FindingKind::UnpushedTags, Level::AtRisk)]
        );
    });
}

#[test]
fn unreachable_server_is_at_risk() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let url = refused_url();
        git(&repo, &["remote", "set-url", "origin", &url]);
        let report = check(&repo);
        let f = finding(&report, FindingKind::RemoteUnreachable);
        assert_eq!(f.level, Level::AtRisk);
        assert!(
            f.message.starts_with("Remote origin can't be reached:"),
            "{}",
            f.message
        );
        assert_eq!(f.details, vec![url.clone()]);
        assert_eq!(
            f.evidence.as_deref(),
            Some(&*format!("git ls-remote {url}"))
        );
        assert_eq!(report.verdict, Level::AtRisk);
    });
}

#[test]
fn server_refusing_authentication_is_at_risk() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let url = server().private_url(&fx.remotes.join("app.git"));
        git(&repo, &["remote", "set-url", "origin", &url]);
        let report = check(&repo);
        let f = finding(&report, FindingKind::RemoteUnreachable);
        assert_eq!(f.level, Level::AtRisk);
        assert!(
            f.message
                .starts_with("Remote origin refused authentication:"),
            "{}",
            f.message
        );
    });
}

#[test]
fn deleted_server_repo_is_at_risk_and_nothing_counts_as_pushed() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        fs::remove_dir_all(fx.remotes.join("app.git")).unwrap();
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![
                (FindingKind::RemoteUnreachable, Level::AtRisk),
                (FindingKind::UnpushedCommits, Level::AtRisk),
            ]
        );
        assert!(
            report.findings[0]
                .message
                .starts_with("Remote origin has no repository at "),
            "{}",
            report.findings[0].message
        );
    });
}

#[test]
fn a_second_remote_with_the_commits_makes_them_pushed() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        fx.repo("mirror-src");
        let mirror = fx.remotes.join("mirror-src.git");
        git(&repo, &["remote", "add", "mirror", &server().url(&mirror)]);
        commit(&repo, "mine.txt");
        git(&repo, &["push", "-q", "mirror", "main:main", "--force"]);
        git(&repo, &["update-ref", "-d", "refs/remotes/mirror/main"]);
        assert_eq!(check(&repo).findings, vec![]);
    });
}

#[test]
fn offline_marks_pushed_work_not_verified_and_keeps_local_only_work_at_risk() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let git_ = Git::detect().unwrap();
        let before = git_.calls();
        let report = check_repo(
            &git_,
            &Network::new(git_.clone(), offline()),
            RepoLocation {
                path: repo.clone(),
                kind: RepoKind::WorkTree,
            },
        );
        assert_eq!(git_.calls() - before, 3, "no network calls offline");
        assert_eq!(
            summary(&report),
            vec![(FindingKind::Offline, Level::NotVerified)]
        );
        assert_eq!(server().ref_requests(&fx.remotes.join("app.git")), 0);

        git(&repo, &["checkout", "-q", "-b", "wip"]);
        commit(&repo, "wip.txt");
        assert_eq!(
            summary(&check_with(&repo, offline())),
            vec![
                (FindingKind::UnpushedCommits, Level::AtRisk),
                (FindingKind::Offline, Level::NotVerified),
            ]
        );
    });
}

#[test]
fn repo_config_cant_choose_programs_for_network_calls() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let marker = fx.remotes.join("ran.txt");
        let marker_sh = marker.to_str().unwrap().replace('\\', "/");
        let private = server().private_url(&fx.remotes.join("app.git"));
        git(&repo, &["remote", "set-url", "origin", &private]);
        git(
            &repo,
            &["remote", "add", "viassh", "ssh://reposafe.invalid/x.git"],
        );
        let run_marker = format!("!f() {{ echo ran >> '{marker_sh}'; }}; f");
        git(&repo, &["config", "credential.helper", &run_marker]);
        git(
            &repo,
            &[
                "config",
                "core.sshCommand",
                &format!("echo ssh >> '{marker_sh}'; false"),
            ],
        );
        git(
            &repo,
            &[
                "config",
                "remote.origin.uploadpack",
                &format!("echo up >> '{marker_sh}'; false"),
            ],
        );

        let report = check(&repo);
        assert!(
            !marker.exists(),
            "repo config ran a program: {}",
            fs::read_to_string(&marker).unwrap()
        );
        assert_eq!(report.verdict, Level::AtRisk);

        // Control: the same config does run when Git is called inside the repo.
        let inside = std::process::Command::new("git")
            .args(["ls-remote", "origin"])
            .current_dir(&repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(!inside.status.success());
        assert!(
            marker.exists(),
            "control: the credential helper should run inside the repo"
        );
    });
}

#[test]
fn local_checks_stream_while_a_server_hangs() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let hang = Hang::new();
        let stuck = fx.repo("a/stuck");
        git(
            &stuck,
            &[
                "remote",
                "set-url",
                "origin",
                &format!("{}stuck.git", hang.base),
            ],
        );
        let lonely: Vec<PathBuf> = (0..3)
            .map(|i| fx.local_repo(&format!("b/lonely{i}")))
            .collect();
        // One walker and one check thread, with the hanging repo's folder walked first.
        let options = ScanOptions {
            roots: vec![fx.scan_root.join("a"), fx.scan_root.join("b")],
            workers: 1,
            walk: reposafe_core::WalkOptions {
                threads: 1,
                ..Default::default()
            },
            network: NetworkOptions {
                timeout: Duration::from_secs(4),
                ..NetworkOptions::default()
            },
            ..ScanOptions::default()
        };
        let start = Instant::now();
        let mut checked = Vec::new();
        for event in scan(Git::detect().unwrap(), options) {
            if let ScanEvent::Checked(report) = event {
                checked.push((report.path, start.elapsed(), report.verdict));
            }
        }
        assert_eq!(checked.len(), 4, "{checked:?}");
        for (path, at, verdict) in &checked[..3] {
            assert!(lonely.contains(path), "{checked:?}");
            assert!(*at < Duration::from_secs(2), "{checked:?}");
            assert_eq!(*verdict, Level::AtRisk);
        }
        assert_eq!(checked[3].0, stuck);
        assert!(checked[3].1 >= Duration::from_secs(4), "{checked:?}");
        assert_eq!(checked[3].2, Level::AtRisk);
    });
}

#[test]
fn a_scan_asks_each_url_once_across_repos() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let first = fx.repo("first");
        let bare = fx.remotes.join("first.git");
        for name in ["second", "third"] {
            let clone = fx.scan_root.join(name);
            git(
                &fx.scan_root,
                &["clone", "-q", &server().url(&bare), clone.to_str().unwrap()],
            );
        }
        git(&first, &["remote", "add", "again", &server().url(&bare)]);
        let options = ScanOptions {
            roots: vec![fx.scan_root.clone()],
            ..ScanOptions::default()
        };
        let verdicts: Vec<Level> = scan(Git::detect().unwrap(), options)
            .into_iter()
            .filter_map(|e| match e {
                ScanEvent::Checked(r) => Some(r.verdict),
                _ => None,
            })
            .collect();
        assert_eq!(verdicts, vec![Level::Safe; 3]);
        assert_eq!(server().ref_requests(&bare), 1);
    });
}

#[test]
fn only_the_push_urls_server_counts_as_pushed() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let fetch_server = fx.remotes.join("app.git");
        // A copy of the history so far: a separate repo's first commit matches this one only when
        // both are made in the same second.
        let push_server = fx.remotes.join("push-target.git");
        git(
            &fx.remotes,
            &[
                "clone",
                "-q",
                "--bare",
                fetch_server.to_str().unwrap(),
                push_server.to_str().unwrap(),
            ],
        );
        commit(&repo, "mine.txt");
        git(&repo, &["push", "-q", "origin", "main"]);
        // Pushes now go to a server that doesn't have the commit; the fetch server does.
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                &server().url(&push_server),
            ],
        );
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedCommits, Level::AtRisk)]
        );
        assert_eq!(
            server().ref_requests(&fetch_server),
            1,
            "fetch URL is checked too"
        );

        // Reversed: the push server has the commit, so the fetch server lacking it doesn't matter.
        git(
            &repo,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                &server().url(&fetch_server),
            ],
        );
        git(
            &repo,
            &["remote", "set-url", "origin", &server().url(&push_server)],
        );
        assert_eq!(check(&repo).findings, vec![]);
    });
}

/// A `--filter=blob:none` clone of a server that then gets a commit this clone lacks, with an
/// unpushed local commit so the scan has history to trace.
fn partial_clone(fx: &Fixture) -> (PathBuf, String) {
    let source = fx.repo("partial-src");
    let bare = fx.remotes.join("partial-src.git");
    git(&bare, &["config", "uploadpack.allowFilter", "true"]);
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let url = format!(
        "file:///{}",
        bare.to_str()
            .unwrap()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let clone = fx.scan_root.join("partial");
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            &url,
            clone.to_str().unwrap(),
        ],
    );
    commit(&source, "theirs.txt");
    git(&source, &["push", "-q"]);
    let theirs = git(&source, &["rev-parse", "HEAD"]).trim().to_string();
    commit(&clone, "mine.txt");
    (clone, theirs)
}

fn has_object(repo: &Path, oid: &str) -> bool {
    std::process::Command::new("git")
        .args(["cat-file", "-e", oid])
        .current_dir(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_scan_never_fetches_missing_objects_into_a_partial_clone() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (clone, theirs) = partial_clone(&fx);
        assert!(!has_object(&clone, &theirs));
        let report = check(&clone);
        assert!(
            !has_object(&clone, &theirs),
            "the scan fetched {theirs} into the repo: {:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == FindingKind::ServerCommitsMissing),
            "{:#?}",
            report.findings
        );
    });
}

#[test]
fn partial_clones_are_not_verified_with_git_that_cant_stop_lazy_fetches() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (clone, theirs) = partial_clone(&fx);
        let git_ = Git::detect()
            .unwrap()
            .assume_version(reposafe_core::GitVersion(2, 44, 0))
            .without_no_lazy_fetch();
        let report = check_repo(
            &git_,
            &Network::new(git_.clone(), NetworkOptions::default()),
            RepoLocation {
                path: clone.clone(),
                kind: RepoKind::WorkTree,
            },
        );
        assert!(!has_object(&clone, &theirs));
        assert_eq!(
            summary(&report),
            vec![
                (FindingKind::LocalRemote, Level::AtRisk),
                (FindingKind::Unreadable, Level::NotVerified)
            ]
        );
    });
}

#[test]
fn a_tag_counts_as_pushed_when_any_server_has_it_at_the_same_object() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        for (name, matching) in [("first", "origin"), ("second", "mirror")] {
            let repo = fx.repo(name);
            fx.repo(&format!("{name}-mirror"));
            let mirror = fx.remotes.join(format!("{name}-mirror.git"));
            git(&repo, &["remote", "add", "mirror", &server().url(&mirror)]);
            git(&repo, &["push", "-q", "mirror", "main:main", "--force"]);
            let other = if matching == "origin" {
                "mirror"
            } else {
                "origin"
            };
            git(&repo, &["tag", "-a", "-m", "elsewhere", "v1"]);
            git(&repo, &["push", "-q", other, "v1"]);
            git(&repo, &["tag", "-d", "v1"]);
            git(&repo, &["tag", "-a", "-m", "mine", "v1"]);
            git(&repo, &["push", "-q", matching, "v1"]);
            assert_eq!(check(&repo).findings, vec![], "tag pushed to {matching}");
        }
    });
}

#[test]
fn commits_a_server_keeps_under_other_refs_count_as_pushed() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        commit(&repo, "review.txt");
        git(&repo, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
        assert_eq!(check(&repo).findings, vec![]);
    });
}

/// Adds a ref whose name isn't UTF-8 straight to `packed-refs`, since file systems such as
/// APFS and NTFS refuse such loose ref file names.
fn add_packed_ref(git_dir: &Path, name: &[u8], oid: &str) {
    let file = git_dir.join("packed-refs");
    let mut content = b"# pack-refs with: peeled\n".to_vec();
    content.extend_from_slice(format!("{oid} ").as_bytes());
    content.extend_from_slice(name);
    content.push(b'\n');
    fs::write(file, content).unwrap();
}

#[test]
fn tag_names_that_arent_utf8_must_match_the_server_byte_for_byte() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        add_packed_ref(&repo.join(".git"), b"refs/tags/v\xff", &head);
        add_packed_ref(&fx.remotes.join("app.git"), b"refs/tags/v\xfe", &head);
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedTags, Level::AtRisk)],
            "{:#?}",
            report.findings
        );
        assert_eq!(
            finding(&report, FindingKind::UnpushedTags).details,
            vec!["v\\xff (not on the server)"]
        );
        add_packed_ref(&fx.remotes.join("app.git"), b"refs/tags/v\xff", &head);
        assert_eq!(check(&repo).findings, vec![]);
    });
}

fn file_url(path: &Path) -> String {
    format!(
        "file:///{}",
        path.to_str()
            .unwrap()
            .replace('\\', "/")
            .trim_start_matches('/')
    )
}

/// A repo whose three pushed commits a depth-1 bare copy of its server holds only the last of.
fn shallow_server(fx: &Fixture) -> (PathBuf, PathBuf) {
    let repo = fx.repo("app");
    commit(&repo, "two.txt");
    commit(&repo, "three.txt");
    git(&repo, &["push", "-q", "origin", "main"]);
    let shallow = fx.remotes.join("shallow.git");
    git(
        &fx.remotes,
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "1",
            &file_url(&fx.remotes.join("app.git")),
            shallow.to_str().unwrap(),
        ],
    );
    (repo, shallow)
}

#[test]
fn history_on_a_dumb_http_server_is_not_verified() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (repo, shallow) = shallow_server(&fx);
        git(&shallow, &["update-server-info"]);
        git(
            &repo,
            &["remote", "set-url", "origin", &server().dumb_url(&shallow)],
        );
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedCommits, Level::NotVerified)],
            "{:#?}",
            report.findings
        );
    });
}

#[test]
fn history_a_shallow_server_cut_off_is_not_verified() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (repo, shallow) = shallow_server(&fx);
        git(
            &repo,
            &["remote", "set-url", "origin", &server().url(&shallow)],
        );
        let report = check(&repo);
        assert_eq!(
            summary(&report),
            vec![(FindingKind::UnpushedCommits, Level::NotVerified)],
            "{:#?}",
            report.findings
        );
        assert!(
            finding(&report, FindingKind::UnpushedCommits)
                .message
                .contains("shallow")
        );
    });
}

#[test]
fn a_remote_url_that_isnt_utf8_is_at_risk() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        commit(&repo, "mine.txt");
        // The server at the path a lossy reading of the URL names has the commit; Git's own
        // path, with the raw byte, doesn't exist.
        let lossy = fx.remotes.join("b\u{FFFD}.git");
        git(
            &fx.remotes,
            &[
                "clone",
                "-q",
                "--bare",
                fx.remotes.join("app.git").to_str().unwrap(),
                lossy.to_str().unwrap(),
            ],
        );
        git(&repo, &["push", "-q", lossy.to_str().unwrap(), "main"]);
        git(&repo, &["config", "remote.origin.url", "PLACEHOLDER"]);
        let mut url = format!("{}/b", server().url(&fx.remotes)).into_bytes();
        url.extend_from_slice(b"\xff.git");
        let config = repo.join(".git/config");
        let text = fs::read(&config).unwrap();
        let at = text.windows(11).position(|w| w == b"PLACEHOLDER").unwrap();
        let mut patched = text[..at].to_vec();
        patched.extend_from_slice(&url);
        patched.extend_from_slice(&text[at + 11..]);
        fs::write(&config, patched).unwrap();

        let report = check(&repo);
        assert_eq!(report.verdict, Level::AtRisk, "{:#?}", report.findings);
        assert!(
            finding(&report, FindingKind::RemoteUnreachable)
                .message
                .contains("UTF-8")
        );
    });
}

/// A `--filter=tree:0 --no-checkout` clone and its HEAD tree, which the clone lacks. With
/// `filter_only`, the remote keeps only `partialclonefilter`, which Git still reads as a
/// promisor.
fn treeless_clone(fx: &Fixture, filter_only: bool) -> (PathBuf, String) {
    let source = fx.repo("tree-src");
    commit(&source, "more.txt");
    git(&source, &["push", "-q"]);
    let bare = fx.remotes.join("tree-src.git");
    git(&bare, &["config", "uploadpack.allowFilter", "true"]);
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let clone = fx.scan_root.join("treeless");
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--no-tags",
            "--filter=tree:0",
            &file_url(&bare),
            clone.to_str().unwrap(),
        ],
    );
    if filter_only {
        git(&clone, &["config", "--unset", "remote.origin.promisor"]);
    }
    // Read from the commit itself: `rev-parse HEAD^{tree}` would fetch the tree to check it.
    let commit = std::process::Command::new("git")
        .args(["cat-file", "commit", "HEAD"])
        .current_dir(&clone)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .unwrap();
    let text = String::from_utf8(commit.stdout).unwrap();
    let tree = text.lines().next().unwrap().strip_prefix("tree ").unwrap();
    assert!(!has_object(&clone, tree));
    (clone, tree.to_string())
}

fn check_as(git_: &Git, path: &Path) -> RepoReport {
    check_repo(
        git_,
        &Network::new(git_.clone(), NetworkOptions::default()),
        RepoLocation {
            path: path.to_path_buf(),
            kind: RepoKind::WorkTree,
        },
    )
}

#[test]
fn partial_clones_on_old_git_stop_before_any_call_that_reads_objects() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (clone, tree) = treeless_clone(&fx, false);
        let git_ = Git::detect()
            .unwrap()
            .assume_version(reposafe_core::GitVersion(2, 44, 0))
            .without_no_lazy_fetch();
        let report = check_as(&git_, &clone);
        assert!(!has_object(&clone, &tree), "the scan fetched the HEAD tree");
        assert_eq!(
            summary(&report),
            vec![
                (FindingKind::LocalRemote, Level::AtRisk),
                (FindingKind::Unreadable, Level::NotVerified)
            ]
        );
    });
}

#[test]
fn a_remote_with_only_a_partial_clone_filter_is_a_partial_clone() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (clone, tree) = treeless_clone(&fx, true);
        let git_ = Git::detect()
            .unwrap()
            .assume_version(reposafe_core::GitVersion(2, 43, 0))
            .without_no_lazy_fetch();
        let report = check_as(&git_, &clone);
        assert!(!has_object(&clone, &tree), "the scan fetched the HEAD tree");
        assert_eq!(
            summary(&report),
            vec![
                (FindingKind::LocalRemote, Level::AtRisk),
                (FindingKind::Unreadable, Level::NotVerified)
            ]
        );
    });
}

#[test]
fn every_git_call_blocks_lazy_fetches_whatever_the_version() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let (clone, tree) = treeless_clone(&fx, true);
        // Debian's Git 2.39 honors GIT_NO_LAZY_FETCH, backported.
        let git_ = Git::detect()
            .unwrap()
            .assume_version(reposafe_core::GitVersion(2, 39, 5));
        let _ = git_.run(&clone, ["cat-file", "-t", tree.as_str()]);
        assert!(!has_object(&clone, &tree), "the call fetched the HEAD tree");
    });
}
