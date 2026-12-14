//! Opens a repo folder in the file manager or a terminal.
//!
//! Repo paths can hold any bytes, so a path only ever travels as one process argument or as the
//! working directory, never inside a shell command. Programs are looked up on `PATH` here,
//! skipping relative entries, so a program planted in the repo can't be started instead.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A program to start, with its arguments and working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub dir: Option<PathBuf>,
    /// Windows only: give the program its own console window.
    pub new_console: bool,
}

impl Launch {
    fn new(program: PathBuf) -> Self {
        Self {
            program,
            args: Vec::new(),
            dir: None,
            new_console: false,
        }
    }

    fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    fn dir(mut self, dir: &Path) -> Self {
        self.dir = Some(dir.to_path_buf());
        self
    }
}

/// The parts of the environment that decide which programs open things.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub path: Option<OsString>,
    /// `$TERMINAL`, used on Linux.
    pub terminal: Option<OsString>,
    /// `%ComSpec%`, used on Windows.
    pub comspec: Option<OsString>,
}

impl Env {
    pub fn current() -> Self {
        Self {
            path: std::env::var_os("PATH"),
            terminal: std::env::var_os("TERMINAL").filter(|t| !t.is_empty()),
            comspec: std::env::var_os("ComSpec").filter(|t| !t.is_empty()),
        }
    }

    /// The absolute path of `name`: itself if absolute, else the first match in an absolute
    /// `PATH` entry. A relative name with a folder in it is refused.
    pub fn find(&self, name: &OsStr) -> Option<PathBuf> {
        let name = Path::new(name);
        if name.is_absolute() {
            return exists(name).then(|| name.to_path_buf());
        }
        if name.components().count() != 1 {
            return None;
        }
        let path = self.path.as_ref()?;
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .flat_map(|dir| {
                let plain = dir.join(name);
                let exe = (cfg!(windows) && name.extension().is_none())
                    .then(|| dir.join(name).with_extension("exe"));
                std::iter::once(plain).chain(exe)
            })
            .find(|candidate| exists(candidate))
    }
}

fn exists(path: &Path) -> bool {
    // Windows Terminal is an app execution alias, which can be started but not followed.
    fs::metadata(path).is_ok_and(|m| m.is_file())
        || (cfg!(windows) && fs::symlink_metadata(path).is_ok())
}

fn check_folder(folder: &Path) -> Result<(), String> {
    if !folder.is_absolute() {
        Err(format!("{} isn't an absolute path", folder.display()))
    } else if folder.is_dir() {
        Ok(())
    } else {
        Err(format!("{} is no longer a folder", folder.display()))
    }
}

/// How to show `folder` in the OS file manager.
pub fn open_folder(folder: &Path, env: &Env) -> Result<Launch, String> {
    check_folder(folder)?;
    let (name, args): (&str, Vec<OsString>) = if cfg!(target_os = "macos") {
        // `-R` reveals the folder in Finder. Plain `open` would run a bundle such as `x.app`.
        ("open", vec!["-R".into(), folder.into()])
    } else if cfg!(windows) {
        // Explorer splits its command line on commas, so pass the folder as its working
        // directory instead.
        ("explorer.exe", vec![".".into()])
    } else {
        ("xdg-open", vec![folder.into()])
    };
    let program = env
        .find(OsStr::new(name))
        .ok_or_else(|| format!("Can't open the folder: `{name}` wasn't found"))?;
    let mut launch = Launch::new(program);
    launch.args = args;
    if cfg!(windows) {
        launch = launch.dir(folder);
    }
    Ok(launch)
}

/// The terminals to try, best first, and a note to show the user when a setting was ignored.
#[derive(Debug)]
pub struct Terminals {
    pub launches: Vec<Launch>,
    pub note: Option<String>,
}

