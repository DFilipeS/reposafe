use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::git::{Git, GitError};
use crate::model::{Finding, FindingKind, Level};
use crate::network::ServerRef;

/// A local tag.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tag {
    pub name: String,
    /// The object the tag ref points at: a tag object for annotated tags.
    pub oid: String,
    /// The commit it peels to, or `None` for a tag on a tree or blob.
    pub commit: Option<String>,
}

/// Local branches and tags, and the remote-tracking tips.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    /// `(name, commit)`, sorted by name.
    branches: Vec<(String, String)>,
    tags: Vec<Tag>,
    /// `refs/replace/*` refs with the commit each points at, if it is one.
    replacements: Vec<(String, Option<String>)>,
    remote_tips: Vec<String>,
    /// `refs/stash` exists. A bare repo keeps it after the worktree that made it is gone.
    pub has_stash: bool,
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
                "refs/replace",
                "refs/stash",
            ],
        )?;
        let (mut refs, unpeeled) = Self::parse(&crate::git::escape_non_utf8(&out));
        if !unpeeled.is_empty() {
            refs.peel(git, repo, &unpeeled)?;
        }
        Ok(refs)
    }

    /// Returns the refs and the indexes of tags that `%(*objecttype)` left as a tag. Current Git
    /// peels a tag of a tag fully; older versions may peel only one level.
    fn parse(out: &str) -> (Self, Vec<usize>) {
        let mut refs = Self::default();
        let mut unpeeled = Vec::new();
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
            let commit = match (kind, peeled_kind) {
                ("commit", _) => Some(oid.to_string()),
                (_, "commit") => Some(peeled.to_string()),
                _ => None,
            };
            if let Some(tag) = name.strip_prefix("refs/tags/") {
                if peeled_kind == "tag" {
                    unpeeled.push(refs.tags.len());
                }
                refs.tags.push(Tag {
                    name: tag.to_string(),
                    oid: oid.to_string(),
                    commit,
                });
            } else if name == "refs/stash" {
                refs.has_stash = true;
            } else if name.starts_with("refs/replace/") {
                refs.replacements.push((name.to_string(), commit));
            } else if let Some(commit) = commit {
                match name.strip_prefix("refs/heads/") {
                    Some(branch) => refs.branches.push((branch.to_string(), commit)),
                    None => refs.remote_tips.push(commit),
                }
            }
        }
        (refs, unpeeled)
    }

    /// Peels nested tags all the way with one `cat-file` call.
    fn peel(&mut self, git: &Git, repo: &Path, unpeeled: &[usize]) -> Result<(), GitError> {
        let input: String = unpeeled
            .iter()
            .map(|&i| format!("{}^{{}}\n", self.tags[i].oid))
            .collect();
        let out = git.run_with_input(repo, ["cat-file", "--batch-check"], input.as_bytes())?;
        for (&i, line) in unpeeled.iter().zip(String::from_utf8_lossy(&out).lines()) {
            let mut fields = line.split(' ');
            if let (Some(oid), Some("commit")) = (fields.next(), fields.next()) {
                self.tags[i].commit = Some(oid.to_string());
            }
        }
        Ok(())
    }
}

/// What a remote already has. Every check that asks "was this pushed?" reads it from here.
pub(crate) struct Pushed {
    /// Commits a remote has, together with their history.
    pub tips: HashSet<String>,
    /// Tag names with the object each points at on some server, or `None` when unknown.
    /// Servers can disagree, so one name can appear with several objects.
    pub tags: Option<HashSet<(String, String)>>,
    /// A server has a tip that isn't on this disk, so commits outside `tips` may still be on
    /// that server. Only a fetch can tell.
    pub missing: bool,
}

impl Pushed {
    /// Offline, the remote-tracking refs from the last fetch or push. They don't record which
    /// tags a server has.
    pub fn offline(refs: &Refs) -> Self {
        Self {
            tips: refs.remote_tips.iter().cloned().collect(),
            tags: None,
            missing: false,
        }
    }

