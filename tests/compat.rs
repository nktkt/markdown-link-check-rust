use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use markdown_link_check::{
    CheckOptions, HttpHeaderRule, IgnorePattern, LinkStatus, ReplacementPattern, check_markdown,
};
use url::Url;

struct TestServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set server nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_in_thread = Arc::clone(&stop);
        let later_count = Arc::new(AtomicUsize::new(0));
        let later_count_in_thread = Arc::clone(&later_count);
        let join = thread::spawn(move || {
            while !stop_in_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_connection(stream, &later_count_in_thread);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            join: Some(join),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, later_count: &AtomicUsize) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut buf = [0_u8; 8192];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }

    let request = String::from_utf8_lossy(&buf[..n]);
    let mut lines = request.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default();
    let path = request_parts.next().unwrap_or_default();
    let headers = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect::<HashMap<_, _>>();

    match (method, path) {
        ("HEAD", "/nohead") => write_response(&mut stream, 405, &[], ""),
        (_, "/nohead") => write_response(&mut stream, 200, &[], ""),
        (_, "/partial") => write_response(&mut stream, 206, &[], ""),
        (_, "/doc.md") => write_response(&mut stream, 200, &[], "# Remote\n[ok](#remote)\n"),
        (_, "/foo/bar") => write_response(&mut stream, 200, &[], r#"{"foo":"bar"}"#),
        (_, path) if path.starts_with("/foo/bar?") => write_response(&mut stream, 200, &[], ""),
        (_, "/foo/redirect") => write_response(&mut stream, 302, &[("Location", "/foo/bar")], ""),
        (_, "/redirect-with-body-in-head") => write_response(
            &mut stream,
            302,
            &[("Location", "/foo/bar")],
            "Let me send you a body, although you only asked for a HEAD.",
        ),
        (_, "/basic-auth")
            if headers.get("authorization").map(String::as_str) == Some("Basic Zm9vOmJhcg==") =>
        {
            write_response(&mut stream, 200, &[], "")
        }
        (_, "/basic-auth") => write_response(&mut stream, 401, &[], ""),
        (_, "/loop") => write_response(&mut stream, 302, &[("Location", "/loop")], ""),
        (_, "/later") => {
            let previous = later_count.fetch_add(1, Ordering::SeqCst);
            if previous < 5 {
                write_response(&mut stream, 429, &[("Retry-After", "0")], "");
            } else {
                write_response(&mut stream, 200, &[], "");
            }
        }
        (_, "/hello.jpg") => {
            write_response(&mut stream, 200, &[("Content-Type", "image/jpeg")], "jpg")
        }
        (_, "/foo(a=b.42).aspx") => write_response(&mut stream, 200, &[], r#"{"a":"b"}"#),
        _ => write_response(&mut stream, 404, &[], ""),
    }
}

fn write_response(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &str) {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        _ => "Unknown",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(body);
    stream
        .write_all(response.as_bytes())
        .expect("write test response");
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join(name)
}

fn fixture_text(name: &str) -> String {
    fs::read_to_string(fixture_path(name)).expect("read fixture")
}

fn file_url_without_trailing_slash(path: &Path) -> String {
    Url::from_directory_path(path)
        .expect("file url")
        .to_string()
        .trim_end_matches('/')
        .to_owned()
}

fn statuses(results: &[markdown_link_check::LinkCheckResult]) -> Vec<(u16, LinkStatus)> {
    results
        .iter()
        .map(|result| (result.status_code, result.status.clone()))
        .collect()
}

#[tokio::test]
async fn sample_fixture_matches_original_core_statuses() {
    let server = TestServer::start();
    let markdown = fixture_text("sample.md")
        .replace("%%BASE_URL%%", &server.base_url)
        .replace("http://example.example.example.com/", "http://127.0.0.1:1/");
    let opts = CheckOptions {
        base_url: Some(server.base_url.clone()),
        ignore_patterns: vec![IgnorePattern {
            pattern: "not-working-and-ignored".to_owned(),
        }],
        replacement_patterns: vec![ReplacementPattern {
            pattern: "boo".to_owned(),
            replacement: "foo".to_owned(),
            global: false,
        }],
        http_headers: vec![HttpHeaderRule {
            urls: vec![format!("{}/basic-auth", server.base_url)],
            headers: HashMap::from([
                ("Authorization".to_owned(), "Basic Zm9vOmJhcg==".to_owned()),
                ("Foo".to_owned(), "Bar".to_owned()),
            ]),
        }],
        alive_status_codes: Some(vec![200, 206]),
        retry_on429: true,
        retry_count: Some(5),
        fallback_retry_delay: Some("1ms".to_owned()),
        ..CheckOptions::default()
    };

    let results = check_markdown(&markdown, opts).await.expect("check sample");
    assert_eq!(
        statuses(&results),
        vec![
            (200, LinkStatus::Alive),
            (0, LinkStatus::Dead),
            (200, LinkStatus::Alive),
            (404, LinkStatus::Dead),
            (0, LinkStatus::Dead),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (0, LinkStatus::Ignored),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (206, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (400, LinkStatus::Dead),
            (400, LinkStatus::Dead),
            (500, LinkStatus::Error),
            (500, LinkStatus::Error),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
        ]
    );
}

#[tokio::test]
async fn file_and_replacement_fixtures_are_checked() {
    let server = TestServer::start();
    let test_dir = fixture_path("hello.jpg")
        .parent()
        .expect("test directory")
        .to_path_buf();
    let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let test_base = file_url_without_trailing_slash(&test_dir);
    let repo_base = file_url_without_trailing_slash(repo_dir);

    let file_markdown = fixture_text("file.md").replace("%%BASE_URL%%", &test_base);
    let file_results = check_markdown(
        &file_markdown,
        CheckOptions {
            base_url: Some(server.base_url.clone()),
            ..CheckOptions::default()
        },
    )
    .await
    .expect("check file fixture");
    assert_eq!(
        statuses(&file_results),
        vec![
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (404, LinkStatus::Dead),
        ]
    );

    let local_file_markdown = fixture_text("local-file.md").replace("%%BASE_URL%%", &test_base);
    let local_file_results = check_markdown(
        &local_file_markdown,
        CheckOptions {
            base_url: Some(test_base.clone()),
            project_base_url: Some(repo_base),
            replacement_patterns: vec![ReplacementPattern {
                pattern: "^/".to_owned(),
                replacement: "{{BASEURL}}/".to_owned(),
                global: false,
            }],
            ..CheckOptions::default()
        },
    )
    .await
    .expect("check local file fixture");
    assert_eq!(
        statuses(&local_file_results),
        vec![
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (404, LinkStatus::Dead),
            (404, LinkStatus::Dead),
        ]
    );
}

#[tokio::test]
async fn section_links_match_fixture_expectations() {
    let results = check_markdown(
        &fixture_text("section-links.md"),
        CheckOptions {
            base_url: Some("https://BASEURL".to_owned()),
            ..CheckOptions::default()
        },
    )
    .await
    .expect("check section links");

    assert_eq!(
        statuses(&results),
        vec![
            (200, LinkStatus::Alive),
            (404, LinkStatus::Dead),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (404, LinkStatus::Dead),
            (404, LinkStatus::Dead),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
            (200, LinkStatus::Alive),
        ]
    );
}

#[tokio::test]
async fn env_and_named_group_replacements_work_for_file_links() {
    let test_dir = fixture_path("hello.jpg")
        .parent()
        .expect("test directory")
        .to_path_buf();
    let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let test_base = file_url_without_trailing_slash(&test_dir);
    let repo_base = file_url_without_trailing_slash(repo_dir);

    unsafe {
        std::env::set_var("MLC_RUST_MIXED_CASE", "hello.jpg");
        std::env::set_var("MLC_RUST_UPPERCASE", "hello.jpg");
        std::env::set_var("MLC_RUST_lowercase", "hello.jpg");
        std::env::set_var("MLC-RUST_SPECIAL_123", "hello.jpg");
    }

    let special_markdown = fixture_text("special-replacements.md")
        .replace("%%BASE_URL%%", &test_base)
        .replace("%%ENVVAR_MIXEDCASE_TEST%%", "%%MLC_RUST_MIXED_CASE%%")
        .replace("%%ENVVAR_UPPERCASE_TEST%%", "%%MLC_RUST_UPPERCASE%%")
        .replace("%%ENVVAR_LOWERCASE_TEST%%", "%%MLC_RUST_lowercase%%")
        .replace(
            "%%ENVVAR_WITHSPECIALCHARACTERS_TEST%%",
            "%%MLC-RUST_SPECIAL_123%%",
        );
    let special_results = check_markdown(
        &special_markdown,
        CheckOptions {
            base_url: Some(test_base.clone()),
            project_base_url: Some(repo_base.clone()),
            replacement_patterns: vec![
                ReplacementPattern {
                    pattern: "^/".to_owned(),
                    replacement: "{{BASEURL}}/".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "%%MLC_RUST_MIXED_CASE%%".to_owned(),
                    replacement: "{{env.MLC_RUST_MIXED_CASE}}".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "%%MLC_RUST_UPPERCASE%%".to_owned(),
                    replacement: "{{env.MLC_RUST_UPPERCASE}}".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "%%MLC_RUST_lowercase%%".to_owned(),
                    replacement: "{{env.MLC_RUST_lowercase}}".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "%%MLC-RUST_SPECIAL_123%%".to_owned(),
                    replacement: "{{env.MLC-RUST_SPECIAL_123}}".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "%%ENVVAR_NONEXISTENT_TEST%%".to_owned(),
                    replacement: "{{env.MLC_RUST_DOES_NOT_EXIST}}".to_owned(),
                    global: false,
                },
            ],
            ..CheckOptions::default()
        },
    )
    .await
    .expect("check special replacements");
    assert!(
        special_results
            .iter()
            .all(|result| result.status == LinkStatus::Alive)
    );

    let regex_results = check_markdown(
        &fixture_text("regex-groups-replacement.md").replace("%%BASE_URL%%", &test_base),
        CheckOptions {
            base_url: Some(test_base),
            project_base_url: Some(repo_base),
            replacement_patterns: vec![
                ReplacementPattern {
                    pattern: "^/".to_owned(),
                    replacement: "{{BASEURL}}/".to_owned(),
                    global: false,
                },
                ReplacementPattern {
                    pattern: "folder-to-be-ignored/(?<filename>.*)".to_owned(),
                    replacement: "$<filename>".to_owned(),
                    global: false,
                },
            ],
            ..CheckOptions::default()
        },
    )
    .await
    .expect("check regex replacement");
    assert_eq!(regex_results.len(), 4);
    assert!(
        regex_results
            .iter()
            .all(|result| result.status == LinkStatus::Alive)
    );
}

#[test]
fn cli_reports_success_failure_progress_and_junit() {
    let bin = env!("CARGO_BIN_EXE_markdown-link-check");
    let ok = Command::new(bin)
        .arg(fixture_path("alive-links-only.md"))
        .output()
        .expect("run success cli");
    assert!(ok.status.success());
    assert!(String::from_utf8_lossy(&ok.stdout).contains("1 link checked."));

    let progress = Command::new(bin)
        .arg("--progress")
        .arg(fixture_path("alive-links-only.md"))
        .output()
        .expect("run progress cli");
    assert!(progress.status.success());
    assert!(String::from_utf8_lossy(&progress.stderr).contains("Checking..."));

    let broken = Command::new(bin)
        .arg(fixture_path("section-links.md"))
        .output()
        .expect("run failing cli");
    assert!(!broken.status.success());
    let broken_output = format!(
        "{}{}",
        String::from_utf8_lossy(&broken.stdout),
        String::from_utf8_lossy(&broken.stderr)
    );
    assert!(broken_output.contains("dead links found!"));

    let junit_path = temp_output_path("markdown-link-check-rust-junit.xml");
    let junit = Command::new(bin)
        .arg("--reporters")
        .arg("junit")
        .arg("--junit-output")
        .arg(&junit_path)
        .arg(fixture_path("alive-links-only.md"))
        .output()
        .expect("run junit cli");
    assert!(junit.status.success());
    let xml = fs::read_to_string(&junit_path).expect("read junit xml");
    assert!(xml.contains("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml.contains("<testsuites name=\"markdown-link-check\""));
    assert!(xml.contains("<testcase name=\"#sub-heading\""));
    let _ = fs::remove_file(junit_path);
}

#[test]
fn cli_handles_stdin_remote_urls_directories_ignore_verbose_and_alive_codes() {
    let bin = env!("CARGO_BIN_EXE_markdown-link-check");
    let mut stdin_child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn stdin cli");
    stdin_child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"# Stdin\n[ok](#stdin)\n")
        .expect("write stdin markdown");
    let stdin_output = stdin_child.wait_with_output().expect("wait stdin cli");
    assert!(stdin_output.status.success());
    assert!(String::from_utf8_lossy(&stdin_output.stdout).contains("1 link checked."));

    let server = TestServer::start();
    let remote = Command::new(bin)
        .arg(format!("{}/doc.md", server.base_url))
        .output()
        .expect("run remote cli");
    assert!(remote.status.success());
    assert!(String::from_utf8_lossy(&remote.stdout).contains("#remote"));

    let alive_file = markdown_file_with(&format!("[partial]({}/partial)\n", server.base_url));
    let alive_codes = Command::new(bin)
        .arg("-a")
        .arg("200,206")
        .arg("-v")
        .arg(&alive_file)
        .output()
        .expect("run alive code cli");
    assert!(alive_codes.status.success());
    assert!(String::from_utf8_lossy(&alive_codes.stdout).contains("Status: 206"));
    let _ = fs::remove_file(alive_file);

    let dir = temp_dir_path("markdown-link-check-cli-dir");
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::write(dir.join("ok.md"), "# OK\n[ok](#ok)\n").expect("write ok fixture");
    fs::write(dir.join("skip.md"), "# Skip\n[bad](#missing)\n").expect("write skipped fixture");
    let directory = Command::new(bin)
        .arg(&dir)
        .arg("--ignore")
        .arg("skip.md")
        .output()
        .expect("run directory cli");
    assert!(directory.status.success());
    assert!(String::from_utf8_lossy(&directory.stdout).contains("ok.md"));
    let _ = fs::remove_dir_all(dir);
}

fn markdown_file_with(markdown: &str) -> PathBuf {
    let path = temp_output_path("markdown-link-check-inline.md");
    fs::write(&path, markdown).expect("write markdown file");
    path
}

fn temp_output_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    std::env::temp_dir().join(format!("{}-{nanos}-{name}", std::process::id()))
}

fn temp_dir_path(name: &str) -> PathBuf {
    temp_output_path(name)
}
