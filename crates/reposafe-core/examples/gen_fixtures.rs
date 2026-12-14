//! Generates a tree of fixture repos for timing scans: `gen_fixtures <dir> <count>`.
//! Repos go in `<dir>/scan` and share a remote URL that is never contacted. Every tenth repo has
//! an uncommitted change and every fifth an unpushed branch, so the scan exercises findings too.
//! Each repo also has a gitignored `target` folder, so the walk's cost inside artifacts is timed.

use std::path::PathBuf;
use std::time::Instant;

use reposafe_core::fixture::{git, write};

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: gen_fixtures <dir> <count>"));
    let count: usize = args.next().map_or(200, |n| n.parse().expect("count"));
    let start = Instant::now();

    let remote = "https://example.invalid/origin.git";

    for i in 0..count {
        let repo = dir
            .join("scan")
            .join(format!("group{}", i % 10))
            .join(format!("repo{i:03}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for f in 0..20 {
            write(&repo, &format!("src/file{f}.txt"), &format!("{i} {f}\n"));
        }
        // Gitignored build output, which the walk searches for nested repos.
        write(&repo, ".gitignore", "target/\n");
        for c in 0..20 {
            write(&repo, &format!("target/debug/build/c{c}/out/o"), "o");
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["remote", "add", "origin", remote]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        if i % 5 == 1 {
            git(&repo, &["checkout", "-q", "-b", "wip"]);
            write(&repo, "src/wip.txt", "wip\n");
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-q", "-m", "wip"]);
            git(&repo, &["checkout", "-q", "main"]);
        }
        if i % 10 == 0 {
            write(&repo, "src/file0.txt", "edited\n");
        }
    }
    eprintln!(
        "generated {count} repos in {:.1}s",
        start.elapsed().as_secs_f64()
    );
}
