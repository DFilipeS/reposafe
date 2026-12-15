use std::io::{IsTerminal, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anstyle::{AnsiColor, Style};
use clap::Parser;
use reposafe_core::{
    Git, Level, NetworkOptions, RepoReport, ScanEvent, ScanOptions, ScanTally, Settings, WalkError,
    apply_acknowledgements, settings,
};
use serde_json::json;
use tracing_subscriber::EnvFilter;

const SCHEMA_VERSION: u32 = 1;

const EXIT_SAFE: u8 = 0;
const EXIT_AT_RISK: u8 = 1;
const EXIT_NOT_VERIFIED: u8 = 2;
const EXIT_ERROR: u8 = 3;

/// Find Git repositories holding work that exists only on this disk.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// Folders to scan for repositories [default: `roots` in the config file]
    #[arg(value_name = "ROOT")]
    roots: Vec<PathBuf>,

    /// Read settings from this file instead of the one in the OS config folder
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// List safe repos too
    #[arg(long)]
    all: bool,

    /// Print a JSON report instead of text
    #[arg(long)]
    json: bool,

    /// Descend into other filesystems mounted below a root
    #[arg(long)]
    cross_filesystems: bool,

    /// Treat ignored files matching this .gitignore-style pattern as rebuildable, on top of the
    /// built-in list (node_modules, target, dist, *.pyc, ...). Repeat for several patterns
    #[arg(long, value_name = "PATTERN")]
    rebuildable: Vec<String>,

    /// Don't ask servers what they have; everything that depends on them is then not verified
    #[arg(long)]
    offline: bool,

    /// Seconds to wait for each server [default: 15, or `network.timeout_secs` in the config]
    #[arg(long, value_name = "SECS")]
    network_timeout: Option<f64>,

    /// Servers to ask at once on the same host [default: 4, or `network.per_host_limit`]
    #[arg(long, value_name = "N")]
    per_host_limit: Option<NonZeroUsize>,

    /// Repos to check at once [default: one per CPU]
    #[arg(short, long, value_name = "N")]
    jobs: Option<NonZeroUsize>,

    /// Log debug output to stderr (-vv for trace). REPOSAFE_LOG sets filters instead.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(if err.use_stderr() { EXIT_ERROR } else { 0 });
        }
    };
    init_logging(cli.verbose);
    match run(&cli) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

