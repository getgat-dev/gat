//! Async object bodies and their conservative payload-buffer requirements.

use super::{NetworkRemote, RemoteClient, RemoteError, classify_opendal_error, tuning};
use bytes::Buf;
use futures::StreamExt;
use gat_core::oid::Oid;

pub const TRANSFER_CHUNK_SIZE: usize = 1024 * 1024;

/// Payload one network download retains across suspension points, whatever
/// the object's size. The reader streams one GET without read-ahead, and the
/// receiver moves one chunk buffer between it and the cache without
/// overlapping a second. While that chunk is staged, the reader retains at
/// most the unconsumed tail of one transport frame, which is itself limited
/// to one chunk, so less than one chunk. Inline incremental hash/ingest
/// storage is included as for file receives.
///
/// Between suspension points the peak is higher: detaching a frame's tail
/// copies it while the frame and the filled chunk are still alive, with no
/// await in between, so momentarily the chunk, the frame (whose transport
/// allocation Gat does not control) and a copy of almost a whole frame
/// coexist, close to three chunks of Gat-visible payload.
pub const DOWNLOAD_BUFFER_BYTES: usize =
    2 * TRANSFER_CHUNK_SIZE + std::mem::size_of::<crate::CacheIngest>();

/// Backend options are opaque; the coordinator only sees retained payload cost.
/// Only [`RemoteClient::prepare_write`] creates one, and only for a network
/// remote.
#[derive(Clone)]
pub struct PreparedRemoteWrite {
    options: opendal::options::WriteOptions,
    part_bytes: usize,
    buffer_bytes: usize,
    size: u64,
}

impl PreparedRemoteWrite {
    #[must_use]
    pub const fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }
    /// Whether the object is written in one request rather than streamed.
    #[must_use]
    pub const fn whole_object(&self) -> bool {
        self.size <= self.part_bytes as u64
    }
    /// The size of every buffer passed to [`AsyncRemoteWriter::write`] but the
    /// last, which ends the object.
    #[must_use]
    pub const fn part_bytes(&self) -> usize {
        self.part_bytes
    }
}

/// One object's body, read from the remote in bounded chunks.
pub struct RemoteRead(Chunks<opendal::BufferStream>);

impl RemoteRead {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, RemoteError> {
        self.next_into(Vec::new()).await
    }

    /// Read one chunk, reusing a bounded buffer returned by the previous
    /// downstream write. An empty buffer grows only as bytes arrive. A
    /// shorter chunk means EOF was reached, and the next call returns `None`.
    pub async fn next_into(&mut self, bytes: Vec<u8>) -> Result<Option<Vec<u8>>, RemoteError> {
        self.0.next_into(bytes).await
    }
}

/// Regroups a stream of transport frames into transfer chunks.
struct Chunks<S> {
    stream: S,
    pending: opendal::Buffer,
    emitted_full_chunk: bool,
    eof: bool,
}

impl<S> Chunks<S>
where
    S: futures::Stream<Item = opendal::Result<opendal::Buffer>> + Unpin,
{
    const fn new(stream: S) -> Self {
        Self {
            stream,
            pending: opendal::Buffer::new(),
            emitted_full_chunk: false,
            eof: false,
        }
    }

    async fn next_into(&mut self, mut bytes: Vec<u8>) -> Result<Option<Vec<u8>>, RemoteError> {
        check_buffer(bytes.capacity(), TRANSFER_CHUNK_SIZE)?;
        bytes.clear();
        while !self.eof && bytes.len() < TRANSFER_CHUNK_SIZE {
            if self.pending.is_empty() {
                let Some(buffer) = self.stream.next().await else {
                    self.eof = true;
                    break;
                };
                let buffer = buffer.map_err(classify_opendal_error)?;
                if buffer.len() > TRANSFER_CHUNK_SIZE {
                    return Err(buffer_limit(buffer.len(), TRANSFER_CHUNK_SIZE));
                }
                self.pending = buffer;
                if self.pending.is_empty() {
                    continue;
                }
            }
            let length = self
                .pending
                .chunk()
                .len()
                .min(TRANSFER_CHUNK_SIZE - bytes.len());
            let needed = bytes.len() + length;
            if needed > bytes.capacity() {
                // Start with the bytes received, since most small objects
                // finish in the first chunk and need no megabyte reservation.
                // Grow geometrically for fragmented input, capped to the
                // admitted chunk size. After one full chunk, allocate the
                // whole capacity once per chunk for the streaming path.
                let capacity = if self.emitted_full_chunk {
                    TRANSFER_CHUNK_SIZE
                } else {
                    needed.max((bytes.capacity() * 2).min(TRANSFER_CHUNK_SIZE))
                };
                bytes.reserve_exact(capacity - bytes.len());
            }
            bytes.extend_from_slice(&self.pending.chunk()[..length]);
            self.pending.advance(length);
            // Advancing OpenDAL's segmented buffer to zero leaves its backing
            // parts owned. Release them before yielding or awaiting more data.
            if self.pending.is_empty() {
                self.pending = opendal::Buffer::new();
            }
        }
        self.emitted_full_chunk = bytes.len() == TRANSFER_CHUNK_SIZE;
        retain_download_remainder(&mut self.pending);
        Ok((!bytes.is_empty()).then_some(bytes))
    }
}

// A transport slice can hide a much larger allocation. Only its unconsumed
// tail crosses a Gat suspension boundary, so detach that tail before yielding.
// Fully consumed frames are dropped without this additional copy.
fn retain_download_remainder(pending: &mut opendal::Buffer) {
    if !pending.is_empty() {
        *pending = pending.to_vec().into();
    }
}

/// Uploads exactly the prepared number of bytes, or publishes nothing.
pub struct AsyncRemoteWriter {
    client: RemoteClient,
    oid: Oid,
    /// Absent once [`Self::close`] discarded the upload.
    inner: Option<opendal::Writer>,
    conditional: bool,
    part_bytes: usize,
    remaining: u64,
}

impl AsyncRemoteWriter {
    /// Send the next part, whose allocation is retained until it is stored.
    ///
    /// # Errors
    /// [`RemoteError::SourceSizeChanged`] when `bytes` is not the next
    /// [`PreparedRemoteWrite::part_bytes`] or the rest of the prepared size,
    /// before any of it is sent.
    ///
    /// # Panics
    /// After [`Self::close`] discarded the upload.
    pub async fn write(&mut self, bytes: Vec<u8>) -> Result<(), RemoteError> {
        // The provider's part limit and the reservation both rely on
        // full parts and on the prepared size.
        let length = bytes.len() as u64;
        if length != self.remaining.min(self.part_bytes as u64) {
            return Err(RemoteError::SourceSizeChanged);
        }
        check_buffer(bytes.capacity(), self.part_bytes)?;
        self.remaining -= length;
        self.inner
            .as_mut()
            .expect("a closed writer accepts no data")
            .write(bytes)
            .await
            .map_err(classify_opendal_error)
    }

