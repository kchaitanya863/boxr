use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boxr"));
    for key in [
        "BOXR_SENTRY_DSN",
        "BOXR_SENTRY_TEST_EVENT",
        "BOXR_HOME",
        "CONTAINER_HOST",
        "CONTAINER_CONNECTION",
        "SENTRY_DSN",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env_remove(key);
    }
    command
}

fn receive_event(args: &[&str], test_event: bool) -> (Output, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dsn = format!("http://key@{}/1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "Sentry event was not received");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        let body_start = loop {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&buffer[..count]);
            if let Some(index) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..body_start]).to_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while request.len() - body_start < length {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&buffer[..count]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        String::from_utf8(request[body_start..body_start + length].to_vec()).unwrap()
    });
    let temp = tempfile::tempdir().unwrap();
    let mut cmd = command();
    cmd.args(args)
        .env("HOME", temp.path())
        .env("BOXR_HOME", temp.path())
        .env("XDG_DATA_HOME", temp.path())
        .env("XDG_CONFIG_HOME", temp.path())
        .env("BOXR_SENTRY_DSN", dsn);
    if test_event {
        cmd.env("BOXR_SENTRY_TEST_EVENT", "1");
    }
    let output = cmd.output().unwrap();
    (output, server.join().unwrap())
}

#[test]
fn diagnostic_event_is_delivered() {
    let (output, event) = receive_event(&[], true);
    assert!(output.status.success());
    assert!(
        event.contains("boxr Sentry diagnostic test event"),
        "{event}"
    );
    assert!(event.contains(env!("CARGO_PKG_VERSION")), "{event}");
    assert!(event.contains(std::env::consts::OS), "{event}");
}

#[test]
fn top_level_error_is_delivered_without_identifiers() {
    let (output, event) = receive_event(&["tag", "private-image-secret", "another-image"], false);
    assert!(!output.status.success());
    assert!(event.contains("boxr top-level error"), "{event}");
    assert!(!event.contains("private-image-secret"), "{event}");
}

#[test]
fn validation_usage_error_is_not_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dsn = format!("http://key@{}/1", listener.local_addr().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let output = command()
        .args([
            "run",
            "--cpu-period",
            "1000",
            "--cpus",
            "1",
            "private-image-secret",
        ])
        .env("BOXR_HOME", temp.path())
        .env("BOXR_SENTRY_DSN", dsn)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--cpu-period and --cpus cannot be set together")
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(target_os = "linux")]
#[test]
fn panic_is_delivered_before_exit() {
    let (output, event) = receive_event(&["__internal-health-supervisor"], false);
    assert!(!output.status.success());
    assert!(event.contains("boxr panic"), "{event}");
    assert!(!event.contains("src/main.rs"), "{event}");
}

#[test]
fn no_dsn_or_invalid_dsn_never_sends_even_with_diagnostic_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let fallback_dsn = format!("http://key@{}/1", listener.local_addr().unwrap());
    for dsn in [None, Some(""), Some("not a dsn")] {
        let mut cmd = command();
        cmd.arg("--version")
            .env("SENTRY_DSN", &fallback_dsn)
            .env("BOXR_SENTRY_TEST_EVENT", "1");
        if let Some(dsn) = dsn {
            cmd.env("BOXR_SENTRY_DSN", dsn);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(env!("CARGO_PKG_VERSION")));
    }
    let temp = tempfile::tempdir().unwrap();
    let output = command()
        .args(["tag", "private-image-secret", "another-image"])
        .env("BOXR_HOME", temp.path())
        .env("SENTRY_DSN", &fallback_dsn)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let output = command()
        .arg("--version")
        .env("BOXR_SENTRY_DSN", &fallback_dsn)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn unresponsive_server_does_not_hang_exit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dsn = format!("http://key@{}/1", listener.local_addr().unwrap());
    let (release, wait) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let _stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "Sentry request was not received");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        let _ = wait.recv_timeout(Duration::from_secs(10));
    });
    let mut child = command()
        .env("BOXR_SENTRY_DSN", dsn)
        .env("BOXR_SENTRY_TEST_EVENT", "1")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(7);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let _ = release.send(());
    server.join().unwrap();
    assert!(
        status.is_some_and(|status| status.success()),
        "exit timed out"
    );
}
