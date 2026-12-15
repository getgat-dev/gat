Track files, directories, or quoted glob patterns. Gat caches the bytes, records
paths and <Tooltip tip="A BLAKE3 hash of the file bytes. Identical content shares an ID even under different filenames." cta="Content identity" href="/concepts/how-gat-works#content-identity-is-independent-of-path">content IDs</Tooltip> in `gat.lock`, and hides the paths from Git with a rule in the root `.gitignore`.
See [the file lifecycle](/concepts/how-gat-works#follow-one-file-through-a-change)
for how this becomes a shared Git version.

The report counts each processed file once, including updates and unchanged
files whose cached content Gat reuses. Skipped counts describe matches.
Overlapping arguments such as `data` and `'data/*.bin'` can match the same
ignored file twice. A skipped directory counts as one directory match
per encounter. Gat does not scan its contents.

Only `.gatignore` filters what `gat add` selects. Git's own ignore rules play no
part, because what Git ignores is often exactly what Gat should track: a broad
`gat add .` picks up `.env` files, dependency directories, and build output
unless `.gatignore` lists them. `gat init` writes a starter `.gatignore` for
that reason. `--force` bypasses `.gatignore` only for the requested paths. It
still rejects Git-tracked files, mount-owned paths, unsupported file types, and
Gat or Git infrastructure paths. Directory walks skip nested Git repositories.
To add a file inside one, run Gat from that repository.
As in Git, a `!` pattern cannot re-include a file beneath an ignored directory:
ignore the directory's contents (`data/*`) instead of the directory (`data/`).

Each argument becomes one rule in Gat's block of the root `.gitignore`: the
file, the directory, or the glob itself. A glob for everything below a
directory, such as `data/**`, gets the directory's rule. Commit `.gitignore`
together with `gat.lock`.

`gat add .` at the repository root writes `/*`, which ignores every root entry
except Gat's own files. Anything else you want in Git afterwards needs
`git add -f` once. See [ignore rules](/guides/improving-performance#keep-ignore-rules-broad)
for how the rules are chosen and how to turn them off.

<Accordion title="Tracking succeeded, but metadata cleanup failed">
  If ownership recording or the `.gitignore` update fails after publication, the
  paths are already tracked in `gat.lock`. The error names the incomplete stage;
  it does not mean the addition was undone. Inspect the lock and `.gitignore`
  before staging files with Git.
</Accordion>
