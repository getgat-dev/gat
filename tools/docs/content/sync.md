Sync updates working files to match the current `gat.lock`, using the local
cache. Preview updates, removals, conflicts, and missing objects before applying:

```sh
gat sync --dry-run
```

The preview and execution reports go to stderr. To save a preview, run
`gat sync --dry-run 2>sync-preview.txt`. A preview describes what would
change and leaves working files untouched. If a preview reports missing or
corrupt cache content, use `gat fetch` with the same selection to download
verified objects, then repeat the preview. Both modes return exit status 1
if selected paths remain unresolved.

Sync preserves conflicting local edits unless you pass `--force`. Reuse the
same selection options from the same directory when reviewing and resolving
conflicts. Dropping those options can change which local edits are overwritten
or removed. A pre-existing file at a tracked path can be replaced even on
the first sync. Move blocking directories or ancestor files aside first.
`--force` cannot clear these obstructions.
See [how sync plans changes](/concepts/how-gat-works#how-sync-decides-what-to-change)
and [resolving conflicts](/concepts/automatic-sync#local-changes-and-conflicts).

| Option | Effect |
| --- | --- |
| `--fetch` | Fetch missing objects needed during reconciliation. Also enabled by `sync.auto_fetch`. |
| `--repair` | Fetch clean replacements for corrupted cache objects. Also enabled by `sync.auto_repair`. |
| `--trust-state` | Skip file checks where desired content and recorded materialized state agree. Also enabled by `sync.trust_state`. |
| `--rematerialize` | Recreate clean files using the current materialization strategy, always validating them. Preview with `--dry-run`. |

If a fetch fails, Gat can still apply changes using cached content and completed
downloads. The diagnostic includes applied changes. After resolving the cause,
retry the sync using the same selection. One downloaded object can restore
several files with identical bytes.

Without fetching or repair enabled, sync uses only the local cache.
[Materialization strategies](/guides/improving-performance#avoid-unnecessary-copying-during-materialization)
control how cached bytes become working files;
[configuration scopes](/concepts/config-inheritance) control whether sync settings
apply to one clone or the whole project.

<Warning>
Trusting recorded state can miss files changed or deleted outside Gat.
</Warning>