/// The terminals to try for `folder`, best first: Terminal on macOS, Windows Terminal then the
/// command prompt on Windows, `$TERMINAL` then `x-terminal-emulator` elsewhere.
pub fn terminals(folder: &Path, env: &Env) -> Result<Terminals, String> {
    check_folder(folder)?;
    let mut found = Vec::new();
    let mut note = None;
    if cfg!(target_os = "macos") {
        if let Some(open) = env.find(OsStr::new("open")) {
            found.push(Launch::new(open).arg("-a").arg("Terminal").arg(folder));
        }
    } else if cfg!(windows) {
        if let Some(wt) = env.find(OsStr::new("wt.exe")) {
            // `-d .` rather than the path: Windows Terminal treats `;` in its arguments as a
            // separator between commands.
            found.push(Launch::new(wt).arg("-d").arg(".").dir(folder));
        }
        let cmd = env
            .comspec
            .as_deref()
            .and_then(|c| env.find(c))
            .or_else(|| env.find(OsStr::new("cmd.exe")));
        if let Some(cmd) = cmd {
            let mut launch = Launch::new(cmd).dir(folder);
            launch.new_console = true;
            found.push(launch);
        }
    } else {
        let mut missing = None;
        if let Some(name) = &env.terminal {
            match env.find(name) {
                Some(program) => found.push(Launch::new(program).dir(folder)),
                None => {
                    tracing::warn!(?name, "$TERMINAL not found");
                    missing = Some(format!(
                        "$TERMINAL `{}` wasn't found",
                        name.to_string_lossy()
                    ));
                }
            }
        }
        if let Some(program) = env.find(OsStr::new("x-terminal-emulator")) {
            found.push(Launch::new(program).dir(folder));
        }
        if let Some(missing) = missing {
            if found.is_empty() {
                return Err(format!("{missing}. {}", no_terminal()));
            }
            note = Some(format!("{missing}; using x-terminal-emulator"));
        }
    }
    if found.is_empty() {
        return Err(no_terminal());
    }
    Ok(Terminals {
        launches: found,
        note,
    })
}

fn no_terminal() -> String {
    if cfg!(target_os = "macos") {
        "No terminal found: `open` is missing".into()
    } else if cfg!(windows) {
        "No terminal found: neither Windows Terminal (wt.exe) nor cmd.exe is installed".into()
    } else {
        "No terminal found. Set $TERMINAL to your terminal program, or install one that \
         provides x-terminal-emulator."
            .into()
    }
}

/// Starts the first launch that runs, without waiting for it.
pub fn spawn_first(launches: &[Launch]) -> Result<(), String> {
    let mut last = None;
    for launch in launches {
        match spawn(launch) {
            Ok(()) => return Ok(()),
            Err(err) => {
                tracing::warn!(program = %launch.program.display(), %err, "couldn't start");
                last = Some(format!(
                    "Couldn't start {}: {err}",
                    launch.program.display()
                ));
            }
        }
    }
    Err(last.unwrap_or_else(no_terminal))
}

