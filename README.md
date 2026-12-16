# gat

Simple, fast, versioned large-file storage for git.

`gat` is what `git-lfs` would be if it didn't need a special server, and what
`dvc` would be if it did one thing. Point it at S3, Azure Blob, GCS, and
other object stores (or a plain directory), `gat add` your large files or
directories, and keep using `git` exactly as before — `commit`, `push`,
`pull`, `clone` all just work. No clean/smudge filter magic: `gat sync`
automatically reconciles the working tree with the current `gat.lock`.

## Install

**Linux / macOS**

```bash
curl -fsSL https://getgat.dev/install.sh | sh
```

**Windows (PowerShell)**

```powershell
& ([scriptblock]::Create((irm https://getgat.dev/install.ps1)))
```

This downloads the latest matching release archive, verifies its checksum,
and installs `gat` to your user-local bin directory. See [Installation](https://getgat.dev/installation)
for version-pinned installs, manual downloads, and Cargo-based
source installs.

Alternatively, install from source with Cargo:

```bash
cargo install --locked --bin gat --git https://github.com/getgat-dev/gat gat
```

Building `gat` from source requires Rust 1.95 or newer (the minimum supported
Rust version, or MSRV, tracked by `rust-version` in `Cargo.toml`). Bumping the
MSRV is considered a breaking change.

## Quick example

Run inside an existing Git repository, using a file Git does not already track.
Replace the bucket and region and configure
[storage credentials](https://getgat.dev/references/remote-providers).

```sh
gat init
gat remote add origin 's3://my-bucket/assets?region=eu-west-1'
gat add models/encoder.safetensors
git add gat.lock gat.yaml
git commit -m "Track encoder weights with gat"
gat push --remote origin
```

Adding a remote does not select a default. Use `--remote origin` for each
transfer, or run `gat remote default origin`. See
[remote setup](https://getgat.dev/set-up-a-remote) for sharing storage configuration and
[How Gat works](https://getgat.dev/concepts/how-gat-works) for the lock, cache, and working files.

## Terminal output

Use `-o` or `--full-output` to see every row, full name and detail. Use
`-p` or `--no-progress` to disable spinners and progress bars. On terminals that
support dim text, Gat dims routine metadata and supporting counts. Set
`NO_COLOR=1` to turn off color and dimming independently of progress.

| Stream | Output |
| --- | --- |
| Standard output | Reports from `status`, `diff`, `ls-files`, `add`, `rm` and `system`, configuration and resource queries, effective defaults, explicit help and version |
| Standard error | Errors, hints outside reports, lifecycle notices, progress, routine confirmations and results from `init`, `mv`, `push`, `fetch`, `pull`, `sync` and `gc` |

For example, `gat sync --dry-run 2>preview.txt` captures the preview and
any warnings. For scripts, `gat ls-files --format jsonl` or `--format raw`
writes every selected record to standard output. Scope notices stay on
standard error.

A successful command exits with 0. A completed inspection can report findings
and still succeed. Command failures, unresolved sync or pull results, incomplete
publication and unresolved repairs exit with 1. Invalid usage exits with 2.
Git hooks tolerate unresolved paths and report them without failing Git.

## Docs

Open the documentation at **[getgat.dev](https://getgat.dev/)**.

- [Quickstart](https://getgat.dev/quickstart) — track, push, and pull your first file
- [Installation](https://getgat.dev/installation) — prerequisites and setup
- [Set up a remote](https://getgat.dev/set-up-a-remote) — connect storage and choose a default
- [Gat MCP server](https://getgat.dev/guides/use-gat-mcp) — connect your AI tool to the docs
- [Commands](https://getgat.dev/commands/add) — reference, one page per subcommand

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for dev setup and PR conventions.
