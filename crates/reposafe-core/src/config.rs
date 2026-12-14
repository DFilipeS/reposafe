use std::path::Path;

use crate::git::{Git, GitError};

/// A repo's Git config, read once with `git config --list --show-scope`.
#[derive(Debug, Default)]
pub(crate) struct RepoConfig {
    /// `(scope, key, value)`. Section and variable names are lowercase; subsections keep case.
    entries: Vec<(String, String, String)>,
    /// Keys with a value that isn't UTF-8, which `entries` holds only lossily.
    non_utf8: std::collections::HashSet<String>,
}

/// A remote's effective URLs, resolved the way Git resolves them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Remote {
    pub name: String,
    /// `remote.<name>.url` values after `url.<base>.insteadOf` rewriting.
    pub fetch_urls: Vec<String>,
    /// Where `git push` sends commits: `pushurl` values after `insteadOf` rewriting if any are
    /// set; otherwise the `url` values that `url.<base>.pushInsteadOf` rewrites, if any do;
    /// otherwise the fetch URLs.
    pub push_urls: Vec<String>,
    /// A URL isn't UTF-8, so the strings above don't name the server Git uses.
    pub non_utf8: bool,
}

impl Remote {
    /// Fetch and push URLs together, without duplicates.
    pub fn all_urls(&self) -> Vec<&str> {
        let mut urls: Vec<&str> = Vec::new();
        for url in self.fetch_urls.iter().chain(&self.push_urls) {
            if !urls.contains(&url.as_str()) {
                urls.push(url);
            }
        }
        urls
    }
}

impl RepoConfig {
    pub fn read(git: &Git, repo: &Path) -> Result<Self, GitError> {
        let out = git.run(repo, ["config", "-z", "--show-scope", "--list"])?;
        Ok(Self::parse(&out))
    }

    /// Parses `scope NUL key LF value NUL` records.
    fn parse(out: &[u8]) -> Self {
        let mut fields = out.split(|b| *b == 0).map(String::from_utf8_lossy);
        let mut entries = Vec::new();
        let mut non_utf8 = std::collections::HashSet::new();
        while let (Some(scope), Some(kv)) = (fields.next(), fields.next()) {
            let (key, value) = kv.split_once('\n').unwrap_or((&kv, ""));
            if matches!(kv, std::borrow::Cow::Owned(_)) {
                non_utf8.insert(key.to_string());
            }
            entries.push((scope.into_owned(), key.to_string(), value.to_string()));
        }
        Self { entries, non_utf8 }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(_, k, _)| k == key)
            .map(|(_, _, v)| v.as_str())
    }

    /// Whether this is a partial clone, whose missing objects Git fetches when asked for them.
    /// Git treats a remote as a promisor when it has `promisor` set or a `partialclonefilter`.
    pub fn is_partial_clone(&self) -> bool {
        self.entries.iter().any(|(_, key, value)| {
            key == "extensions.partialclone"
                || (key.starts_with("remote.") && key.ends_with(".partialclonefilter"))
                || (key.starts_with("remote.")
                    && key.ends_with(".promisor")
                    && !matches!(
                        value.to_ascii_lowercase().as_str(),
                        "false" | "no" | "off" | "0"
                    ))
        })
    }

    /// A boolean setting, read as Git reads it, or `default` when unset or unclear.
    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key).map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "yes" | "on" | "1" | "") => true,
            Some("false" | "no" | "off" | "0") => false,
            _ => default,
        }
    }

    /// Each remote's fetch and push URLs. Git rewrites URLs with `url.<base>.insteadOf` and
    /// `pushInsteadOf` rules whose precedence depends on config order and includes, so for a
    /// remote that any such rule could match, Git resolves them: one or two `git remote get-url`
    /// calls. Other remotes' URLs are read from the config as they are, at no cost.
    pub fn remotes(&self, git: &Git, repo: &Path) -> Result<Vec<Remote>, GitError> {
        // Git applies a rule only to URLs that start with its value.
        let prefixes: Vec<&str> = self
            .entries
            .iter()
            .filter(|(_, key, _)| {
                key.starts_with("url.")
                    && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"))
            })
            .map(|(_, _, value)| value.as_str())
            .collect();
        let mut remotes = Vec::new();
        for (name, urls, pushurls) in self.raw_remotes() {
            let rewritten = urls
                .iter()
                .chain(&pushurls)
                .any(|url| prefixes.iter().any(|p| url.starts_with(p)));
            let mut non_utf8 = ["url", "pushurl"]
                .iter()
                .any(|var| self.non_utf8.contains(&format!("remote.{name}.{var}")));
            let (fetch_urls, push_urls) = if rewritten {
                let mut get_url = |push: bool| -> Result<Vec<String>, GitError> {
                    let mut args = vec!["remote", "get-url", "--all"];
                    if push {
                        args.push("--push");
                    }
                    args.extend(["--", name]);
                    let out = git.run(repo, args)?;
                    non_utf8 |= std::str::from_utf8(&out).is_err();
                    Ok(dedup(
                        String::from_utf8_lossy(&out).lines().map(String::from),
                    ))
                };
                // Without a `url`, Git fetches from a path named like the remote; skip that.
                let fetch = if urls.is_empty() {
                    Vec::new()
                } else {
                    get_url(false)?
                };
                (fetch, get_url(true)?)
            } else {
                let fetch = dedup(urls.iter().map(|u| u.to_string()));
                let push = if pushurls.is_empty() {
                    fetch.clone()
                } else {
                    dedup(pushurls.iter().map(|u| u.to_string()))
                };
                (fetch, push)
            };
            remotes.push(Remote {
                name: name.to_string(),
                fetch_urls,
                push_urls,
                non_utf8,
            });
        }
        Ok(remotes)
    }

    /// `(name, urls, pushurls)` for each remote with a URL, in the order Git reads them.
    fn raw_remotes(&self) -> Vec<(&str, Vec<&str>, Vec<&str>)> {
        let mut raw: Vec<(&str, Vec<&str>, Vec<&str>)> = Vec::new();
        for (_, key, value) in &self.entries {
            let Some((name, var)) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
            else {
                continue;
            };
            if var != "url" && var != "pushurl" {
                continue;
            }
            let index = match raw.iter().position(|(n, _, _)| *n == name) {
                Some(index) => index,
                None => {
                    raw.push((name, Vec::new(), Vec::new()));
                    raw.len() - 1
                }
            };
            let entry = &mut raw[index];
            if var == "url" {
                entry.1.push(value);
            } else {
                entry.2.push(value);
            }
        }
        raw
    }

    /// `-c` arguments that switch off every filter driver the repo's own config defines.
    ///
    /// `git status` and `git hash-object` run a path's `clean` or `process` filter when its stat
    /// data is stale, so a copied repo could otherwise run a program during a scan. Filters from
    /// your global and system config, such as Git LFS, still run.
    pub fn untrusted_filter_overrides(&self) -> Vec<String> {
        let mut names: Vec<&str> = self
            .entries
            .iter()
            .filter(|(scope, _, _)| scope == "local" || scope == "worktree")
            .filter_map(|(_, key, _)| key.strip_prefix("filter.")?.rsplit_once('.'))
            .map(|(name, _)| name)
            .filter(|name| !name.contains('='))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .flat_map(|name| {
                ["clean=", "process=", "required=false"]
                    .map(|var| ["-c".to_string(), format!("filter.{name}.{var}")])
            })
            .flatten()
            .collect()
    }

    /// Bytes in an object ID: 20 for SHA-1 repos, 32 for SHA-256.
    pub fn hash_len(&self) -> usize {
        match self.get("extensions.objectformat") {
            Some(format) if format.eq_ignore_ascii_case("sha256") => 32,
            _ => 20,
        }
    }
}

