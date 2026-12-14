//! The user's reposafe settings, read from `config.toml`.
//!
//! There is no per-repo config on purpose: a repo must never change how reposafe judges it.

use std::ffi::OsString;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::{env, fs};

use toml_edit::{Document, Item, Table, TableLike};

use crate::acknowledge::Acknowledgement;
use crate::ignored::IgnoredFilesOptions;
use crate::model::FindingKind;
use crate::network::NetworkOptions;
use crate::walk::WalkOptions;

/// A setting is wrong or the file can't be read or written.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("can't read {}: {source}", file.display())]
    Read { file: PathBuf, source: io::Error },
    #[error("can't write {}: {source}", file.display())]
    Write { file: PathBuf, source: io::Error },
    #[error("{}:{line}: {message}", file.display())]
    Invalid {
        file: PathBuf,
        line: usize,
        /// The dotted setting name, such as `network.timeout_secs`, when the problem is in one.
        key: Option<String>,
        message: String,
    },
}

/// Settings from `config.toml`, with the built-in defaults where the file says nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// The file these settings came from, or `None` when there was no file.
    pub file: Option<PathBuf>,
    /// Folders to scan when none are given on the command line.
    pub roots: Vec<PathBuf>,
    pub walk: WalkSettings,
    pub ignored_files: IgnoredFilesSettings,
    pub network: NetworkSettings,
    pub acknowledge: Vec<Acknowledgement>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkSettings {
    /// Folder names to skip, in addition to the built-in ones unless `replace` is set.
    pub skip: Vec<String>,
    pub replace: bool,
}

/// Not read by any check yet: stage 3 uses it for the rebuildable-artifact list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoredFilesSettings {
    /// Glob patterns for rebuildable files, in addition to the built-in list unless `replace`
    /// is set.
    pub rebuildable: Vec<String>,
    pub replace: bool,
}

/// How reposafe talks to servers with `git ls-remote`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkSettings {
    pub timeout_secs: u64,
    pub per_host_limit: usize,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            timeout_secs: 15,
            per_host_limit: 4,
        }
    }
}

impl Settings {
    /// Reads `explicit`, which must exist, or else the default file if there is one.
    pub fn load(explicit: Option<&Path>) -> Result<Self, SettingsError> {
        let (file, required) = match explicit {
            Some(file) => (file.to_path_buf(), true),
            None => match default_path() {
                Some(file) => (file, false),
                None => {
                    tracing::debug!("no config folder known, using defaults");
                    return Ok(Self::default());
                }
            },
        };
        let source = match fs::read_to_string(&file) {
            Ok(source) => source,
            Err(err) if !required && err.kind() == io::ErrorKind::NotFound => {
                tracing::debug!(file = %file.display(), "no config file, using defaults");
                return Ok(Self::default());
            }
            Err(source) => return Err(SettingsError::Read { file, source }),
        };
        tracing::debug!(file = %file.display(), "reading config file");
        Self::parse(&source, &file, env::home_dir().as_deref())
    }

