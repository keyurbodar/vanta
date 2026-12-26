use serde_json::{Value, json};
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vanta_proto::{ErrorCode, VantaError};

const MAX_HEAD: usize = 16 * 1024;
const MAX_HTTP_BODY: usize = 256 * 1024;
const MAX_WS_MESSAGE: usize = 64 * 1024 * 1024;

pub(crate) fn transport(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::TransportFailed, message)
}

fn io_error(what: &str, error: std::io::Error) -> VantaError {
    transport(format!("{what}: {error}"))
}

struct Reader {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Reader {
    async fn connect(addr: SocketAddr) -> Result<Self, VantaError> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|error| io_error("connect", error))?;
        stream
            .set_nodelay(true)
            .map_err(|error| io_error("connect", error))?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), VantaError> {
        self.stream
            .write_all(bytes)
            .await
            .map_err(|error| io_error("write", error))
    }

    async fn fill(&mut self) -> Result<bool, VantaError> {
        let read = self
            .stream
            .read_buf(&mut self.buffer)
            .await
            .map_err(|error| io_error("read", error))?;
        Ok(read > 0)
    }

    async fn take(&mut self, count: usize) -> Result<Vec<u8>, VantaError> {
        while self.buffer.len() < count {
            if !self.fill().await? {
                return Err(transport("connection closed mid-message"));
            }
        }
        let rest = self.buffer.split_off(count);
        Ok(std::mem::replace(&mut self.buffer, rest))
    }

    async fn take_until(&mut self, end: &[u8], limit: usize) -> Result<String, VantaError> {
        loop {
            if let Some(at) = self
                .buffer
                .windows(end.len())
                .position(|window| window == end)
            {
                let bytes = self.take(at + end.len()).await?;
                return String::from_utf8(bytes).map_err(|_| transport("response is not UTF-8"));
            }
            if self.buffer.len() > limit {
                return Err(transport("response head is too large"));
            }
            if !self.fill().await? {
                return Err(transport("connection closed before a full response"));
            }
        }
    }
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

impl Head {
    async fn read(reader: &mut Reader) -> Result<Self, VantaError> {
        let text = reader.take_until(b"\r\n\r\n", MAX_HEAD).await?;
        let mut lines = text.split("\r\n");
        let status = lines
            .next()
            .filter(|line| line.starts_with("HTTP/1."))
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| transport("peer does not speak HTTP/1.x"))?;
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        Ok(Self { status, headers })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) async fn http_get(addr: SocketAddr, path: &str) -> Result<Vec<u8>, VantaError> {
    let mut reader = Reader::connect(addr).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    reader.write(request.as_bytes()).await?;
    let head = Head::read(&mut reader).await?;
    if head.status != 200 {
        return Err(transport(format!(
            "GET {path} returned HTTP {}",
            head.status
        )));
    }

    let too_large = || transport("response body is too large");
    if head
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        let mut body = Vec::new();
        loop {
            let line = reader.take_until(b"\r\n", MAX_HEAD).await?;
            let digits = line.split(';').next().unwrap_or_default().trim();
            let size =
                usize::from_str_radix(digits, 16).map_err(|_| transport("malformed chunk size"))?;
            if size == 0 {
                return Ok(body);
            }
            if size > MAX_HTTP_BODY - body.len() {
                return Err(too_large());
            }
            body.extend(reader.take(size).await?);
            reader.take(2).await?;
        }
    }
    if let Some(length) = head.get("content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| transport("malformed Content-Length"))?;
        if length > MAX_HTTP_BODY {
            return Err(too_large());
        }
        return reader.take(length).await;
    }
    while reader.fill().await? {
        if reader.buffer.len() > MAX_HTTP_BODY {
            return Err(too_large());
        }
    }
    Ok(reader.buffer)
}

