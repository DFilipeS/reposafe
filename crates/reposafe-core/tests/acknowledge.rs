use std::fs;
use std::path::{Path, PathBuf};

use reposafe_core::fixture::Fixture;
use reposafe_core::{
    Acknowledgement, Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport, Settings,
    SettingsError, append_acknowledgement, apply_acknowledgements,
};

fn report(path: &Path, kinds: &[FindingKind]) -> RepoReport {
    let findings = kinds
        .iter()
        .map(|&kind| Finding::new(kind, Level::AtRisk, format!("{kind} finding")))
        .collect();
    RepoReport::new(
        RepoLocation {
            path: path.to_path_buf(),
            kind: RepoKind::WorkTree,
        },
        Some("main".into()),
        findings,
    )
}

fn entry(path: &Path, kinds: &[FindingKind], all: bool, reason: &str) -> Acknowledgement {
    Acknowledgement {
        path: path.to_path_buf(),
        all,
        kinds: kinds.to_vec(),
        reason: reason.into(),
    }
}

fn acknowledged(report: &RepoReport) -> Vec<(FindingKind, Option<&str>)> {
    report
        .findings
        .iter()
        .map(|f| (f.kind, f.acknowledged.as_deref()))
        .collect()
}

#[test]
fn an_entry_covers_only_the_kinds_it_names() {
    let fx = Fixture::new();
    let repo = fx.repo("a");
    let mut reports = [report(&repo, &[FindingKind::Stash, FindingKind::Untracked])];
    let entries = [entry(&repo, &[FindingKind::Stash], false, "old stash")];
    let unmatched = apply_acknowledgements(&mut reports, &entries);
    assert!(unmatched.is_empty());
    assert_eq!(
        acknowledged(&reports[0]),
        [
            (FindingKind::Stash, Some("old stash")),
            (FindingKind::Untracked, None)
        ]
    );
    assert_eq!(reports[0].verdict, Level::AtRisk, "untracked still counts");
}

#[test]
fn a_fully_acknowledged_repo_has_the_acknowledged_verdict() {
    let fx = Fixture::new();
    let repo = fx.repo("a");
    let mut reports = [report(&repo, &[FindingKind::Stash, FindingKind::NoRemote])];
    apply_acknowledgements(&mut reports, &[entry(&repo, &[], true, "review clone")]);
    assert_eq!(reports[0].verdict, Level::Acknowledged);
    assert!(
        reports[0]
            .findings
            .iter()
            .all(|f| f.acknowledged.as_deref() == Some("review clone"))
    );
}

#[test]
fn a_new_finding_kind_on_an_acknowledged_repo_still_counts() {
    let fx = Fixture::new();
    let repo = fx.repo("a");
    let entries = [entry(&repo, &[FindingKind::Stash], false, "old stash")];
    let mut first = [report(&repo, &[FindingKind::Stash])];
    apply_acknowledgements(&mut first, &entries);
    assert_eq!(first[0].verdict, Level::Acknowledged);
    let mut later = [report(
        &repo,
        &[FindingKind::Stash, FindingKind::UnpushedCommits],
    )];
    apply_acknowledgements(&mut later, &entries);
    assert_eq!(later[0].verdict, Level::AtRisk);
}

#[test]
fn all_never_covers_unreadable_but_naming_it_does() {
    let fx = Fixture::new();
    let repo = fx.repo("a");
    let kinds = [FindingKind::Unreadable, FindingKind::Stash];

    let mut reports = [report(&repo, &kinds)];
    apply_acknowledgements(&mut reports, &[entry(&repo, &[], true, "all")]);
    assert_eq!(
        acknowledged(&reports[0]),
        [
            (FindingKind::Unreadable, None),
            (FindingKind::Stash, Some("all"))
        ]
    );
    assert_eq!(reports[0].verdict, Level::AtRisk);

    let mut reports = [report(&repo, &kinds)];
    let named = entry(&repo, &[FindingKind::Unreadable], true, "known broken");
    apply_acknowledgements(&mut reports, &[named]);
    assert_eq!(reports[0].verdict, Level::Acknowledged);
}

#[test]
fn entries_match_by_canonical_path_and_unmatched_ones_are_returned() {
    let fx = Fixture::new();
    let a = fx.repo("a");
    let b = fx.repo("b");
    let roundabout = b.join("..").join("a");
    let missing = fx.scan_root.join("gone");
    let entries = [
        entry(&roundabout, &[], true, "via .."),
        entry(&missing, &[], true, "deleted repo"),
        entry(&a, &[FindingKind::Stash], false, "second entry for a"),
    ];
    let mut reports = [
        report(&a, &[FindingKind::Stash]),
        report(&b, &[FindingKind::Stash]),
    ];
    let unmatched = apply_acknowledgements(&mut reports, &entries);
    assert_eq!(unmatched, [&entries[1]]);
    assert_eq!(
        acknowledged(&reports[0]),
        [(FindingKind::Stash, Some("via .."))]
    );
    assert_eq!(acknowledged(&reports[1]), [(FindingKind::Stash, None)]);
}

#[test]
fn a_repo_is_not_matched_by_its_parent_or_child_folder() {
    let fx = Fixture::new();
    let outer = fx.repo("outer");
    let inner = fx.repo("outer/inner");
    let mut reports = [
        report(&outer, &[FindingKind::Stash]),
        report(&inner, &[FindingKind::Stash]),
    ];
    let entries = [entry(&inner, &[], true, "inner only")];
    let unmatched = apply_acknowledgements(&mut reports, &entries);
    assert!(unmatched.is_empty());
    assert_eq!(acknowledged(&reports[0]), [(FindingKind::Stash, None)]);
    assert_eq!(
        acknowledged(&reports[1]),
        [(FindingKind::Stash, Some("inner only"))]
    );
}

