use super::{cache_root, test_repo};
use crate::common::{assert_ok, gat_with_env, stderr};
use gat_core::{oid::Oid, progress::NoopProgress};
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Barrier;

const EMPTY_BUCKET: &[u8] =
    b"<ListBucketResult><Name>fixture</Name><IsTruncated>false</IsTruncated></ListBucketResult>";

/// Reads one request, returning its method, target and body.
async fn read_request(socket: &mut BufReader<TcpStream>) -> (String, String, Vec<u8>) {
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let mut request = line.split_whitespace().map(str::to_owned);
    let (method, target) = (request.next().unwrap(), request.next().unwrap());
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
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (method, target, body)
}

async fn respond(socket: &mut BufReader<TcpStream>, status: &str, body: &[u8]) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"fixture\"\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

/// A bucket behind `listener`, addressed without credentials.
fn loopback_s3(listener: &TcpListener) -> url::Url {
    let mut endpoint = url::Url::parse("s3://fixture").unwrap();
    endpoint
        .query_pairs_mut()
        .append_pair(
            "endpoint",
            &format!("http://{}", listener.local_addr().unwrap()),
        )
        .append_pair("region", "fixture")
        .append_pair("skip_signature", "true");
    endpoint
}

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
        let (method, target, body) = read_request(&mut socket).await;
        assert_eq!(method, expected_method);
        if readiness {
            assert!(target.contains("list-type=2"), "{target}");
            assert!(target.contains("max-keys=1"), "{target}");
        } else {
            assert!(target.ends_with(&key), "{target}");
        }

        let (status, body): (&str, &[u8]) = match expected_method {
            "GET" if readiness => ("200 OK", EMPTY_BUCKET),
            "HEAD" => ("404 Not Found", b""),
            "PUT" => {
                uploaded = Some(body);
                ("200 OK", b"")
            }
            "GET" => ("200 OK", uploaded.as_deref().unwrap()),
            _ => unreachable!(),
        };
        respond(&mut socket, status, body).await;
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
    crate::common::enter_remote_runtime!(runtime);
    let fixture = test_repo();
    let repo = ::test_support::repository(fixture.path());
    let payload: Vec<u8> = (0..=250).cycle().take(size).collect();
    fixture.write("object.bin", &payload);
    test_support::add(&repo, &[PathBuf::from("object.bin")], &NoopProgress).unwrap();
    let oid = Oid::from_bytes(*blake3::hash(&payload).as_bytes());
    let object = cache_root(&repo).object_path_for_test(&oid);

    let listener = runtime
        .block_on(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let endpoint = loopback_s3(&listener);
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

/// Two full native batches and a last one with a single object.
const COLLECTED: usize = 2001;

/// Answer no deletion before all three batches are in flight. The batch of
/// one object fails with `failure`.
async fn serve_collection(listener: TcpListener, listing: String, failure: Option<&'static str>) {
    let listing = Arc::new(listing);
    let batches = Arc::new(Barrier::new(3));
    loop {
        let (socket, _) = listener.accept().await.unwrap();
        let (listing, batches) = (Arc::clone(&listing), Arc::clone(&batches));
        tokio::spawn(async move {
            let mut socket = BufReader::new(socket);
            let (method, target, _) = read_request(&mut socket).await;
            let (status, body) = match method.as_str() {
                "GET" if target.contains("max-keys=1") => ("200 OK", EMPTY_BUCKET),
                "GET" => ("200 OK", listing.as_bytes()),
                "POST" => {
                    batches.wait().await;
                    ("200 OK", &b"<DeleteResult/>"[..])
                }
                "DELETE" => {
                    batches.wait().await;
                    (failure.unwrap_or("204 No Content"), &b""[..])
                }
                _ => panic!("unexpected {method} {target}"),
            };
            respond(&mut socket, status, body).await;
        });
    }
}

#[test]
fn s3_collection_overlaps_batches_and_counts_only_confirmed_deletions() {
    crate::common::enter_remote_runtime!(runtime);
    let mut objects = String::new();
    for index in 0..COLLECTED {
        let oid = Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes());
        write!(
            objects,
            "<Contents><Key>{}</Key><LastModified>2024-01-01T00:00:00.000Z</LastModified>\
             <ETag>fixture</ETag><Size>1</Size></Contents>",
            gat_io::object_key_oid(&oid)
        )
        .unwrap();
    }
    let listing = format!(
        "<ListBucketResult><Name>fixture</Name><IsTruncated>false</IsTruncated>{objects}\
         </ListBucketResult>"
    );
    for failure in [None, Some("403 Forbidden")] {
        let fixture = test_repo();
        let repo = ::test_support::repository(fixture.path());
        let listener = runtime
            .block_on(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)))
            .unwrap();
        let endpoint = loopback_s3(&listener);
        test_support::remote_add_with_default(&repo, "origin", endpoint.into()).unwrap();
        let server = runtime.spawn(serve_collection(listener, listing.clone(), failure));
        let output = gat_with_env(
            fixture.path(),
            &["gc", "--remote", "origin", "--unsafe"],
            &[("NO_PROXY", Some("127.0.0.1"))],
        );
        server.abort();
        let report = stderr(&output);
        if failure.is_some() {
            assert!(!output.status.success());
            assert!(
                report.contains("2000 remote object deletions confirmed"),
                "{report}"
            );
            assert!(report.contains("Additional deletions may have"), "{report}");
        } else {
            assert_ok(&output, "collect a loopback S3 remote");
            assert!(report.contains("deleted 2001 objects"), "{report}");
        }
    }
}
