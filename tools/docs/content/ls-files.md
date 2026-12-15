List paths from the current `gat.lock`, including files missing from disk.
Filters match tracked paths without walking the filesystem. Use
[Path selection](/concepts/path-selection#preview-your-selection) to preview a working set,
or {{command:status}} to compare the working lock with the staged lock.
`gat ls` is the same command.

## Output formats

`--format` selects how the selected files are written:

| Format | Output |
| --- | --- |
| `default` | A report with a heading, counts, and hints. Rows and long paths are limited. |
| `raw` | One `gat.lock` row per file (`<oid><TAB><path>`), without the version line. Path bytes below `0x20` are `\xhh`-escaped; others are written as stored and can affect a terminal. |
| `jsonl` | One [JSON Lines](https://jsonlines.org) object per file: `{"path":"…","oid":"…"}`. Control and bidirectional formatting characters in the path are `\u`-escaped. |

<Note>
Use `raw` or `jsonl` in scripts. Both write every selected file in lock order
with nothing else on standard output, and an empty selection writes nothing.
When a selection limits the listing, a hint on standard error says so.
Prefer `jsonl` when you also need to inspect unusual filenames in a terminal.
The `default` report is for people and may change; `--full-output` shows all
of its rows and complete paths.
</Note>