    /// Parses `source`, which was read from `file`. `home` expands a leading `~` in paths.
    pub fn parse(source: &str, file: &Path, home: Option<&Path>) -> Result<Self, SettingsError> {
        let source = source.strip_prefix('\u{feff}').unwrap_or(source);
        let ctx = Ctx { source, file, home };
        let doc = Document::parse(source).map_err(|e| ctx.invalid(e.span(), None, e.message()))?;
        let root = doc.as_table();
        ctx.check_keys(
            root,
            "",
            &["roots", "walk", "ignored_files", "network", "acknowledge"],
        )?;
        let mut settings = Settings {
            file: Some(file.to_path_buf()),
            ..Settings::default()
        };

        if let Some(item) = root.get("roots") {
            for (value, span) in ctx.strings(item, "roots")? {
                settings.roots.push(ctx.path(&value, span, "roots")?);
            }
        }

        if let Some(table) = ctx.section(root, "walk", &["skip", "replace"])? {
            if let Some(item) = table.get("skip") {
                for (name, span) in ctx.strings(item, "walk.skip")? {
                    if name.is_empty() || name.contains(['/', '\\']) {
                        return Err(ctx.invalid(
                            span,
                            Some("walk.skip"),
                            format!("`walk.skip` takes folder names, not paths: `{name}`"),
                        ));
                    }
                    settings.walk.skip.push(name);
                }
            }
            settings.walk.replace = ctx.flag(table, "walk.replace")?;
        }

        if let Some(table) = ctx.section(root, "ignored_files", &["rebuildable", "replace"])? {
            if let Some(item) = table.get("rebuildable") {
                for (pattern, span) in ctx.strings(item, "ignored_files.rebuildable")? {
                    if pattern.trim().is_empty() {
                        return Err(ctx.invalid(
                            span,
                            Some("ignored_files.rebuildable"),
                            "`ignored_files.rebuildable` has an empty pattern",
                        ));
                    }
                    settings.ignored_files.rebuildable.push(pattern);
                }
            }
            settings.ignored_files.replace = ctx.flag(table, "ignored_files.replace")?;
        }

        if let Some(table) = ctx.section(root, "network", &["timeout_secs", "per_host_limit"])? {
            if let Some(n) = ctx.positive(table, "network.timeout_secs")? {
                settings.network.timeout_secs = n;
            }
            if let Some(n) = ctx.positive(table, "network.per_host_limit")? {
                settings.network.per_host_limit = usize::try_from(n).unwrap_or(usize::MAX);
            }
        }

        if let Some(item) = root.get("acknowledge") {
            let Some(tables) = item.as_array_of_tables() else {
                return Err(ctx.bad_value(item, "acknowledge", "a list of [[acknowledge]] tables"));
            };
            for (index, table) in tables.iter().enumerate() {
                settings
                    .acknowledge
                    .push(ctx.acknowledgement(table, index)?);
            }
        }
        Ok(settings)
    }

    /// The walk options with the built-in skip names extended, or replaced, by `[walk]`.
    pub fn walk_options(&self) -> WalkOptions {
        let mut options = WalkOptions::default();
        let names = self.walk.skip.iter().map(OsString::from);
        if self.walk.replace {
            options.skip_names = names.collect();
        } else {
            options.skip_names.extend(names);
        }
        options
    }

    /// The network options from `[network]`, online by default.
    pub fn network_options(&self) -> NetworkOptions {
        NetworkOptions {
            timeout: std::time::Duration::from_secs(self.network.timeout_secs),
            per_host_limit: self.network.per_host_limit,
            ..NetworkOptions::default()
        }
    }

    /// The ignored-files options with the built-in rebuildable list extended, or replaced, by
    /// `[ignored_files]`.
    pub fn ignored_files_options(&self) -> IgnoredFilesOptions {
        let patterns = self.ignored_files.rebuildable.iter().cloned();
        if self.ignored_files.replace {
            IgnoredFilesOptions::default().replace_rebuildable(patterns)
        } else {
            IgnoredFilesOptions::default().extend_rebuildable(patterns)
        }
    }
}

/// `config.toml` in the OS config folder, if the environment names one: `$XDG_CONFIG_HOME` or
/// `~/.config` on Linux, `~/Library/Application Support` on macOS, `%APPDATA%` on Windows.
pub fn default_path() -> Option<PathBuf> {
    let non_empty = |name| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let dir = if cfg!(windows) {
        non_empty("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env::home_dir()?.join("Library/Application Support")
    } else {
        non_empty("XDG_CONFIG_HOME")
            .filter(|dir| dir.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".config")))?
    };
    Some(dir.join("reposafe").join("config.toml"))
}

/// A string from the file and where it sits.
type Spanned = (String, Option<Range<usize>>);

/// What the parser needs to turn a position in the file into an error.
struct Ctx<'a> {
    source: &'a str,
    file: &'a Path,
    home: Option<&'a Path>,
}

