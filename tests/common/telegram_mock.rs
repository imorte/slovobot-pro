use std::{
    collections::{HashMap, VecDeque},
    io::{self, ErrorKind},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

#[derive(Clone, Debug)]
pub struct CapturedFile {
    pub field: String,
    pub filename: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub method: String,
    pub fields: Value,
    pub files: Vec<CapturedFile>,
}

#[derive(Default)]
struct State {
    requests: Vec<CapturedRequest>,
    queues: HashMap<String, VecDeque<(u16, Value)>>,
    responses: HashMap<String, Value>,
    files: HashMap<String, Vec<u8>>,
    delays: HashMap<String, Duration>,
}

pub struct MockTelegram {
    url: url::Url,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

#[allow(dead_code)]
impl MockTelegram {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(8), serve(stream, shared)).await;
                });
            }
        });
        Self { url, state, task }
    }

    pub fn url(&self) -> url::Url {
        self.url.clone()
    }

    pub fn enqueue_ok(&self, method: &str, result: Value) {
        self.enqueue(method, 200, json!({"ok": true, "result": result}));
    }

    pub fn enqueue_error(&self, method: &str, status: u16, description: &str) {
        self.enqueue(
            method,
            status,
            json!({"ok": false, "error_code": status, "description": description}),
        );
    }

    pub fn enqueue(&self, method: &str, status: u16, response: Value) {
        self.state
            .lock()
            .unwrap()
            .queues
            .entry(method.to_ascii_lowercase())
            .or_default()
            .push_back((status, response));
    }

    pub fn set_response(&self, method: &str, result: Value) {
        self.state
            .lock()
            .unwrap()
            .responses
            .insert(method.to_ascii_lowercase(), result);
    }

    pub fn set_file(&self, file_path: &str, bytes: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(file_path.to_owned(), bytes);
    }

    pub fn set_delay(&self, method: &str, delay: Duration) {
        self.state
            .lock()
            .unwrap()
            .delays
            .insert(method.to_ascii_lowercase(), delay);
    }

    pub fn requests(&self, method: &str) -> Vec<CapturedRequest> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.method.eq_ignore_ascii_case(method))
            .cloned()
            .collect()
    }

    pub fn take_requests(&self) -> Vec<CapturedRequest> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }
}

impl Drop for MockTelegram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

const MAX_HEADERS: usize = 32 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

fn invalid_request(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> io::Result<CapturedRequest> {
    let mut headers = String::new();
    let mut header_stream = stream.take(MAX_HEADERS as u64);
    loop {
        let start = headers.len();
        if header_stream.read_line(&mut headers).await? == 0 {
            return Err(invalid_request("incomplete HTTP headers"));
        }
        if &headers[start..] == "\r\n" {
            break;
        }
    }

    let mut lines = headers.lines();
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let (verb, path) = (request_line.next(), request_line.next());
    if verb == Some("GET") && path.is_some_and(|p| p.starts_with("/file/bot")) {
        let file_path = path
            .unwrap()
            .strip_prefix("/file/bot")
            .and_then(|p| p.split_once('/'))
            .filter(|(token, fp)| !token.is_empty() && !fp.is_empty())
            .map(|(_, fp)| fp)
            .ok_or_else(|| invalid_request("expected /file/bot<token>/<file_path>"))?;
        return Ok(CapturedRequest {
            method: "GET_FILE".to_owned(),
            fields: json!({"file_path": file_path}),
            files: Vec::new(),
        });
    }
    if verb == Some("GET") && path.is_some_and(|p| p.starts_with("/twemoji/")) {
        let file_path = path.unwrap().strip_prefix("/twemoji/").unwrap();
        return Ok(CapturedRequest {
            method: "GET_FILE".to_owned(),
            fields: json!({"file_path": format!("twemoji/{file_path}")}),
            files: Vec::new(),
        });
    }
    let method = match (verb, path) {
        (Some("POST"), Some(path)) => path
            .strip_prefix("/bot")
            .and_then(|path| path.split_once('/'))
            .filter(|(token, method)| !token.is_empty() && !method.is_empty())
            .map(|(_, method)| method)
            .ok_or_else(|| invalid_request("expected /bot<token>/<method>"))?,
        _ => {
            return Err(invalid_request(
                "expected POST /bot<token>/<method> or GET /file/bot<token>/<file_path>",
            ));
        }
    };
    let header = |name: &str| {
        lines
            .clone()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    };

    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        read_chunks(stream).await?
    } else {
        let length = header("content-length")
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| invalid_request("invalid Content-Length"))?
            .unwrap_or(0);
        if length > MAX_BODY {
            return Err(invalid_request("HTTP body too large"));
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await?;
        body
    };
    let (fields, files) = parse_body(header("content-type").unwrap_or(""), &body);
    Ok(CapturedRequest {
        method: method.to_owned(),
        fields,
        files,
    })
}