    /// Online, remote-tracking refs can be stale, so evidence commands fetch before comparing.
    fn fetch_first(&self) -> &'static str {
        if self.tags.is_some() {
            "git fetch --prune && "
        } else {
            ""
        }
    }

    /// Online, every ref the servers of the push URLs report now, such as `refs/pull/*`.
    ///
    /// Costs no git call when every local tip is itself a server tip. Otherwise one
    /// `cat-file` finds which server tips no local ref points at are on this disk.
    pub fn online(
        git: &Git,
        repo: &Path,
        refs: &Refs,
        server: &[ServerRef],
        check: &RefCheck,
    ) -> Result<Self, GitError> {
        let detached_head = check.detached_head;
        let orphans = check.orphan_heads.iter().map(|(_, oid)| oid.as_str());
        let tags = server
            .iter()
            .filter_map(|r| {
                Some((
                    r.name.strip_prefix("refs/tags/")?.to_string(),
                    r.oid.clone(),
                ))
            })
            .collect();
        let candidates: HashSet<&str> = server
            .iter()
            .map(|r| r.peeled.as_deref().unwrap_or(&r.oid))
            .collect();
        let mut local = refs
            .branches
            .iter()
            .map(|(_, oid)| oid.as_str())
            .chain(refs.tags.iter().filter_map(|t| t.commit.as_deref()))
            .chain(refs.replacements.iter().filter_map(|(_, c)| c.as_deref()))
            .chain(orphans.clone())
            .chain(detached_head);
        if local.all(|oid| candidates.contains(oid)) {
            // Nothing will be traced, so tips that aren't on this disk don't matter.
            return Ok(Self {
                tips: candidates.into_iter().map(String::from).collect(),
                tags: Some(tags),
                missing: false,
            });
        }
        let known: HashSet<&str> = refs
            .branches
            .iter()
            .map(|(_, oid)| oid.as_str())
            .chain(refs.tags.iter().filter_map(|t| t.commit.as_deref()))
            .chain(refs.remote_tips.iter().map(String::as_str))
            .chain(orphans)
            .chain(detached_head)
            .collect();
        let mut tips = HashSet::new();
        let mut unknown = Vec::new();
        for oid in candidates {
            if known.contains(oid) {
                tips.insert(oid.to_string());
            } else {
                unknown.push(oid);
            }
        }
        let mut missing = false;
        if !unknown.is_empty() {
            unknown.sort_unstable();
            let input: String = unknown.iter().map(|oid| format!("{oid}\n")).collect();
            let out = git.run_with_input(repo, ["cat-file", "--batch-check"], input.as_bytes())?;
            for line in String::from_utf8_lossy(&out).lines() {
                let mut fields = line.split(' ');
                match (fields.next(), fields.next()) {
                    (Some(_), Some("missing")) => missing = true,
                    (Some(oid), Some("commit")) => {
                        tips.insert(oid.to_string());
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            tips,
            tags: Some(tags),
            missing,
        })
    }
}

/// What to look for in [`unpushed_findings`].
pub(crate) struct RefCheck<'a> {
    /// The commit HEAD points at when it is detached.
    pub detached_head: Option<&'a str>,
    /// Report branches and tags. A linked worktree shares them with its main repo, which
    /// reports them once.
    pub shared_refs: bool,
    /// HEADs of linked worktree entries no working tree uses any more, by entry name. Nothing
    /// else checks them, but their commits are still only in this repo.
    pub orphan_heads: Vec<(String, String)>,
}

