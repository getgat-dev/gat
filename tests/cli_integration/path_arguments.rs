//! Path arguments resolve against the process working directory, like Git
//! pathspecs, while results stay repository-root-relative.
use crate::common::{
    assert_failure_code, assert_stderr_contains, assert_success, gat, init_repo, stdout,
};
use std::path::Path;

/// Tracked paths as listed from the repository root.
fn tracked(root: &Path) -> Vec<String> {
    listed(root, &["--path", "."])
}

/// Paths `ls-files` selects from `dir`, read from the raw record format
/// (`<oid><TAB><path>`) rather than the human report.
fn listed(dir: &Path, selection: &[&str]) -> Vec<String> {
    let args = [&["ls-files", "--format", "raw"], selection].concat();
    run(dir, &args)
        .lines()
        .filter_map(|record| record.split_once('\t'))
        .map(|(_, path)| path.to_owned())
        .collect()
}

fn run(dir: &Path, args: &[&str]) -> String {
    let out = gat(dir, args);
    assert_success(dir, args, &out);
    stdout(&out)
}

fn fixture() -> test_support::TestRepo {
    let repo = init_repo();
    for path in ["top.bin", "data/a.bin", "data/sub/b.bin", "data/sub/c.txt"] {
        repo.write(path, path);
    }
    repo
}

#[test]
fn add_resolves_literals_globs_and_dot_from_a_subdirectory() {
    let repo = fixture();
    let data = repo.path().join("data");

    run(&data, &["add", "sub/b.bin"]);
    assert_eq!(tracked(repo.path()), ["data/sub/b.bin"]);

    // `*.bin` is anchored at `data/`: neither `top.bin` nor `data/sub/` match.
    let added = run(&data, &["add", "*.bin"]);
    assert!(added.contains("data/a.bin"), "{added}");
    assert_eq!(tracked(repo.path()), ["data/a.bin", "data/sub/b.bin"]);

    run(&data.join("sub"), &["add", "."]);
    run(&data.join("sub"), &["add", "../../top.bin"]);
    assert_eq!(
        tracked(repo.path()),
        ["data/a.bin", "data/sub/b.bin", "data/sub/c.txt", "top.bin"]
    );
}

#[test]
fn local_mount_urls_are_saved_relative_to_the_destination_root() {
    use crate::common::{assert_ok, commit_all, git};

    let parent = tempfile::tempdir().unwrap();
    let repository = |name: &str| {
        let path = parent.path().join(name);
        std::fs::create_dir(&path).unwrap();
        assert_ok(&git(&path, &["init", "-q", "-b", "main"]), "git init");
        path
    };
    for name in ["original", "replacement"] {
        let source = repository(name);
        let lock = format!(
            "{}\n{}\t{name}.bin\n",
            gat_core::lock::VERSION,
            "a".repeat(64)
        );
        std::fs::write(source.join("gat.lock"), lock).unwrap();
        commit_all(&source, name);
    }

    let root = repository("consumer");
    let nested = root.join("nested");
    let other = root.join("other");
    std::fs::create_dir(&nested).unwrap();
    std::fs::create_dir(&other).unwrap();
    let config = || std::fs::read_to_string(root.join("gat.yaml")).unwrap();

    run(
        &nested,
        &["mount", "add", "models", "../../original", "../vendor"],
    );
    assert!(config().contains("url: ../original"));
    run(&other, &["mount", "update", "models"]);
    assert_eq!(tracked(&root), ["vendor/original.bin"]);

    run(
        &other,
        &["mount", "update", "models", "--url", "../../replacement"],
    );
    assert!(config().contains("url: ../replacement"));
    run(&root, &["mount", "update", "models"]);
    assert_eq!(tracked(&root), ["vendor/replacement.bin"]);
}

/// `root` spelled as discovery sees it from inside: Unix reports the working
/// directory with symlinks resolved (macOS temporary directories live
/// behind `/var -> /private/var`), while Windows keeps the spelling the
/// child was started with.
fn as_discovered(root: &Path) -> std::path::PathBuf {
    if cfg!(unix) {
        std::fs::canonicalize(root).unwrap()
    } else {
        root.to_path_buf()
    }
}

