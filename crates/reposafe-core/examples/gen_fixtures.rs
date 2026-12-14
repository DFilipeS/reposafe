//! Generates a tree of fixture repos for timing scans: `gen_fixtures <dir> <count>`.
//! Repos go in `<dir>/scan`; their shared remote goes in `<dir>/remotes`. Every tenth repo has
//! an uncommitted change, so the scan exercises findings too.

use std::path::PathBuf;
use std::time::Instant;

use reposafe_core::fixture::{git, write};

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: gen_fixtures <dir> <count>"));
    let count: usize = args.next().map_or(200, |n| n.parse().expect("count"));
    let start = Instant::now();

    let remote = dir.join("remotes").join("origin.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    let remote = remote.to_str().unwrap();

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
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["remote", "add", "origin", remote]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        if i % 10 == 0 {
            write(&repo, "src/file0.txt", "edited\n");
        }
    }
    eprintln!(
        "generated {count} repos in {:.1}s",
        start.elapsed().as_secs_f64()
    );
}
