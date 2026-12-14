use std::path::Path;

use crate::git::{Git, GitError};

/// A repo's Git config, read once with `git config --list --show-scope`.
#[derive(Debug, Default)]
pub(crate) struct RepoConfig {
    /// `(scope, key, value)`. Section and variable names are lowercase; subsections keep case.
    entries: Vec<(String, String, String)>,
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
        while let (Some(scope), Some(kv)) = (fields.next(), fields.next()) {
            let (key, value) = kv.split_once('\n').unwrap_or((&kv, ""));
            entries.push((scope.into_owned(), key.to_string(), value.to_string()));
        }
        Self { entries }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(_, k, _)| k == key)
            .map(|(_, _, v)| v.as_str())
    }

    /// A boolean setting, read as Git reads it, or `default` when unset or unclear.
    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key).map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "yes" | "on" | "1" | "") => true,
            Some("false" | "no" | "off" | "0") => false,
            _ => default,
        }
    }

    pub fn remotes(&self) -> Vec<Remote> {
        // (name, urls, pushurls) in the order Git reads them.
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
        raw.into_iter()
            .map(|(name, urls, pushurls)| {
                let fetch_urls = dedup(urls.iter().map(|u| self.rewrite_url(u, ".insteadof")));
                let push_urls = if !pushurls.is_empty() {
                    dedup(pushurls.iter().map(|u| self.rewrite_url(u, ".insteadof")))
                } else {
                    let aliased: Vec<String> = urls
                        .iter()
                        .filter_map(|u| {
                            let push = self.rewrite_url(u, ".pushinsteadof");
                            (push != *u).then_some(push)
                        })
                        .collect();
                    if aliased.is_empty() {
                        fetch_urls.clone()
                    } else {
                        dedup(aliased.into_iter())
                    }
                };
                Remote {
                    name: name.to_string(),
                    fetch_urls,
                    push_urls,
                }
            })
            .collect()
    }

    /// Applies the longest matching `url.<base><suffix>` prefix, as Git does. Of equally long
    /// prefixes, Git keeps the first one in config order.
    fn rewrite_url(&self, url: &str, suffix: &str) -> String {
        self.entries
            .iter()
            .filter_map(|(_, key, prefix)| {
                let base = key.strip_prefix("url.")?.strip_suffix(suffix)?;
                url.starts_with(prefix.as_str()).then_some((base, prefix))
            })
            .fold(
                None,
                |best: Option<(&str, &String)>, (base, prefix)| match best {
                    Some((_, kept)) if kept.len() >= prefix.len() => best,
                    _ => Some((base, prefix)),
                },
            )
            .map_or_else(
                || url.to_string(),
                |(base, prefix)| format!("{base}{}", &url[prefix.len()..]),
            )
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

    fn remote(name: &str, fetch: &[&str], push: &[&str]) -> Remote {
        Remote {
            name: name.into(),
            fetch_urls: fetch.iter().map(|u| u.to_string()).collect(),
            push_urls: push.iter().map(|u| u.to_string()).collect(),
        }
    }

    #[test]
    fn remotes_apply_the_longest_insteadof_and_keep_subsection_case() {
        let c = config(
            "global|url.https://github.com/.insteadof\ngh:|\
             global|url.https://example.com/.insteadof\ng|\
             local|remote.Up.Stream.url\ngh:me/app.git|\
             local|remote.Up.Stream.pushurl\ngh:me/app.git|\
             local|remote.origin.fetch\n+refs/heads/*:refs/remotes/origin/*|\
             local|remote.backup.pushurl\n/mnt/backup/app.git|",
        );
        let gh = "https://github.com/me/app.git";
        assert_eq!(
            c.remotes(),
            vec![
                remote("Up.Stream", &[gh], &[gh]),
                remote("backup", &[], &["/mnt/backup/app.git"]),
            ]
        );
    }

    #[test]
    fn push_urls_follow_gits_precedence() {
        let c = config(
            "global|url./mnt/usb/.pushinsteadof\nhttps://host/|\
             global|url.https://mirror/.insteadof\nhttps://host/|\
             local|remote.a.url\nhttps://host/a.git|\
             local|remote.a.url\nhttps://other/a.git|\
             local|remote.b.url\nhttps://host/b.git|\
             local|remote.b.pushurl\nhttps://host/b-push.git|\
             local|remote.c.url\nhttps://other/c.git|",
        );
        assert_eq!(
            c.remotes(),
            vec![
                // Only URLs that pushInsteadOf rewrites are pushed to.
                remote(
                    "a",
                    &["https://mirror/a.git", "https://other/a.git"],
                    &["/mnt/usb/a.git"]
                ),
                // An explicit pushurl wins over pushInsteadOf, and insteadOf applies to it.
                remote(
                    "b",
                    &["https://mirror/b.git"],
                    &["https://mirror/b-push.git"]
                ),
                remote("c", &["https://other/c.git"], &["https://other/c.git"]),
            ]
        );
    }

    /// Reads each case's URLs back from Git itself and compares.
    #[test]
    fn urls_match_git_remote_get_url() {
        use crate::fixture::{Fixture, git};
        let fx = Fixture::new();
        let repo = fx.local_repo("urls");
        for (key, value) in [
            ("url./first/.insteadOf", "https://host/"),
            ("url./second/.insteadOf", "https://host/"),
            ("url./push-first/.pushInsteadOf", "https://host/"),
            ("url./push-second/.pushInsteadOf", "https://host/"),
            ("url./longer/.pushInsteadOf", "https://host/b"),
            ("remote.a.url", "https://host/a.git"),
            ("remote.b.url", "https://host/b.git"),
            ("remote.c.url", "https://host/c.git"),
            ("remote.c.pushurl", "https://host/c-push.git"),
        ] {
            git(&repo, &["config", "--add", key, value]);
        }
        let config = RepoConfig::read(&Git::detect().unwrap(), &repo).unwrap();
        for remote in config.remotes() {
            let urls = |push: bool| -> Vec<String> {
                let mut args = vec!["remote", "get-url", "--all"];
                if push {
                    args.push("--push");
                }
                args.push(&remote.name);
                git(&repo, &args).lines().map(String::from).collect()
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