#[test]
fn absolute_arguments_inside_the_work_tree_are_accepted() {
    let repo = fixture();
    let absolute = as_discovered(repo.path()).join("data").join("a.bin");
    run(
        &repo.path().join("data").join("sub"),
        &["add", absolute.to_str().unwrap()],
    );
    assert_eq!(tracked(repo.path()), ["data/a.bin"]);
}

#[test]
fn arguments_escaping_the_work_tree_fail_with_a_typed_error() {
    let repo = fixture();
    let data = repo.path().join("data");
    for args in [
        ["add", "../../outside.bin"].as_slice(),
        ["ls-files", "--path", "../.."].as_slice(),
    ] {
        let out = gat(&data, args);
        assert_failure_code(&data, args, &out, 1);
        assert_stderr_contains(&data, args, &out, "This path is outside the repository");
    }
    let outside = repo.path().parent().unwrap().join("elsewhere.bin");
    let args = ["add", outside.to_str().unwrap()];
    let out = gat(&data, &args);
    assert_stderr_contains(&data, &args, &out, "This path is outside the repository");
}

#[test]
fn rm_and_mv_resolve_against_the_current_directory() {
    let repo = fixture();
    run(repo.path(), &["add", "data", "top.bin"]);
    let sub = repo.path().join("data").join("sub");
    run(&sub, &["mv", "b.bin", "../moved.bin"]);
    assert!(repo.path().join("data/moved.bin").is_file());
    run(&sub, &["rm", "*.txt"]);
    run(&sub, &["rm", "--cached", "../a.bin"]);
    assert!(repo.path().join("data/a.bin").is_file());
    assert!(!repo.path().join("data/sub/c.txt").exists());
    // Emptied by the commands above, but still the directory they ran in.
    assert!(sub.is_dir());
    assert_eq!(tracked(repo.path()), ["data/moved.bin", "top.bin"]);
}

#[test]
fn selection_paths_resolve_against_the_current_directory() {
    let repo = fixture();
    run(repo.path(), &["add", "data", "top.bin"]);
    let data = repo.path().join("data");

    assert_eq!(
        listed(&data, &["--path", "sub"]),
        ["data/sub/b.bin", "data/sub/c.txt"]
    );
    assert_eq!(
        listed(&data, &["--path", "./sub", "--include", "*.bin"]),
        ["data/sub/b.bin"]
    );
    assert_eq!(listed(&data, &["--path", ".."]), tracked(repo.path()));
    // An omitted `--path` still means the whole repository.
    assert_eq!(
        listed(&data, &["--include", "**/*.bin"]),
        ["data/a.bin", "data/sub/b.bin", "top.bin"]
    );

    let status = run(&data, &["status", "--path", "sub"]);
    assert!(!status.contains("no tracked files match"), "{status}");
    std::fs::remove_file(data.join("sub/b.bin")).unwrap();
    let status = run(&data, &["status", "--path", "sub"]);
    assert!(status.contains("data/sub/b.bin"), "{status}");
    let status = run(&data, &["status", "--path", "."]);
    assert!(status.contains("data/sub/b.bin"), "{status}");

    run(&data, &["sync", "--path", "sub"]);
    assert!(data.join("sub/b.bin").is_file());

    run(&data, &["selection", "add", "nested", "--path", "sub"]);
    let show = run(repo.path(), &["selection", "show", "nested"]);
    assert!(show.contains("data/sub"), "{show}");
}

#[test]
fn glob_metacharacters_in_the_current_directory_are_literal() {
    let repo = init_repo();
    for path in ["d[1]/a.bin", "d1/x.bin", "d[1]/b.txt"] {
        repo.write(path, path);
    }
    let dir = repo.path().join("d[1]");
    run(&dir, &["add", "*.bin"]);
    assert_eq!(tracked(repo.path()), ["d[1]/a.bin"]);
    run(&dir, &["add", "b.txt"]);
    run(&dir, &["rm", "--cached", "*.txt"]);
    assert_eq!(tracked(repo.path()), ["d[1]/a.bin"]);
}