async fn serve(stream: TcpStream, state: Arc<Mutex<State>>) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let request = read_request(&mut stream).await?;
    enum ServeOutcome {
        File(Option<Vec<u8>>),
        Json {
            status: u16,
            response: Value,
            delay: Option<Duration>,
        },
    }
    let outcome = {
        let mut state = state.lock().unwrap();
        let key = request.method.to_ascii_lowercase();
        if key == "get_file" {
            let file_path = request
                .fields
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let bytes = state.files.get(&file_path).cloned();
            state.requests.push(request);
            ServeOutcome::File(bytes)
        } else {
            let (status, response) = if let Some(response) =
                state.queues.get_mut(&key).and_then(VecDeque::pop_front)
            {
                response
            } else if let Some(result) = state.responses.get(&key) {
                (200, json!({"ok": true, "result": result}))
            } else if let Some(result) = default_response(&request) {
                (200, json!({"ok": true, "result": result}))
            } else {
                (
                    404,
                    json!({"ok": false, "error_code": 404, "description": format!("Unexpected method: {}", request.method)}),
                )
            };
            let delay = state.delays.get(&key).copied();
            state.requests.push(request);
            ServeOutcome::Json {
                status,
                response,
                delay,
            }
        }
    };
    let (status, response) = match outcome {
        ServeOutcome::File(Some(bytes)) => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(&bytes).await?;
            return stream.shutdown().await;
        }
        ServeOutcome::File(None) => {
            let body = json!({"ok": false, "error_code": 404, "description": "file not found"})
                .to_string();
            let head = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(body.as_bytes()).await?;
            return stream.shutdown().await;
        }
        ServeOutcome::Json {
            status,
            response,
            delay,
        } => {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            (status, response)
        }
    };
    let body = response.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

async fn read_chunks(stream: &mut BufReader<TcpStream>) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        stream.take(128).read_line(&mut line).await?;
        let size = line
            .strip_suffix("\r\n")
            .and_then(|line| line.split(';').next())
            .and_then(|hex| usize::from_str_radix(hex.trim(), 16).ok())
            .ok_or_else(|| invalid_request("invalid chunk size"))?;
        if size == 0 {
            let mut trailer = stream.take(MAX_HEADERS as u64);
            loop {
                line.clear();
                if trailer.read_line(&mut line).await? == 0 {
                    return Err(invalid_request("incomplete final chunk"));
                }
                if line == "\r\n" {
                    return Ok(body);
                }
            }
        }
        let offset = body.len();
        if size > MAX_BODY - offset {
            return Err(invalid_request("HTTP body too large"));
        }
        body.resize(offset + size, 0);
        stream.read_exact(&mut body[offset..]).await?;
        let mut end = [0; 2];
        stream.read_exact(&mut end).await?;
        if &end != b"\r\n" {
            return Err(invalid_request("invalid chunk terminator"));
        }
    }
}

fn field_value(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()))
}

fn header_parameter(header: &str, name: &str) -> Option<String> {
    let mut quoted = false;
    let mut escaped = false;
    let value = header
        .split(|c| {
            if escaped {
                escaped = false;
                return false;
            }
            if quoted && c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = !quoted;
            }
            c == ';' && !quoted
        })
        .skip(1)
        .filter_map(|part| part.split_once('='))
        .find_map(|(key, value)| {
            key.trim()
                .eq_ignore_ascii_case(name)
                .then_some(value.trim())
        })?;

    let Some(quoted_value) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return Some(value.to_owned());
    };
    let mut chars = quoted_value.chars();
    Some(
        std::iter::from_fn(|| match chars.next()? {
            '\\' => chars.next(),
            c => Some(c),
        })
        .collect(),
    )
}