fn init_logging(verbose: u8) {
    let filter = match std::env::var("REPOSAFE_LOG") {
        Ok(filter) => EnvFilter::new(filter),
        Err(_) => EnvFilter::new(match verbose {
            0 => "error",
            1 => "reposafe=debug,reposafe_core=debug",
            _ => "reposafe=trace,reposafe_core=trace",
        }),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
        .init();
}

struct Outcome {
    reports: Vec<RepoReport>,
    walk_errors: Vec<WalkError>,
    /// Folders `[walk] skip` kept the walk out of, sorted.
    skipped: Vec<PathBuf>,
    warnings: Vec<String>,
    elapsed: Duration,
    /// Repos the scan found but never checked, which only a bug in the scan can cause.
    unchecked: Vec<PathBuf>,
}

fn run(cli: &Cli) -> Result<u8, String> {
    let git = Git::detect().map_err(|e| e.to_string())?;
    tracing::debug!(version = %git.version(), "found git");

    let settings = Settings::load(cli.config.as_deref()).map_err(|e| e.to_string())?;
    let given = if cli.roots.is_empty() {
        &settings.roots
    } else {
        &cli.roots
    };
    if given.is_empty() {
        let hint = match (&settings.file, settings::default_path()) {
            (Some(file), _) => format!("or set `roots` in {}", file.display()),
            (None, Some(file)) => format!("or set `roots` in {}", file.display()),
            (None, None) => String::new(),
        };
        return Err(format!(
            "no folders to scan: pass one or more folders {hint}"
        ));
    }

    let mut roots = Vec::new();
    for root in given {
        let path =
            dunce::canonicalize(root).map_err(|e| format!("can't scan {}: {e}", root.display()))?;
        if !path.is_dir() {
            return Err(format!("{} is not a folder", root.display()));
        }
        roots.push(path);
    }

    let options = ScanOptions {
        roots: roots.clone(),
        walk: reposafe_core::WalkOptions {
            cross_filesystems: cli.cross_filesystems,
            ..settings.walk_options()
        },
        workers: cli.jobs.map_or(0, NonZeroUsize::get),
        ignored_files: settings
            .ignored_files_options()
            .extend_rebuildable(cli.rebuildable.iter().cloned()),

        network: network_options(cli, &settings)?,
    };
    let mut outcome = collect(reposafe_core::scan(git.clone(), options));
    if let Some(message) = unfinished(&outcome) {
        return Err(message);
    }
    let file = settings.file.as_deref().map(|f| f.display().to_string());
    for entry in apply_acknowledgements(&mut outcome.reports, &settings.acknowledge) {
        let warning = format!(
            "{}acknowledge entry for {} matches no scanned repo",
            file.as_ref().map_or(String::new(), |f| format!("{f}: ")),
            entry.path.display()
        );
        eprintln!("warning: {warning}");
        outcome.warnings.push(warning);
    }
    let code = exit_code(&outcome);

    if cli.json {
        print_json(
            &git,
            &roots,
            settings.file.as_deref(),
            cli.offline,
            &outcome,
            code,
        );
    } else {
        print_text(cli.all, &outcome).map_err(|e| e.to_string())?;
    }
    Ok(code)
}

/// The config file's `[network]` settings, overridden by flags.
fn network_options(cli: &Cli, settings: &Settings) -> Result<NetworkOptions, String> {
    let mut options = settings.network_options();
    options.offline = cli.offline;
    if let Some(secs) = cli.network_timeout {
        options.timeout = Duration::try_from_secs_f64(secs)
            .ok()
            .filter(|t| !t.is_zero())
            .ok_or("--network-timeout must be a positive number of seconds")?;
    }
    if let Some(limit) = cli.per_host_limit {
        options.per_host_limit = limit.get();
    }
    if options.timeout > NetworkOptions::MAX_TIMEOUT {
        return Err(format!(
            "a network timeout of {}s is longer than the limit of {}s",
            options.timeout.as_secs(),
            NetworkOptions::MAX_TIMEOUT.as_secs()
        ));
    }
    Ok(options)
}

fn collect(events: crossbeam_channel::Receiver<ScanEvent>) -> Outcome {
    let start = Instant::now();
    let mut progress = Progress::new();
    let mut reports = Vec::new();
    let mut walk_errors = Vec::new();
    let mut skipped = Vec::new();
    let mut tally = ScanTally::default();
    for event in events {
        tally.record(&event);
        match event {
            ScanEvent::Found(_) => progress.found += 1,
            ScanEvent::Checked(report) => {
                progress.checked += 1;
                reports.push(report);
            }
            ScanEvent::WalkError(error) => walk_errors.push(error),
            ScanEvent::Skipped(path) => skipped.push(path),
        }
        progress.draw(false);
    }
    progress.clear();
    reports.sort_by(|a, b| a.path.cmp(&b.path));
    walk_errors.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort();
    skipped.dedup();
    Outcome {
        reports,
        walk_errors,
        skipped,
        warnings: Vec::new(),
        elapsed: start.elapsed(),
        unchecked: tally.unchecked(),
    }
}

/// Why the scan can't be trusted when it ended without checking every repo it found.
fn unfinished(outcome: &Outcome) -> Option<String> {
    if outcome.unchecked.is_empty() {
        return None;
    }
    let names: Vec<String> = outcome
        .unchecked
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    tracing::error!(?names, "scan ended without checking every repo");
    Some(format!(
        "the scan ended before checking {} of the repos it found, so it can't tell whether they are safe: {}",
        names.len(),
        names.join(", ")
    ))
}

/// A live count on stderr, shown only when stderr is a terminal.
struct Progress {
    enabled: bool,
    found: usize,
    checked: usize,
    last: Option<Instant>,
}

impl Progress {
    fn new() -> Self {
        Self {
            enabled: std::io::stderr().is_terminal(),
            found: 0,
            checked: 0,
            last: None,
        }
    }

    fn draw(&mut self, force: bool) {
        if !self.enabled || (!force && self.last.is_some_and(|t| t.elapsed().as_millis() < 100)) {
            return;
        }
        self.last = Some(Instant::now());
        eprint!(
            "\r\x1b[2KScanning: {} repos found, {} checked",
            self.found, self.checked
        );
    }

    fn clear(&self) {
        if self.enabled && self.last.is_some() {
            eprint!("\r\x1b[2K");
        }
    }
}

fn exit_code(outcome: &Outcome) -> u8 {
    if !outcome.unchecked.is_empty() {
        return EXIT_ERROR;
    }
    let worst = outcome.reports.iter().map(|r| r.verdict).max();
    if worst == Some(Level::AtRisk) {
        EXIT_AT_RISK
    } else if worst == Some(Level::NotVerified) || !outcome.walk_errors.is_empty() {
        EXIT_NOT_VERIFIED
    } else {
        EXIT_SAFE
    }
}

fn style(level: Level) -> Style {
    let color = match level {
        Level::AtRisk => AnsiColor::Red,
        Level::NotVerified => AnsiColor::Yellow,
        Level::Review => AnsiColor::Cyan,
        Level::Acknowledged => AnsiColor::BrightBlack,
        Level::Safe => AnsiColor::Green,
    };
    Style::new().fg_color(Some(color.into()))
}

fn print_text(all: bool, outcome: &Outcome) -> std::io::Result<()> {
    let mut out = anstream::stdout().lock();
    let bold = Style::new().bold();
    let dim = Style::new().dimmed();
    for report in &outcome.reports {
        if report.verdict == Level::Safe && !all {
            continue;
        }
        let s = style(report.verdict);
        write!(out, "{bold}{}{bold:#}", report.path.display())?;
        if let Some(branch) = &report.branch {
            write!(out, " ({branch})")?;
        }
        writeln!(out, ": {s}{}{s:#}", report.verdict)?;
        let width = report
            .findings
            .iter()
            .map(|f| f.kind.as_str().len())
            .max()
            .unwrap_or(0)
            .max(12);
        for finding in &report.findings {
            let s = style(finding.effective_level());
            let mut lines = finding.message.lines();
            write!(
                out,
                "  {s}{:<12}{s:#} {:<width$} {}",
                finding.effective_level().label(),
                finding.kind.as_str(),
                lines.next().unwrap_or_default()
            )?;
            if let Some(evidence) = &finding.evidence {
                write!(out, "  {dim}$ {evidence}{dim:#}")?;
            }
            writeln!(out)?;
            for line in lines {
                writeln!(out, "  {:<12} {:<width$} {line}", "", "")?;
            }
            if let Some(reason) = &finding.acknowledged {
                writeln!(out, "  {:<12} {:<width$} acknowledged: {reason}", "", "")?;
            }
        }
    }
    for error in &outcome.walk_errors {
        let s = style(Level::NotVerified);
        writeln!(out, "{s}couldn't read{s:#} {}", error.message)?;
    }
    for path in &outcome.skipped {
        writeln!(out, "{dim}skipped by config{dim:#} {}", path.display())?;
    }

    let count = |level| {
        outcome
            .reports
            .iter()
            .filter(|r| r.verdict == level)
            .count()
    };
    let n = outcome.reports.len();
    write!(
        out,
        "{bold}Scanned {n} {} in {:.1}s:{bold:#} ",
        if n == 1 { "repo" } else { "repos" },
        outcome.elapsed.as_secs_f64()
    )?;
    let parts: Vec<String> = Level::ALL_WORST_FIRST
        .iter()
        .map(|&level| {
            let s = style(level);
            format!("{s}{} {}{s:#}", count(level), level.label())
        })
        .collect();
    write!(out, "{}", parts.join(", "))?;
    if !outcome.walk_errors.is_empty() {
        let e = outcome.walk_errors.len();
        write!(
            out,
            "; {e} {} couldn't be read",
            if e == 1 { "folder" } else { "folders" }
        )?;
    }
    if !outcome.skipped.is_empty() {
        let n = outcome.skipped.len();
        write!(
            out,
            "; {n} {} skipped by config",
            if n == 1 { "folder" } else { "folders" }
        )?;
    }
    writeln!(out)
}

fn print_json(
    git: &Git,
    roots: &[PathBuf],
    config_file: Option<&std::path::Path>,
    offline: bool,
    outcome: &Outcome,
    code: u8,
) {
    let count = |level| {
        outcome
            .reports
            .iter()
            .filter(|r| r.verdict == level)
            .count()
    };
    let report = json!({
        "schemaVersion": SCHEMA_VERSION,
        "gitVersion": git.version().to_string(),
        "roots": roots.iter().map(|r| r.to_string_lossy()).collect::<Vec<_>>(),
        "configFile": config_file.map(|f| f.to_string_lossy()),
        "warnings": outcome.warnings,
        "offline": offline,
        "summary": {
            "repos": outcome.reports.len(),
            "atRisk": count(Level::AtRisk),
            "notVerified": count(Level::NotVerified),
            "review": count(Level::Review),
            "acknowledged": count(Level::Acknowledged),
            "safe": count(Level::Safe),
            "walkErrors": outcome.walk_errors.len(),
            "skippedFolders": outcome.skipped.len(),
        },
        "exitCode": code,
        "repos": outcome.reports,
        "walkErrors": outcome.walk_errors,
        "skippedFolders": outcome.skipped.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "stats": {
            "elapsedMs": outcome.elapsed.as_millis() as u64,
            "gitCalls": git.calls(),
        },
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("report serializes")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use reposafe_core::{RepoKind, RepoLocation};

    fn location(name: &str) -> RepoLocation {
        RepoLocation {
            path: PathBuf::from(name),
            kind: RepoKind::WorkTree,
        }
    }

    #[test]
    fn a_scan_that_checks_fewer_repos_than_it_found_is_an_error() {
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(ScanEvent::Found(location("a"))).unwrap();
        tx.send(ScanEvent::Found(location("b"))).unwrap();
        tx.send(ScanEvent::Checked(RepoReport::new(
            location("a"),
            None,
            vec![],
        )))
        .unwrap();
        drop(tx);
        let outcome = collect(rx);
        assert_eq!(exit_code(&outcome), EXIT_ERROR);
        let message = unfinished(&outcome).unwrap();
        assert!(
            message.contains("1 of the repos") && message.ends_with(": b"),
            "{message}"
        );
    }
}
