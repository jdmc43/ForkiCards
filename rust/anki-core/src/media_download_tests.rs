use super::*;

use std::collections::HashMap as StdHashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use serde_json::json;

#[derive(Clone)]
struct MockRequest {
    method: String,
    path: String,
    headers: StdHashMap<String, String>,
    body: Vec<u8>,
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    chunk_delay: Duration,
    truncate: bool,
    announced_length: Option<usize>,
}

impl MockResponse {
    fn json(status: u16, value: serde_json::Value) -> Self {
        Self {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            chunks: vec![serde_json::to_vec(&value).unwrap()],
            chunk_delay: Duration::ZERO,
            truncate: false,
            announced_length: None,
        }
    }

    fn bytes(status: u16, bytes: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![],
            chunks: vec![bytes],
            chunk_delay: Duration::ZERO,
            truncate: false,
            announced_length: None,
        }
    }
}

struct MockServer {
    endpoint: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: impl Fn(MockRequest) -> MockResponse + Send + Sync + 'static) -> Self {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();
        socket.set_reuse_address(true).unwrap();
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        socket.listen(256).unwrap();
        let listener: TcpListener = socket.into();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handler = Arc::new(handler);
        let server_thread = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        workers.push(thread::spawn(move || handle_connection(stream, handler)));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self {
            endpoint: format!("http://{address}"),
            stop,
            thread: Some(server_thread),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(address) = self.endpoint.strip_prefix("http://") {
            let _ = TcpStream::connect(address);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: Arc<dyn Fn(MockRequest) -> MockResponse + Send + Sync>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let Ok(read) = stream.read(&mut buffer) else {
            return;
        };
        if read == 0 {
            return;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() > 1024 * 1024 {
            return;
        }
    };
    let header_text = String::from_utf8_lossy(&bytes[..header_end]);
    let mut lines = header_text.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split_whitespace();
    let method = request_line.next().unwrap_or("").to_string();
    let path = request_line.next().unwrap_or("").to_string();
    let mut headers = StdHashMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < header_end + content_length {
        let Ok(read) = stream.read(&mut buffer) else {
            return;
        };
        if read == 0 {
            return;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    let response = handler(MockRequest {
        method,
        path,
        headers,
        body: bytes[header_end..header_end + content_length].to_vec(),
    });
    let reason = match response.status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let body_length = response.chunks.iter().map(Vec::len).sum::<usize>();
    let announced = response.announced_length.unwrap_or_else(|| {
        if response.truncate {
            body_length.saturating_add(17)
        } else {
            body_length
        }
    });
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        response.status, reason, announced
    );
    for (name, value) in response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    for chunk in response.chunks {
        if stream.write_all(&chunk).is_err() {
            return;
        }
        let _ = stream.flush();
        if !response.chunk_delay.is_zero() {
            thread::sleep(response.chunk_delay);
        }
    }
}

fn test_paths(label: &str) -> (PathBuf, String, String) {
    let root = std::env::temp_dir().join(format!(
        "forki-media-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let collection = root.join("collection.anki2");
    let media = root.join("collection.media");
    std::fs::create_dir_all(&media).unwrap();
    (
        root,
        collection.to_string_lossy().to_string(),
        media.to_string_lossy().to_string(),
    )
}

fn test_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(100)
        .build()
        .unwrap()
}

fn plan_response(request: &MockRequest) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let filenames = value["filenames"].as_array().unwrap();
    json!({
        "files": filenames.iter().map(|filename| {
            let filename = filename.as_str().unwrap();
            json!({
                "filename": filename,
                "url": format!("/v2/media/{}", crate::session::urlencode(filename)),
                "size_bytes": 1,
                "requires_auth": true,
            })
        }).collect::<Vec<_>>(),
        "missing": [],
    })
}

fn required_files(count: usize) -> Vec<RequiredMedia> {
    (0..count)
        .map(|index| RequiredMedia {
            filename: format!("file-{index}.bin"),
            modified_at: "v1".to_string(),
            size_bytes: Some(1),
        })
        .collect()
}

#[test]
fn ordinary_plan_requests_partition_501_as_500_and_1() {
    let plan_sizes = Arc::new(Mutex::new(Vec::new()));
    let server = MockServer::start({
        let plan_sizes = plan_sizes.clone();
        move |request| {
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer secret")
            );
            let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let names = value["filenames"].as_array().unwrap();
            plan_sizes.lock().unwrap().push(names.len());
            MockResponse::json(200, json!({ "files": [], "missing": names }))
        }
    });
    let (root, collection, media) = test_paths("plan-501");
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(501),
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(*plan_sizes.lock().unwrap(), vec![500, 1]);
    assert_eq!(result.missing.len(), 501);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn ordinary_pool_reaches_64_with_auth() {
    let plan_sizes = Arc::new(Mutex::new(Vec::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let auth_violation = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let plan_sizes = plan_sizes.clone();
        let active = active.clone();
        let maximum = maximum.clone();
        let auth_violation = auth_violation.clone();
        move |request| {
            if request.headers.get("authorization").map(String::as_str) != Some("Bearer secret") {
                auth_violation.store(true, Ordering::SeqCst);
            }
            if request.method == "POST" && request.path == "/v2/media/download-plan" {
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                plan_sizes
                    .lock()
                    .unwrap()
                    .push(value["filenames"].as_array().unwrap().len());
                MockResponse::json(200, plan_response(&request))
            } else {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(20));
                active.fetch_sub(1, Ordering::SeqCst);
                MockResponse::bytes(200, b"x".to_vec())
            }
        }
    });
    let (root, collection, media) = test_paths("ordinary-501");
    let progress = Arc::new(Mutex::new(V2MediaProgress::default()));
    let completed_count = Arc::new(AtomicUsize::new(0));
    let _result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(65),
        Some(progress.clone()),
        {
            let completed_count = completed_count.clone();
            let collection = collection.clone();
            move |completed| {
                completed_count.fetch_add(completed.len(), Ordering::SeqCst);
                clear_staging_entries(&collection, completed);
                Ok(())
            }
        },
    ));
    assert_eq!(*plan_sizes.lock().unwrap(), vec![65]);
    assert_eq!(
        progress.lock().unwrap().peak_active_downloads,
        ORDINARY_CONCURRENCY
    );
    assert!(maximum.load(Ordering::SeqCst) <= ORDINARY_CONCURRENCY);
    assert!(!auth_violation.load(Ordering::SeqCst));
    let snapshot = progress.lock().unwrap();
    assert!(snapshot.checked <= 65);
    assert!(snapshot.downloaded_files <= snapshot.checked);
    assert!(snapshot.transferred_bytes <= snapshot.total_bytes);
    drop(snapshot);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn plan_404_uses_authenticated_legacy_endpoint() {
    let legacy_gets = Arc::new(AtomicUsize::new(0));
    let auth_violation = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let legacy_gets = legacy_gets.clone();
        let auth_violation = auth_violation.clone();
        move |request| {
            if request.headers.get("authorization").map(String::as_str) != Some("Bearer secret") {
                auth_violation.store(true, Ordering::SeqCst);
            }
            if request.method == "POST" {
                MockResponse::bytes(404, vec![])
            } else {
                legacy_gets.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(200, b"x".to_vec())
            }
        }
    });
    let (root, collection, media) = test_paths("legacy");
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(1),
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(result.downloaded, 1);
    assert_eq!(legacy_gets.load(Ordering::SeqCst), 1);
    assert!(!auth_violation.load(Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn size_mismatch_retries_three_times_and_preserves_destination() {
    let gets = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let gets = gets.clone();
        move |request| {
            if request.method == "POST" {
                let mut plan = plan_response(&request);
                plan["files"][0]["size_bytes"] = json!(3);
                MockResponse::json(200, plan)
            } else {
                gets.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(200, b"no".to_vec())
            }
        }
    });
    let (root, collection, media) = test_paths("size-mismatch");
    std::fs::write(Path::new(&media).join("file-0.bin"), b"old").unwrap();
    let required = vec![RequiredMedia {
        filename: "file-0.bin".to_string(),
        modified_at: "v1".to_string(),
        size_bytes: Some(3),
    }];
    let error = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required,
        None,
        |_| Ok(()),
    ))
    .unwrap_err();
    // A stale pooled connection can consume one client attempt before the
    // request reaches this deliberately connection-closing mock server.
    assert!((TRANSFER_ATTEMPTS - 1..=TRANSFER_ATTEMPTS).contains(&gets.load(Ordering::SeqCst)));
    assert_eq!(
        std::fs::read(Path::new(&media).join("file-0.bin")).unwrap(),
        b"old"
    );
    assert!(!error.contains("file-0"));
    assert!(!error.contains(&server.endpoint));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn staged_file_resumes_without_plan_or_get_and_changed_version_redownloads() {
    let requests = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let requests = requests.clone();
        move |request| {
            requests.fetch_add(1, Ordering::SeqCst);
            if request.method == "POST" {
                MockResponse::json(200, plan_response(&request))
            } else {
                MockResponse::bytes(200, b"x".to_vec())
            }
        }
    });
    let (root, collection, media) = test_paths("resume");
    std::fs::write(Path::new(&media).join("file-0.bin"), b"x").unwrap();
    persist_staging_entry(
        &collection,
        &StagingEntry {
            filename: "file-0.bin".to_string(),
            manifest_modified_at: "v1".to_string(),
            expected_size_bytes: 1,
        },
    )
    .unwrap();
    crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(1),
        None,
        {
            let collection = collection.clone();
            move |completed| {
                clear_staging_entries(&collection, completed);
                Ok(())
            }
        },
    ))
    .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    let changed = vec![RequiredMedia {
        filename: "file-0.bin".to_string(),
        modified_at: "v2".to_string(),
        size_bytes: Some(1),
    }];
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        changed,
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(result.downloaded, 1);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_dir_all(root);
}

