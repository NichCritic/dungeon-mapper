//! MCP over Streamable HTTP for any MCP-compatible agent: JSON-RPC requests
//! POSTed to `/mcp`, each answered with a single JSON response. No sessions and no
//! server-initiated messages, so the optional SSE stream (GET) is refused with 405.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use serde_json::{json, Value};

use super::{LinkStats, McpCall, ToolOutput};

/// Newest first; an unknown version from the client gets the first.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// How long a call may wait for the UI thread before the client is told the app is stuck.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// An idle keep-alive connection is closed after this long.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 16;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

const INSTRUCTIONS: &str = "\
Dungeon Mapper is open on the user's screen: these tools read and edit the map they \
have open, and every edit shows up live. Edits are undoable in the app with Ctrl+Z.

- Start with get_overview (rooms, connections, floors) and get_selection (what the \
user has clicked on; \"this room\" usually means the selection).
- A campaign has several maps; tools work on the open one. switch_map opens another \
(the user sees it change). list_files, open_file, new_campaign and save (with optional \
path for Save As) manage which .dungeon campaign file is loaded in the app.
- Rooms are referred to by id or by label (case-insensitive, must be unique).
- Sizes and positions are in grid squares. A square is the map's feet_per_square \
(get_overview): 5 on a battle map, more on an overview map.
- Outdoor maps (ground other than Rock) have open ground between the areas. An area's \
sides can be Wall, Open, Fence, StoneWall (drystone; both seen over, half cover) or \
Hedge (blocks sight); terrain sections (Rough, TallGrass, Thicket, Water) can have \
natural outlines; Path connections are tracks. Keep maps black and white: colour is \
for plants, water and fire only, which the app handles.
- A campaign often has an overview map whose areas link (detail_map) to battle maps.
- Decor positions are room-local grid units from the room's top-left corner; \
get_room gives the room's width and height.
- Floors are integers (0 is the ground floor). A room can span a range of floors.
- A room's description, read-aloud text and secrets live in its note (Markdown, \
Obsidian-style [[wikilinks]]). Use read_note/write_note for them.
- New rooms are placed next to the room they connect to; the existing layout is never \
re-solved, so placing rooms is cheap but positions are approximate.
- render_map returns a picture of the map when you need to see the layout.";

pub(super) struct Server {
    pub token: String,
    pub shutdown: Arc<AtomicBool>,
    pub calls: mpsc::Sender<McpCall>,
    pub ctx: egui::Context,
    pub stats: Arc<LinkStats>,
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

impl Response {
    fn empty(status: u16) -> Self {
        Self { status, headers: Vec::new(), body: None }
    }

    fn json(value: &Value) -> Self {
        Self { status: 200, headers: Vec::new(), body: Some(value.to_string()) }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

fn is_local_host_port(host: &str) -> bool {
    let h = host.trim();
    if let Some(rest) = h.strip_prefix("[::1]") {
        return rest.is_empty() || rest.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let (name, port) = match h.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (h, None),
    };
    let host_ok = name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1";
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    host_ok && port_ok
}

fn is_local_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    rest.is_some_and(is_local_host_port)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl Server {
    pub fn run(self, listener: TcpListener) {
        let server = Arc::new(self);
        let active_conns = Arc::new(AtomicUsize::new(0));
        listener.set_nonblocking(true).ok();
        while !server.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if active_conns.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                        active_conns.fetch_sub(1, Ordering::SeqCst);
                        drop(stream);
                        continue;
                    }
                    let server = server.clone();
                    let active = active_conns.clone();
                    let spawned = std::thread::Builder::new()
                        .name("mcp-link-conn".into())
                        .spawn(move || {
                            struct Guard(Arc<AtomicUsize>);
                            impl Drop for Guard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::SeqCst);
                                }
                            }
                            let _guard = Guard(active);
                            server.serve_connection(stream);
                        });
                    if spawned.is_err() {
                        active_conns.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn serve_connection(&self, stream: TcpStream) {
        stream.set_nonblocking(false).ok();
        stream.set_read_timeout(Some(IDLE_TIMEOUT)).ok();
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
        let Ok(write_half) = stream.try_clone() else { return };
        let mut writer = write_half;
        let mut reader = BufReader::new(stream);
        // Keep-alive: serve requests until the client closes or goes quiet.
        while let Ok(Some(request)) = read_request_with_writer(&mut reader, Some(&mut writer)) {
            let client_close = request
                .header("connection")
                .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
            let response = if self.shutdown.load(Ordering::SeqCst) {
                Response::empty(503)
            } else {
                self.handle(&request)
            };
            if write_response(&mut writer, &response).is_err() || response.status == 503 || client_close {
                break;
            }
        }
    }

    fn handle(&self, request: &Request) -> Response {
        if !matches!(request.path.split('?').next(), Some("/mcp") | Some("/mcp/")) {
            return Response::empty(404);
        }
        // Reject non-local Host headers (DNS rebinding protection) and non-local browser Origins.
        if let Some(host) = request.header("host") {
            if !is_local_host_port(host) {
                return Response::empty(403);
            }
        }
        let local_origin = match request.header("origin") {
            Some(origin) if is_local_origin(origin) => Some(origin.to_string()),
            Some(_) => return Response::empty(403),
            None => None,
        };
        let attach_cors = |mut resp: Response| -> Response {
            if let Some(origin) = &local_origin {
                resp = resp
                    .with_header("Access-Control-Allow-Origin", origin.clone())
                    .with_header("Vary", "Origin");
            }
            resp
        };
        if request.method == "OPTIONS" {
            let resp = Response::empty(204)
                .with_header("Access-Control-Allow-Methods", "POST, OPTIONS")
                .with_header(
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id",
                )
                .with_header("Access-Control-Max-Age", "600");
            return attach_cors(resp);
        }
        let auth_ok = request.header("authorization").is_some_and(|h| {
            let mut parts = h.split_whitespace();
            matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(scheme), Some(tok), None)
                    if scheme.eq_ignore_ascii_case("bearer")
                        && ct_eq(tok.as_bytes(), self.token.as_bytes())
            )
        });
        if !auth_ok {
            return attach_cors(Response::empty(401));
        }
        match request.method.as_str() {
            "POST" => {}
            _ => return attach_cors(Response::empty(405)),
        }
        let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
            return attach_cors(Response::json(&rpc_error(Value::Null, -32700, "Parse error")));
        };
        let resp = match message {
            Value::Array(batch) => {
                let replies: Vec<Value> = batch.iter().filter_map(|m| self.handle_message(m)).collect();
                if replies.is_empty() { Response::empty(202) } else { Response::json(&Value::Array(replies)) }
            }
            m => match self.handle_message(&m) {
                Some(reply) => Response::json(&reply),
                None => Response::empty(202),
            },
        };
        attach_cors(resp)
    }

    /// Answer one JSON-RPC message; notifications and responses get no reply.
    fn handle_message(&self, message: &Value) -> Option<Value> {
        let id = message.get("id")?.clone();
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return None;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                if let Some(client_info) = params.get("clientInfo") {
                    let client_name = client_info
                        .get("title")
                        .or_else(|| client_info.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(name) = client_name {
                        let clipped: String = name.chars().take(64).collect();
                        if let Ok(mut last) = self.stats.last_client.lock() {
                            *last = Some(clipped);
                        }
                    }
                }
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = PROTOCOL_VERSIONS
                    .iter()
                    .find(|v| Some(**v) == asked)
                    .unwrap_or(&PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "dungeon-mapper", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": super::tools::definitions() }),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "tools/call needs a tool name"));
                };
                let args = match params.get("arguments") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => json!({}),
                };
                let output = self.call_tool(name, args);
                json!({ "content": output.content, "isError": output.is_error })
            }
            _ => return Some(rpc_error(id, -32601, &format!("Method not found: {}", method))),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// Hand a call to the UI thread and wait for its answer.
    fn call_tool(&self, name: &str, args: Value) -> ToolOutput {
        self.stats.calls.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.stats.last_tool.lock() {
            *last = Some(name.to_string());
        }
        let (reply, answer) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let call = McpCall {
            tool: name.to_string(),
            args,
            reply,
            cancelled: cancelled.clone(),
        };
        if self.calls.send(call).is_err() {
            return ToolOutput::error("Dungeon Mapper is shutting down the MCP server.");
        }
        self.ctx.request_repaint();
        match answer.recv_timeout(CALL_TIMEOUT) {
            Ok(out) => out,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::SeqCst);
                ToolOutput::error("Dungeon Mapper didn't answer in time (is a dialog open, or the app busy?).")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cancelled.store(true, Ordering::SeqCst);
                ToolOutput::error("Dungeon Mapper is shutting down the MCP server.")
            }
        }
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Read one line capped to `max_bytes` so an unauthenticated peer cannot OOM without `\n`.
fn read_bounded_line(reader: &mut impl BufRead, buf: &mut String, max_bytes: usize) -> std::io::Result<usize> {
    buf.clear();
    let n = reader.take((max_bytes + 1) as u64).read_line(buf)?;
    if n > max_bytes {
        return Err(std::io::Error::other("header line too large"));
    }
    Ok(n)
}