fn parse_body(content_type: &str, body: &[u8]) -> (Value, Vec<CapturedFile>) {
    if content_type.starts_with("application/json") {
        return (
            serde_json::from_slice(body).unwrap_or_else(|_| json!({})),
            Vec::new(),
        );
    }
    let mut fields = serde_json::Map::new();
    let mut files = Vec::new();
    if content_type.starts_with("application/x-www-form-urlencoded") {
        for (key, value) in url::form_urlencoded::parse(body) {
            fields.insert(key.into_owned(), field_value(&value));
        }
    } else if content_type.starts_with("multipart/form-data")
        && let Some(boundary) = header_parameter(content_type, "boundary")
    {
        let marker = format!("--{boundary}").into_bytes();
        let separator = [b"\r\n".as_slice(), marker.as_slice()].concat();
        let mut remaining = body;
        while remaining.starts_with(&marker) {
            remaining = &remaining[marker.len()..];
            if !remaining.starts_with(b"\r\n") {
                break;
            }
            remaining = &remaining[2..];
            let Some(header_end) = find(remaining, b"\r\n\r\n") else {
                break;
            };
            let headers = String::from_utf8_lossy(&remaining[..header_end]);
            let disposition = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find_map(|(key, value)| {
                    key.eq_ignore_ascii_case("content-disposition")
                        .then_some(value)
                });
            let name = disposition.and_then(|value| header_parameter(value, "name"));
            let filename = disposition.and_then(|value| header_parameter(value, "filename"));
            remaining = &remaining[header_end + 4..];
            let Some(end) = remaining.windows(separator.len() + 2).position(|window| {
                window.starts_with(&separator)
                    && matches!(&window[separator.len()..], b"\r\n" | b"--")
            }) else {
                break;
            };
            if let Some(name) = name {
                if let Some(filename) = filename {
                    files.push(CapturedFile {
                        field: name,
                        filename,
                        bytes: remaining[..end].to_vec(),
                    });
                } else {
                    fields.insert(
                        name,
                        field_value(&String::from_utf8_lossy(&remaining[..end])),
                    );
                }
            }
            remaining = &remaining[end + 2..];
        }
    }
    (Value::Object(fields), files)
}

fn default_response(request: &CapturedRequest) -> Option<Value> {
    let fields = &request.fields;
    let chat_id = fields.get("chat_id").cloned().unwrap_or(json!(880001));
    let user_id = fields.get("user_id").cloned().unwrap_or(json!(880001));
    let user =
        json!({"id": user_id, "is_bot": false, "first_name": "Test", "username": "testuser"});
    let chat_type = if chat_id.as_i64().unwrap_or(0) < 0 {
        "supergroup"
    } else {
        "private"
    };
    let chat =
        json!({"id": chat_id, "type": chat_type, "title": "Test chat", "first_name": "Test"});
    let message = || json!({"message_id": 1, "date": 1700000000, "chat": chat, "text": fields.get("text").and_then(Value::as_str).unwrap_or("")});
    match request.method.to_ascii_lowercase().as_str() {
        "getme" => Some(
            json!({"id": 880099, "is_bot": true, "first_name": "Test Bot", "username": "e2etestbot"}),
        ),
        "sendmessage" | "editmessagetext" | "sendsticker" | "sendphoto" | "senddocument" => {
            Some(message())
        }
        "setmycommands"
        | "answercallbackquery"
        | "sendchataction"
        | "createnewstickerset"
        | "addstickertoset"
        | "setstickersettitle"
        | "deletestickerfromset" => Some(json!(true)),
        "getuserprofilephotos" => Some(json!({"total_count": 0, "photos": []})),
        "getchat" => {
            let mut chat = chat;
            chat["accepted_gift_types"] = json!({"unlimited_gifts": false, "limited_gifts": false, "unique_gifts": false, "premium_subscription": false});
            chat["max_reaction_count"] = json!(1);
            Some(chat)
        }
        "getchatmember" => Some(json!({"status": "member", "user": user})),
        "getfile" => fields.get("file_id").and_then(Value::as_str).map(|fid| {
            json!({
                "file_id": fid,
                "file_unique_id": format!("u_{fid}"),
                "file_size": 128,
                "file_path": format!("{fid}.png"),
            })
        }),
        "getcustomemojistickers" => Some(json!([])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_json_form_and_chunked_multipart() {
        let mock = MockTelegram::start().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let endpoint = mock.url().join("bot123/sendMessage").unwrap();
        client
            .post(endpoint.clone())
            .json(&json!({"chat_id": -123, "text": "hello"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        client
            .post(endpoint)
            .header("content-type", "application/x-www-form-urlencoded")
            .body("chat_id=-123&text=hello+world")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", mock.url().port().unwrap()))
            .await
            .unwrap();
        let body = b"--boundary\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n-123\r\n--boundary\r\nContent-Disposition: form-data; name=\"sticker\"; filename=\"test;part.webp\"\r\nContent-Type: application/octet-stream\r\n\r\n\x00\xff\r\n--boundary-data\r\n--boundary--\r\n";
        stream.write_all(b"POST /bot123/sendSticker HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=boundary\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        for part in body.chunks(13) {
            stream
                .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                .await
                .unwrap();
            stream.write_all(part).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
        }
        stream.write_all(b"0\r\n\r\n").await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        let messages = mock.requests("SENDMESSAGE");
        assert_eq!(messages[0].fields["chat_id"], -123);
        assert_eq!(messages[1].fields["text"], "hello world");
        let stickers = mock.requests("sendSticker");
        assert_eq!(stickers[0].fields["chat_id"], -123);
        assert_eq!(stickers[0].files[0].field, "sticker");
        assert_eq!(stickers[0].files[0].filename, "test;part.webp");
        assert_eq!(stickers[0].files[0].bytes, b"\x00\xff\r\n--boundary-data");
    }
}
