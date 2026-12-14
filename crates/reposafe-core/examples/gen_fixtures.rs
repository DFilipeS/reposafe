//! Generates a tree of fixture repos for timing scans: `gen_fixtures <dir> <count>`.
//! Repos go in `<dir>/scan` and push `main` to their own branch of one shared bare repo,
//! `<dir>/origin.git`, so an online scan makes one `ls-remote` for all of them. Every tenth repo
//! has an uncommitted change, every fifth an unpushed branch and every fourth an ignored `.env`,
//! so the scan exercises findings too. Every repo has ignored `node_modules` and `target`
//! folders, so the walk's cost inside artifacts is timed.

use std::path::PathBuf;
use std::time::Instant;

use reposafe_core::fixture::{git, write};

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: gen_fixtures <dir> <count>"));
    let count: usize = args.next().map_or(200, |n| n.parse().expect("count"));
    let start = Instant::now();

    let origin = dir.join("origin.git");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    let path = origin.to_str().unwrap().replace('\\', "/");
    let remote = format!("file:///{}", path.trim_start_matches('/'));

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
        write(&repo, ".gitignore", "node_modules/\ntarget/\n.env\n");
        for c in 0..20 {
            write(&repo, &format!("target/debug/build/c{c}/out/o"), "o");
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        for f in 0..50 {
            write(&repo, &format!("node_modules/pkg/f{f}.js"), "x\n");
        }
        write(&repo, "target/debug/app", "x\n");
        if i % 4 == 2 {
            write(&repo, ".env", "SECRET=1\n");
        }
                git(&repo, &["remote", "add", "origin", &remote]);
        git(&repo, &["push", "-q", "origin", &format!("main:r{i:03}")]);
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