/// Read a chunked HTTP/1.1 body capped to `MAX_BODY_BYTES`.
fn read_chunked_body(reader: &mut impl BufRead) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        let n = read_bounded_line(reader, &mut line, MAX_HEADER_BYTES)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated chunk size"));
        }
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| std::io::Error::other("malformed chunk size"))?;
        if size == 0 {
            // Drain any trailer headers up to the terminating empty line.
            let mut trailer_bytes = 0usize;
            loop {
                let remaining = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                if remaining == 0 {
                    return Err(std::io::Error::other("chunk trailers too large"));
                }
                let tn = read_bounded_line(reader, &mut line, remaining)?;
                trailer_bytes += tn;
                if tn == 0 {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated chunk trailer"));
                }
                if line.trim_end().is_empty() {
                    break;
                }
            }
            break;
        }
        if body.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(std::io::Error::other("body too large"));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        // Consume CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(std::io::Error::other("malformed chunk terminator"));
        }
    }
    Ok(body)
}

/// Read one HTTP/1.1 request. `Ok(None)` when the client closed the connection.
#[cfg(test)]
fn read_request(reader: &mut impl BufRead) -> std::io::Result<Option<Request>> {
    read_request_with_writer::<_, std::io::Sink>(reader, None)
}

fn read_request_with_writer<R: BufRead, W: Write>(
    reader: &mut R,
    mut writer: Option<&mut W>,
) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    let first_n = read_bounded_line(reader, &mut line, MAX_HEADER_BYTES)?;
    if first_n == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Err(std::io::Error::other("malformed request line"));
    };
    let (method, path) = (method.to_string(), path.to_string());

    let mut headers = Vec::new();
    let mut header_bytes = first_n;
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(header_bytes);
        if remaining == 0 {
            return Err(std::io::Error::other("headers too large"));
        }
        let n = read_bounded_line(reader, &mut line, remaining)?;
        header_bytes += n;
        if n == 0 || header_bytes > MAX_HEADER_BYTES {
            return Err(std::io::Error::other("bad headers"));
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }

    let transfer_encodings: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k == "transfer-encoding")
        .map(|(_, v)| v.as_str())
        .collect();
    let content_lengths: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k == "content-length")
        .map(|(_, v)| v.as_str())
        .collect();

    if !transfer_encodings.is_empty() && !content_lengths.is_empty() {
        return Err(std::io::Error::other("both transfer-encoding and content-length present"));
    }

    let is_chunked = if !transfer_encodings.is_empty() {
        if transfer_encodings.len() == 1 && transfer_encodings[0].eq_ignore_ascii_case("chunked") {
            true
        } else {
            return Err(std::io::Error::other("unsupported transfer-encoding"));
        }
    } else {
        false
    };

    if content_lengths.len() > 1 {
        return Err(std::io::Error::other("duplicate content-length"));
    }
    let length: usize = if is_chunked {
        0
    } else {
        match content_lengths.first() {
            None => 0,
            Some(v) => v.parse::<usize>().map_err(|_| std::io::Error::other("malformed content-length"))?,
        }
    };
    if length > MAX_BODY_BYTES {
        return Err(std::io::Error::other("body too large"));
    }

    if let Some(w) = writer.as_deref_mut() {
        let expects_continue = headers
            .iter()
            .any(|(k, v)| k == "expect" && v.eq_ignore_ascii_case("100-continue"));
        if expects_continue {
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            w.flush()?;
        }
    }

    let body = if is_chunked {
        read_chunked_body(reader)?
    } else {
        let mut body = Vec::new();
        reader.take(length as u64).read_to_end(&mut body)?;
        if body.len() != length {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated body"));
        }
        body
    };
    Ok(Some(Request { method, path, headers, body }))
}

