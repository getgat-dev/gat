Routes map tracked path prefixes to named remotes independently of mount ownership.
The most-specific matching path wins; route names identify rules, not their priority.

A <Tooltip tip="A literal repository-relative path matched by complete segments. A route for models covers models/a.bin, but not models-old/a.bin; it is not a glob pattern." cta="Routing examples" href="/guides/using-multiple-remotes#remote-selection-at-a-glance">path prefix</Tooltip>
selects storage for a subtree. An explicit `--remote NAME` overrides routing for one
command. See [Using multiple remotes](/guides/using-multiple-remotes) for setup,
backups, and moving content between stores.

Reads combine routes from all configuration layers. Changes target one layer and
leave mounts, tracked entries, and remote definitions intact. See
[Config inheritance](/concepts/config-inheritance#what-inherits) for local overrides,
and {{command:remote}} to manage the storage locations themselves.

Use `gat route update NAME --path PATH` to change the matched path or
`gat route update NAME --remote REMOTE` to change the destination.
If the definition stays the same, Gat reports it as unchanged.

`gat route list` shows the fallback remote in the `*` row. A missing default
is valid. If a route or default names an undefined remote, the list flags
that destination. Use `gat route show NAME` to see which scope defines a route.