    /// Publish the object. The object is available when another publisher won
    /// the race to create it, or when only the response to our own request was
    /// lost, so that also succeeds.
    ///
    /// # Errors
    /// [`RemoteError::SourceSizeChanged`] when bytes are missing. The caller
    /// must abort after any error.
    ///
    /// # Panics
    /// After an earlier call discarded the upload.
    pub async fn close(&mut self) -> Result<(), RemoteError> {
        if self.remaining > 0 {
            return Err(RemoteError::SourceSizeChanged);
        }
        let inner = self.inner.as_mut().expect("a writer closes once");
        let Err(error) = inner.close().await else {
            return Ok(());
        };
        let undecided = match create_conflict(&error).filter(|_| self.conditional) {
            Some(CreateConflict::Exists) => {
                // Our multipart upload still holds storage. Failing to discard
                // it does not make the published object unavailable.
                let _ = self.abort().await;
                return Ok(());
            }
            Some(CreateConflict::Undecided) => true,
            None => may_have_completed(&error),
        };
        // The caller's abort reports an upload that cannot be discarded.
        if !undecided || self.abort().await.is_err() {
            return Err(classify_opendal_error(error));
        }
        self.inner = None;
        self.client.resolve_undecided(&self.oid, error).await
    }

    /// Discard an unfinished upload, so that its parts hold no storage.
    ///
    /// # Errors
    /// An upload that may still exist.
    pub async fn abort(&mut self) -> Result<(), RemoteError> {
        match &mut self.inner {
            Some(inner) => {
                abort_with_timeout(self.client.network().io_timeout, inner.abort()).await
            }
            None => Ok(()),
        }
    }
}

/// Bound the whole cleanup attempt, including shared request admission and
/// backend retries. Ordinary transfer cancellation does not interrupt cleanup.
///
/// An upload the remote no longer knows needs no cleanup: an interrupted
/// request, or an attempt whose response was lost, already ended it.
async fn abort_with_timeout(
    timeout: std::time::Duration,
    abort: impl std::future::Future<Output = opendal::Result<()>>,
) -> Result<(), RemoteError> {
    match tokio::time::timeout(timeout, abort).await {
        Ok(Err(error)) if error.kind() != opendal::ErrorKind::NotFound => {
            Err(classify_opendal_error(error))
        }
        Ok(_) => Ok(()),
        Err(_) => Err(RemoteError::CleanupTimedOut),
    }
}

/// Why a remote refused to create an object.
enum CreateConflict {
    /// Another publisher created it.
    Exists,
    /// Another request for it was in progress, which may since have created or
    /// deleted it, or failed.
    Undecided,
}

fn create_conflict(error: &opendal::Error) -> Option<CreateConflict> {
    match error.kind() {
        opendal::ErrorKind::AlreadyExists | opendal::ErrorKind::ConditionNotMatch => {
            Some(CreateConflict::Exists)
        }
        opendal::ErrorKind::Conflict => Some(CreateConflict::Undecided),
        _ => None,
    }
}

/// Whether a multipart upload may have published its object although the remote
/// rejected the request to complete it. A repeated request whose first response
/// was lost finds no upload left, which providers report as a missing or an
/// unexpected resource. An unreachable remote cannot decide it either.
fn may_have_completed(error: &opendal::Error) -> bool {
    match error.kind() {
        opendal::ErrorKind::NotFound => true,
        opendal::ErrorKind::Unexpected => {
            super::cause::<super::deadline::TransitFailure>(error).is_none()
        }
        _ => false,
    }
}

const fn buffer_limit(required_bytes: usize, limit_bytes: usize) -> RemoteError {
    RemoteError::PayloadLimitExceeded {
        required_bytes,
        limit_bytes,
    }
}

const fn check_buffer(capacity: usize, limit: usize) -> Result<(), RemoteError> {
    // A short payload can retain a large allocation across asynchronous
    // boundaries, so checking length alone would not protect the envelope.
    if capacity > limit {
        return Err(buffer_limit(capacity, limit));
    }
    Ok(())
}

/// A network-remote object read. Only [`RemoteClient::prepare_read`] creates
/// one, and only for a network remote, so async reads never bypass a file
/// remote's admitted file transfer.
pub struct PreparedRemoteRead(Oid);

/// How one object is read: file remotes through an admitted local transfer,
/// network remotes through async object I/O.
pub enum PreparedObjectRead {
    File(super::PreparedFileRead),
    Network(PreparedRemoteRead),
}

/// How one object is written: file remotes through an admitted local
/// transfer, network remotes through async object I/O.
#[allow(
    clippy::large_enum_variant,
    reason = "Returned once per object and unpacked at once; boxing adds a per-object allocation"
)]
pub enum PreparedObjectWrite {
    File(super::PreparedFileWrite),
    Network(PreparedRemoteWrite),
}

impl RemoteClient {
    /// Pure preparation; physical work starts only after local admission.
    #[must_use]
    pub fn prepare_read(&self, oid: Oid) -> PreparedObjectRead {
        match self.prepare_file_read(oid) {
            Some(read) => PreparedObjectRead::File(read),
            None => PreparedObjectRead::Network(PreparedRemoteRead(oid)),
        }
    }

    /// Pure preparation; physical work starts only after local admission.
    ///
    /// # Errors
    ///
    /// For a network remote, any error choosing write options, or
    /// [`RemoteError::PayloadLimitExceeded`] when the write cannot fit
    /// `buffer_limit_bytes`.
    pub fn prepare_write(
        &self,
        oid: &Oid,
        size: u64,
        buffer_limit_bytes: usize,
    ) -> Result<PreparedObjectWrite, RemoteError> {
        match self.prepare_file_write(oid, size) {
            Some(write) => Ok(PreparedObjectWrite::File(write)),
            None => self
                .prepare_network_write(size, buffer_limit_bytes)
                .map(PreparedObjectWrite::Network),
        }
    }

