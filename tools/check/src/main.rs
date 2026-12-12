//! Repository policy checks, independent of the application dependency graph.
mod lockfile;
mod release;
mod source;
mod workspace;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    path: String,
    line: usize,
    rule: &'static str,
    message: String,
}

/// The source rule groups a policy command runs.
#[derive(Clone, Copy)]
enum Rules {
    Architecture,
    TestHygiene,
    All,
}

impl Rules {
    fn parse(command: &str) -> Option<Self> {
        match command {
            "architecture" => Some(Self::Architecture),
            "test-hygiene" => Some(Self::TestHygiene),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    const fn architecture(self) -> bool {
        matches!(self, Self::Architecture | Self::All)
    }

    const fn hygiene(self) -> bool {
        matches!(self, Self::TestHygiene | Self::All)
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("gat-check: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let root = root().canonicalize()?;
    let Some(command) = arguments.first().and_then(|argument| argument.to_str()) else {
        return Err(
            "usage: gat-check architecture | test-hygiene | all | release BINARY TARGET MAX_GLIBC"
                .into(),
        );
    };
    if command == "release" && arguments.len() == 4 {
        if let Some(reason) = release::check(
            Path::new(&arguments[1]),
            arguments[2].to_str().ok_or("target must be Unicode")?,
            arguments[3]
                .to_str()
                .ok_or("glibc version must be Unicode")?,
        )? {
            eprintln!(
                "{}: [release/abi] {reason}",
                Path::new(&arguments[1]).display()
            );
            return Ok(false);
        }
        println!("release: OK");
        return Ok(true);
    }
    let Some(rules) = Rules::parse(command).filter(|_| arguments.len() == 1) else {
        return Err(
            "unknown command or arguments; use architecture, test-hygiene, all, or release".into(),
        );
    };
    let mut findings = Vec::new();
    if rules.architecture() {
        workspace::check(&root, &mut findings)?;
        lockfile::check(&root, &mut findings)?;
    }
    source::check(&root, rules, &mut findings)?;
    findings.sort();
    findings.dedup();
    for finding in &findings {
        eprintln!(
            "{}:{}: [{}] {}",
            finding.path, finding.line, finding.rule, finding.message
        );
    }
    println!("{command}: {} finding(s)", findings.len());
    Ok(findings.is_empty())
}
