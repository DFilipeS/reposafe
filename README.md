# reposafe

reposafe finds every Git repository under the folders you give it and tells you, for each one, whether you can wipe or migrate the disk without losing work. It treats a repository as at risk unless it can prove the work exists somewhere else.

It flags:

- staged, unstaged, conflicted and untracked changes, and stashes
- commits on any local branch, tag or `HEAD` that no server has, and unpushed tags
- repositories with no remote, with a remote that is a folder on the same disk, or with a remote that is unreachable
- merges, rebases, cherry-picks and bisects in progress
- files hidden from `git status` with `skip-worktree` or `assume-unchanged`
- ignored files that look valuable (`.env`, local databases, notes) rather than rebuildable (`node_modules`, `target`)

reposafe only reads. It never fetches, pulls, pushes or writes to a repository, and it switches off the programs a repository's own config could start (`core.fsmonitor` and filter drivers) while it scans.

It doesn't fix anything, look in the reflog for work you already discarded, or check Git LFS objects (it marks LFS repositories "not verified").

reposafe ships as a command-line tool (`reposafe`) and as a desktop app (`reposafe-gui`). Both use the same checks.

## Install

Download the files for your system from the [latest release](https://github.com/DFilipeS/reposafe/releases/latest). reposafe needs Git 2.30 or newer on your `PATH`.

| System | Command-line tool | Desktop app |
| --- | --- | --- |
| Windows x64 | `reposafe-<version>-x86_64-pc-windows-msvc.zip` | `reposafe-gui-<version>-x86_64-pc-windows-msvc.setup.exe` |
| macOS, Apple silicon | `reposafe-<version>-aarch64-apple-darwin.tar.gz` | `reposafe-gui-<version>-aarch64-apple-darwin.dmg` |
| Linux x64 | `reposafe-<version>-x86_64-unknown-linux-musl.tar.gz` | `reposafe-gui-<version>-x86_64-unknown-linux-gnu.AppImage` |

The Linux command-line tool is a static binary, so it runs on any x64 distribution. The AppImage needs a graphical desktop with Vulkan and FUSE 2, or you can run it with `--appimage-extract-and-run`.

Each release also has a `SHA256SUMS` file. To check a download, compute its SHA-256 and compare it with the matching line:

```sh
sha256sum reposafe-*.tar.gz        # Linux
shasum -a 256 reposafe-*.tar.gz    # macOS
```

```powershell
Get-FileHash .\reposafe-*.zip      # Windows
```

### Command-line tool

Each archive holds the `reposafe` binary, this README and both licenses.

- **Linux and macOS:** `tar -xzf reposafe-*.tar.gz`, then copy `reposafe` to a folder on your `PATH`, for example `install -m 755 reposafe ~/.local/bin/`.
- **Windows:** unzip the archive and put the folder with `reposafe.exe` on your `PATH`, or run it by its full path.

Check it with `reposafe --version`.

### Desktop app

- **Windows:** run the `.setup.exe`. It installs for the current user and needs no administrator rights.
- **macOS:** open the `.dmg` and drag reposafe to Applications.
- **Linux:** make the file executable and run it: `chmod +x reposafe-gui-*.AppImage && ./reposafe-gui-*.AppImage`.

### Unsigned builds: Gatekeeper and SmartScreen

These builds aren't code-signed or notarized, so Windows and macOS warn you the first time you run them. Check the SHA-256 against `SHA256SUMS` first, then:

- **macOS, desktop app:** open reposafe once and dismiss the warning. Then open System Settings, go to Privacy & Security, scroll to the message about reposafe and choose Open Anyway. On older macOS versions, Control-click the app, choose Open, and confirm. Or remove the quarantine flag in a terminal: `xattr -dr com.apple.quarantine /Applications/reposafe.app`.
- **macOS, command-line tool:** if macOS blocks `reposafe` after you extract it with Archive Utility, run `xattr -d com.apple.quarantine reposafe`. Extracting with `tar` in a terminal doesn't set the flag.
- **Windows, installer or `reposafe.exe`:** when SmartScreen says "Windows protected your PC", choose More info, then Run anyway. If you downloaded the `.zip`, you can instead run `Unblock-File .\reposafe-*.zip` in PowerShell before unzipping.
- **Linux:** nothing blocks it.

## Use

```sh
reposafe ~/code ~/work           # scan these folders
reposafe                         # scan the `roots` from config.toml
reposafe --all ~/code            # list safe repositories too
reposafe --offline ~/code        # don't contact any server
reposafe --json ~/code > report.json
```

The text report lists every repository that isn't safe, sorted by path, with one line per finding and the Git command that shows the evidence. A summary line comes last. Progress goes to stderr, only when stderr is a terminal. Colors appear only on a terminal, and `NO_COLOR` turns them off.

`reposafe --help` lists every option:

| Option | What it does |
| --- | --- |
| `[ROOT]...` | Folders to scan. Without any, reposafe uses `roots` from the config file. |
| `--config <FILE>` | Read settings from this file instead of the one in the OS config folder. |
| `--all` | List safe repositories too. |
| `--json` | Print a JSON report instead of text. |
| `--cross-filesystems` | Descend into other filesystems mounted below a root. |
| `--rebuildable <PATTERN>` | Treat ignored files matching this `.gitignore`-style pattern as rebuildable, on top of the built-in list. Repeat for several patterns. |
| `--offline` | Don't ask servers what they have. Everything that depends on a server is then "not verified". |
| `--network-timeout <SECS>` | Seconds to wait for each server (default 15, at most 86400). |
| `--per-host-limit <N>` | Servers to ask at once on the same host (default 4). |
| `-j, --jobs <N>` | Repositories to check at once (default: one per CPU). |
| `-v, --verbose` | Log debug output to stderr. Use `-vv` for trace output. `REPOSAFE_LOG` sets log filters instead. |
| `-h, --help` | Print help. |
| `-V, --version` | Print the version. |

reposafe starts checking repositories while it is still finding them. It skips folders such as `node_modules`, `target`, `.venv` and system folders, doesn't follow symlinks, and stays on one filesystem unless you pass `--cross-filesystems`. In those built-in folders it still looks for `.git` entries, so a repository inside `node_modules` is found. Folders you list in `[walk] skip` are different: reposafe doesn't look inside them at all, and the report lists each one it left out.

By default, reposafe runs `git ls-remote` once per unique remote URL and compares the server's branches and tags with yours. A commit counts as pushed only when a server has it. Git never prompts: your credential helper and SSH agent still work, but a password prompt fails instead of waiting.

### Verdicts

Each repository gets one verdict, the worst level among its findings.

| Verdict | Meaning |
| --- | --- |
| at risk | Some work exists only on this disk, or Git refused to read the repository. |
| not verified | Nothing is proven at risk, but a check couldn't run: you're offline, a server has commits you don't, or the repository uses Git LFS. |
| review | Ignored files that look valuable. Look at them before you wipe. |
| acknowledged | Every finding is covered by an entry in your config. Still listed. |
| safe | Everything checked and pushed. |

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Nothing is at risk and everything was verified. Repositories marked review or acknowledged still give 0. |
| 1 | At least one repository is at risk. |
| 2 | Nothing is at risk, but at least one repository is not verified, or a folder couldn't be read. |
| 3 | A usage error, a Git version below 2.30, a missing or invalid config file, a folder to scan that doesn't exist, or a scan that couldn't check every repository it found. |

### Findings

The `kind` names are what `--json` prints and what a config file uses to acknowledge a finding.

| Kind | Level | Meaning |
| --- | --- | --- |
| `staged`, `unstaged`, `conflicted`, `untracked` | at risk | Changes that aren't committed. |
| `stash` | at risk | Stashed changes. |
| `noRemote` | at risk | No remote is configured. |
| `unpushedCommits` | at risk | Commits on a branch, tag or `HEAD` that no server has. Not verified when the server has commits you don't have locally, so reposafe can't compare the history without fetching. |
| `unpushedTags` | at risk | Tags that no server has. |
| `detachedHead` | at risk | Commits on a detached `HEAD` that are on no branch. |
| `operationInProgress` | at risk | A merge, rebase, cherry-pick or bisect is unfinished. |
| `hiddenChanges` | at risk | Files marked `skip-worktree` or `assume-unchanged` that differ from the index. |
| `localRemote` | at risk | A remote is a folder on the same disk as the repository. |
| `remoteUnreachable` | at risk | The server didn't answer or refused to authenticate. |
| `unreadable` | at risk | Git couldn't read the repository, for example because another user owns it. Git's message is shown in full. |
| `serverCommitsMissing` | not verified | The server has commits you don't have locally. Run `git fetch` and scan again. |
| `offline` | not verified | You used `--offline`. |
| `lfs` | not verified | The repository uses Git LFS. |
| `ignoredFiles` | review | Ignored files that aren't on the rebuildable list. |

Linked worktrees, submodules and nested repositories are scanned as repositories of their own. Bare repositories get the same checks without the working-tree ones.

`reposafe --json` prints one document with `schemaVersion`, a `summary`, the `exitCode`, every repository with its verdict and findings (`kind`, `level`, `message`, `details`, `evidence`, and `acknowledged` when a config entry covers it), and any folders the scan couldn't read.

## Configuration

reposafe reads `config.toml` from the OS config folder, and `--config` points to another file. Flags override the file.

| System | Default location |
| --- | --- |
| Linux | `$XDG_CONFIG_HOME/reposafe/config.toml`, or `~/.config/reposafe/config.toml` |
| macOS | `~/Library/Application Support/reposafe/config.toml` |
| Windows | `%APPDATA%\reposafe\config.toml` |

A missing default file is fine. A file you name with `--config` must exist. An unknown or invalid setting is an error that names the file, the line and the setting. A leading `~` in `roots` and in an acknowledgement's `path` means your home folder. Folders given on the command line replace `roots`.

```toml
# Folders to scan when none are given on the command line.
roots = ["~/code", "~/work"]

[walk]
# Folder names to ignore, with everything inside them.
skip = ["Dropbox"]

[ignored_files]
# Ignored files that are safe to lose, added to the built-in list.
# Set `replace = true` to use only your own list.
rebuildable = ["*.egg-info", "vendor/bundle"]
# replace = true

[network]
timeout_secs = 30     # default 15
per_host_limit = 2    # default 4

# Findings you have seen and accept.
[[acknowledge]]
path = "~/code/review/some-oss-clone"
findings = ["all"]
reason = "Clone for code review only"
```

Repositories can't change how reposafe judges them, so there's no per-repository config.

A `walk.skip` entry ignores every folder with that name below a root, and everything inside it, so repositories there aren't checked. A folder you pass as a root is scanned even if its name is listed. Skipped folders never disappear silently: the text report names each one and adds "N folders skipped by config" to the summary, and the JSON report lists them under `skippedFolders`. A repository found inside a skipped folder of another repository's working tree still shows as untracked work in that outer repository. To ignore `node_modules` completely instead of searching it for `.git` entries, add it to `skip`.

### Acknowledgements

An `[[acknowledge]]` entry says you've seen certain findings on one repository and accept them. `findings` takes finding kinds such as `["untracked", "stash"]`, or `"all"` for every kind except `unreadable`, which you must name explicitly. All three keys are required, and `reason` can't be empty.

Acknowledged findings never disappear. The text report and the JSON report still list them with your reason. An entry covers only the kinds it names, so a new kind of finding on the same repository still counts. A repository whose findings are all acknowledged gets the verdict "acknowledged", which doesn't affect the exit code. reposafe warns when an entry's path matches no scanned repository.

## Known limits

- A bare repository inside a built-in folder such as `node_modules` isn't found.
- A repository whose own config defines a Git filter driver, such as git-crypt or `git lfs install --local`, can show false unstaged changes, because reposafe switches those drivers off.
- Repositories that use Git LFS are "not verified". reposafe doesn't compare LFS objects with the server.
- reposafe doesn't look at the reflog, so work dropped by `reset --hard`, `rebase -i` or `git branch -D` isn't reported.
- The same-disk check for remotes on Windows (volume serial numbers, junctions, `subst`, mount points) was written without a Windows machine to test the unusual setups.
- Edge cases that need deliberate tampering inside `.git`, or mounts at the filesystem root, are out of scope.
- The builds are unsigned and only the three targets above exist.
- Opening a terminal in an untrusted repository from the desktop app runs your shell's prompt hooks there. For example, a git-aware prompt runs git in that repository.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