    fn prepare_network_write(
        &self,
        size: u64,
        buffer_limit_bytes: usize,
    ) -> Result<PreparedRemoteWrite, RemoteError> {
        let NetworkRemote {
            capability,
            max_parts,
            ..
        } = *self.network();
        let part_bytes = tuning::part_size(size, capability, max_parts)?;
        let mut concurrent = tuning::part_concurrency(size, max_parts);
        let reservation =
            |concurrent| tuning::upload_reservation(size, part_bytes, concurrent, max_parts);
        if reservation(concurrent) > buffer_limit_bytes {
            concurrent = 1;
        }
        let buffer_bytes = reservation(concurrent);
        check_buffer(buffer_bytes, buffer_limit_bytes)?;
        Ok(PreparedRemoteWrite {
            // The writer passes whole parts, so `OpenDAL` must not regroup
            // them into chunks of its own.
            options: opendal::options::WriteOptions {
                concurrent,
                if_not_exists: capability.write_with_if_not_exists(),
                ..Default::default()
            },
            part_bytes,
            buffer_bytes,
            size,
        })
    }

    pub async fn open_read(&self, read: PreparedRemoteRead) -> Result<RemoteRead, RemoteError> {
        let PreparedRemoteRead(oid) = read;
        let reader = self
            .network()
            .operator
            .reader_options(
                &crate::cache::object_key_oid(&oid),
                opendal::options::ReaderOptions {
                    concurrent: 1,
                    prefetch: 0,
                    ..Default::default()
                },
            )
            .await
            .map_err(classify_opendal_error)?;
        let stream = reader
            .into_stream(..)
            .await
            .map_err(classify_opendal_error)?;
        Ok(RemoteRead(Chunks::new(stream)))
    }

    /// Publish a whole object in one request. The object is available when
    /// another publisher won the race to create it, so that also succeeds.
    ///
    /// # Errors
    /// [`RemoteError::SourceSizeChanged`] when `bytes` does not have the
    /// prepared size, before any request.
    pub async fn write_object(
        &self,
        oid: &Oid,
        bytes: Vec<u8>,
        prepared: PreparedRemoteWrite,
    ) -> Result<(), RemoteError> {
        if bytes.len() as u64 != prepared.size {
            return Err(RemoteError::SourceSizeChanged);
        }
        check_buffer(bytes.capacity(), prepared.buffer_bytes)?;
        let conditional = prepared.options.if_not_exists;
        let Err(error) = self
            .network()
            .operator
            .write_options(&crate::cache::object_key_oid(oid), bytes, prepared.options)
            .await
        else {
            return Ok(());
        };
        match create_conflict(&error).filter(|_| conditional) {
            Some(CreateConflict::Exists) => Ok(()),
            Some(CreateConflict::Undecided) => self.resolve_undecided(oid, error).await,
            None => Err(classify_opendal_error(error)),
        }
    }

    /// Succeeds if `oid` is published although publishing it failed with
    /// `error`, and otherwise fails with that error.
    async fn resolve_undecided(&self, oid: &Oid, error: opendal::Error) -> Result<(), RemoteError> {
        match self.contains_object(oid).await {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(classify_opendal_error(error)),
        }
    }