#[cfg(unix)]
#[test]
fn a_symlinked_working_directory_anchors_at_its_physical_location() {
    let repo = fixture();
    run(repo.path(), &["add", "data"]);
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("data-link");
    std::os::unix::fs::symlink(repo.path().join("data"), &link).unwrap();

    assert_eq!(
        listed(&link, &["--path", "sub"]),
        ["data/sub/b.bin", "data/sub/c.txt"]
    );
}

#[test]
fn relative_arguments_from_inside_the_git_directory_fail_with_a_typed_error() {
    let repo = fixture();
    run(repo.path(), &["add", "data"]);
    let git_dir = repo.path().join(".git").join("refs");
    for args in [
        ["ls-files", "--path", "."].as_slice(),
        ["add", "a.bin"].as_slice(),
    ] {
        let out = gat(&git_dir, args);
        assert_failure_code(&git_dir, args, &out, 1);
        assert_stderr_contains(
            &git_dir,
            args,
            &out,
            "Relative paths need a current directory in the working tree",
        );
    }
    // Commands without path arguments, and absolute arguments, still work.
    assert_eq!(
        listed(&git_dir, &[]),
        ["data/a.bin", "data/sub/b.bin", "data/sub/c.txt"]
    );
    let absolute = as_discovered(repo.path()).join("data").join("sub");
    assert_eq!(
        listed(&git_dir, &["--path", absolute.to_str().unwrap()]),
        ["data/sub/b.bin", "data/sub/c.txt"]
    );
}

#[test]
fn git_tracking_hint_keeps_a_subdirectory_path_literal_and_root_relative() {
    use crate::common::{assert_ok, git, stderr};
    let repo = init_repo();
    let root = repo.path();
    for path in ["dir/two words.bin", "dir/two", "words.bin"] {
        repo.write(path, path);
    }
    assert_ok(&git(root, &["add", "--", "dir", "words.bin"]), "git add");
    let result = gat(&root.join("dir"), &["add", "two words.bin"]);
    assert_eq!(result.status.code(), Some(1));
    let err = stderr(&result)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(err.matches("dir/two words.bin").count(), 1, "{err}");
    assert!(
        err.contains("`git --literal-pathspecs rm --cached -- <path>` from the repository root"),
        "{err}"
    );
    assert!(err.contains("one shell-quoted argument"), "{err}");
    let preview = git(
        root,
        &[
            "--literal-pathspecs",
            "rm",
            "--cached",
            "--dry-run",
            "--",
            "dir/two words.bin",
        ],
    );
    assert_ok(&preview, "git rm --dry-run");
    let selected = stdout(&preview);
    assert_eq!(selected.lines().count(), 1, "{selected}");
    assert!(selected.contains("dir/two words.bin"), "{selected}");
}

/// The name fails in the filesystem itself, whoever runs the test. The error
/// names the path as the repository tracks it, not where the clone lives.
#[cfg(unix)]
#[test]
fn an_inaccessible_path_is_named_relative_to_the_repository() {
    let repo = init_repo();
    let dir = repo.path();
    std::fs::write(dir.join("a.bin"), b"a").unwrap();
    run(dir, &["add", "a.bin"]);
    let unusable = format!("{}/a.bin", "x".repeat(300));

    let moved = gat(dir, &["mv", "a.bin", &unusable]);
    let lock = std::fs::read_to_string(dir.join("gat.lock")).unwrap();
    std::fs::write(
        dir.join("gat.lock"),
        lock.replace("\ta.bin", &format!("\t{unusable}")),
    )
    .unwrap();
    let synced = gat(dir, &["sync"]);

    for output in [moved, synced] {
        assert_eq!(output.status.code(), Some(1));
        let message = crate::common::stderr(&output);
        assert!(message.contains("Could not access this path"), "{message}");
        assert!(message.contains(&unusable), "{message}");
        assert!(!message.contains(dir.to_str().unwrap()), "{message}");
    }
}
