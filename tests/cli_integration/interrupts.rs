//! Signals during a real command's outstanding HTTP request.
use crate::common::{assert_ok, commit_all, gat, gat_bin, init_repo, isolated_child_env};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn interrupted_transfers_exit_with_signal_status_and_hooks_stay_quiet() {
    let repo = init_repo();
    repo.write("asset.bin", "payload");
    assert_ok(&gat(repo.path(), &["add", "asset.bin"]), "add asset");
    commit_all(repo.path(), "asset");
    // Interrupt push both during initial readiness and during the HEAD probe.
    // Sync and the hook need a missing local object.
    for (args, signal, code, interrupt_readiness) in [
        (vec!["push"], "-INT", 130, true),
        (vec!["push"], "-INT", 130, false),
        (vec!["push"], "-TERM", 143, false),
        (vec!["sync", "--fetch"], "-INT", 130, false),
        (
            vec!["hook", "post-checkout", "", "", "1"],
            "-INT",
            130,
            false,
        ),
    ] {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut url = url::Url::parse("s3://fixture").unwrap();
        url.query_pairs_mut()
            .append_pair(
                "endpoint",
                &format!("http://{}", listener.local_addr().unwrap()),
            )
            .append_pair("region", "fixture")
            .append_pair("skip_signature", "true");
        repo.write("gat.yaml", format!("remotes:\n  default: origin\n  origin:\n    url: '{url}'\nsync:\n  auto_fetch: true\n"));
        let sync = args[0] == "sync";
        let hook = args[0] == "hook";
        if sync {
            // The first pass restores local.bin before fetching asset.bin.
            // Leave asset.bin missing for the hook as well.
            std::fs::remove_dir_all(repo.path().join(".gat/objects")).unwrap();
            std::fs::remove_file(repo.path().join("asset.bin")).unwrap();
            repo.write("local.bin", "cached");
            assert_ok(&gat(repo.path(), &["add", "local.bin"]), "add cached file");
            std::fs::remove_file(repo.path().join("local.bin")).unwrap();
        }
        let (ready, request) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    headers.push(byte[0]);
                }
                let headers = String::from_utf8(headers).unwrap();
                if !interrupt_readiness && headers.lines().next().unwrap().contains("list-type=2") {
                    let body = "<ListBucketResult><Name>fixture</Name><IsTruncated>false</IsTruncated></ListBucketResult>";
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    continue;
                }
                ready.send(headers).unwrap();
                // No response until the client cancels. EOF proves the command
                // dropped this request; there is no sleep or timed failure trigger.
                let mut byte = [0];
                // `read_exact` retries when a signal interrupts the read.
                let end = stream.read_exact(&mut byte).unwrap_err();
                assert_eq!(end.kind(), std::io::ErrorKind::UnexpectedEof);
                break;
            }
        });
        let mut command = Command::new(gat_bin());
        command
            .args(&args)
            .current_dir(repo.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolated_child_env(&mut command);
        command.env("NO_PROXY", "127.0.0.1");
        let mut child = test_support::ChildGuard::spawn(command);
        let headers = request.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            headers.starts_with(if hook || sync || interrupt_readiness {
                "GET "
            } else {
                "HEAD "
            }),
            "{headers}"
        );
        assert_eq!(headers.contains("list-type=2"), interrupt_readiness);
        assert!(
            Command::new("kill")
                .args([signal, &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        server.join().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(code));
        if sync || hook {
            assert!(!repo.path().join("asset.bin").exists());
            assert_eq!(repo.read("local.bin"), "cached");
        } else {
            assert_eq!(repo.read("asset.bin"), "payload");
        }
        let mut stdout = String::new();
        child
            .take_stdout()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        let mut stderr = String::new();
        child
            .take_stderr()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(stdout.is_empty(), "{stdout}");
        if hook {
            assert!(stderr.is_empty(), "{stderr}");
        } else {
            assert_eq!(stderr.matches("Interrupted").count(), 1, "{stderr}");
            assert_eq!(stderr.contains("restored 1 file"), sync, "{stderr}");
            assert!(!stderr.contains("hint:"), "{stderr}");
        }
        assert!(!stderr.contains("complete"), "{stderr}");
    }
}

/// A pass that fails midway still says which files it had already restored.
#[test]
fn a_failed_sync_reports_the_files_it_restored_first() {
    let repo = init_repo();
    for path in ["a/one.bin", "a/two.bin", "z/last.bin"] {
        repo.write(path, path);
    }
    assert_ok(&gat(repo.path(), &["add", "a", "z"]), "add files");
    for path in ["a/one.bin", "a/two.bin", "z/last.bin"] {
        std::fs::remove_file(repo.path().join(path)).unwrap();
    }
    std::fs::remove_file(repo.path().join(".gitignore")).unwrap();
    std::fs::create_dir(repo.path().join(".gitignore")).unwrap();

    let output = gat(repo.path(), &["sync"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(".gitignore is not a regular file"),
        "{stderr}"
    );
    assert!(stderr.contains("restored 3 files"), "{stderr}");
}