/// Branches, tags and a detached HEAD with commits that `pushed` doesn't contain, and tags
/// that can't be shown to be on a server.
///
/// Costs no git call when every local tip is itself a pushed tip, and one `rev-list` otherwise.
pub(crate) fn unpushed_findings(
    git: &Git,
    repo: &Path,
    refs: &Refs,
    pushed: &Pushed,
    check: RefCheck,
) -> Result<Vec<Finding>, GitError> {
    let is_unpushed = |oid: &str| !pushed.tips.contains(oid);
    let branches: Vec<_> = refs
        .branches
        .iter()
        .filter(|(_, oid)| is_unpushed(oid))
        .collect();
    let tags: &[Tag] = if check.shared_refs { &refs.tags } else { &[] };
    let head = check.detached_head.filter(|oid| is_unpushed(oid));

    let mut tips: Vec<&str> = branches.iter().map(|(_, oid)| oid.as_str()).collect();
    tips.extend(
        tags.iter()
            .filter_map(|t| t.commit.as_deref())
            .filter(|c| is_unpushed(c)),
    );
    tips.extend(head);
    let orphan_heads: Vec<&(String, String)> = check
        .orphan_heads
        .iter()
        .filter(|(_, oid)| is_unpushed(oid))
        .collect();
    tips.extend(orphan_heads.iter().map(|(_, oid)| oid.as_str()));
    if check.shared_refs {
        tips.extend(
            refs.replacements
                .iter()
                .filter_map(|(_, c)| c.as_deref())
                .filter(|c| is_unpushed(c)),
        );
    }
    let out = if tips.is_empty() {
        Vec::new()
    } else {
        let mut input = String::new();
        for oid in tips {
            input.push_str(oid);
            input.push('\n');
        }
        for oid in &pushed.tips {
            input.push('^');
            input.push_str(oid);
            input.push('\n');
        }
        git.run_with_input(repo, ["rev-list", "--parents", "--stdin"], input.as_bytes())?
    };
    let out = String::from_utf8_lossy(&out);
    let graph = Graph::parse(&out);

    let mut findings = Vec::new();
    if check.shared_refs {
        for (name, oid) in &branches {
            let n = graph.reachable(oid).len();
            if n > 0 && pushed.missing {
                findings.push(not_fetched(n, &format!("on branch {name}"), name));
            } else if n > 0 {
                findings.push(
                    Finding::new(
                        FindingKind::UnpushedCommits,
                        Level::AtRisk,
                        format!("{} on branch {name} that no remote has", commits(n)),
                    )
                    .details(vec![name.clone()])
                    .evidence(format!(
                        "{}git log --oneline {name} --not --remotes",
                        pushed.fetch_first()
                    )),
                );
            }
        }
        findings.extend(replacement_findings(&refs.replacements, &graph));
        findings.extend(tag_findings(tags, pushed, &graph));
    }
    let on_branches: HashSet<&str> = branches
        .iter()
        .flat_map(|(_, oid)| graph.reachable(oid))
        .collect();
    for (name, oid) in orphan_heads {
        let n = graph
            .reachable(oid)
            .into_iter()
            .filter(|c| !on_branches.contains(c))
            .count();
        if n > 0 {
            findings.push(
                Finding::new(
                    FindingKind::DetachedHead,
                    Level::AtRisk,
                    format!("Unlinked worktree {name} has {} on no branch", commits(n)),
                )
                .details(vec![oid.clone()])
                .evidence(format!(
                    "git log --oneline worktrees/{name}/HEAD --not --remotes --branches"
                )),
            );
        }
    }
    if let Some(head) = head {
        let n = graph
            .reachable(head)
            .into_iter()
            .filter(|c| !on_branches.contains(c))
            .count();
        if n > 0 && pushed.missing {
            findings.push(not_fetched(n, "on detached HEAD", head));
        } else if n > 0 {
            findings.push(
                Finding::new(
                    FindingKind::DetachedHead,
                    Level::AtRisk,
                    format!("Detached HEAD has {} on no branch", commits(n)),
                )
                .details(vec![head.to_string()])
                .evidence(format!(
                    "{}git log --oneline HEAD --not --remotes --branches",
                    pushed.fetch_first()
                )),
            );
        }
    }
    Ok(findings)
}

/// `git push` doesn't send `refs/replace/*`, so a replacement whose commits no remote has, or
/// that replaces with a tree or blob reposafe can't trace, exists only here.
fn replacement_findings(
    replacements: &[(String, Option<String>)],
    graph: &Graph,
) -> Option<Finding> {
    let unpushed: Vec<String> = replacements
        .iter()
        .filter(|(_, commit)| {
            commit
                .as_deref()
                .is_none_or(|c| !graph.reachable(c).is_empty())
        })
        .map(|(name, _)| name.clone())
        .collect();
    let message = match unpushed.len() {
        0 => return None,
        1 => "1 replacement ref points at commits or objects no remote has".to_string(),
        n => format!("{n} replacement refs point at commits or objects no remote has"),
    };
    Some(
        Finding::new(FindingKind::UnpushedCommits, Level::AtRisk, message)
            .details(unpushed)
            .evidence("git replace --list --format=long"),
    )
}

