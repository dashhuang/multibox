# Multibox

[简体中文](README.md) | English

**`git worktree` for game development: a new worktree is ready to work in, with no reimport and no full rebuild.**

`git multibox add` takes the same arguments as `git worktree add` and creates an ordinary git worktree, while bringing along the caches that are safe to reuse from your current worktree — such as Unity's `Library/`, Rust's compiled dependencies, and TypeScript's `.tsbuildinfo`. Built for running multiple AI agents or teammates in parallel on one machine, or trying a branch next to your main checkout while your open editor stays untouched.

---

## Measured

Real Unity 6, Rust, and pnpm projects on Windows and macOS, benchmarked on the same volume against native `git worktree` with zero configuration:

![Multibox Benchmarks: Unity 6 on NTFS drops from 1,165s to 91s (12.8x faster), Dev Drive hits 80s with 94% less disk](docs/images/benchmark-en.png)

<details>
<summary>View full benchmark tables (Windows NTFS / Dev Drive &amp; macOS APFS)</summary>

### Windows

One workstation (32 threads, 61 GiB RAM, Gen4 NVMe), measured on plain NTFS and on a Dev Drive. Each figure covers the listed steps starting from creating the worktree.

| Project, steps | NTFS native | NTFS Multibox | Dev Drive native | Dev Drive Multibox |
| --- | --- | --- | --- | --- |
| Unity 6 game, 104,330 files: create and first launch | 1,165 s | **91 s** | 873 s | **80 s** |
| Disk afterwards | 49.5 GiB | **15.3 GiB** | 47.8 GiB | **2.9 GiB** |
| Rust workspace, 970 packages: create and build the tests | 238 s | **156 s** | 233 s | **148 s** |
| Disk afterwards | 30.2 GiB | **27.5 GiB** | 30.3 GiB | **24.5 GiB** |
| pnpm monorepo with Rust helpers: create, install, type check, dev build, installer | 497 s | **361 s** | 498 s | **326 s** |
| Disk afterwards | 5.2 GiB | **3.0 GiB** | 4.7 GiB | **1.9 GiB** |

### macOS

On APFS every file is shared until modified, just like a Windows Dev Drive, with nothing to set up.

| Project, steps | Native | Multibox |
| --- | --- | --- |
| Unity 6 project, 202,929 files, 47 GiB (M4 Mac mini): create | 49 s | **15 s** |
| Disk afterwards | 8.4 GiB, without `Library/` | **110 MiB, with `Library/`** |
| First launch | not measured | 82 s, 1 import |
| Rust: Multibox's own workspace, 38 packages (Mac Studio): create and build the tests | 2.2 s, 38 packages compiled | **1.4 to 1.7 s, 3 compiled** |
| The same pnpm monorepo, 2,328 packages (Mac Studio): create and install | 12 s | 12 s |
| Disk after the install | 1.5 GiB | **1.1 GiB** |

> Note: The macOS projects and steps differ from Windows (Rust is Multibox's own small workspace, pnpm stops after install, and Unity's native first launch is not yet measured). On both platforms, `pnpm install` alone is not faster because `node_modules/` intentionally stays behind (pnpm already uses a shared store). Merging produces the exact same commits as native worktrees, down to the commit ID.

</details>

Every figure, per-operation timings (e.g. removing 104,330 files `18.3 s → 0.30 s`, first `git status` `0.43 s → 0.10 s`), and hard-link safety experiments are documented in [docs/benchmarks.md](docs/benchmarks.md).

---

## How it works

![How Multibox works: register worktree, clone files and safe caches, install Git index, reset to target commit](docs/images/architecture-en.png)

Multibox only carries caches where cloning beats rebuilding and never lets a new worktree reach back into the source tree. Any repository without a matching adapter gets exactly what `git worktree add` gives it.

---

## The window

`git multibox ui` opens a native desktop window (built with GPUI) showing what each worktree really takes on disk, the space and builds/imports Multibox saved, and whether worktrees have uncommitted changes or are already merged. New, finish, remove, lock, and safe one-click cleanup of merged worktrees and interrupted removals are built in — always listing everything before deleting. The window is in Chinese for now.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/ui-dark.png">
  <img alt="The Multibox window: total disk use, free space and what can be cleaned up at the top, the worktrees and their state in a list, and the selected worktree's breakdown and git details on the right" src="docs/images/ui-light.png">
</picture>

What each panel shows: [crates/multibox-ui/README.md](crates/multibox-ui/README.md) (in Chinese).

---

## Quickstart

