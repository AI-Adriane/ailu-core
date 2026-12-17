//! The HTTP client configuration shared by every outbound call the gateway makes (provider
//! adapters, the PII redactor, the prompt compressor, the cross-encoder).

use std::time::Duration;

/// How long to wait for a TCP/TLS connection to be established.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Default longest silence tolerated while waiting for a response: for the headers of a
/// non-streamed completion (sent only once generation ends), or between two chunks of a streamed
/// one. Generous so long reasoning completions finish, but finite so a peer that accepts the
/// connection and never answers cannot hang a run forever. Override with
/// `AILU_HTTP_READ_TIMEOUT_SECS`.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(600);

fn read_timeout() -> Duration {
    std::env::var("AILU_HTTP_READ_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_READ_TIMEOUT)
}

/// A client with connect/read timeouts that never follows redirects.
///
/// Redirects are refused because provider keys travel in headers reqwest keeps when it follows a
/// redirect to another host (it strips only `Authorization` and cookies): Anthropic's `x-api-key`
/// and Gemini's `x-goog-api-key` would be re-sent to wherever a 3xx points. The APIs called here
/// answer directly; a redirect surfaces as the non-2xx error it is.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(read_timeout())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("static HTTP client configuration is valid")
}

/// Fixed failure reasons for a call that got no usable response: reqwest's error text names the
/// request URL, so it is never passed on. (reqwest reports a body cut short as a decode error,
/// so a failed JSON read cannot tell a broken connection from an unexpected body.)
pub(crate) const NO_RESPONSE: &str = "no complete response (network error or timeout)";
pub(crate) const NO_JSON_RESPONSE: &str = "no complete JSON response";
pub(crate) const INVALID_REQUEST: &str = "invalid request (URL or header)";

/// Why `send()` failed, as a fixed reason. A request that cannot be built (a URL without a
/// scheme, a key that is not a valid header value) is a configuration error, not a network one.
pub(crate) fn send_failure(error: &reqwest::Error) -> &'static str {
    if error.is_builder() {
        INVALID_REQUEST
    } else {
        NO_RESPONSE
    }
}

/// Reads one request (headers, then `content-length` bytes of body) and returns it.
#[cfg(test)]
fn read_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;

    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&request);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    let line = line.to_ascii_lowercase();
                    line.strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
        }
        let read = stream.read(&mut buffer).expect("read");
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// A one-shot local HTTP server for the adapters' tests: reads one request, answers it with
/// `status` and `body`, and hands back the request it read. Returns `http://127.0.0.1:<port>`
/// and the server thread.
#[cfg(test)]
pub(crate) fn serve_once(
    status: &'static str,
    body: &'static str,
) -> (String, std::thread::JoinHandle<String>) {
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let request = read_request(&mut stream);
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        request
    });
    (format!("http://{address}"), server)
}

/// The path marker the transport tests put in their URLs, to show no error carries it.
#[cfg(test)]
pub(crate) const URL_MARKER: &str = "url-marker";

/// A base URL nothing listens on (the port is bound, then freed), so a request is refused.
#[cfg(test)]
pub(crate) fn refused_base_url() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    format!("http://127.0.0.1:{port}/{URL_MARKER}")
}

/// A local server that answers each of `connections` requests with a 200 announcing more body
/// than it sends, then closes: the response is cut short. Returns a base URL with the marker.
#[cfg(test)]
pub(crate) fn serve_cut_short(connections: usize) -> (String, std::thread::JoinHandle<()>) {
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let server = std::thread::spawn(move || {
        for _ in 0..connections {
            let (mut stream, _) = listener.accept().expect("accept");
            read_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\ndata: {\"a\"",
            );
        }
    });
    (format!("http://{address}/{URL_MARKER}"), server)
}

/// `error` reads `expected` and carries nothing of the request URL, in `Display` or `Debug`.
#[cfg(test)]
pub(crate) fn assert_fixed_error(error: &crate::LlmError, expected: &str) {
    assert_eq!(error.to_string(), expected);
    let debug = format!("{error:?}");
    assert!(!debug.contains(URL_MARKER), "{debug}");
    assert!(!debug.contains("127.0.0.1"), "{debug}");
}

/// A provider error body that echoes the key it was sent, for the non-2xx tests.
#[cfg(test)]
pub(crate) const ECHOED_KEY_BODY: &str =
    r#"{"error":{"message":"invalid key sk-fake-echoed","input":"secret text"}}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn does_not_follow_a_redirect_carrying_a_key_elsewhere() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0_u8; 2048];
            let _ = stream.read(&mut buffer);
            // Point the redirect at a port nothing listens on: following it would fail to connect.
            let _ = write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://127.0.0.1:1/steal\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        });

        let response = http_client()
            .post(format!("http://{address}/v1/messages"))
            .header("x-api-key", "provider-secret")
            .send()
            .await
            .expect("the 307 itself is returned, not followed");
        assert_eq!(response.status().as_u16(), 307);
        server.join().expect("server");
    }
}
