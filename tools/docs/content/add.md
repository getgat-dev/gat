Track files, directories, or quoted glob patterns. Gat caches the bytes, records
paths and <Tooltip tip="A BLAKE3 hash of the file bytes. Identical content shares an ID even under different filenames." cta="Content identity" href="/concepts/how-gat-works#content-identity-is-independent-of-path">content IDs</Tooltip> in `gat.lock`, and hides the paths from Git with a rule in the root `.gitignore`.
See [the file lifecycle](/concepts/how-gat-works#follow-one-file-through-a-change)
for how this becomes a shared Git version.

The progress counter includes each selected file once, whether Gat reuses its
cached content or stores new bytes. If several selected files shared a missing
cache object, Gat checks each file's bytes so an edit to one copy gets its own
content ID. To restore missing objects while keeping the versions in `gat.lock`,
use `gat system repair cache`.

Only `.gatignore` filters what `gat add` selects; Git's own ignore rules play no
part. A broad `gat add .` therefore picks up secrets, dependency directories, and
build output unless `.gatignore` lists them. `gat init` writes a starter file.

`--force` bypasses `.gatignore` for the requested paths. It still rejects
Git-tracked files, mount-owned paths, and Gat or Git infrastructure. Gat skips
nested Git repositories; run it inside them instead.
As in Git, a `!` pattern cannot re-include a file beneath an ignored directory:
ignore the directory's contents (`data/*`) instead of the directory (`data/`).

Each argument becomes one rule in Gat's block of the root `.gitignore`: the
file, the directory, or the glob. Commit `.gitignore` together with `gat.lock`.

<Note>
`gat add .` at the repository root ignores every root entry except Gat's own
files. Use `git add -f` for anything new you want in Git afterwards. See
[ignore rules](/guides/improving-performance#keep-ignore-rules-broad) for how
rules are chosen and how to turn them off.
</Note>

<Accordion title="Tracking succeeded, but metadata cleanup failed">
  If ownership recording or the `.gitignore` update fails after publication, the
  paths are already tracked in `gat.lock`. The error names the incomplete stage;
  it does not mean the addition was undone. Inspect the lock and `.gitignore`
  before staging files with Git.
</Accordion>
