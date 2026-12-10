use super::{cache_root, test_repo};
use crate::common::{assert_ok, gat_with_env};
use gat_core::{oid::Oid, progress::NoopProgress};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const EMPTY_BUCKET: &[u8] =
    b"<ListBucketResult><Name>fixture</Name><IsTruncated>false</IsTruncated></ListBucketResult>";

/// Serve one cold push and fetch through `OpenDAL`'s S3 transport. The GET
/// returns the stored PUT body, so both directions must preserve every byte.
async fn serve_round_trip(listener: TcpListener, key: String) {
    let mut uploaded = None;
    for (expected_method, readiness) in [
        ("GET", true),
        ("HEAD", false),
        ("PUT", false),
        ("GET", true),
        ("GET", false),
    ] {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        let mut request = line.split_whitespace();
        assert_eq!(request.next(), Some(expected_method));
        let target = request.next().unwrap();
        if readiness {
            assert!(target.contains("list-type=2"), "{target}");
            assert!(target.contains("max-keys=1"), "{target}");
        } else {
            assert!(target.ends_with(&key), "{target}");
        }

        let mut length = 0;
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let (status, body): (&str, &[u8]) = match expected_method {
            "GET" if readiness => ("200 OK", EMPTY_BUCKET),
            "HEAD" => ("404 Not Found", b""),
            "PUT" => {
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                uploaded = Some(body);
                ("200 OK", b"")
            }
            "GET" => ("200 OK", uploaded.as_deref().unwrap()),
            _ => unreachable!(),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"fixture\"\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
    }
}

#[test]
fn cold_s3_push_and_fetch_round_trip_without_extra_requests() {
    s3_round_trip(4 * gat_io::TRANSFER_CHUNK_SIZE + 17);
}

#[test]
fn cold_s3_fetch_accepts_the_short_and_exact_chunk_boundaries() {
    for size in [17, gat_io::TRANSFER_CHUNK_SIZE] {
        s3_round_trip(size);
    }
}

fn s3_round_trip(size: usize) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    opendal::init_default_registry();
    let fixture = test_repo();
    let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
        .unwrap()
        .repository_at(fixture.path().to_path_buf());
    let payload: Vec<u8> = (0..=250).cycle().take(size).collect();
    fixture.write("object.bin", &payload);
    test_support::add(&repo, &[PathBuf::from("object.bin")], &NoopProgress).unwrap();
    let oid = Oid::from_bytes(*blake3::hash(&payload).as_bytes());
    let object = cache_root(&repo).object_path_for_test(&oid);

    let listener = runtime
        .block_on(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let mut endpoint = url::Url::parse("s3://fixture").unwrap();
    endpoint
        .query_pairs_mut()
        .append_pair(
            "endpoint",
            &format!("http://{}", listener.local_addr().unwrap()),
        )
        .append_pair("region", "fixture")
        .append_pair("skip_signature", "true");
    let exchange = runtime.spawn(serve_round_trip(listener, gat_io::object_key_oid(&oid)));
    test_support::remote_add_with_default(&repo, "origin", endpoint.into()).unwrap();

    // Reqwest reads the process proxy environment on first use. Isolate
    // the real HTTP exchange without mutating the test runner's environment.
    let proxy_env = [("NO_PROXY", Some("127.0.0.1"))];
    assert_ok(
        &gat_with_env(fixture.path(), &["push"], &proxy_env),
        "push to loopback S3",
    );
    std::fs::remove_file(&object).unwrap();
    assert_ok(
        &gat_with_env(fixture.path(), &["fetch"], &proxy_env),
        "fetch from loopback S3",
    );
    assert_eq!(std::fs::read(object).unwrap(), payload);
    runtime.block_on(exchange).unwrap();
}