/// Tags with unpushed commits are At risk. Other tags count as pushed only when the server
/// has the same name pointing at the same object; offline that's unknown, so Not verified.
fn tag_findings(tags: &[Tag], pushed: &Pushed, graph: &Graph) -> Vec<Finding> {
    let mut at_risk = Vec::new();
    let mut unverified = Vec::new();
    for tag in tags {
        let n = tag
            .commit
            .as_deref()
            .map_or(0, |c| graph.reachable(c).len());
        if n > 0 {
            at_risk.push(format!("{} ({})", tag.name, commits(n)));
            continue;
        }
        match &pushed.tags {
            Some(server) if server.contains(&(tag.name.clone(), tag.oid.clone())) => {}
            Some(_) => at_risk.push(format!("{} (not on the server)", tag.name)),
            None => unverified.push(tag.name.clone()),
        }
    }
    let mut findings = Vec::new();
    if !at_risk.is_empty() {
        // Online, a tag can be missing from the server even on a pushed commit.
        let (what, evidence) = match pushed.tags {
            None => (
                "on commits no remote has",
                "git log --oneline --tags --not --remotes",
            ),
            Some(_) => ("that no server has", "git push --dry-run --tags"),
        };
        let message = match at_risk.len() {
            1 => format!("1 tag {what}"),
            n => format!("{n} tags {what}"),
        };
        findings.push(
            Finding::new(FindingKind::UnpushedTags, Level::AtRisk, message)
                .details(at_risk)
                .evidence(evidence),
        );
    }
    if !unverified.is_empty() {
        let message = format!(
            "{} reposafe can't confirm were pushed; tags are checked against the server in online mode",
            match unverified.len() {
                1 => "1 tag".to_string(),
                n => format!("{n} tags"),
            }
        );
        findings.push(
            Finding::new(FindingKind::UnpushedTags, Level::NotVerified, message)
                .details(unverified)
                .evidence("git ls-remote --tags"),
        );
    }
    findings
}

/// Commits no server tip on this disk contains, while a server has a tip this disk lacks.
fn not_fetched(n: usize, place: &str, detail: &str) -> Finding {
    Finding::new(
        FindingKind::ServerCommitsMissing,
        Level::NotVerified,
        format!(
            "{} {place} that no server tip on this disk has; a server has commits this disk \
             doesn't, so run `git fetch` to check",
            commits(n)
        ),
    )
    .details(vec![detail.to_string()])
    .evidence("git fetch")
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
    fn parses_refs_and_keeps_every_tag() {
        let (refs, unpeeled) = Refs::parse(
            "a1 commit   refs/heads/feature/x\n\
             t1 tag c1 commit refs/tags/v1\n\
             t2 tag e1 tree refs/tags/tree-tag\n\
             b1 blob   refs/tags/blob-tag\n\
             t3 tag t1 tag refs/tags/nested\n\
             r1 commit   refs/remotes/origin/main\n",
        );
        let tag = |name: &str, oid: &str, commit: Option<&str>| Tag {
            name: name.into(),
            oid: oid.into(),
            commit: commit.map(Into::into),
        };
        assert_eq!(refs.branches, vec![("feature/x".into(), "a1".into())]);
        assert_eq!(
            refs.tags,
            vec![
                tag("v1", "t1", Some("c1")),
                tag("tree-tag", "t2", None),
                tag("blob-tag", "b1", None),
                tag("nested", "t3", None),
            ]
        );
        assert_eq!(unpeeled, vec![3]);
        assert_eq!(refs.remote_tips, vec!["r1"]);
    }

    /// Simulates a Git that peels `%(*objectname)` only one level, leaving a tag of a tag.
    #[test]
    fn peels_nested_tags_that_old_git_leaves_unpeeled() {
        use crate::fixture::{Fixture, git};
        let fx = Fixture::new();
        let repo = fx.repo("nested");
        git(&repo, &["tag", "-a", "-m", "inner", "inner"]);
        git(
            &repo,
            &[
                "-c",
                "advice.nestedTag=false",
                "tag",
                "-a",
                "-m",
                "outer",
                "outer",
                "inner",
            ],
        );
        let outer = git(&repo, &["rev-parse", "outer"]);
        let inner = git(&repo, &["rev-parse", "inner"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let (mut refs, unpeeled) = Refs::parse(&format!(
            "{} tag {} tag refs/tags/outer\n",
            outer.trim(),
            inner.trim()
        ));
        refs.peel(&Git::detect().unwrap(), &repo, &unpeeled)
            .unwrap();
        assert_eq!(refs.tags[0].commit.as_deref(), Some(head.trim()));
    }

    #[test]
    fn counts_only_unpushed_ancestors_across_merges() {
        let graph = Graph::parse("m a b\na base\nb base\n");
        assert_eq!(graph.reachable("m").len(), 3);
        assert_eq!(graph.reachable("b").len(), 1);
        assert_eq!(graph.reachable("pushed").len(), 0);
    }
}
