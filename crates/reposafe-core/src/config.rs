use std::path::Path;

use crate::git::{Git, GitError};

/// A repo's Git config, read once with `git config --list --show-scope`.
#[derive(Debug, Default)]
pub(crate) struct RepoConfig {
    /// `(scope, key, value)`. Section and variable names are lowercase; subsections keep case.
    entries: Vec<(String, String, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Remote {
    pub name: String,
    /// Fetch and push URLs, after `url.<base>.insteadOf` rewriting, without duplicates.
    pub urls: Vec<String>,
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

    pub fn remotes(&self) -> Vec<Remote> {
        let mut remotes: Vec<Remote> = Vec::new();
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
            let url = self.rewrite_url(value);
            match remotes.iter_mut().find(|r| r.name == name) {
                Some(remote) if remote.urls.contains(&url) => {}
                Some(remote) => remote.urls.push(url),
                None => remotes.push(Remote {
                    name: name.to_string(),
                    urls: vec![url],
                }),
            }
        }
        remotes
    }

    /// Applies the longest matching `url.<base>.insteadOf` prefix, as Git does.
    fn rewrite_url(&self, url: &str) -> String {
        self.entries
            .iter()
            .filter_map(|(_, key, prefix)| {
                let base = key.strip_prefix("url.")?.strip_suffix(".insteadof")?;
                url.starts_with(prefix.as_str()).then_some((base, prefix))
            })
            .max_by_key(|(_, prefix)| prefix.len())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> RepoConfig {
        RepoConfig::parse(text.replace('|', "\0").as_bytes())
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
        assert_eq!(
            c.remotes(),
            vec![
                Remote {
                    name: "Up.Stream".into(),
                    urls: vec!["https://github.com/me/app.git".into()],
                },
                Remote {
                    name: "backup".into(),
                    urls: vec!["/mnt/backup/app.git".into()],
                },
            ]
        );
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