    pub async fn open_writer(
        &self,
        oid: &Oid,
        prepared: PreparedRemoteWrite,
    ) -> Result<AsyncRemoteWriter, RemoteError> {
        let conditional = prepared.options.if_not_exists;
        let inner = self
            .network()
            .operator
            .writer_options(&crate::cache::object_key_oid(oid), prepared.options)
            .await
            .map_err(classify_opendal_error)?;
        Ok(AsyncRemoteWriter {
            client: self.clone(),
            oid: *oid,
            part_bytes: prepared.part_bytes,
            remaining: prepared.size,
            inner: Some(inner),
            conditional,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn segmented_download_preserves_bytes_across_output_boundaries() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let payload: Vec<u8> = (0..=255)
            .cycle()
            .take(2 * TRANSFER_CHUNK_SIZE + 13)
            .collect();
        let fixture = HttpFixture::new(payload.clone(), "200 OK");
        let client = fixture.client();
        runtime.block_on(async {
            let mut reader = client
                .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                .await
                .unwrap();
            reader.0.pending = vec![
                bytes::Bytes::from_static(b"first"),
                bytes::Bytes::from_static(b"second"),
            ]
            .into();
            let mut actual = Vec::new();
            while let Some(chunk) = reader.next().await.unwrap() {
                assert!(chunk.len() <= TRANSFER_CHUNK_SIZE);
                actual.extend(chunk);
            }
            let mut expected = b"firstsecond".to_vec();
            expected.extend(payload);
            assert_eq!(actual, expected);
            assert!(reader.next().await.unwrap().is_none());
        });
    }

    /// A reader over `frames`, each of the given length, as the transport
    /// would deliver them.
    fn framed(
        frames: &[usize],
    ) -> Chunks<impl futures::Stream<Item = opendal::Result<opendal::Buffer>> + Unpin> {
        let frames: Vec<_> = frames
            .iter()
            .map(|length| Ok(opendal::Buffer::from(vec![42; *length])))
            .collect();
        Chunks::new(futures::stream::iter(frames))
    }

    /// Reads every chunk the way the receiver does, handing each chunk back
    /// as the next read's buffer, and returns the chunk lengths and the peak
    /// payload retained across a suspension point.
    fn receive_all(
        mut reader: Chunks<impl futures::Stream<Item = opendal::Result<opendal::Buffer>> + Unpin>,
    ) -> (Vec<usize>, usize) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut buffer = Vec::new();
            let mut lengths = Vec::new();
            let mut peak = 0;
            while let Some(chunk) = reader.next_into(buffer).await.unwrap() {
                // The receiver stages this chunk while the reader keeps only
                // its pending tail, part of a single frame.
                assert!(reader.pending.len() < TRANSFER_CHUNK_SIZE);
                peak = peak.max(chunk.capacity() + reader.pending.len());
                lengths.push(chunk.len());
                buffer = chunk;
            }
            assert!(reader.next_into(Vec::new()).await.unwrap().is_none());
            (lengths, peak)
        })
    }

    /// The worst reachable straddle: a frame one byte short of a chunk, then
    /// a frame of the largest accepted size, leaves all but one byte of that
    /// frame pending while the receiver stages the full chunk.
    #[test]
    fn reserved_download_buffer_covers_the_worst_reachable_straddle() {
        let chunk = TRANSFER_CHUNK_SIZE;
        let (lengths, peak) = receive_all(framed(&[chunk - 1, chunk, chunk, 17]));
        assert_eq!(lengths, [chunk, chunk, chunk, 16]);
        assert_eq!(peak, 2 * chunk - 1);
        assert!(peak <= DOWNLOAD_BUFFER_BYTES);
    }

    /// An object of exactly whole chunks ends with an empty read, which the
    /// receiver publishes without a tail.
    #[test]
    fn an_object_of_whole_chunks_ends_with_an_empty_read() {
        let chunk = TRANSFER_CHUNK_SIZE;
        for frames in [vec![chunk, chunk], vec![chunk / 2, chunk, chunk / 2]] {
            let (lengths, _) = receive_all(framed(&frames));
            assert_eq!(lengths, [chunk, chunk], "frames {frames:?}");
        }
    }

    #[test]
    fn consumed_download_buffers_release_backing_owners_before_returning() {
        struct Payload {
            bytes: Vec<u8>,
            dropped: Arc<AtomicBool>,
        }
        impl AsRef<[u8]> for Payload {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "200 OK");
        let client = fixture.client();
        runtime.block_on(async {
            for segmented in [false, true] {
                let dropped = Arc::new(AtomicBool::new(false));
                let backing = bytes::Bytes::from_owner(Payload {
                    bytes: vec![42; TRANSFER_CHUNK_SIZE],
                    dropped: Arc::clone(&dropped),
                });
                let mut reader = client
                    .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                    .await
                    .unwrap();
                reader.0.pending = if segmented {
                    vec![backing.slice(..17), backing.slice(17..)].into()
                } else {
                    backing.clone().into()
                };
                drop(backing);
                assert!(!dropped.load(Ordering::Acquire));
                let chunk = reader.next().await.unwrap().unwrap();
                assert_eq!(chunk, vec![42; TRANSFER_CHUNK_SIZE]);
                assert!(reader.0.pending.is_empty());
                assert!(
                    dropped.load(Ordering::Acquire),
                    "a consumed buffer must not retain backing storage until the next read"
                );
            }
        });
    }

    #[test]
    fn download_remainder_does_not_retain_hidden_transport_backing() {
        struct Payload(Arc<Vec<u8>>);
        impl AsRef<[u8]> for Payload {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        for segmented in [false, true] {
            let allocation = Arc::new(vec![42; 8 * TRANSFER_CHUNK_SIZE]);
            let owner = Arc::downgrade(&allocation);
            let backing = bytes::Bytes::from_owner(Payload(allocation));
            let mut pending: opendal::Buffer = if segmented {
                vec![backing.slice(..17), backing.slice(17..34)].into()
            } else {
                backing.slice(..34).into()
            };
            drop(backing);
            assert!(owner.upgrade().is_some());
            retain_download_remainder(&mut pending);
            assert!(owner.upgrade().is_none());
            assert_eq!(pending.to_vec(), vec![42; 34]);
        }
    }

    /// Writes `size` bytes the way the uploader does.
    async fn write_parts(
        writer: &mut AsyncRemoteWriter,
        mut size: usize,
    ) -> Result<(), RemoteError> {
        while size > 0 {
            let part = size.min(writer.part_bytes);
            writer.write(vec![42; part]).await?;
            size -= part;
        }
        Ok(())
    }

    struct HttpFixture {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    struct RequestGate {
        matches: fn(&str) -> bool,
        arrived: tokio::sync::oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl HttpFixture {
        fn new(payload: Vec<u8>, status: &'static str) -> Self {
            Self::with_chunked_response(payload, status, false)
        }

        fn with_chunked_response(payload: Vec<u8>, status: &'static str, chunked: bool) -> Self {
            Self::with_responses(payload, status, chunked, 0, None)
        }

        fn with_responses(
            payload: Vec<u8>,
            status: &'static str,
            chunked: bool,
            successful_delete_batches: usize,
            reported_length: Option<usize>,
        ) -> Self {
            Self::serve(
                payload,
                status,
                chunked,
                successful_delete_batches,
                reported_length,
                None,
            )
        }

        fn serve(
            payload: Vec<u8>,
            status: &'static str,
            chunked: bool,
            successful_delete_batches: usize,
            reported_length: Option<usize>,
            mut gate: Option<RequestGate>,
        ) -> Self {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let worker = std::thread::spawn(move || {
                let mut deletion_batches = 0;
                while let Ok((mut stream, _)) = listener.accept() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        if stream.read(&mut byte).unwrap_or(0) == 0 {
                            break;
                        }
                        request.push(byte[0]);
                    }
                    let request = String::from_utf8(request).unwrap();
                    let head = request.starts_with("HEAD ");
                    let length = request
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<u64>().unwrap())
                        })
                        .unwrap_or(0);
                    std::io::copy(&mut (&mut stream).take(length), &mut std::io::sink()).unwrap();
                    let initiating = request.starts_with("POST ")
                        && request.lines().next().unwrap().contains("uploads");
                    let deleting = request.starts_with("POST ")
                        && request.lines().next().unwrap().contains("?delete");
                    let completing = request.starts_with("POST ") && !initiating;
                    let response: &[u8] = if request.starts_with("DELETE ") {
                        b""
                    } else if deleting {
                        if payload.is_empty() || deletion_batches < successful_delete_batches {
                            b"<DeleteResult/>"
                        } else {
                            &payload
                        }
                    } else if initiating {
                        b"<InitiateMultipartUploadResult><UploadId>fixture</UploadId></InitiateMultipartUploadResult>"
                    } else if completing && status == "200 OK" {
                        b"<CompleteMultipartUploadResult><ETag>fixture</ETag></CompleteMultipartUploadResult>"
                    } else {
                        &payload
                    };
                    deletion_batches += usize::from(deleting);
                    let response_status = if request.starts_with("DELETE ") {
                        "204 No Content"
                    } else if initiating
                        || request.starts_with("PUT ") && request.contains("uploadId=")
                    {
                        "200 OK"
                    } else {
                        status
                    };
                    let gated = gate.as_ref().is_some_and(|gate| (gate.matches)(&request));
                    recorded.lock().unwrap().push(request);
                    if gated {
                        let gate = gate.take().unwrap();
                        let _ = gate.arrived.send(());
                        let _ = gate.release.recv();
                    }
                    let framing = if chunked {
                        "Transfer-Encoding: chunked".to_owned()
                    } else {
                        format!(
                            "Content-Length: {}",
                            reported_length.unwrap_or(response.len())
                        )
                    };
                    let headers = format!(
                        "HTTP/1.1 {response_status}\r\n{framing}\r\nETag: fixture\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(headers.as_bytes()).is_ok() && !head {
                        if chunked {
                            for chunk in response.chunks(64 * 1024) {
                                if write!(stream, "{:x}\r\n", chunk.len())
                                    .and_then(|()| stream.write_all(chunk))
                                    .and_then(|()| stream.write_all(b"\r\n"))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            let _ = stream.write_all(b"0\r\n\r\n");
                        } else {
                            let _ = stream.write_all(response);
                        }
                    }
                }
            });
            Self {
                address,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        fn client(&self) -> RemoteClient {
            let builder = opendal::services::S3::default()
                .bucket("fixture")
                .region("fixture")
                .endpoint(&format!("http://{}", self.address))
                .skip_signature();
            let operator = opendal::Operator::new(builder).unwrap();
            RemoteClient::from_network(NetworkRemote {
                capability: operator.info().capability(),
                operator,
                max_parts: tuning::max_upload_parts(gat_core::endpoint::RemoteScheme::S3),
                io_timeout: gat_core::settings::NetworkOptions::default()
                    .io_timeout
                    .duration(),
            })
        }
    }

    impl Drop for HttpFixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn cancelled_http_read_write_and_close_release_requests_and_abort_owned_writers() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for phase in ["read", "write", "close"] {
            let (arrived, arrival) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let matches: fn(&str) -> bool = match phase {
                "read" => |request| request.starts_with("GET "),
                "write" => |request| request.starts_with("PUT ") && request.contains("uploadId="),
                _ => |request| request.starts_with("POST ") && request.contains("uploadId="),
            };
            let fixture = HttpFixture::serve(
                Vec::new(),
                "200 OK",
                false,
                0,
                None,
                Some(RequestGate {
                    matches,
                    arrived,
                    release: released,
                }),
            );
            let (budget, occupancy) = crate::remote::RemoteRequestBudget::with_test_observer(
                std::num::NonZeroUsize::new(2).unwrap(),
                std::num::NonZeroUsize::new(1).unwrap(),
            );
            let client = fixture
                .client()
                .with_test_layer(|op| op.layer(budget.layer));
            // The future owns the release sender so panic/drop also unblocks
            // the fixture before its thread is joined.
            runtime.block_on(async move {
                let oid = Oid::from_bytes([1; 32]);
                if phase == "read" {
                    {
                        let read = async {
                            let mut reader =
                                client.open_read(PreparedRemoteRead(oid)).await.unwrap();
                            reader.next().await.unwrap()
                        };
                        tokio::pin!(read);
                        tokio::select! {
                            _ = &mut read => panic!("held GET cannot complete"),
                            result = arrival => result.unwrap(),
                        }
                    } // Cooperative cancellation drops the pending network future.
                    assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
                    release.send(()).unwrap();
                } else {
                    let prepared = client
                        .prepare_network_write(
                            if phase == "close" { 10 } else { 64 } * TRANSFER_CHUNK_SIZE as u64,
                            128 * TRANSFER_CHUNK_SIZE,
                        )
                        .unwrap();
                    let mut writer = client.open_writer(&oid, prepared).await.unwrap();
                    if phase == "close" {
                        write_parts(&mut writer, 10 * TRANSFER_CHUNK_SIZE)
                            .await
                            .unwrap();
                    }
                    {
                        let transfer = async {
                            if phase == "write" {
                                write_parts(&mut writer, 64 * TRANSFER_CHUNK_SIZE)
                                    .await
                                    .unwrap();
                            } else {
                                writer.close().await.unwrap();
                            }
                        };
                        tokio::pin!(transfer);
                        tokio::select! {
                            () = &mut transfer => panic!("held writer operation cannot complete"),
                            result = arrival => result.unwrap(),
                        }
                    }
                    release.send(()).unwrap();
                    writer.abort().await.unwrap();
                    assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
                }
                assert_eq!(occupancy.peak.load(Ordering::Acquire), 1);
            });
            let requests = fixture.requests.lock().unwrap();
            if phase != "read" {
                assert!(
                    requests
                        .iter()
                        .any(|request| request.starts_with("DELETE ")
                            && request.contains("uploadId="))
                );
            }
        }
    }

    #[test]
    fn misreported_content_length_cannot_expand_download_accumulation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        // HTTP framing hides bytes beyond a short content length; a long
        // content length must fail at EOF rather than allocate for that length.
        for (actual, reported) in [(2 * TRANSFER_CHUNK_SIZE, 17), (17, 2 * TRANSFER_CHUNK_SIZE)] {
            let fixture =
                HttpFixture::with_responses(vec![42; actual], "200 OK", false, 0, Some(reported));
            let client = fixture.client();
            runtime.block_on(async {
                let mut reader = client
                    .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                    .await
                    .unwrap();
                let mut received = 0;
                let failed = loop {
                    match reader.next().await {
                        Ok(Some(bytes)) => {
                            assert!(bytes.capacity() <= TRANSFER_CHUNK_SIZE);
                            received += bytes.len();
                        }
                        Ok(None) => break false,
                        Err(_) => break true,
                    }
                };
                assert_eq!(failed, reported > actual);
                assert!(received <= actual.min(reported));
                if !failed {
                    assert_eq!(received, reported);
                }
            });
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("GET "));
        }
    }

    #[test]
    fn deletion_uses_native_batches_and_flushes_the_final_partial_batch() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "200 OK");
        let client = fixture.client();
        let oids: Vec<_> = (0u64..2001)
            .map(|index| {
                let mut bytes = [0; 32];
                bytes[..8].copy_from_slice(&index.to_le_bytes());
                Oid::from_bytes(bytes)
            })
            .collect();
        runtime.block_on(async {
            assert_eq!(
                client.delete_batch(&mut std::iter::empty()).await.unwrap(),
                0
            );
            assert!(fixture.requests.lock().unwrap().is_empty());
            let mut input = oids.iter().copied();
            for expected in [1000, 1000, 1] {
                let remaining = input.len() - expected;
                assert_eq!(client.delete_batch(&mut input).await.unwrap(), expected);
                assert_eq!(input.len(), remaining);
            }
            assert_eq!(client.delete_batch(&mut input).await.unwrap(), 0);
        });
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.starts_with("POST ") && r.contains("?delete"))
                .count(),
            2
        );
        assert!(requests[2].starts_with("DELETE "));
        assert!(requests[2].contains(&crate::cache::object_key_oid(&oids[2000])));
    }

    #[test]
    fn partial_native_deletion_failure_does_not_confirm_the_window() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let oids = [Oid::from_bytes([1; 32]), Oid::from_bytes([2; 32])];
        let response = format!(
            "<DeleteResult><Error><Key>{}</Key><Code>AccessDenied</Code><Message>denied</Message></Error></DeleteResult>",
            crate::cache::object_key_oid(&oids[0])
        );
        let fixture = HttpFixture::new(response.into_bytes(), "200 OK");
        let client = fixture.client();
        assert!(
            runtime
                .block_on(client.delete_batch(&mut oids.into_iter()))
                .is_err()
        );
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("POST ") && requests[0].contains("?delete"));
    }

    #[test]
    fn later_batch_failure_preserves_prior_confirmations_and_stops_submission() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let oids: Vec<_> = (0u64..2001)
            .map(|index| {
                let mut bytes = [0; 32];
                bytes[..8].copy_from_slice(&index.to_le_bytes());
                Oid::from_bytes(bytes)
            })
            .collect();
        let response = format!(
            "<DeleteResult><Error><Key>{}</Key><Code>AccessDenied</Code><Message>denied</Message></Error></DeleteResult>",
            crate::cache::object_key_oid(&oids[1000])
        );
        let fixture = HttpFixture::with_responses(response.into_bytes(), "200 OK", false, 1, None);
        let client = fixture.client();
        let mut input = oids.iter().copied();
        assert_eq!(
            runtime.block_on(client.delete_batch(&mut input)).unwrap(),
            1000
        );
        assert!(runtime.block_on(client.delete_batch(&mut input)).is_err());
        assert_eq!(input.next(), Some(oids[2000]));
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn cleanup_deadline_bounds_a_stalled_abort_with_virtual_time() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let attempted = AtomicBool::new(false);
            let abort = std::future::poll_fn(|_| {
                attempted.store(true, Ordering::Release);
                std::task::Poll::<opendal::Result<()>>::Pending
            });
            let cleanup = abort_with_timeout(
                gat_core::settings::NetworkOptions::default()
                    .io_timeout
                    .duration(),
                abort,
            );
            tokio::pin!(cleanup);
            assert!(futures::poll!(&mut cleanup).is_pending());
            assert!(attempted.load(Ordering::Acquire));
            tokio::time::advance(
                gat_core::settings::NetworkOptions::default()
                    .io_timeout
                    .duration(),
            )
            .await;
            assert!(matches!(cleanup.await, Err(RemoteError::CleanupTimedOut)));
        });
    }

    #[test]
    fn cleanup_preserves_success_and_provider_errors_before_the_deadline() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            assert!(
                abort_with_timeout(
                    gat_core::settings::NetworkOptions::default()
                        .io_timeout
                        .duration(),
                    async { Ok(()) }
                )
                .await
                .is_ok()
            );
            assert!(matches!(
                abort_with_timeout(
                    gat_core::settings::NetworkOptions::default()
                        .io_timeout
                        .duration(),
                    async {
                        Err(opendal::Error::new(
                            opendal::ErrorKind::PermissionDenied,
                            "provider denied abort",
                        ))
                    }
                )
                .await,
                Err(RemoteError::PermissionDenied { .. })
            ));
        });
    }

    #[test]
    fn live_response_holds_shared_http_capacity_until_dropped() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let first = HttpFixture::new(vec![42; 3 * TRANSFER_CHUNK_SIZE], "200 OK");
        let second = HttpFixture::new(b"next".to_vec(), "200 OK");
        let (budget, occupancy) = crate::remote::RemoteRequestBudget::with_test_observer(
            std::num::NonZeroUsize::new(2).unwrap(),
            std::num::NonZeroUsize::new(1).unwrap(),
        );
        let first_client = first
            .client()
            .with_test_layer(|op| op.layer(budget.layer.clone()));
        let second_client = second.client().with_test_layer(|op| op.layer(budget.layer));
        runtime.block_on(async {
            let oid = Oid::from_bytes([1; 32]);
            let mut first_reader = first_client
                .open_read(PreparedRemoteRead(oid))
                .await
                .unwrap();
            assert_eq!(
                first_reader.next().await.unwrap().unwrap().len(),
                TRANSFER_CHUNK_SIZE
            );
            assert_eq!(occupancy.active.load(Ordering::Acquire), 1);
            let mut cancelled_reader = second_client
                .open_read(PreparedRemoteRead(oid))
                .await
                .unwrap();
            {
                let waiting = cancelled_reader.next();
                tokio::pin!(waiting);
                assert!(futures::poll!(&mut waiting).is_pending());
            }
            drop(cancelled_reader);
            assert!(second.requests.lock().unwrap().is_empty());
            let mut second_reader = second_client
                .open_read(PreparedRemoteRead(oid))
                .await
                .unwrap();
            {
                let next = second_reader.next();
                tokio::pin!(next);
                assert!(futures::poll!(&mut next).is_pending());
                assert!(second.requests.lock().unwrap().is_empty());
                drop(first_reader);
                assert_eq!(next.await.unwrap().unwrap(), b"next");
            }
            assert!(second_reader.next().await.unwrap().is_none());
            assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
            drop(second_reader);
            assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
            assert_eq!(occupancy.peak.load(Ordering::Acquire), 1);
        });
        assert_eq!(first.requests.lock().unwrap().len(), 1);
        assert_eq!(second.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_http_read_releases_shared_request_capacity() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "500 Internal Server Error");
        let (budget, occupancy) = crate::remote::RemoteRequestBudget::with_test_observer(
            std::num::NonZeroUsize::new(1).unwrap(),
            std::num::NonZeroUsize::new(1).unwrap(),
        );
        let client = fixture
            .client()
            .with_test_layer(|op| op.layer(budget.layer));
        runtime.block_on(async {
            for _ in 0..2 {
                let mut reader = client
                    .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                    .await
                    .unwrap();
                assert!(reader.next().await.is_err());
                drop(reader);
                assert_eq!(occupancy.active.load(Ordering::Acquire), 0);
            }
            assert_eq!(occupancy.peak.load(Ordering::Acquire), 1);
        });
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn tiny_body_uses_one_get_without_head() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(b"payload".to_vec(), "200 OK");
        let client = fixture.client();
        runtime.block_on(async {
            let mut reader = client
                .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                .await
                .unwrap();
            let bytes = reader.next_into(Vec::new()).await.unwrap().unwrap();
            assert_eq!(bytes, b"payload");
            assert!(bytes.capacity() < 2 * bytes.len());
            assert!(reader.next_into(bytes).await.unwrap().is_none());
            assert!(reader.0.eof);
        });
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }

    #[test]
    fn download_reuses_the_supplied_buffer_and_rejects_oversized_capacity() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let size = 2 * TRANSFER_CHUNK_SIZE + 17;
        let fixture = HttpFixture::new(vec![42; size], "200 OK");
        let client = fixture.client();
        runtime.block_on(async {
            let mut reader = client
                .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                .await
                .unwrap();
            let oversized = Vec::with_capacity(TRANSFER_CHUNK_SIZE + 1);
            assert!(matches!(
                reader.next_into(oversized).await,
                Err(RemoteError::PayloadLimitExceeded { .. })
            ));
            let mut buffer = vec![0; TRANSFER_CHUNK_SIZE];
            let allocation = buffer.as_ptr();
            for expected in [TRANSFER_CHUNK_SIZE, TRANSFER_CHUNK_SIZE, 17] {
                buffer = reader.next_into(buffer).await.unwrap().unwrap();
                assert_eq!(buffer.len(), expected);
                assert_eq!(buffer.as_ptr(), allocation);
                assert!(buffer.iter().all(|&byte| byte == 42));
            }
            assert!(reader.next_into(buffer).await.unwrap().is_none());
        });
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }

    /// The S3 backend needs the object size from `Content-Length` or
    /// `Content-Range`; a response carrying neither fails the read at once,
    /// with no `HEAD` fallback and no retry.
    #[test]
    fn a_response_without_a_content_length_fails_after_one_get() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for size in [0, 7, 3 * TRANSFER_CHUNK_SIZE + 17] {
            let fixture = HttpFixture::with_chunked_response(vec![42; size], "200 OK", true);
            let client = fixture.client();
            runtime.block_on(async {
                let opened = client
                    .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                    .await;
                let failed = match opened {
                    Ok(mut reader) => reader.next().await.is_err(),
                    Err(_) => true,
                };
                assert!(failed, "size {size}");
            });
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("GET "));
        }
    }

    #[test]
    fn large_body_uses_one_get_with_bounded_chunks() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let payload = vec![42; 3 * TRANSFER_CHUNK_SIZE + 17];
        let fixture = HttpFixture::new(payload.clone(), "200 OK");
        let client = fixture.client();
        runtime.block_on(async {
            let mut reader = client
                .open_read(PreparedRemoteRead(Oid::from_bytes([1; 32])))
                .await
                .unwrap();
            let mut received = Vec::new();
            while let Some(chunk) = reader.next().await.unwrap() {
                assert!(chunk.len() <= TRANSFER_CHUNK_SIZE);
                received.extend(chunk);
            }
            assert_eq!(received, payload);
        });
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }

    #[test]
    fn multipart_completion_conflict_aborts_the_losing_upload() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for status in ["200 OK", "412 Precondition Failed"] {
            let fixture = HttpFixture::new(Vec::new(), status);
            let client = fixture.client();
            runtime.block_on(async {
                let prepared = client
                    .prepare_network_write(
                        10 * TRANSFER_CHUNK_SIZE as u64,
                        128 * TRANSFER_CHUNK_SIZE,
                    )
                    .unwrap();
                let mut writer = client
                    .open_writer(&Oid::from_bytes([1; 32]), prepared)
                    .await
                    .unwrap();
                write_parts(&mut writer, 10 * TRANSFER_CHUNK_SIZE)
                    .await
                    .unwrap();
                writer.close().await.unwrap();
            });
            let requests = fixture.requests.lock().unwrap();
            assert!(
                requests
                    .iter()
                    .any(|r| r.starts_with("POST ") && r.contains("uploads"))
            );
            assert!(
                requests
                    .iter()
                    .any(|r| r.starts_with("POST ") && r.contains("uploadId="))
            );
            assert_eq!(
                requests.iter().filter(|r| r.starts_with("DELETE ")).count(),
                usize::from(status != "200 OK")
            );
        }
    }

    /// Losing the race to create an object leaves the object available, even
    /// if discarding the losing upload fails.
    #[test]
    fn a_failed_cleanup_after_a_completion_conflict_is_still_a_publication() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "412 Precondition Failed");
        let client = fixture
            .client()
            .with_test_layer(|op| answered(&op, http::Method::DELETE, http::StatusCode::FORBIDDEN));
        runtime.block_on(async {
            let size = 10 * TRANSFER_CHUNK_SIZE;
            let prepared = client
                .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                .unwrap();
            let mut writer = client
                .open_writer(&Oid::from_bytes([1; 32]), prepared)
                .await
                .unwrap();
            write_parts(&mut writer, size).await.unwrap();
            writer.close().await.unwrap();
            assert!(writer.abort().await.is_err(), "cleanup must have failed");
        });
    }

    /// A request whose response the client never saw may have ended the
    /// upload, so aborting it finds nothing left to discard.
    #[test]
    fn aborting_an_upload_the_remote_no_longer_knows_succeeds() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "403 Forbidden");
        let client = fixture
            .client()
            .with_test_layer(|op| answered(&op, http::Method::DELETE, http::StatusCode::NOT_FOUND));
        runtime.block_on(async {
            let size = 10 * TRANSFER_CHUNK_SIZE;
            let prepared = client
                .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                .unwrap();
            let mut writer = client
                .open_writer(&Oid::from_bytes([1; 32]), prepared)
                .await
                .unwrap();
            write_parts(&mut writer, size).await.unwrap();
            assert!(matches!(
                writer.close().await,
                Err(RemoteError::PermissionDenied { .. })
            ));
            writer.abort().await.unwrap();
        });
    }

    /// Answers every request with one method itself, with an empty body.
    struct Answered {
        inner: opendal::HttpTransporter,
        method: http::Method,
        status: http::StatusCode,
    }

    impl opendal::HttpTransport for Answered {
        async fn fetch(
            &self,
            request: http::Request<opendal::Buffer>,
        ) -> opendal::Result<http::Response<opendal::HttpBody>> {
            if request.method() != self.method {
                return self.inner.fetch(request).await;
            }
            Ok(http::Response::builder()
                .status(self.status)
                .header(http::header::CONTENT_LENGTH, 0)
                .body(opendal::HttpBody::new(futures::stream::empty(), Some(0)))
                .unwrap())
        }
    }

    fn answered(
        op: &opendal::Operator,
        method: http::Method,
        status: http::StatusCode,
    ) -> opendal::Operator {
        let transport = opendal::HttpTransporter::new(Answered {
            inner: op.context().http_transport().clone(),
            method,
            status,
        });
        op.clone()
            .with_context(op.context().with_http_transport(transport))
    }

    /// A conflicting request only shows that another publisher was busy with
    /// the object, and a missing upload only that some request ended it, so
    /// the object itself decides.
    #[test]
    fn an_undecided_publication_succeeds_only_if_the_object_exists() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let conflict: (&str, &[u8]) = (
            "409 Conflict",
            b"<Error><Code>ConditionalRequestConflict</Code></Error>",
        );
        let ended: (&str, &[u8]) = ("404 Not Found", b"<Error><Code>NoSuchUpload</Code></Error>");
        let multipart = 10 * TRANSFER_CHUNK_SIZE;
        for ((status, response), size) in [(conflict, 7), (conflict, multipart), (ended, multipart)]
        {
            for (presence, exists) in [
                (http::StatusCode::OK, true),
                (http::StatusCode::NOT_FOUND, false),
            ] {
                let fixture = HttpFixture::new(response.to_vec(), status);
                let client = fixture
                    .client()
                    .with_test_layer(|op| answered(&op, http::Method::HEAD, presence));
                let oid = Oid::from_bytes([1; 32]);
                let prepared = client
                    .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                    .unwrap();
                let whole = prepared.whole_object();
                let result = runtime.block_on(async {
                    if whole {
                        return client.write_object(&oid, vec![42; size], prepared).await;
                    }
                    let mut writer = client.open_writer(&oid, prepared).await.unwrap();
                    write_parts(&mut writer, size).await.unwrap();
                    let result = writer.close().await;
                    writer.abort().await.unwrap();
                    result
                });
                if exists {
                    result.unwrap();
                } else {
                    // The failure is reported, not the absence it left behind.
                    let error = result.unwrap_err();
                    assert!(!matches!(error, RemoteError::NotFound { .. }), "{status}");
                }
                let requests = fixture.requests.lock().unwrap();
                assert_eq!(
                    requests.iter().filter(|r| r.starts_with("DELETE ")).count(),
                    usize::from(!whole)
                );
            }
        }
    }

    #[test]
    fn conditional_whole_write_treats_precondition_conflict_as_publication() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "412 Precondition Failed");
        let client = fixture.client();
        let prepared = client
            .prepare_network_write(7, TRANSFER_CHUNK_SIZE)
            .unwrap();
        runtime
            .block_on(client.write_object(&Oid::from_bytes([1; 32]), b"payload".to_vec(), prepared))
            .unwrap();
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("if-none-match: *")
        );
    }

    #[test]
    fn a_large_upload_falls_back_to_sequential_parts_before_admission() {
        let fixture = HttpFixture::new(Vec::new(), "200 OK");
        let client = fixture.client();
        let size = 64 * TRANSFER_CHUNK_SIZE as u64;
        let prepare = |limit| client.prepare_network_write(size, limit);
        let parallel = prepare(128 * TRANSFER_CHUNK_SIZE).unwrap();
        assert_eq!(parallel.options.concurrent, 4);
        let sequential = prepare(parallel.buffer_bytes() - 1).unwrap();
        assert_eq!(sequential.options.concurrent, 1);
        assert!(sequential.buffer_bytes() < parallel.buffer_bytes());
        assert!(matches!(
            prepare(1),
            Err(RemoteError::PayloadLimitExceeded { required_bytes, limit_bytes: 1 })
                if required_bytes == sequential.buffer_bytes()
        ));
        assert!(fixture.requests.lock().unwrap().is_empty());
    }

    /// The transport copies a body made of several buffers, and the copy would
    /// exceed the reservation.
    #[test]
    fn every_uploaded_part_is_sent_from_the_callers_buffer() {
        struct Contiguous(opendal::HttpTransporter, Arc<Mutex<Vec<usize>>>);

        impl opendal::HttpTransport for Contiguous {
            async fn fetch(
                &self,
                request: http::Request<opendal::Buffer>,
            ) -> opendal::Result<http::Response<opendal::HttpBody>> {
                if request.method() == http::Method::PUT {
                    let body = request.body();
                    assert_eq!(body.chunk().len(), body.len(), "one buffer per part");
                    self.1.lock().unwrap().push(body.len());
                }
                self.0.fetch(request).await
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        for size in [9 * TRANSFER_CHUNK_SIZE, 65 * TRANSFER_CHUNK_SIZE] {
            let fixture = HttpFixture::new(Vec::new(), "200 OK");
            let sent = Arc::new(Mutex::new(Vec::new()));
            let client = fixture.client().with_test_layer(|op| {
                let transport = opendal::HttpTransporter::new(Contiguous(
                    op.context().http_transport().clone(),
                    Arc::clone(&sent),
                ));
                let context = op.context().with_http_transport(transport);
                op.with_context(context)
            });
            let part = runtime.block_on(async {
                let prepared = client
                    .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                    .unwrap();
                let part = prepared.part_bytes();
                let mut writer = client
                    .open_writer(&Oid::from_bytes([1; 32]), prepared)
                    .await
                    .unwrap();
                write_parts(&mut writer, size).await.unwrap();
                writer.close().await.unwrap();
                part
            });
            let mut sent = sent.lock().unwrap().clone();
            sent.sort_unstable();
            let mut expected = vec![part; size / part];
            expected.insert(0, size % part);
            assert_eq!(sent, expected);
        }
    }

    #[test]
    fn uploads_of_another_size_are_never_published() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "200 OK");
        let client = fixture.client();
        let oid = Oid::from_bytes([1; 32]);
        let prepare = |size: usize| {
            client
                .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                .unwrap()
        };
        runtime.block_on(async {
            let part = prepare(1).part_bytes();
            for (sent, wrong) in [(0, 7), (0, part + 1), (part, 0), (part, 6), (part, 8)] {
                let mut writer = client.open_writer(&oid, prepare(part + 7)).await.unwrap();
                write_parts(&mut writer, sent).await.unwrap();
                assert!(matches!(
                    writer.write(vec![42; wrong]).await,
                    Err(RemoteError::SourceSizeChanged)
                ));
                assert!(matches!(
                    writer.close().await,
                    Err(RemoteError::SourceSizeChanged)
                ));
                writer.abort().await.unwrap();
            }
            for length in [6, 8] {
                assert!(matches!(
                    client
                        .write_object(&oid, vec![42; length], prepare(7))
                        .await,
                    Err(RemoteError::SourceSizeChanged)
                ));
            }
        });
        assert!(fixture.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn upload_limits_include_spare_capacity_before_provider_io() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = HttpFixture::new(Vec::new(), "200 OK");
        let client = fixture.client();
        let spacious = |length: usize| {
            let mut bytes = Vec::with_capacity(length + 2);
            bytes.resize(length, 42);
            bytes
        };
        runtime.block_on(async {
            let oid = Oid::from_bytes([1; 32]);
            let prepare = |size: usize| {
                client
                    .prepare_network_write(size as u64, 128 * TRANSFER_CHUNK_SIZE)
                    .unwrap()
            };
            let part = prepare(1).part_bytes();
            let mut writer = client.open_writer(&oid, prepare(2 * part)).await.unwrap();
            for (limit, error) in [
                (part, writer.write(spacious(part)).await.unwrap_err()),
                (
                    8,
                    client
                        .write_object(&oid, spacious(7), prepare(7))
                        .await
                        .unwrap_err(),
                ),
            ] {
                assert!(matches!(error, RemoteError::PayloadLimitExceeded {
                    required_bytes, limit_bytes
                } if required_bytes > limit && limit_bytes == limit));
            }
        });
        assert!(fixture.requests.lock().unwrap().is_empty());
    }
}
