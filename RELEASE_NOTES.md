# v0.1.0: Directory, Git and worktree status in one screen

## Rationale

Knowing where you stand in a repository usually takes several commands: `git status`, `git worktree list`, `git diff --stat`, `ls`, `du`. `status` answers them together, in one screen that fits your terminal, and `status -l` keeps the answer current while you, your editor or other tools change files.

## What's New

This is the first public release: `status` and its short name `st`, for macOS and Linux, on 64-bit ARM and Intel/AMD.

## Main Features

- Every registered worktree with its branch, distance from `main` and local changes.
- Changed, staged, untracked and conflicted files as totals and per file, with added and deleted lines.
- A compact tree with disk usage and line counts. Partial totals are marked, never shown as exact.
- Live mode (`-l`): refreshes itself, searches, sorts, and opens worktrees, folders, files and commits in place. It restores the terminal when it ends, also when it is terminated.
- Commit history (`--history`) and the processes working in your worktrees (`--processes`).
- Plain output for pipes and scripts, `NO_COLOR`, clickable names, and an optional settings file.
- One self-contained binary. The Linux builds are static and do not depend on the distribution.

## Install

```sh
brew install nikhi1g/tap/status-cli
```

or, without Homebrew, into `~/.local/bin` with the checksum verified:

```sh
curl -fsSL https://raw.githubusercontent.com/nikhi1g/status-cli/main/scripts/get.sh | sh
```

## Tested on

The test suite and the packaged binaries, in plain and live mode, ran on:

- macOS 15 and 26, on Apple silicon and on Intel
- Ubuntu 22.04 and 24.04, on x86_64 and arm64

The Linux binaries also ran in plain mode in Debian 11 and 13, Alpine and BusyBox containers; on x86_64 also with Git 2.30 and 2.34. The Homebrew formula was installed on macOS 26 (both architectures) and Ubuntu 24.04 x86_64.

## Known limits

- The macOS binaries are built for macOS 11 (Apple silicon) and 10.12 (Intel) and newer; versions before 15 are untested.
- They are signed ad hoc, not notarized. macOS blocks a tarball downloaded with a browser until you run `xattr -d com.apple.quarantine status` on the unpacked binary. Homebrew and `curl` downloads are not affected.
- The first launch after an install can take a few seconds on macOS while the system checks the new binary.
- On Linux, live mode polls: every second while files change, backing off to every 8 seconds while nothing does.
- Homebrew lists Intel Macs as Tier 3 and prints a notice about it.
- If another formula already provides `st`, only `status` is installed; use `alias st=status`. In fish, `status` is a builtin, so use `st` or `command status`.
- Windows is not supported.
