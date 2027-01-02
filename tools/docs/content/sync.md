Sync updates working files to match the current `gat.lock`. It keeps files that
already match, even on the first sync or after losing local state. Use a dry
run to preview working file changes, cache recovery and unresolved paths.

```sh
gat sync --path . --dry-run
```

A dry run writes nothing, including Gat's own local state.

Run `gat sync --path .` at the repository root to reconcile the whole checkout.
If the object cache is gone, sync can rebuild it from regular working files.
Gat verifies the bytes against the lock before caching them. A normal warm sync
skips cache checks for unchanged regular files. If another selected path needs
the same content, Gat can use an unchanged copy to recover it. A managed symlink
depends on its cache object, so sync checks the target too. To check for missing
objects across the entire lock, run `gat system repair cache`.

If sync rebuilds only part of the cache, retry with `gat sync --fetch --path .`
at the repository root. Gat checks the remaining objects even when the working
files still match their recorded metadata.

By default, Gat checks the working file's bytes before replacing a previous
version with recovered content. When `--rematerialize` rebuilds a missing
object, Gat checks each selected copy. If sync stops while validating
replacements, the next validating sync rechecks file contents.

Gat counts each file once across all phases. With `--rematerialize` and fetch
or repair enabled, Gat counts some cache hits during validation and the rest
during checkout. A single download can advance the counter by several files
when they share content. Checkout can continue after the counter reaches the
total.

Sync preserves conflicting local edits unless you pass `--force`. Use the same
selection options for the preview and the forced run so you overwrite only what
you reviewed. Move any blocking directory or file aside yourself.
See [how sync plans changes](/concepts/how-gat-works#how-sync-decides-what-to-change)
and [resolving conflicts](/concepts/automatic-sync#local-changes-and-conflicts).

On a case-insensitive Linux volume, an interrupted rename can leave a
temporary entry beside its destination. See [recovering a move](/commands/mv)
before removing any `.gat-materialize-*.rename` entry.

| Option | Effect |
| --- | --- |
| `--fetch` | Fetch missing objects needed during reconciliation. Also enabled by `sync.auto_fetch`. |
| `--repair` | Fetch clean replacements for corrupted cache objects. Also enabled by `sync.auto_repair`. |
| `--trust-state` | Skip file checks where desired content and recorded materialized state agree. Files Gat would replace or remove are still checked. Also enabled by `sync.trust_state`. |
| `--rematerialize` | Recreate clean files using the current materialization strategy, always validating them. Preview with `--dry-run`. |

If a fetch fails, sync still applies what it can from the cache. Run it again once
the problem is resolved.

Without fetching or repair enabled, sync works offline.
[Materialization strategies](/guides/improving-performance#avoid-unnecessary-copying-during-materialization)
control how cached bytes become working files.
[Configuration scopes](/concepts/config-inheritance) control whether sync settings
apply to one clone or the whole project.

<Warning>
Trusting recorded state can miss files changed or deleted outside Gat until their
tracked content changes. Sync still never replaces or removes an edited file
without `--force`.
</Warning>