![Multibox 3-step quickstart and platform support status](docs/images/quickstart-en.png)

---

## Install

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/fpgames/multibox/main/install.ps1 | iex
```

macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/fpgames/multibox/main/install.sh | sh
```

Both scripts download the latest [release](https://github.com/fpgames/multibox/releases), verify `SHA256SUMS`, and install both `git-multibox` and `multibox-ui`. On macOS binaries install into `~/.local/bin` (with a PATH hint if needed). Or build from source with Rust:

```bash
cargo install --locked --git https://github.com/fpgames/multibox git-multibox multibox-ui
```

To update later from any directory, run `git multibox update` (`--check` to check only, `--force` to reinstall). Updates use the system `curl` and `tar`, verify `SHA256SUMS`, and do not require Rust. Close the Multibox window first on Windows.

---

## CLI & AI Agent Reference

> Concise plain-text reference for developers, scripts, and AI agents. Use `git multibox -h` for help (not `--help`, which git intercepts as a man page request).

### Core commands

```bash
git multibox add ../feature -b feature      # drop-in replacement for git worktree add
git multibox finish ../feature              # merge back here, then remove worktree and branch
git multibox remove ../feature              # discard worktree (returns at once; --wait stays foreground)
git multibox init                           # Windows: set up a Dev Drive & migrate while you keep working
git multibox ui                             # open the desktop window
git multibox doctor                         # inspect machine capabilities, adapters & config
git multibox disk                           # inspect volume free space, Dev Drive VHDX & leftover backups
```

Standard `git worktree` subcommands (`list`, `lock`, `unlock`, `move`, `prune`, `repair`) pass straight through to Git.

### Automation & AI agent notes

- **Structured output & dry runs**:
  - `git multibox add --json ../feat -b feat` prints structured JSON on stdout (worktree path, mode, env hints).
  - `git multibox add --dry-run ../feat -b feat` shows what would be cloned without making changes.
  - `git multibox disk --json` reports volume and Dev Drive space as JSON.
- **Working beside an open main editor**:
  - In a Unity worktree without its own editor, bare CLI tools can fall back to an already open main editor. Run `eval "$(git multibox env)"` to pin tools to the worktree, or pass `--project-path`.
  - `remove` and `finish` refuse while an editor has the target worktree open (`remove -f` overrides).
  - A worktree a Cindy session uses cannot be removed or finished, not even with `-f`, except by that session: `git multibox remove .` inside its own worktree removes it (on Windows, in the background right after the command exits). A lease whose Cindy has exited and missed two heartbeats no longer blocks.
- **Extra `add` flags** (in addition to all `git worktree add` options):
  - `--from <worktree>` clones from another worktree instead of the current one.
  - `--no-cache` skips ignored caches.
  - `--copy` / `--reflink` forces a clone mode (`--reflink` fails if unavailable).
- **Safe merge & cleanup**:
  - `git multibox finish [--keep-branch] <worktree> [-- <merge options>]` runs from the receiving worktree, checks for uncommitted work first, and stops cleanly on merge conflicts without deleting anything. Unity projects automatically pass `-X find-renames=90%` to avoid `.meta` false-rename conflicts.
  - `git multibox disk --delete-original` deletes the `<name>.multibox-original` backup left by `init` after verifying it holds no un-migrated commits or edits.

### Windows Dev Drive & configuration

- **On Windows, run `git multibox init` once.** On plain NTFS most files are copied (only write-once caches are hard-linked); on a Dev Drive (ReFS), as on macOS APFS, files are copy-on-write reflinks so a new worktree takes seconds and almost no extra space. `init` creates a VHDX-backed Dev Drive and migrates the repository while you keep working.
- **Per-repo tuning**: Nothing needs configuring. Add `.multibox.toml` or `.worktreeinclude` at the repository root to include/exclude ignored paths, toggle engine adapters, or adjust merge options. Full syntax, internals, and every flag are in [docs/guide.md](docs/guide.md).

---

## Status

Early. Used on Windows and macOS with real Unity 6, Rust, and pnpm projects, and tested on every change on Windows (NTFS and Dev Drive) and Apple Silicon Macs. Linux builds but is untested. Unreal Engine is planned.

## Acknowledgements

The window is built with [GPUI](https://www.gpui.rs), the framework behind the Zed editor, and [GPUI Kit](https://github.com/longbridge/gpui-kit), with icons from [Lucide](https://lucide.dev). Every release archive carries third-party license notices in `THIRD-PARTY-LICENSES.md`.

## License

MIT or Apache-2.0, at your option.