pub fn spawn(launch: &Launch) -> io::Result<()> {
    let mut command = Command::new(&launch.program);
    command
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = &launch.dir {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    if launch.new_console {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    let mut child = command.spawn()?;
    // Reap it in the background so it doesn't linger as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder with the awkward characters a repo path can have.
    fn awkward_folder(base: &Path) -> PathBuf {
        let name = if cfg!(windows) {
            "a b & c; d, e 'f'"
        } else {
            "a b & \"c\" $(d) `e`\nf; g"
        };
        let folder = base.join(name);
        fs::create_dir(&folder).unwrap();
        folder
    }

    fn fake_program(dir: &Path, name: &str) -> PathBuf {
        let name = if cfg!(windows) && Path::new(name).extension().is_none() {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        let path = dir.join(name);
        fs::write(&path, "").unwrap();
        path
    }

    fn env_with(dirs: &[&Path]) -> Env {
        Env {
            path: Some(std::env::join_paths(dirs).unwrap()),
            ..Env::default()
        }
    }

    #[test]
    fn programs_in_relative_path_entries_are_never_used() {
        let base = tempfile::tempdir().unwrap();
        let bin = base.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let repo = base.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fake_program(&repo, "tool");
        let relative = Path::new("repo");
        let env = env_with(&[relative, Path::new(""), Path::new(".")]);
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(base.path()).unwrap();
        let found = env.find(OsStr::new("tool"));
        std::env::set_current_dir(cwd).unwrap();
        assert_eq!(found, None);
        assert_eq!(env.find(OsStr::new("repo/tool")), None);

        let real = fake_program(&bin, "tool");
        let env = env_with(&[relative, &bin]);
        assert_eq!(env.find(OsStr::new("tool")), Some(real));
    }

    #[test]
    fn the_folder_travels_whole_as_an_argument_or_working_directory() {
        let base = tempfile::tempdir().unwrap();
        let folder = awkward_folder(base.path());
        let bin = base.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for name in ["open", "explorer.exe", "xdg-open", "wt.exe", "cmd.exe"] {
            fake_program(&bin, name);
        }
        let mut env = env_with(&[&bin]);
        env.terminal = Some(fake_program(&bin, "my-term").into());

        let open = open_folder(&folder, &env).unwrap();
        let mut launches = terminals(&folder, &env).unwrap().launches;
        launches.push(open);
        for launch in &launches {
            assert!(launch.program.is_absolute(), "{launch:?}");
            let whole_arg = launch.args.iter().any(|a| Path::new(a) == folder);
            let as_dir = launch.dir.as_deref() == Some(folder.as_path());
            assert!(whole_arg || as_dir, "{launch:?}");
            for arg in &launch.args {
                assert!(
                    Path::new(arg) == folder || !arg.to_string_lossy().contains("a b"),
                    "the folder is split or embedded in {arg:?}"
                );
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_prefers_terminal_then_x_terminal_emulator() {
        let base = tempfile::tempdir().unwrap();
        let folder = awkward_folder(base.path());
        let bin = base.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let fallback = fake_program(&bin, "x-terminal-emulator");
        let mine = fake_program(&bin, "kitty");
        let mut env = env_with(&[&bin]);
        env.terminal = Some("kitty".into());
        let programs: Vec<_> = terminals(&folder, &env)
            .unwrap()
            .launches
            .into_iter()
            .map(|l| (l.program, l.args.len(), l.dir))
            .collect();
        let dir = Some(folder.clone());
        assert_eq!(
            programs,
            [(mine, 0, dir.clone()), (fallback.clone(), 0, dir.clone())]
        );

        env.terminal = Some("missing-term".into());
        assert_eq!(
            terminals(&folder, &env).unwrap().launches[0].program,
            fallback
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefers_windows_terminal_then_cmd() {
        let base = tempfile::tempdir().unwrap();
        let folder = awkward_folder(base.path());
        let bin = base.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let cmd = fake_program(&bin, "cmd.exe");
        let mut env = env_with(&[&bin]);
        assert_eq!(terminals(&folder, &env).unwrap().launches[0].program, cmd);
        let wt = fake_program(&bin, "wt.exe");
        let launches = terminals(&folder, &env).unwrap().launches;
        assert_eq!(launches[0].program, wt);
        assert_eq!(launches[0].args, ["-d", "."]);
        assert!(launches[1].new_console);
        env.comspec = Some(cmd.clone().into());
        assert_eq!(terminals(&folder, &env).unwrap().launches[1].program, cmd);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reveals_the_folder_so_a_bundle_never_runs() {
        let base = tempfile::tempdir().unwrap();
        let app = base.path().join("x.app");
        fs::create_dir(&app).unwrap();
        let launch = open_folder(&app, &Env::current()).unwrap();
        assert_eq!(launch.args, [OsString::from("-R"), app.into_os_string()]);
    }

    #[test]
    fn relative_paths_are_refused() {
        let env = Env::current();
        for path in [".", "src", "-x"] {
            let path = Path::new(path);
            let err = open_folder(path, &env).unwrap_err();
            assert!(err.contains("absolute"), "{err}");
            assert!(terminals(path, &env).unwrap_err().contains("absolute"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_missing_terminal_setting_is_reported_with_the_fallback() {
        let base = tempfile::tempdir().unwrap();
        let bin = base.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fake_program(&bin, "x-terminal-emulator");
        let mut env = env_with(&[&bin]);
        env.terminal = Some("kitty --single-instance".into());
        let found = terminals(base.path(), &env).unwrap();
        assert_eq!(found.launches.len(), 1);
        assert_eq!(
            found.note.as_deref(),
            Some("$TERMINAL `kitty --single-instance` wasn't found; using x-terminal-emulator")
        );

        let empty = env_with(&[base.path()]);
        let env = Env {
            terminal: Some("kitty --single-instance".into()),
            ..empty
        };
        let err = terminals(base.path(), &env).unwrap_err();
        assert!(
            err.contains("$TERMINAL `kitty --single-instance` wasn't found"),
            "{err}"
        );
    }

    #[test]
    fn no_terminal_is_a_clear_error() {
        let base = tempfile::tempdir().unwrap();
        let env = env_with(&[base.path()]);
        let err = terminals(base.path(), &env).unwrap_err();
        assert!(err.starts_with("No terminal found"), "{err}");
    }

    #[test]
    fn a_folder_that_is_gone_is_an_error() {
        let base = tempfile::tempdir().unwrap();
        let gone = base.path().join("gone");
        let err = open_folder(&gone, &Env::current()).unwrap_err();
        assert!(err.contains("no longer a folder"), "{err}");
        assert!(terminals(&gone, &Env::current()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn spawning_passes_the_folder_through_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let folder = awkward_folder(base.path());
        let out = base.path().join("out");
        let script = base.path().join("record");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\npwd > '{0}.dir'\nprintf '%s' \"$1\" > '{0}.arg'\n",
                out.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let launch = Launch::new(script).arg(&folder).dir(&folder);
        spawn_first(&[launch]).unwrap();
        let arg_file = out.with_extension("arg");
        for _ in 0..100 {
            if arg_file.exists() && out.with_extension("dir").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        let canonical = fs::canonicalize(&folder).unwrap();
        assert_eq!(
            fs::read(&arg_file).unwrap(),
            folder.as_os_str().as_encoded_bytes()
        );
        let pwd = fs::read_to_string(out.with_extension("dir")).unwrap();
        assert_eq!(Path::new(pwd.strip_suffix('\n').unwrap()), canonical);
    }
}