fn write_octal(field: &mut [u8], value: u64) {
    field.fill(0);
    let width = field.len().saturating_sub(1);
    let value = format!("{value:0width$o}");
    field[..width].copy_from_slice(value.as_bytes());
}

fn tar_for(payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (index, payload) in payloads.iter().enumerate() {
        let mut header = [0_u8; 512];
        let name = index.to_string();
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], 0o644);
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], payload.len() as u64);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = b'0';
        let checksum = header.iter().map(|byte| u64::from(*byte)).sum::<u64>();
        let checksum_text = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_text.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(payload);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.extend_from_slice(&[0; 1024]);
    tar
}

fn tar_response(payloads: &[Vec<u8>], slow: bool) -> MockResponse {
    let body = tar_for(payloads);
    let chunks = if slow {
        body.chunks(257).map(|chunk| chunk.to_vec()).collect()
    } else {
        vec![body]
    };
    MockResponse {
        status: 200,
        headers: vec![
            ("content-type".to_string(), "application/x-tar".to_string()),
            (
                "x-kelma-media-files".to_string(),
                payloads.len().to_string(),
            ),
            (
                "x-kelma-media-bytes".to_string(),
                payloads.iter().map(Vec::len).sum::<usize>().to_string(),
            ),
        ],
        chunks,
        chunk_delay: if slow {
            Duration::from_millis(3)
        } else {
            Duration::ZERO
        },
        truncate: false,
        announced_length: None,
    }
}

