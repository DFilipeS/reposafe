# reposafe

reposafe finds every Git repository under the folders you give it and tells you, for each one, whether you can wipe or migrate the disk without losing work. It treats a repository as at risk unless it can prove the work exists somewhere else.

It flags uncommitted and untracked changes, stashes, unpushed commits on any branch or tag, missing or unreachable remotes, remotes on the same disk, and more. It only reads: it never fetches, pulls or pushes.

**Status:** under development. Nothing is usable yet.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
