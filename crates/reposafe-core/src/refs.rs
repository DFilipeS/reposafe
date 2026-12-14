use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::git::{Git, GitError};
use crate::model::{Finding, FindingKind, Level};

/// Local branches and tags with the commits they point at, and the remote-tracking tips.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    /// `(name, commit)`, sorted by name.
    branches: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    remote_tips: Vec<String>,
}

impl Refs {
    pub fn read(git: &Git, repo: &Path) -> Result<Self, GitError> {
        let out = git.run(
            repo,
            [
                "for-each-ref",
                "--format=%(objectname) %(objecttype) %(*objectname) %(*objecttype) %(refname)",
                "refs/heads",
                "refs/tags",
                "refs/remotes",
            ],
        )?;
        Ok(Self::parse(&String::from_utf8_lossy(&out)))
    }

    fn parse(out: &str) -> Self {
        let mut refs = Self::default();
        for line in out.lines() {
            let mut fields = line.splitn(5, ' ');
            let (Some(oid), Some(kind), Some(peeled), Some(peeled_kind), Some(name)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            // Tags can point at trees or blobs, which hold no history to lose.
            let commit = match (kind, peeled_kind) {
                ("commit", _) => oid,
                (_, "commit") => peeled,
                _ => continue,
            }
            .to_string();
            if let Some(branch) = name.strip_prefix("refs/heads/") {
                refs.branches.push((branch.to_string(), commit));
            } else if let Some(tag) = name.strip_prefix("refs/tags/") {
                refs.tags.push((tag.to_string(), commit));
            } else {
                refs.remote_tips.push(commit);
            }
        }
        refs
    }

    /// Commits that count as pushed, with their history.
    ///
    /// Offline, these are the remote-tracking refs from the last fetch or push. Online mode
    /// replaces this with the tips the servers report.
    fn pushed_tips(&self) -> &[String] {
        &self.remote_tips
    }
}

/// What to look for in [`unpushed_findings`].
pub(crate) struct RefCheck<'a> {
    /// The commit HEAD points at when it is detached.
    pub detached_head: Option<&'a str>,
    /// Report branches and tags. A linked worktree shares them with its main repo, which
    /// reports them once.
    pub shared_refs: bool,
}

/// Branches, tags and a detached HEAD with commits that no pushed tip contains.
///
/// Costs no git call when every local tip is itself a pushed tip, and one `rev-list` otherwise.
pub(crate) fn unpushed_findings(
    git: &Git,
    repo: &Path,
    refs: &Refs,
    check: RefCheck,
) -> Result<Vec<Finding>, GitError> {
    let pushed: HashSet<&str> = refs.pushed_tips().iter().map(String::as_str).collect();
    let is_unpushed = |(_, oid): &&(String, String)| !pushed.contains(oid.as_str());
    let branches: Vec<_> = refs.branches.iter().filter(is_unpushed).collect();
    let tags: Vec<_> = if check.shared_refs {
        refs.tags.iter().filter(is_unpushed).collect()
    } else {
        Vec::new()
    };
    let head = check.detached_head.filter(|oid| !pushed.contains(oid));
    let report_branches = check.shared_refs && !branches.is_empty();
    if !report_branches && tags.is_empty() && head.is_none() {
        return Ok(Vec::new());
    }

    let mut input = String::new();
    for (_, oid) in branches.iter().chain(&tags) {
        input.push_str(oid);
        input.push('\n');
    }
    if let Some(oid) = head {
        input.push_str(oid);
        input.push('\n');
    }
    for oid in &pushed {
        input.push('^');
        input.push_str(oid);
        input.push('\n');
    }
    let out = git.run_with_input(repo, ["rev-list", "--parents", "--stdin"], input.as_bytes())?;
    let out = String::from_utf8_lossy(&out);
    let graph = Graph::parse(&out);

    let mut findings = Vec::new();
    if check.shared_refs {
        for (name, oid) in &branches {
            let n = graph.reachable(oid).len();
            if n > 0 {
                findings.push(
                    Finding::new(
                        FindingKind::UnpushedCommits,
                        Level::AtRisk,
                        format!("{} on branch {name} that no remote has", commits(n)),
                    )
                    .details(vec![name.clone()])
                    .evidence(format!("git log --oneline {name} --not --remotes")),
                );
            }
        }
        let tagged: Vec<String> = tags
            .iter()
            .filter_map(|(name, oid)| {
                let n = graph.reachable(oid).len();
                (n > 0).then(|| format!("{name} ({})", commits(n)))
            })
            .collect();
        if !tagged.is_empty() {
            let message = match tagged.len() {
                1 => "1 tag on commits no remote has".to_string(),
                n => format!("{n} tags on commits no remote has"),
            };
            findings.push(
                Finding::new(FindingKind::UnpushedTags, Level::AtRisk, message)
                    .details(tagged)
                    .evidence("git log --oneline --tags --not --remotes"),
            );
        }
    }
    if let Some(head) = head {
        let on_branches: HashSet<&str> = branches
            .iter()
            .flat_map(|(_, oid)| graph.reachable(oid))
            .collect();
        let n = graph
            .reachable(head)
            .into_iter()
            .filter(|c| !on_branches.contains(c))
            .count();
        if n > 0 {
            findings.push(
                Finding::new(
                    FindingKind::DetachedHead,
                    Level::AtRisk,
                    format!("Detached HEAD has {} on no branch", commits(n)),
                )
                .details(vec![head.to_string()])
                .evidence("git log --oneline HEAD --not --remotes --branches"),
            );
        }
    }
    Ok(findings)
}

fn commits(n: usize) -> String {
    if n == 1 {
        "1 commit".to_string()
    } else {
        format!("{n} commits")
    }
}

/// The unpushed commits from `rev-list --parents`, each with its parents.
struct Graph<'a> {
    parents: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> Graph<'a> {
    fn parse(out: &'a str) -> Self {
        let parents = out
            .lines()
            .filter_map(|line| {
                let mut oids = line.split(' ');
                Some((oids.next()?, oids.collect()))
            })
            .collect();
        Self { parents }
    }

    /// Unpushed commits reachable from `tip`, including `tip`.
    fn reachable(&self, tip: &str) -> HashSet<&'a str> {
        let mut seen = HashSet::new();
        let mut stack: Vec<&str> = self
            .parents
            .get_key_value(tip)
            .map(|(k, _)| *k)
            .into_iter()
            .collect();
        while let Some(commit) = stack.pop() {
            if seen.insert(commit) {
                stack.extend(
                    self.parents[commit]
                        .iter()
                        .filter(|p| self.parents.contains_key(*p)),
                );
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refs_and_peels_annotated_tags() {
        let refs = Refs::parse(
            "a1 commit   refs/heads/feature/x\n\
             t1 tag c1 commit refs/tags/v1\n\
             t2 tag e1 tree refs/tags/tree-tag\n\
             b1 blob   refs/tags/blob-tag\n\
             r1 commit   refs/remotes/origin/main\n",
        );
        assert_eq!(refs.branches, vec![("feature/x".into(), "a1".into())]);
        assert_eq!(refs.tags, vec![("v1".into(), "c1".into())]);
        assert_eq!(refs.remote_tips, vec!["r1"]);
    }

    #[test]
    fn counts_only_unpushed_ancestors_across_merges() {
        let graph = Graph::parse("m a b\na base\nb base\n");
        assert_eq!(graph.reachable("m").len(), 3);
        assert_eq!(graph.reachable("b").len(), 1);
        assert_eq!(graph.reachable("pushed").len(), 0);
    }
}