pub(crate) fn parse_ws_url(url: &str) -> Result<(SocketAddr, &str), VantaError> {
    let bad = || transport(format!("unusable WebSocket URL '{url}'"));
    let rest = url.strip_prefix("ws://").ok_or_else(bad)?;
    let slash = rest.find('/').ok_or_else(bad)?;
    let (authority, path) = rest.split_at(slash);
    let addr = authority
        .replace("localhost", "127.0.0.1")
        .parse()
        .map_err(|_| bad())?;
    Ok((addr, path))
}

pub(crate) struct WsClient {
    reader: Reader,
    next_id: u64,
    events: Vec<Value>,
}

impl WsClient {
    pub async fn connect(addr: SocketAddr, path: &str) -> Result<Self, VantaError> {
        let mut reader = Reader::connect(addr).await?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: aHlwZXJicm93c2VyLXdzIQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        reader.write(request.as_bytes()).await?;
        let head = Head::read(&mut reader).await?;
        if head.status != 101 {
            return Err(transport(format!(
                "WebSocket upgrade of {path} returned HTTP {}",
                head.status
            )));
        }
        Ok(Self {
            reader,
            next_id: 1,
            events: Vec::new(),
        })
    }

    pub async fn call(&mut self, method: &str, params: &Value) -> Result<Value, VantaError> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({ "id": id, "method": method, "params": params });
        self.send_frame(0x1, message.to_string().as_bytes()).await?;
        loop {
            let mut message = self.receive().await?;
            if message["id"] != json!(id) {
                self.events.push(message);
                continue;
            }

            return match message.get("error") {
                Some(error) => Err(VantaError::with_detail(
                    ErrorCode::Internal,
                    format!("{method} was rejected by the engine"),
                    error.to_string(),
                )),
                None => Ok(message["result"].take()),
            };
        }
    }

    #[cfg(test)]
    pub async fn wait_event(&mut self, method: &str) -> Result<Value, VantaError> {
        loop {
            if let Some(at) = self.events.iter().position(|e| e["method"] == method) {
                return Ok(self.events.drain(..=at).next_back().unwrap_or_default());
            }
            let message = self.receive().await?;
            self.events.push(message);
        }
    }

    #[cfg(test)]
    pub fn forget_events(&mut self) {
        self.events.clear();
    }

    async fn receive(&mut self) -> Result<Value, VantaError> {
        let mut message = Vec::new();
        loop {
            let head = self.reader.take(2).await?;
            let length = match head[1] & 0x7f {
                126 => {
                    let bytes = self.reader.take(2).await?;
                    bytes.iter().fold(0, |n, byte| n << 8 | u64::from(*byte))
                }
                127 => {
                    let bytes = self.reader.take(8).await?;
                    bytes.iter().fold(0, |n, byte| n << 8 | u64::from(*byte))
                }
                short => u64::from(short),
            };
            if head[1] & 0x80 != 0 {
                return Err(transport("server sent a masked WebSocket frame"));
            }
            let length = usize::try_from(length)
                .ok()
                .filter(|length| *length <= MAX_WS_MESSAGE.saturating_sub(message.len()))
                .ok_or_else(|| transport("WebSocket message is too large"))?;
            let payload = self.reader.take(length).await?;
            match head[0] & 0x0f {
                0x0..=0x2 => {
                    message.extend(payload);
                    if head[0] & 0x80 != 0 {
                        return serde_json::from_slice(&message)
                            .map_err(|error| transport(format!("bad WebSocket JSON: {error}")));
                    }
                }
                0x8 => return Err(transport("engine closed the WebSocket")),
                0x9 => self.send_frame(0xA, &payload).await?,
                _ => {}
            }
        }
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), VantaError> {
        const MASK: [u8; 4] = [0x48, 0x42, 0x57, 0x53];
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            length @ 0..=125 => frame.push(0x80 | length as u8),
            length @ 126..=0xffff => {
                frame.push(0x80 | 126);
                frame.extend((length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend((length as u64).to_be_bytes());
            }
        }
        frame.extend(MASK);
        frame.extend(payload.iter().zip(MASK.iter().cycle()).map(|(b, m)| b ^ m));
        self.reader.write(&frame).await
    }
}
