Manage named storage locations for large-file objects. Reads show the <Tooltip tip="The result of combining global, project, and local settings. A remote can be inherited even when it is absent from the file you are editing." cta="Understand configuration layers" href="/concepts/config-inheritance">effective configuration</Tooltip>; changes use project scope unless you pass `--global` or `--local`.

<Note>
  Adding a remote does not choose a default. Run `gat remote default NAME`, or
  use `--remote NAME` for one transfer. Gat remotes are separate from Git remotes.
</Note>

Check `gat remote list` for configured names. For a remote called `origin`,
use `gat push --remote origin` for one push or `gat remote default origin`
to select it by default. A default change confirms the edited scope on
stderr and shows the effective choice on stdout. A higher-priority choice
can still apply. Before removing the default remote, choose another or use
`gat remote default --unset` in the scope that selected it.

Gat checks that the requested remote exists even when a higher-priority
default is active. If a hand-edited default names a missing remote,
`gat remote list` and `gat remote default` identify the scope to fix.

Updates and removals must target the defining scope. To override a project
remote on one machine, add the same name with `--local`.

<Accordion title="URL templates and storage options">
  Gat supports `file://`, `s3://`, `azblob://`, `gcs://`, and `oss://` when
  enabled in the build. Use single-quoted `${VAR}` references for URL secrets.
  Read-only commands redact sensitive values without expanding templates or
  contacting storage. Redaction does not remove secrets from the saved file.

  File remotes accept only the optional `root` query setting. Uploads publish
  by atomic rename and may replace an existing object at the same key.

  See [Remote providers](/references/remote-providers) for authentication and
  [Set up a remote](/set-up-a-remote) for a complete workflow.
</Accordion>