#[cfg(windows)]
#[test]
fn paths_match_ignoring_case_on_windows() {
    let fx = Fixture::new();
    let repo = fx.repo("Repo");
    let shouting = PathBuf::from(repo.to_string_lossy().to_uppercase());
    let mut reports = [report(&repo, &[FindingKind::Stash])];
    let entries = [entry(&shouting, &[], true, "r")];
    let unmatched = apply_acknowledgements(&mut reports, &entries);
    assert!(unmatched.is_empty());
    assert_eq!(reports[0].verdict, Level::Acknowledged);
}

fn parse(source: &str) -> Settings {
    Settings::parse(source, Path::new("config.toml"), None).unwrap()
}

#[test]
fn append_keeps_comments_and_formatting_and_the_entry_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let before = "# my reposafe settings\nroots   = [ \"/a\" ]   # where I keep code\n\n[network]\n# be patient\ntimeout_secs = 30\n\n[[acknowledge]]\npath = \"/old\"\nfindings = [\"all\"]\nreason = \"first\"\n";
    fs::write(&file, before).unwrap();

    let new = entry(
        Path::new("/code/clone"),
        &[FindingKind::Stash, FindingKind::Unreadable],
        true,
        "a \"quoted\" reason",
    );
    append_acknowledgement(&file, &new).unwrap();

    let after = fs::read_to_string(&file).unwrap();
    assert!(
        after.starts_with(before),
        "everything written before is untouched:\n{after}"
    );
    let settings = parse(&after);
    assert_eq!(settings.acknowledge.len(), 2);
    assert_eq!(settings.acknowledge[1], new);
    assert_eq!(settings.network.timeout_secs, 30);

    let third = entry(
        Path::new("/code/other"),
        &[FindingKind::NoRemote],
        false,
        "again",
    );
    append_acknowledgement(&file, &third).unwrap();
    let settings = parse(&fs::read_to_string(&file).unwrap());
    assert_eq!(settings.acknowledge[1..], [new, third]);
}

#[test]
fn append_creates_a_missing_file_and_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deep").join("reposafe").join("config.toml");
    let new = entry(Path::new("/code/clone"), &[], true, "clone");
    append_acknowledgement(&file, &new).unwrap();
    assert_eq!(
        parse(&fs::read_to_string(&file).unwrap()).acknowledge,
        [new]
    );
}

#[test]
fn append_refuses_a_broken_file_and_an_entry_that_would_not_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let broken = "roots = []\nwhat = 1\n";
    fs::write(&file, broken).unwrap();
    let ok = entry(Path::new("/a"), &[], true, "r");
    match append_acknowledgement(&file, &ok) {
        Err(SettingsError::Invalid { line, .. }) => assert_eq!(line, 2),
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), broken);

    fs::write(&file, "").unwrap();
    for bad in [
        entry(Path::new("/a"), &[], true, "  "),
        entry(Path::new("/a"), &[], false, "no kinds"),
        entry(Path::new(""), &[], true, "no path"),
    ] {
        assert!(append_acknowledgement(&file, &bad).is_err(), "{bad:?}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "");
}

#[cfg(unix)]
#[test]
fn append_writes_through_a_symlinked_config_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("dotfiles-config.toml");
    let link: PathBuf = dir.path().join("config.toml");
    fs::write(&real, "# mine\n").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    append_acknowledgement(&link, &entry(Path::new("/a"), &[], true, "r")).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let text = fs::read_to_string(&real).unwrap();
    assert!(text.starts_with("# mine\n"), "{text:?}");
    assert_eq!(
        parse(&fs::read_to_string(&real).unwrap()).acknowledge.len(),
        1
    );
}

#[test]
fn append_adds_after_trailing_comments_and_a_missing_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    for before in [
        "# only a comment",
        "[network]\ntimeout_secs = 5\n# end of file\n",
        "[network]\r\ntimeout_secs = 5\r\n",
    ] {
        fs::write(&file, before).unwrap();
        let new = entry(Path::new("/a"), &[FindingKind::Stash], false, "r");
        append_acknowledgement(&file, &new).unwrap();
        let after = fs::read_to_string(&file).unwrap();
        assert!(after.starts_with(before), "{after:?}");
        assert_eq!(parse(&after).acknowledge, [new]);
        if before.contains("\r\n") {
            assert!(!after.replace("\r\n", "").contains('\n'), "{after:?}");
        }
    }
}

#[test]
fn appends_at_the_same_time_keep_every_entry() {
    let fx = Fixture::new();
    let config = fx.remotes.join("config.toml");
    for round in 0..5 {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (barrier, config) = (barrier.clone(), config.clone());
                let path = fx.scan_root.join(format!("repo-{round}-{i}"));
                std::thread::spawn(move || {
                    barrier.wait();
                    append_acknowledgement(
                        &config,
                        &entry(&path, &[FindingKind::Stash], false, "x"),
                    )
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
    }
    let saved = Settings::load(Some(&config)).unwrap();
    assert_eq!(saved.acknowledge.len(), 40, "appends were lost");
    let leftovers: Vec<_> = fs::read_dir(&fx.remotes)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().contains("tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
