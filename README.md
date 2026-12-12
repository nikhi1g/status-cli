# status

`status` (short: `st`) shows a directory and its Git context in one screen: every registered worktree, the
uncommitted changes as totals and per file, and a compact tree with disk usage and line counts. `status -l` is the
same view live: it refreshes itself, scrolls, searches, and opens worktrees, files and commits in place.

It is a small Rust binary with one dependency that starts fast and stays cheap when idle. It only reads your files and
repositories, and nothing leaves your machine.

```text
$ status
/home/me/shop  main
TOTALS  ADDED  DELETED  MODIFIED  STAGED  UNTRACKED  CONFLICT
           +1       -0         1       0          1         0
  WORKTREE  vs main   LOCAL      BRANCH
› shop      =         see above  main
• shop-api  ↑2 ↓1     clean      api
2 worktrees · newest → oldest · … = not scanned
GIT       DIFF              TREE
modified  +1   -0           ├── cart.txt  3 lines
untracked -                 └── notes.txt  0 lines
```

## Install

Homebrew, on macOS or Linux:

```sh
brew install nikhi1g/tap/status-cli
```

Prebuilt binary, into `~/.local/bin`, without sudo and with its checksum verified:

```sh
curl -fsSL https://raw.githubusercontent.com/nikhi1g/status-cli/main/scripts/get.sh | sh
```

It replaces only an earlier `status` of its own. `STATUS_INSTALL_DIR` changes the directory and `STATUS_VERSION` picks a
release. The tarballs are also on the [releases page](https://github.com/nikhi1g/status-cli/releases). The macOS
binaries are signed ad hoc, not notarized, so macOS blocks a tarball that was downloaded with a browser (Homebrew and
`curl` are not affected). Clear the flag on the unpacked binary:

```sh
xattr -d com.apple.quarantine status
```

From source, with Rust 1.89 or newer:

```sh
cargo install --locked --git https://github.com/nikhi1g/status-cli
```

This installs `status` only. From a clone, `./install.sh` builds and installs `status` and `st` into `~/.local/bin`
(or `STATUS_INSTALL_DIR`).

Git is optional at run time: outside a repository `status` shows the tree without Git columns, and without Git it also
says so. Git 2.36 or newer is recommended; the oldest version tested is 2.30, on Linux x86_64.

### The name `st`

homebrew-core has an unrelated formula [`st`](https://formulae.brew.sh/formula/st), `schemathesis` installs an `st` too,
and several Linux distributions package the suckless terminal `st`. If another formula already provides `st`, the
`status-cli` formula installs `status` only and leaves it alone; `get.sh` and `install.sh` never replace a foreign `st`
either. For the short name, add `alias st=status` to your shell profile. If you install the other `st` later, Homebrew
installs it but reports a link error; `brew link --overwrite st` then gives it the name.

In the fish shell `status` is a builtin: use `st` there, or `command status`.

## Usage

```sh
status [OPTIONS] [PATH] [DEPTH]
```

| Option | |
| --- | --- |
| `-l`, `--live` | Live, interactive view |
| `-v`, `--verbose` | Modified times and the full depth |
| `-s`, `--sort MODE` | `git` (default), `lines`, `disk`, `name`, `modified`; short forms `-G`, `-L`, `-D`, `--name` |
| `--history` | Commit history; with `-l`, start in it |
| `--processes` | CPU and memory of processes working in this repository's worktrees; with `-l`, start in it |
| `-m`, `--mermaid` | The directory as a Mermaid diagram |
| `--full-scan` | No scan limits; may be slow |
| `--links MODE` | `osc8` (default), `semantic` (iTerm2 Semantic History), `never` |
| `--help`, `--version` | `--help` documents everything, including every live key |

In a terminal the output fits the window and says what it left out. Piped, or with a depth, `-v` or `--full-scan`, the
worktree table is complete. Default scans are bounded: `≥` marks a partial total, `-` something not measured.
`NO_COLOR` is respected.

### Live keys

| Key | |
| --- | --- |
| `↑` `↓`, `j` `k`, wheel | Move or scroll; up from the top of the tree enters the worktrees |
| `Enter`, click | Open the folder, file, worktree or commit |
| `←`, `Esc` | Back |
| `/`, then `n` and `N` | Search, next and previous match |
| `Tab` | Sort by Git state, lines or disk |
| `w` `b` `h` `r` | Worktrees, branches, Git history, processes; again to return |
| `V` | Shorten long names |
| `Space`, `g`, `G` | Next page, top, bottom |
| `q`, `Ctrl-C` | Quit, with the terminal restored |

### Settings

Optional, in `~/.config/status/settings` (or `$XDG_CONFIG_HOME/status/settings`), one `name = value` per line. Flags
override environment variables, which override the file. `status --settings` prints the values in effect and where each
comes from.

| Name | Values |
| --- | --- |
| `timezone` | `local` (default) or a zone such as `America/Los_Angeles`; `TZ` overrides it |
| `links` | `osc8` (default), `semantic`, `never` |
| `color` | `auto` (default), `truecolor`, `256`, `never`; `NO_COLOR` overrides it |
| `editor` | A command for `cmux-tab-open`; overrides `$VISUAL` and `$EDITOR` (default `nvim`) |

## Platforms

CI builds one binary per platform, runs the whole test suite, then runs the packaged binary itself, in plain and live
mode, on a machine of that architecture:

| Platform | Built for | Tested on |
| --- | --- | --- |
| macOS, Apple silicon | macOS 11 and newer | macOS 15 and 26 |
| macOS, Intel | macOS 10.12 and newer | macOS 15 and 26 |
| Linux x86_64 | any distribution (static) | Ubuntu 22.04 and 24.04; plain mode also in Debian 11 and 13, Alpine and BusyBox |
| Linux arm64 | any distribution (static) | the same |

macOS versions older than the tested ones are untested. Windows is not supported.

### What depends on the platform or terminal

- **Live refresh** follows native file events on macOS. On Linux, and on network volumes, it polls instead: every second
  while files change, backing off to every 8 seconds while nothing does.
- **Processes** (`r`, `--processes`, and the mark on worktrees in use) need macOS or Linux, and cover the processes
  whose working directory you are allowed to read.
- **Clickable names** use OSC 8 links, which iTerm2, Ghostty, kitty, WezTerm and others support. `--links never` turns
  them off. What a click opens is up to the terminal.
- **`cmux-tab-open`** is an optional macOS helper for the cmux terminal: it opens a clicked file in your editor in a new
  tab. The editor is the `editor` setting, else `$VISUAL`, else `$EDITOR`, else Neovim. Only `install.sh` installs it,
  and only where cmux is installed.
- **Live mode** needs an interactive terminal with an alternate screen and, for clicks, mouse reporting. Without a
  terminal it exits with status 2.

## Uninstall

- Homebrew: `brew uninstall status-cli`
- `get.sh` or `install.sh`: delete `status` and `st` from `~/.local/bin` (and `cmux-tab-open`, if `install.sh` put it
  there)
- Cargo: `cargo uninstall status`

Settings stay in `~/.config/status/`, the only place `status` writes to.

## License

MIT