impl Ctx<'_> {
    fn invalid(
        &self,
        span: Option<Range<usize>>,
        key: Option<&str>,
        message: impl Into<String>,
    ) -> SettingsError {
        let at = span.map_or(0, |s| s.start).min(self.source.len());
        let line = 1 + self.source.as_bytes()[..at]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
        SettingsError::Invalid {
            file: self.file.to_path_buf(),
            line,
            key: key.map(String::from),
            message: message.into(),
        }
    }

    fn bad_value(&self, item: &Item, key: &str, expected: &str) -> SettingsError {
        self.invalid(
            item.span(),
            Some(key),
            format!("`{key}` must be {expected}"),
        )
    }

    fn check_keys(
        &self,
        table: &dyn TableLike,
        prefix: &str,
        allowed: &[&str],
    ) -> Result<(), SettingsError> {
        for (name, item) in table.iter() {
            if allowed.contains(&name) {
                continue;
            }
            let full = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}.{name}")
            };
            let span = table
                .get_key_value(name)
                .and_then(|(key, _)| key.span())
                .or_else(|| item.span());
            return Err(self.invalid(
                span,
                Some(&full),
                format!(
                    "unknown setting `{full}` (expected one of: {})",
                    allowed.join(", ")
                ),
            ));
        }
        Ok(())
    }

    fn section<'i>(
        &self,
        root: &'i Table,
        name: &str,
        allowed: &[&str],
    ) -> Result<Option<&'i dyn TableLike>, SettingsError> {
        let Some(item) = root.get(name) else {
            return Ok(None);
        };
        let table = item
            .as_table_like()
            .ok_or_else(|| self.bad_value(item, name, "a table"))?;
        self.check_keys(table, name, allowed)?;
        Ok(Some(table))
    }

    fn strings(&self, item: &Item, key: &str) -> Result<Vec<Spanned>, SettingsError> {
        let array = item
            .as_array()
            .ok_or_else(|| self.bad_value(item, key, "a list of strings"))?;
        array
            .iter()
            .map(|value| match value.as_str() {
                Some(s) => Ok((s.to_string(), value.span())),
                None => Err(self.invalid(
                    value.span(),
                    Some(key),
                    format!("`{key}` must be a list of strings"),
                )),
            })
            .collect()
    }

    /// The `replace` flag of the section named by `key`, such as `walk.replace`.
    fn flag(&self, table: &dyn TableLike, key: &str) -> Result<bool, SettingsError> {
        let name = key.rsplit('.').next().unwrap_or(key);
        match table.get(name) {
            None => Ok(false),
            Some(item) => item
                .as_bool()
                .ok_or_else(|| self.bad_value(item, key, "true or false")),
        }
    }

    fn positive(&self, table: &dyn TableLike, key: &str) -> Result<Option<u64>, SettingsError> {
        let name = key.rsplit('.').next().unwrap_or(key);
        let Some(item) = table.get(name) else {
            return Ok(None);
        };
        match item.as_integer().map(u64::try_from) {
            Some(Ok(n)) if n >= 1 => Ok(Some(n)),
            _ => Err(self.bad_value(item, key, "a whole number of 1 or more")),
        }
    }

    /// Expands a leading `~` to the home folder.
    fn path(
        &self,
        value: &str,
        span: Option<Range<usize>>,
        key: &str,
    ) -> Result<PathBuf, SettingsError> {
        let rest = if value == "~" {
            Some("")
        } else if value.starts_with("~/") || (cfg!(windows) && value.starts_with("~\\")) {
            Some(&value[2..])
        } else {
            None
        };
        let Some(rest) = rest else {
            return Ok(PathBuf::from(value));
        };
        let home = self.home.ok_or_else(|| {
            self.invalid(
                span,
                Some(key),
                format!("can't expand `~` in `{key}`: the home folder is unknown"),
            )
        })?;
        Ok(if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        })
    }

    fn acknowledgement(
        &self,
        table: &Table,
        index: usize,
    ) -> Result<Acknowledgement, SettingsError> {
        let name = |key: &str| format!("acknowledge[{index}].{key}");
        self.check_keys(
            table,
            &format!("acknowledge[{index}]"),
            &["path", "findings", "reason"],
        )?;
        let required = |key: &str| {
            table.get(key).ok_or_else(|| {
                self.invalid(
                    table.span(),
                    Some(&name(key)),
                    format!("`{}` is missing", name(key)),
                )
            })
        };
        let text = |key: &str| -> Result<Spanned, SettingsError> {
            let item = required(key)?;
            let value = item
                .as_str()
                .ok_or_else(|| self.bad_value(item, &name(key), "a string"))?;
            if value.trim().is_empty() {
                return Err(self.invalid(
                    item.span(),
                    Some(&name(key)),
                    format!("`{}` must not be empty", name(key)),
                ));
            }
            Ok((value.to_string(), item.span()))
        };

        let (path, span) = text("path")?;
        let path = self.path(&path, span, &name("path"))?;

        let key = name("findings");
        let item = required("findings")?;
        let listed = self.strings(item, &key)?;
        if listed.is_empty() {
            return Err(self.invalid(
                item.span(),
                Some(&key),
                format!("`{key}` must name at least one finding kind, or \"all\""),
            ));
        }
        let (mut all, mut kinds) = (false, Vec::new());
        for (value, span) in listed {
            if value == "all" {
                all = true;
            } else {
                kinds.push(value.parse::<FindingKind>().map_err(|err| {
                    let valid: Vec<&str> = FindingKind::ALL.iter().map(|k| k.as_str()).collect();
                    self.invalid(
                        span,
                        Some(&key),
                        format!(
                            "`{key}`: {err}; use \"all\" or one of: {}",
                            valid.join(", ")
                        ),
                    )
                })?);
            }
        }

        let (reason, _) = text("reason")?;
        Ok(Acknowledgement {
            path,
            all,
            kinds,
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Result<Settings, SettingsError> {
        Settings::parse(
            source,
            Path::new("config.toml"),
            Some(Path::new("/home/me")),
        )
    }

    fn invalid(source: &str) -> (usize, Option<String>, String) {
        match parse(source) {
            Err(SettingsError::Invalid {
                line, key, message, ..
            }) => (line, key, message),
            other => panic!("expected an Invalid error, got {other:?}"),
        }
    }

    #[test]
    fn empty_file_gives_the_defaults() {
        let s = parse("").unwrap();
        assert_eq!(
            s,
            Settings {
                file: Some("config.toml".into()),
                ..Settings::default()
            }
        );
        assert!(s.roots.is_empty() && s.acknowledge.is_empty());
        assert_eq!((s.network.timeout_secs, s.network.per_host_limit), (15, 4));
    }

    #[test]
    fn plan_example_parses() {
        let s = parse(
            r#"
roots = ["~/code", "~/work"]

[walk]
skip = ["Dropbox"]

[ignored_files]
rebuildable = ["*.egg-info", "vendor/bundle"]

[network]
timeout_secs = 30
per_host_limit = 2

[[acknowledge]]
path = "~/code/review/some-oss-clone"
findings = ["all"]
reason = "Clone for code review only"

[[acknowledge]]
path = "/srv/x"
findings = ["stash", "unreadable"]
reason = "old"
"#,
        )
        .unwrap();
        assert_eq!(
            s.roots,
            [Path::new("/home/me/code"), Path::new("/home/me/work")]
        );
        assert_eq!(s.walk.skip, ["Dropbox"]);
        assert!(!s.walk.replace && !s.ignored_files.replace);
        assert_eq!(s.ignored_files.rebuildable, ["*.egg-info", "vendor/bundle"]);
        assert_eq!((s.network.timeout_secs, s.network.per_host_limit), (30, 2));
        assert_eq!(s.acknowledge.len(), 2);
        let first = &s.acknowledge[0];
        assert_eq!(first.path, Path::new("/home/me/code/review/some-oss-clone"));
        assert!(first.all && first.kinds.is_empty());
        assert_eq!(first.reason, "Clone for code review only");
        let second = &s.acknowledge[1];
        assert!(!second.all);
        assert_eq!(second.kinds, [FindingKind::Stash, FindingKind::Unreadable]);
    }

    #[test]
    fn tilde_expands_only_as_a_leading_home_component() {
        let s = parse(r#"roots = ["~", "~/a", "a/~/b", "~other/x"]"#).unwrap();
        assert_eq!(
            s.roots,
            [
                Path::new("/home/me"),
                Path::new("/home/me/a"),
                Path::new("a/~/b"),
                Path::new("~other/x")
            ]
        );
        let err = Settings::parse(r#"roots = ["~/a"]"#, Path::new("c.toml"), None).unwrap_err();
        assert!(
            err.to_string().contains("roots") && err.to_string().contains("home"),
            "{err}"
        );
    }

    #[test]
    fn unknown_keys_are_reported_with_line_and_key() {
        let (line, key, message) = invalid("roots = []\n\n[walk]\nskip = []\nskpi = []\n");
        assert_eq!((line, key.as_deref()), (5, Some("walk.skpi")));
        assert!(
            message.contains("walk.skpi") && message.contains("skip"),
            "{message}"
        );

        let (line, key, _) = invalid("root = []");
        assert_eq!((line, key.as_deref()), (1, Some("root")));

        let (line, key, _) = invalid("[wlak]\nskip = []");
        assert_eq!((line, key.as_deref()), (1, Some("wlak")));

        let (line, key, _) = invalid(
            "[[acknowledge]]\npath = \"/a\"\nfindings = [\"all\"]\nreason = \"r\"\n\n[[acknowledge]]\npath = \"/b\"\nfindings = [\"all\"]\nreason = \"r\"\nwhy = \"x\"\n",
        );
        assert_eq!((line, key.as_deref()), (10, Some("acknowledge[1].why")));
    }

    #[test]
    fn toml_syntax_errors_carry_the_line() {
        let (line, key, _) = invalid("roots = []\n[walk\n");
        assert_eq!((line, key), (2, None));
    }

    #[test]
    fn wrong_values_name_their_key() {
        let cases = [
            ("roots = \"~/code\"", 1, "roots"),
            ("roots = [1]", 1, "roots"),
            ("[walk]\nskip = [\"a/b\"]", 2, "walk.skip"),
            ("[walk]\nreplace = \"yes\"", 2, "walk.replace"),
            ("[network]\ntimeout_secs = 0", 2, "network.timeout_secs"),
            ("[network]\ntimeout_secs = \"x\"", 2, "network.timeout_secs"),
            (
                "[network]\nper_host_limit = -1",
                2,
                "network.per_host_limit",
            ),
            (
                "[ignored_files]\nrebuildable = [\"\"]",
                2,
                "ignored_files.rebuildable",
            ),
            ("acknowledge = 3", 1, "acknowledge"),
        ];
        for (source, line, key) in cases {
            let (got_line, got_key, _) = invalid(source);
            assert_eq!(
                (got_line, got_key.as_deref()),
                (line, Some(key)),
                "{source}"
            );
        }
    }

    #[test]
    fn acknowledge_entries_need_path_findings_and_a_reason() {
        let entry = |body: &str| format!("[[acknowledge]]\n{body}");
        let cases = [
            (
                entry("findings = [\"all\"]\nreason = \"r\""),
                1,
                "acknowledge[0].path",
            ),
            (
                entry("path = \"/a\"\nreason = \"r\""),
                1,
                "acknowledge[0].findings",
            ),
            (
                entry("path = \"/a\"\nfindings = [\"all\"]"),
                1,
                "acknowledge[0].reason",
            ),
            (
                entry("path = \"/a\"\nfindings = [\"all\"]\nreason = \"  \""),
                4,
                "acknowledge[0].reason",
            ),
            (
                entry("path = \"/a\"\nfindings = []\nreason = \"r\""),
                3,
                "acknowledge[0].findings",
            ),
            (
                entry("path = \"/a\"\nfindings = [\"stsh\"]\nreason = \"r\""),
                3,
                "acknowledge[0].findings",
            ),
            (
                entry("path = \"/a\"\nfindings = \"all\"\nreason = \"r\""),
                3,
                "acknowledge[0].findings",
            ),
        ];
        for (source, line, key) in cases {
            let (got_line, got_key, message) = invalid(&source);
            assert_eq!(
                (got_line, got_key.as_deref()),
                (line, Some(key)),
                "{source}"
            );
            if source.contains("stsh") {
                assert!(message.contains("stsh"), "{message}");
            }
        }
    }

    #[test]
    fn walk_skip_extends_the_built_in_names_unless_replaced() {
        let built_in = WalkOptions::default().skip_names;
        let extended = parse("[walk]\nskip = [\"Dropbox\"]")
            .unwrap()
            .walk_options();
        assert_eq!(extended.skip_names.len(), built_in.len() + 1);
        assert!(built_in.iter().all(|n| extended.skip_names.contains(n)));
        assert!(extended.skip_names.contains(&OsString::from("Dropbox")));

        let replaced = parse("[walk]\nreplace = true\nskip = [\"Dropbox\"]")
            .unwrap()
            .walk_options();
        assert_eq!(replaced.skip_names, [OsString::from("Dropbox")]);
        assert_eq!(replaced.skip_paths, WalkOptions::default().skip_paths);

        assert_eq!(parse("").unwrap().walk_options().skip_names, built_in);
    }

    #[test]
    fn a_byte_order_mark_is_ignored() {
        let s = parse("\u{feff}roots = [\"/a\"]\n").unwrap();
        assert_eq!(s.roots, [Path::new("/a")]);
    }

    #[test]
    fn load_reads_an_explicit_file_and_requires_it_to_exist() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mine.toml");
        assert!(matches!(
            Settings::load(Some(&file)),
            Err(SettingsError::Read { .. })
        ));
        std::fs::write(&file, "[network]\ntimeout_secs = 7\n").unwrap();
        let s = Settings::load(Some(&file)).unwrap();
        assert_eq!(s.network.timeout_secs, 7);
        assert_eq!(s.file.as_deref(), Some(file.as_path()));
    }
}
