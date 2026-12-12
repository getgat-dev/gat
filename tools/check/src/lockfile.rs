//! `Cargo.lock` policy: the gitoxide crates resolve to one release family.
//!
//! gitoxide releases `gix` and its `gix-*` crates together, and their types
//! cross crate boundaries. A second version of any of them means a directly
//! declared `gix-*` crate drifted from the version `gix` itself requires
//! (for example, a partial Dependabot group update).
use crate::{Finding, Result};
use std::collections::{BTreeMap, btree_map::Entry};
use std::path::Path;

const LOCKFILE: &str = "Cargo.lock";

pub fn check(root: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let lockfile = std::fs::read_to_string(root.join(LOCKFILE))
        .map_err(|error| format!("{LOCKFILE}: {error}"))?;
    inspect(&lockfile, findings);
    Ok(())
}

fn inspect(lockfile: &str, findings: &mut Vec<Finding>) {
    let mut first_versions = BTreeMap::new();
    let mut package = None;
    for (index, line) in lockfile.lines().enumerate() {
        if line.starts_with('[') {
            package = None;
        } else if let Some(name) = string_value(line, "name") {
            package = Some(name);
        } else if let (Some(name), Some(version)) = (package, string_value(line, "version")) {
            if name != "gix" && !name.starts_with("gix-") {
                continue;
            }
            match first_versions.entry(name) {
                Entry::Vacant(entry) => {
                    entry.insert(version);
                }
                Entry::Occupied(entry) => findings.push(Finding {
                    path: LOCKFILE.into(),
                    line: index + 1,
                    rule: "workspace/gitoxide",
                    message: format!(
                        "{name} {version} duplicates {name} {}; pin every direct gix-* \
                         dependency to the version gix requires, or use its gix re-export",
                        entry.get()
                    ),
                }),
            }
        }
    }
}

/// The value of a `key = "value"` line in Cargo's lockfile format.
fn string_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?
        .strip_prefix(" = \"")?
        .strip_suffix('"')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, version: &str) -> String {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry\"\n\
             dependencies = [\n \"gix-lock 25.0.0\",\n]\n\n"
        )
    }

    fn findings(lockfile: &str) -> Vec<Finding> {
        let mut findings = Vec::new();
        inspect(lockfile, &mut findings);
        findings
    }

    #[test]
    fn a_second_version_of_a_gitoxide_crate_is_reported_at_its_entry() {
        let lockfile = format!(
            "version = 4\n\n{}{}{}{}",
            package("gix", "0.90.0"),
            package("gix-lock", "25.0.0"),
            package("gix-lock", "26.0.1"),
            package("gix", "0.91.0"),
        );
        let found = findings(&lockfile);
        assert_eq!(
            found
                .iter()
                .map(|finding| (finding.rule, finding.line))
                .collect::<Vec<_>>(),
            [("workspace/gitoxide", 21), ("workspace/gitoxide", 29)]
        );
        assert!(
            found[0]
                .message
                .contains("gix-lock 26.0.1 duplicates gix-lock 25.0.0")
        );
        assert_eq!(found[0].path, "Cargo.lock");
    }

    #[test]
    fn one_gitoxide_family_and_duplicates_of_other_crates_are_allowed() {
        let lockfile = format!(
            "version = 4\n\n{}{}{}{}{}",
            package("gix", "0.90.0"),
            package("gix-lock", "26.0.1"),
            package("windows-sys", "0.59.0"),
            package("windows-sys", "0.61.2"),
            package("gixel", "1.0.0"),
        ) + &package("gixel", "2.0.0");
        assert!(findings(&lockfile).is_empty());
    }

    #[test]
    fn dependency_references_and_lockfile_version_are_not_packages() {
        let lockfile = format!(
            "version = 4\n\n{}[[package]]\nname = \"gat\"\nversion = \"0.0.15\"\n\
             dependencies = [\n \"gix 0.88.0\",\n \"gix-url 0.39.0\",\n]\n",
            package("gix", "0.90.0"),
        );
        assert!(findings(&lockfile).is_empty());
    }
}
