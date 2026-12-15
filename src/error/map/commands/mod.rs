//! `Failure` mapping for `gat-command`'s typed command errors, one file
//! per command.

mod add;
mod compare;
mod config;
mod diff;
mod gc;
mod init;
mod merge_driver;
mod mount;
mod move_cmd;
mod ownership;
mod remote;
mod remote_status;
mod remove;
mod repo_snapshot;
mod route;
mod selection;
mod status;
mod sync;
mod system;
mod transfer;

const fn config_scope_flag(scope: gat_core::config::ConfigScope) -> &'static str {
    match scope {
        gat_core::config::ConfigScope::Global => "--global",
        gat_core::config::ConfigScope::Project => "--project",
        gat_core::config::ConfigScope::Local => "--local",
    }
}

/// The scope here chose the default, which can differ from the scope of the definition.
fn default_removal_hint(
    command: &'static str,
    chosen_in: gat_core::config::ConfigScope,
) -> crate::presentation::UserLine {
    use crate::presentation::UserLine;
    UserLine::compose([
        UserLine::authored("Choose a replacement in the "),
        UserLine::authored(chosen_in.as_str()),
        UserLine::authored(" scope or run "),
        UserLine::compose([
            UserLine::authored("`"),
            UserLine::authored(command),
            UserLine::authored(" --unset "),
            UserLine::authored(config_scope_flag(chosen_in)),
            UserLine::authored("`"),
        ])
        .unbroken(),
        UserLine::authored(" before removing this definition."),
    ])
}
