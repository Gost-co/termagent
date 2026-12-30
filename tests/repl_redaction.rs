use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn read_request(stream: &TcpStream) -> (String, String, String) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let target = parts.next().unwrap().to_string();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "request headers ended early");
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.trim().split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).unwrap();
    (method, target, String::from_utf8(body).unwrap())
}

#[test]
fn submitted_password_stays_redacted_after_repl_reload() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let form = "<html><body><main><h1>Login</h1><form action='/login' method='post'><input type='password' name='pw' value=''><input type='submit' value='Log in'></form></main></body></html>";
        let logged_in = "<html><body><main><p>Logged in</p></main></body></html>";
        let reflected = "<html><body><main><p>welcome s3cr3t</p><input type='text' name='note' value='s3cr3t'></main></body></html>";
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut requests = Vec::new();
        while requests.len() < 4 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let (method, target, body) = read_request(&stream);
                    let (status, response_body) = match (method.as_str(), target.as_str()) {
                        ("GET", "/form") => ("200 OK", form),
                        ("POST", "/login") => ("200 OK", logged_in),
                        ("GET", "/login") => ("200 OK", reflected),
                        _ => ("404 Not Found", "<p>not found</p>"),
                    };
                    let response = format!(
                        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        response_body.len(),
                        response_body
                    );
                    stream.write_all(response.as_bytes()).unwrap();
                    requests.push(format!("{} {} {}", method, target, body));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept failed: {}", e),
            }
        }
        requests
    });

    let cache_dir =
        std::env::temp_dir().join(format!("termagent-repl-redaction-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let url = format!("http://127.0.0.1:{}/form", port);
    let mut child = Command::new(env!("CARGO_BIN_EXE_termagent"))
        .arg("repl")
        .arg(&url)
        .args(["--no-cache", "--ignore-robots", "--format", "md"])
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"fill C1 s3cr3t\nsubmit C2\ntext\nreload\ntext\ncontrols\nview\nquit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let requests = server.join().unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "REPL failed: {}\nstdout: {}\nstderr: {}",
        output.status,
        stdout,
        stderr
    );
    assert!(
        requests
            .iter()
            .any(|r| r.starts_with("POST /login ") && r.contains("s3cr3t")),
        "the password was not submitted: {:?}",
        requests
    );
    assert!(
        stdout.contains("Logged in") && stdout.contains("welcome"),
        "the reload path was not exercised: {}",
        stdout
    );
    let combined = format!("{}\n{}", stdout, stderr);
    assert!(
        !combined.contains("s3cr3t"),
        "submitted password leaked after reload: {}",
        combined
    );
    assert!(
        combined.contains("[hidden]"),
        "expected a redaction marker: {}",
        combined
    );
}