fn dedup(urls: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for url in urls {
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> RepoConfig {
        RepoConfig::parse(text.replace('|', "\0").as_bytes())
    }

    /// Reads each case's URLs back from Git itself and compares, with and without rewrite rules.
    #[test]
    fn urls_match_git_remote_get_url() {
        use crate::fixture::{Fixture, git};
        let fx = Fixture::new();
        let remotes = [
            ("remote.a.url", "https://host/a.git"),
            ("remote.a.url", "https://other/a.git"),
            ("remote.b.url", "https://host/b.git"),
            ("remote.Up.Stream.url", "https://host/c.git"),
            ("remote.Up.Stream.pushurl", "https://host/c-push.git"),
        ];
        let rules = [
            ("url./first/.insteadOf", "https://host/"),
            ("url./second/.insteadOf", "https://host/"),
            ("url./push-first/.pushInsteadOf", "https://host/"),
            ("url./push-second/.pushInsteadOf", "https://host/"),
            ("url./longer/.pushInsteadOf", "https://host/b"),
        ];
        for (name, with_rules) in [("plain", false), ("rules", true)] {
            let repo = fx.local_repo(name);
            let rules = if with_rules { &rules[..] } else { &[] };
            for (key, value) in rules.iter().chain(&remotes) {
                git(&repo, &["config", "--add", key, value]);
            }
            let git_runner = Git::detect().unwrap();
            let config = RepoConfig::read(&git_runner, &repo).unwrap();
            check_against_git(&config, &git_runner, &repo);
        }
    }

    fn check_against_git(config: &RepoConfig, runner: &Git, repo: &Path) {
        use crate::fixture::git;
        let remotes = config.remotes(runner, repo).unwrap();
        assert_eq!(remotes.len(), 3);
        for remote in remotes {
            let urls = |push: bool| -> Vec<String> {
                let mut args = vec!["remote", "get-url", "--all"];
                if push {
                    args.push("--push");
                }
                args.push(&remote.name);
                git(repo, &args).lines().map(String::from).collect()
            };
            assert_eq!(remote.fetch_urls, urls(false), "{}", remote.name);
            assert_eq!(remote.push_urls, urls(true), "{}", remote.name);
        }
    }

    #[test]
    fn only_filters_from_repo_config_are_switched_off() {
        let c = config(
            "global|filter.lfs.process\ngit-lfs filter-process|\
             local|filter.Evil.clean\nrm -rf ~|\
             worktree|filter.wt.process\nx|",
        );
        assert_eq!(
            c.untrusted_filter_overrides().join(" "),
            "-c filter.Evil.clean= -c filter.Evil.process= -c filter.Evil.required=false \
             -c filter.wt.clean= -c filter.wt.process= -c filter.wt.required=false"
        );
    }
}