fn write_response(writer: &mut impl Write, response: &Response) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Service Unavailable",
    };
    let body = response.body.as_deref().unwrap_or("");
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
    if response.status != 204 {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if response.body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    if response.status == 405 {
        head.push_str("Allow: POST, OPTIONS\r\n");
    }
    for (k, v) in &response.headers {
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes())?;
    if !body.is_empty() {
        writer.write_all(body.as_bytes())?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> (Server, mpsc::Receiver<McpCall>) {
        let (tx, rx) = mpsc::channel();
        let server = Server {
            token: "secret".into(),
            shutdown: Arc::new(AtomicBool::new(false)),
            calls: tx,
            ctx: egui::Context::default(),
            stats: Arc::default(),
        };
        (server, rx)
    }

    fn post(body: &str, token: &str) -> Request {
        Request {
            method: "POST".into(),
            path: "/mcp".into(),
            headers: vec![("authorization".into(), format!("Bearer {}", token))],
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn parses_a_request_and_keeps_the_next_one_buffered() {
        let raw = "POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nAuthorization: Bearer t\r\n\r\n{}\
                   GET /mcp HTTP/1.1\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        let first = read_request(&mut reader).unwrap().unwrap();
        assert_eq!((first.method.as_str(), first.path.as_str()), ("POST", "/mcp"));
        assert_eq!(first.header("authorization"), Some("Bearer t"));
        assert_eq!(first.body, b"{}");
        let second = read_request(&mut reader).unwrap().unwrap();
        assert_eq!(second.method, "GET");
        assert!(read_request(&mut reader).unwrap().is_none());
    }

    #[test]
    fn refuses_without_the_token() {
        let (server, _rx) = server();
        let r = server.handle(&post(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#, "wrong"));
        assert_eq!(r.status, 401);
    }

    #[test]
    fn initializes_and_lists_tools() {
        let (server, _rx) = server();
        let r = server.handle(&post(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "secret",
        ));
        let v: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v["result"]["serverInfo"]["name"], "dungeon-mapper");

        let r = server.handle(&post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "secret"));
        assert_eq!(r.status, 202);

        let r = server.handle(&post(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, "secret"));
        let v: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert!(v["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "get_overview"));
    }

    #[test]
    fn serves_requests_over_a_keep_alive_socket() {
        use std::io::Read;
        let (server, _rx) = server();
        let shutdown = server.shutdown.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || server.run(listener));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for id in 1..=2 {
            let body = format!(r#"{{"jsonrpc":"2.0","id":{},"method":"ping"}}"#, id);
            write!(stream, "POST /mcp HTTP/1.1\r\nAuthorization: Bearer secret\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            assert!(status.starts_with("HTTP/1.1 200"), "{}", status);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut reply = vec![0; length];
            reader.read_exact(&mut reply).unwrap();
            let v: Value = serde_json::from_slice(&reply).unwrap();
            assert_eq!(v["id"], id);
        }
        shutdown.store(true, Ordering::SeqCst);
        thread.join().unwrap();
    }

    #[test]
    fn tool_calls_are_answered_by_the_ui_thread() {
        let (server, rx) = server();
        let ui = std::thread::spawn(move || {
            let call = rx.recv().unwrap();
            assert_eq!(call.tool, "get_overview");
            call.reply.send(ToolOutput::json(&json!({ "rooms": [] }))).unwrap();
        });
        let r = server.handle(&post(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_overview","arguments":{}}}"#,
            "secret",
        ));
        ui.join().unwrap();
        let v: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(v["result"]["isError"], false);
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("rooms"));
    }

    #[test]
    fn parses_chunked_request_body_and_rejects_mixed_framing() {
        let raw = "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                   5;ext=1\r\n{\"id\"\r\n4\r\n: 1}\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let mut reader = BufReader::new(raw.as_bytes());
        let req = read_request(&mut reader).unwrap().unwrap();
        assert_eq!(req.body, br#"{"id": 1}"#);

        let mixed = "POST /mcp HTTP/1.1\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let mut reader = BufReader::new(mixed.as_bytes());
        assert!(read_request(&mut reader).is_err());
    }

    #[test]
    fn accepts_case_insensitive_bearer_and_records_client_info() {
        let (server, _rx) = server();
        let req = Request {
            method: "POST".into(),
            path: "/mcp/".into(),
            headers: vec![("authorization".into(), "bearer secret".into())],
            body: br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"my-agent","version":"1.0"}}}"#.to_vec(),
        };
        let r = server.handle(&req);
        assert_eq!(r.status, 200);
        assert_eq!(server.stats.last_client.lock().unwrap().as_deref(), Some("my-agent"));
    }

    #[test]
    fn handles_local_cors_preflight_and_rejects_remote_origins() {
        let (server, _rx) = server();
        let local_opt = Request {
            method: "OPTIONS".into(),
            path: "/mcp".into(),
            headers: vec![("origin".into(), "http://localhost:5173".into())],
            body: Vec::new(),
        };
        let r = server.handle(&local_opt);
        assert_eq!(r.status, 204);
        assert!(r.headers.iter().any(|(k, v)| k == "Access-Control-Allow-Origin" && v == "http://localhost:5173"));

        let remote_opt = Request {
            method: "OPTIONS".into(),
            path: "/mcp".into(),
            headers: vec![("origin".into(), "https://evil.example".into())],
            body: Vec::new(),
        };
        assert_eq!(server.handle(&remote_opt).status, 403);
    }

    #[test]
    fn handles_null_tool_arguments() {
        let (server, rx) = server();
        let ui = std::thread::spawn(move || {
            let call = rx.recv().unwrap();
            assert_eq!(call.args, json!({}));
            call.reply.send(ToolOutput::json(&json!({ "ok": true }))).unwrap();
        });
        let r = server.handle(&post(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_overview","arguments":null}}"#,
            "secret",
        ));
        ui.join().unwrap();
        assert_eq!(r.status, 200);
    }
}