#[test]
fn prepare_404_falls_back_to_ordinary_plans() {
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let prepare_calls = prepare_calls.clone();
        let plan_calls = plan_calls.clone();
        move |request| {
            if request.path == "/v2/media/prepare-tar" {
                prepare_calls.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(404, vec![])
            } else {
                plan_calls.fetch_add(1, Ordering::SeqCst);
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                MockResponse::json(
                    200,
                    json!({
                        "files": [],
                        "missing": value["filenames"],
                    }),
                )
            }
        }
    });
    let (root, collection, media) = test_paths("prepare-fallback");
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(1_000),
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert!(prepare_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    assert_eq!(result.missing.len(), 1_000);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn invalid_prepared_tar_falls_back_to_authenticated_ordinary_plans() {
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let plan_calls = plan_calls.clone();
        move |request| {
            if request.method == "POST" && request.path == "/v2/media/prepare-tar" {
                MockResponse::json(
                    201,
                    json!({
                        "job_id": "invalid-archive",
                        "archive_bytes": 513024,
                        "payload_bytes": 0,
                        "files": 1000,
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "POST" && request.path == "/v2/media/download-plan" {
                plan_calls.fetch_add(1, Ordering::SeqCst);
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                MockResponse::json(
                    200,
                    json!({
                        "files": [],
                        "missing": value["filenames"],
                    }),
                )
            } else if request.method == "GET" {
                MockResponse::bytes(200, b"not a tar".to_vec())
            } else {
                MockResponse::bytes(404, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("tar-invalid-fallback");
    let required = (0..1000)
        .map(|index| RequiredMedia {
            filename: format!("fallback-{index}"),
            modified_at: "v1".to_string(),
            size_bytes: Some(0),
        })
        .collect();
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required,
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(result.missing.len(), 1000);
    assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn thousand_file_pull_uses_streamed_tar_and_installs_every_entry() {
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let plan_calls = Arc::new(AtomicUsize::new(0));
    let job_counts = Arc::new(Mutex::new(StdHashMap::<String, usize>::new()));
    let server = MockServer::start({
        let prepare_calls = prepare_calls.clone();
        let plan_calls = plan_calls.clone();
        let job_counts = job_counts.clone();
        move |request| {
            if request.method == "POST" && request.path == "/v2/media/prepare-tar" {
                let call = prepare_calls.fetch_add(1, Ordering::SeqCst) + 1;
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let count = value["filenames"].as_array().unwrap().len();
                let job_id = format!("mass-{call}");
                job_counts.lock().unwrap().insert(job_id.clone(), count);
                MockResponse::json(
                    200,
                    json!({
                        "job_id": job_id,
                        "archive_bytes": count * 512 + 1024,
                        "payload_bytes": 0,
                        "files": count,
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "POST" {
                plan_calls.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(500, vec![])
            } else if request.method == "GET" {
                let job_id = request.path.rsplit('/').next().unwrap();
                let count = job_counts.lock().unwrap()[job_id];
                tar_response(&vec![Vec::new(); count], false)
            } else {
                MockResponse::bytes(200, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("mass-1000");
    let required = (0..1_000)
        .map(|index| RequiredMedia {
            filename: format!("mass-{index}"),
            modified_at: "v1".to_string(),
            size_bytes: Some(0),
        })
        .collect::<Vec<_>>();
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required,
        None,
        {
            let collection = collection.clone();
            move |completed| {
                clear_staging_entries(&collection, completed);
                Ok(())
            }
        },
    ))
    .unwrap();
    assert_eq!(result.downloaded, 1_000);
    assert!((1..=TRANSFER_ATTEMPTS).contains(&prepare_calls.load(Ordering::SeqCst)));
    assert_eq!(plan_calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_dir(&media).unwrap().count(), 1_000);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn prepared_jobs_are_consumed_in_completion_order_with_one_get() {
    let prepare_active = Arc::new(AtomicUsize::new(0));
    let prepare_max = Arc::new(AtomicUsize::new(0));
    let prepare_done = Arc::new(AtomicUsize::new(0));
    let get_active = Arc::new(AtomicUsize::new(0));
    let get_max = Arc::new(AtomicUsize::new(0));
    let first_get = Arc::new(Mutex::new(None::<(String, usize)>));
    let server = MockServer::start({
        let prepare_active = prepare_active.clone();
        let prepare_max = prepare_max.clone();
        let prepare_done = prepare_done.clone();
        let get_active = get_active.clone();
        let get_max = get_max.clone();
        let first_get = first_get.clone();
        move |request| {
            if request.method == "POST" {
                let now = prepare_active.fetch_add(1, Ordering::SeqCst) + 1;
                prepare_max.fetch_max(now, Ordering::SeqCst);
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let filename = value["filenames"][0].as_str().unwrap().to_string();
                if filename == "batch-0" {
                    thread::sleep(Duration::from_millis(220));
                } else {
                    thread::sleep(Duration::from_millis(30));
                }
                prepare_active.fetch_sub(1, Ordering::SeqCst);
                prepare_done.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    200,
                    json!({
                        "job_id": filename,
                        "archive_bytes": 2048,
                        "payload_bytes": 1,
                        "files": 1,
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "GET" {
                let now = get_active.fetch_add(1, Ordering::SeqCst) + 1;
                get_max.fetch_max(now, Ordering::SeqCst);
                let job = request.path.rsplit('/').next().unwrap().to_string();
                let mut first = first_get.lock().unwrap();
                if first.is_none() {
                    *first = Some((job, prepare_done.load(Ordering::SeqCst)));
                }
                drop(first);
                let response = tar_response(&[b"x".to_vec()], true);
                get_active.fetch_sub(1, Ordering::SeqCst);
                response
            } else {
                MockResponse::bytes(200, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("tar-order");
    let partitions = (0..6)
        .map(|index| TarPartition {
            entries: vec![RequiredMedia {
                filename: format!("batch-{index}"),
                modified_at: "v1".to_string(),
                size_bytes: Some(1),
            }],
            payload_bytes: 1,
        })
        .collect::<Vec<_>>();
    let progress = Arc::new(Mutex::new(V2MediaProgress::default()));
    let byte_progress = ByteProgress::new(Some(progress.clone()), 6, 6);
    let mut checked = 0;
    let mut downloaded = 0;
    let used = crate::session::block_on(download_tar_partitions(
        &test_client(),
        &Url::parse(&server.endpoint).unwrap(),
        "secret",
        &collection,
        &media,
        partitions,
        byte_progress,
        &Some(progress),
        &mut checked,
        &mut downloaded,
        &mut |completed| {
            clear_staging_entries(&collection, completed);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(used, TarDownloadResult::Completed));
    assert!((2..=TAR_PREPARE_CONCURRENCY).contains(&prepare_max.load(Ordering::SeqCst)));
    assert_eq!(get_max.load(Ordering::SeqCst), 1);
    let (job, completed_preparations) = first_get.lock().unwrap().clone().unwrap();
    assert_ne!(job, "batch-0");
    assert!(completed_preparations < TAR_PREPARE_CONCURRENCY);
    assert_eq!(checked, 6);
    assert_eq!(downloaded, 6);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn fatal_tar_cleans_up_current_and_prepared_but_unopened_jobs() {
    let deletes = Arc::new(AtomicUsize::new(0));
    let auth_violation = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let deletes = deletes.clone();
        let auth_violation = auth_violation.clone();
        move |request| {
            if request.headers.get("authorization").map(String::as_str) != Some("Bearer secret") {
                auth_violation.store(true, Ordering::SeqCst);
            }
            if request.method == "POST" {
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let filename = value["filenames"][0].as_str().unwrap();
                MockResponse::json(
                    200,
                    json!({
                        "job_id": filename,
                        "archive_bytes": 2048,
                        "payload_bytes": 1,
                        "files": 1,
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "DELETE" {
                deletes.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(200, vec![])
            } else {
                MockResponse::bytes(400, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("tar-cleanup");
    let partitions = (0..5)
        .map(|index| TarPartition {
            entries: vec![RequiredMedia {
                filename: format!("cleanup-{index}"),
                modified_at: "v1".to_string(),
                size_bytes: Some(1),
            }],
            payload_bytes: 1,
        })
        .collect::<Vec<_>>();
    let mut checked = 0;
    let mut downloaded = 0;
    let error = crate::session::block_on(download_tar_partitions(
        &test_client(),
        &Url::parse(&server.endpoint).unwrap(),
        "secret",
        &collection,
        &media,
        partitions,
        ByteProgress::new(None, 5, 5),
        &None,
        &mut checked,
        &mut downloaded,
        &mut |_| Ok(()),
    ))
    .unwrap_err();
    // The current job receives a best-effort acknowledgement and every
    // prepared-but-unopened mock job is cleaned up. Depending on which prepare
    // completion races with the fatal GET, the mock may expose one replacement.
    assert!((5..=6).contains(&deletes.load(Ordering::SeqCst)));
    assert!(!auth_violation.load(Ordering::SeqCst));
    assert!(!error.contains("cleanup-"));
    assert!(!error.contains(&server.endpoint));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn consumed_tar_job_is_replaced_with_only_unstaged_entries() {
    let prepare_bodies = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let get_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let server = MockServer::start({
        let prepare_bodies = prepare_bodies.clone();
        let get_ids = get_ids.clone();
        move |request| {
            if request.method == "POST" {
                let value: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let names = value["filenames"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_string())
                    .collect::<Vec<_>>();
                prepare_bodies.lock().unwrap().push(names.clone());
                MockResponse::json(
                    200,
                    json!({
                        "job_id": format!("job-{}", prepare_bodies.lock().unwrap().len()),
                        "archive_bytes": names.len() * 1024 + 1024,
                        "payload_bytes": names.len(),
                        "files": names.len(),
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "GET" {
                let id = request.path.rsplit('/').next().unwrap().to_string();
                get_ids.lock().unwrap().push(id);
                if get_ids.lock().unwrap().len() == 1 {
                    let full = tar_for(&[b"a".to_vec()]);
                    MockResponse {
                        status: 200,
                        headers: vec![
                            ("content-type".to_string(), "application/x-tar".to_string()),
                            ("x-kelma-media-files".to_string(), "2".to_string()),
                            ("x-kelma-media-bytes".to_string(), "2".to_string()),
                        ],
                        chunks: vec![full[..1024].to_vec()],
                        chunk_delay: Duration::ZERO,
                        truncate: false,
                        announced_length: Some(3072),
                    }
                } else {
                    tar_response(&[b"b".to_vec()], false)
                }
            } else {
                MockResponse::bytes(200, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("tar-resume");
    let partition = TarPartition {
        entries: vec![
            RequiredMedia {
                filename: "a".to_string(),
                modified_at: "v1".to_string(),
                size_bytes: Some(1),
            },
            RequiredMedia {
                filename: "b".to_string(),
                modified_at: "v1".to_string(),
                size_bytes: Some(1),
            },
        ],
        payload_bytes: 2,
    };
    let mut checked = 0;
    let mut downloaded = 0;
    crate::session::block_on(download_tar_partitions(
        &test_client(),
        &Url::parse(&server.endpoint).unwrap(),
        "secret",
        &collection,
        &media,
        vec![partition],
        ByteProgress::new(None, 2, 2),
        &None,
        &mut checked,
        &mut downloaded,
        &mut |completed| {
            clear_staging_entries(&collection, completed);
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(
        *prepare_bodies.lock().unwrap(),
        vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["b".to_string()]
        ]
    );
    let ids = get_ids.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(checked, 2);
    assert_eq!(downloaded, 2);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn slow_tar_reports_streamed_bytes_and_downloading_one_before_completion() {
    let response_started = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let response_started = response_started.clone();
        move |request| {
            if request.method == "POST" {
                MockResponse::json(
                    200,
                    json!({
                        "job_id": "slow",
                        "archive_bytes": 5632,
                        "payload_bytes": 4096,
                        "files": 1,
                        "expires_at": "2026-08-06T19:00:00Z",
                    }),
                )
            } else if request.method == "GET" {
                response_started.store(true, Ordering::SeqCst);
                tar_response(&[vec![7; 4096]], true)
            } else {
                MockResponse::bytes(200, vec![])
            }
        }
    });
    let (root, collection, media) = test_paths("tar-progress");
    let progress = Arc::new(Mutex::new(V2MediaProgress::default()));
    let observed_live = Arc::new(AtomicBool::new(false));
    let stop_observer = Arc::new(AtomicBool::new(false));
    let observer = {
        let progress = progress.clone();
        let observed_live = observed_live.clone();
        let stop_observer = stop_observer.clone();
        thread::spawn(move || {
            while !stop_observer.load(Ordering::SeqCst) {
                if let Ok(snapshot) = progress.lock() {
                    if snapshot.active_downloads == 1
                        && snapshot.transferred_bytes > 0
                        && snapshot.transferred_bytes < snapshot.total_bytes
                    {
                        observed_live.store(true, Ordering::SeqCst);
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let mut checked = 0;
    let mut downloaded = 0;
    let partition = TarPartition {
        entries: vec![RequiredMedia {
            filename: "slow.bin".to_string(),
            modified_at: "v1".to_string(),
            size_bytes: Some(4096),
        }],
        payload_bytes: 4096,
    };
    crate::session::block_on(download_tar_partitions(
        &test_client(),
        &Url::parse(&server.endpoint).unwrap(),
        "secret",
        &collection,
        &media,
        vec![partition],
        ByteProgress::new(Some(progress.clone()), 4096, 1),
        &Some(progress.clone()),
        &mut checked,
        &mut downloaded,
        &mut |_| Ok(()),
    ))
    .unwrap();
    stop_observer.store(true, Ordering::SeqCst);
    observer.join().unwrap();
    assert!(response_started.load(Ordering::SeqCst));
    assert!(observed_live.load(Ordering::SeqCst));
    let snapshot = progress.lock().unwrap();
    assert_eq!(snapshot.transferred_bytes, 4096);
    assert_eq!(snapshot.total_bytes, 4096);
    assert_eq!(snapshot.downloaded_files, 1);
    drop(snapshot);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn authentication_and_nonretryable_client_errors_fail_without_fallback() {
    for status in [401, 403, 400] {
        let requests = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start({
            let requests = requests.clone();
            move |_request| {
                requests.fetch_add(1, Ordering::SeqCst);
                MockResponse::bytes(status, vec![])
            }
        });
        let (root, collection, media) = test_paths("fatal-status");
        let error = crate::session::block_on(download_required_media(
            test_client(),
            &server.endpoint,
            "secret",
            &collection,
            &media,
            required_files(1),
            None,
            |_| Ok(()),
        ))
        .unwrap_err();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(!error.contains(&server.endpoint));
        assert!(!error.contains("secret"));
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn retryable_statuses_retry_and_errors_are_sanitized() {
    let gets = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let gets = gets.clone();
        move |request| {
            if request.method == "POST" {
                MockResponse::json(200, plan_response(&request))
            } else {
                let call = gets.fetch_add(1, Ordering::SeqCst);
                match call {
                    0 => MockResponse::bytes(429, vec![]),
                    1 => MockResponse::bytes(503, vec![]),
                    _ => MockResponse::bytes(200, b"x".to_vec()),
                }
            }
        }
    });
    let (root, collection, media) = test_paths("retry");
    let result = crate::session::block_on(download_required_media(
        test_client(),
        &server.endpoint,
        "secret",
        &collection,
        &media,
        required_files(1),
        None,
        |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(result.downloaded, 1);
    assert_eq!(gets.load(Ordering::SeqCst), 3);
    let _ = std::fs::remove_dir_all(root);

    let direct_error = validate_plan(
        &Url::parse("https://sync.example").unwrap(),
        &required_files(1),
        V2MediaDownloadPlanResponse {
            files: vec![V2MediaDownloadPlanItem {
                filename: "file-0.bin".to_string(),
                url: "https://r2.example/o?X-Amz-Credential=a&X-Amz-Signature=b".to_string(),
                size_bytes: 1,
                requires_auth: false,
            }],
            missing: vec![],
        },
    )
    .unwrap_err();
    assert!(!direct_error.contains("X-Amz-"));
    assert!(!direct_error.contains("https://"));
}
