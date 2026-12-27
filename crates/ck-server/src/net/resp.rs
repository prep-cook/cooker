//! Go's Redis protocol on the main listener (internal/api/redis_queue_protocol.go):
//! management clients `AUTH` with the management key, then `LPOP`/`RPOP` queued usage
//! records or `SUBSCRIBE` to the `usage` and `errors` channels. The listener routes a
//! connection here when its first byte is a RESP type prefix.
//!
//! Until its `AUTH` succeeds a connection is a stranger's: its commands are small and it has
//! little time. Once signed in it may idle, as a subscriber waits, until the management key
//! or its access rules change.

use ck_config::gostr::GoStr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio_util::sync::CancellationToken;

use crate::management::api::Management;
use crate::observability::usage::Subscription;

/// Arguments of one command, signed in or not. No command answered here needs more than
/// three; the rest is room for the greetings client libraries send.
const MAX_ARGS: usize = 16;
/// Bytes of one argument or line. Keys, channel names and counts are far shorter, and with
/// [`MAX_ARGS`] it bounds what one connection can make the server hold.
const MAX_ARG_BYTES: usize = 4096;
/// How long a connection has to sign in: a client sends `AUTH` as soon as it connects.
const SIGN_IN_WITHIN: Duration = Duration::from_secs(10);

/// Go `isRedisRESPPrefix`.
pub(crate) fn is_resp_prefix(byte: u8) -> bool {
    matches!(byte, b'*' | b'$' | b'+' | b'-' | b':')
}

/// Why a command could not be read. A clean end (Go `io.EOF`) gets no reply.
#[derive(Debug)]
enum ReadError {
    Eof,
    UnexpectedEof,
    Protocol,
    Io(std::io::Error),
}

impl ReadError {
    /// The `ERR` text Go writes, or `None` at a clean end.
    fn message(&self) -> Option<String> {
        match self {
            ReadError::Eof => None,
            ReadError::UnexpectedEof => Some("unexpected EOF".into()),
            ReadError::Protocol => Some("protocol error".into()),
            ReadError::Io(e) => Some(e.to_string()),
        }
    }
}

/// Go `readRESPLine`: up to `\n`, without `\n` and one `\r`. A line cut off by the end
/// of the stream is `io.EOF`, as `bufio.Reader.ReadString` reports it.
async fn read_line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<String, ReadError> {
    let mut buf = Vec::new();
    // Room for the longest line and its `\r\n`.
    let mut line = reader.take(MAX_ARG_BYTES as u64 + 2);
    line.read_until(b'\n', &mut buf).await.map_err(ReadError::Io)?;
    if buf.pop() != Some(b'\n') {
        return Err(if line.limit() == 0 {
            ReadError::Protocol
        } else {
            ReadError::Eof
        });
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > MAX_ARG_BYTES {
        return Err(ReadError::Protocol);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Go `strconv.Atoi`.
fn atoi(s: &str) -> Option<i64> {
    s.parse().ok()
}

/// Go `readRESPBulkString`; a negative length is the empty string.
async fn read_bulk<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<String, ReadError> {
    let length = atoi(&read_line(reader).await?).ok_or(ReadError::Protocol)?;
    if length < 0 {
        return Ok(String::new());
    }
    let length = usize::try_from(length).map_err(|_| ReadError::Protocol)?;
    if length > MAX_ARG_BYTES {
        return Err(ReadError::Protocol);
    }
    // Go `io.ReadFull`: EOF when nothing arrived, "unexpected EOF" when part did.
    let mut buf = vec![0u8; length + 2];
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]).await.map_err(ReadError::Io)? {
            0 if filled == 0 => return Err(ReadError::Eof),
            0 => return Err(ReadError::UnexpectedEof),
            n => filled += n,
        }
    }
    if &buf[length..] != b"\r\n" {
        return Err(ReadError::Protocol);
    }
    buf.truncate(length);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Go `readRESPArray`: one command as an array of bulk or simple strings.
async fn read_command<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<Vec<String>, ReadError> {
    let prefix = match reader.read_u8().await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(ReadError::Eof),
        Err(e) => return Err(ReadError::Io(e)),
    };
    if prefix != b'*' {
        return Err(ReadError::Protocol);
    }
    let count = atoi(&read_line(reader).await?)
        .filter(|n| (0..=MAX_ARGS as i64).contains(n))
        .ok_or(ReadError::Protocol)?;
    let mut args = Vec::new();
    for _ in 0..count {
        let kind = match reader.read_u8().await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(ReadError::Eof),
            Err(e) => return Err(ReadError::Io(e)),
        };
        args.push(match kind {
            b'$' => read_bulk(reader).await?,
            b'+' | b':' => read_line(reader).await?,
            _ => return Err(ReadError::Protocol),
        });
    }
    Ok(args)
}

/// RESP replies, buffered until [`flush`].
struct Reply(Vec<u8>);

impl Reply {
    fn simple(&mut self, value: &str) {
        self.0.extend_from_slice(format!("+{value}\r\n").as_bytes());
    }

    fn error(&mut self, message: &str) {
        self.0.extend_from_slice(format!("-{message}\r\n").as_bytes());
    }

    fn bulk(&mut self, payload: Option<&[u8]>) {
        match payload {
            None => self.0.extend_from_slice(b"$-1\r\n"),
            Some(p) => {
                self.0.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
                self.0.extend_from_slice(p);
                self.0.extend_from_slice(b"\r\n");
            }
        }
    }

    fn array(&mut self, count: usize) {
        self.0.extend_from_slice(format!("*{count}\r\n").as_bytes());
    }

    fn integer(&mut self, value: i64) {
        self.0.extend_from_slice(format!(":{value}\r\n").as_bytes());
    }

    /// Go `writeRedisPubSubSubscribe` / `Unsubscribe` / `Message`.
    fn pubsub(&mut self, kind: &str, channel: &str, last: PubSub<'_>) {
        self.array(3);
        self.bulk(Some(kind.as_bytes()));
        self.bulk(Some(channel.as_bytes()));
        match last {
            PubSub::Count(n) => self.integer(n),
            PubSub::Payload(p) => self.bulk(Some(p)),
        }
    }
}

enum PubSub<'a> {
    Count(i64),
    Payload(&'a [u8]),
}

/// Writes and flushes what `reply` holds; false when the client is gone.
async fn flush<W: AsyncWrite + Unpin>(writer: &mut BufWriter<W>, reply: &mut Reply) -> bool {
    let ok = writer.write_all(&reply.0).await.is_ok() && writer.flush().await.is_ok();
    reply.0.clear();
    if !ok {
        tracing::error!("redis protocol flush error");
    }
    ok
}

/// Go `resolveRemoteIP`: the peer address, IPv4-mapped addresses unmapped.
fn remote_ip(peer: SocketAddr) -> (String, bool) {
    let ip = match peer.ip() {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        ip => ip,
    };
    let host = ip.to_string();
    let local = host == "127.0.0.1" || host == "::1";
    (host, local)
}

/// Go `handleRedisConnection`.
pub(crate) async fn serve<IO>(io: IO, peer: SocketAddr, mgmt: Arc<Management>)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read, write) = tokio::io::split(io);
    let (ip, local) = remote_ip(peer);
    let mut client = Client {
        reader: BufReader::new(read),
        writer: BufWriter::new(write),
        reply: Reply(Vec::new()),
        ip,
        local,
        mgmt,
    };
    let Ok(Some(ended)) = tokio::time::timeout(SIGN_IN_WITHIN, client.sign_in()).await else {
        return;
    };
    // Biased: once the key or its rules changed, nothing more is read or sent.
    tokio::select! {
        biased;
        () = ended.cancelled() => {}
        () = client.commands() => {}
    }
}

/// One connection and what its key checks need.
struct Client<R, W> {
    reader: BufReader<R>,
    writer: BufWriter<W>,
    reply: Reply,
    ip: String,
    local: bool,
    mgmt: Arc<Management>,
}

impl<R, W> Client<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    async fn send(&mut self) -> bool {
        flush(&mut self.writer, &mut self.reply).await
    }

    /// The next command and its name; `None` when the connection is over.
    async fn next(&mut self) -> Option<(String, Vec<String>)> {
        loop {
            if !self.mgmt.routes_enabled() {
                return None;
            }
            let args = match read_command(&mut self.reader).await {
                Ok(args) => args,
                Err(e) => {
                    if let Some(message) = e.message() {
                        self.reply.error(&format!("ERR {message}"));
                        self.send().await;
                    }
                    return None;
                }
            };
            if let Some(first) = args.first() {
                return Some((first.trim().go_upper(), args));
            }
            self.reply.error("ERR empty command");
            if !self.send().await {
                return None;
            }
        }
    }

    /// Answers commands until an `AUTH` succeeds; returns the token that ends the connection.
    async fn sign_in(&mut self) -> Option<CancellationToken> {
        loop {
            let (cmd, args) = self.next().await?;
            let ended = if cmd == "AUTH" {
                self.auth(&args).await
            } else {
                self.refuse("NOAUTH Authentication required.").await;
                None
            };
            if !self.send().await {
                return None;
            }
            if ended.is_some() {
                return ended;
            }
        }
    }

    /// The commands of a signed-in client.
    async fn commands(mut self) {
        while let Some((cmd, args)) = self.next().await {
            match cmd.as_str() {
                // The token of the first sign-in stays the one that ends the connection.
                "AUTH" => {
                    self.auth(&args).await;
                }
                "SUBSCRIBE" => {
                    if let Some((channel, subscription)) = self.subscribe(&args) {
                        self.reply.pubsub("subscribe", &channel, PubSub::Count(1));
                        if self.send().await {
                            stream(self.reader, self.writer, &channel, subscription).await;
                        }
                        return;
                    }
                }
                "LPOP" | "RPOP" => self.pop(&cmd, &args),
                _ => self.reply.error(&format!("ERR unknown command '{}'", cmd.go_lower())),
            }
            if !self.send().await {
                return;
            }
        }
    }

    /// Answers `AUTH`; the token of the connection when the key was right.
    async fn auth(&mut self, args: &[String]) -> Option<CancellationToken> {
        // Go `parseAuthPassword`: `AUTH password` or `AUTH user password`.
        let password = match args.len() {
            2 => &args[1],
            3 => &args[2],
            _ => {
                self.refuse("ERR wrong number of arguments for 'auth' command").await;
                return None;
            }
        };
        let checked = self.mgmt.authenticate_key(&self.ip, self.local, password.as_bytes());
        match checked.await {
            Ok(ended) => {
                self.reply.simple("OK");
                Some(ended)
            }
            Err((_, message)) => {
                self.reply.error(&format!("ERR {message}"));
                None
            }
        }
    }

    /// Refuses a command that brought no key. Go reports a ban instead of `otherwise` when an
    /// empty key check says so.
    async fn refuse(&mut self, otherwise: &str) {
        match self.mgmt.authenticate_key(&self.ip, self.local, b"").await {
            Err((status, message))
                if status == axum::http::StatusCode::FORBIDDEN
                    && message.starts_with("IP banned due to too many failed attempts") =>
            {
                self.reply.error(&format!("ERR {message}"));
            }
            _ => self.reply.error(otherwise),
        }
    }

    /// The channel `SUBSCRIBE` names and its subscription; `None` after an error reply.
    fn subscribe(&mut self, args: &[String]) -> Option<(String, Subscription)> {
        if args.len() != 2 {
            self.reply
                .error("ERR wrong number of arguments for 'subscribe' command");
            return None;
        }
        let channel = args[1].trim().to_owned();
        let queue = self.mgmt.rt.usage_queue();
        let subscription = match channel.go_lower().as_str() {
            "usage" => queue.subscribe_usage(),
            "errors" => queue.subscribe_errors(),
            _ => {
                self.reply.error(&format!("ERR unsupported channel '{channel}'"));
                return None;
            }
        };
        Some((channel, subscription))
    }

    /// `LPOP` and `RPOP`: the oldest queued usage records.
    fn pop(&mut self, cmd: &str, args: &[String]) {
        // Go `parsePopCount`: a count that does not parse is 0.
        let count = match args.len() {
            2 => Some((1, false)),
            3 => Some((atoi(args[2].trim()).unwrap_or(0), true)),
            _ => None,
        };
        let reply = &mut self.reply;
        match count {
            None => reply.error(&format!(
                "ERR wrong number of arguments for '{}' command",
                cmd.go_lower()
            )),
            Some((count, _)) if count <= 0 => reply.error("ERR value is not an integer or out of range"),
            Some((count, has_count)) => {
                let channel = args[1].trim();
                if !channel.eq_ignore_ascii_case("usage") {
                    reply.error(&format!("ERR unsupported channel '{channel}'"));
                } else {
                    let items = self.mgmt.rt.usage_queue().pop_oldest(count as usize);
                    if has_count {
                        reply.array(items.len());
                        for item in &items {
                            reply.bulk(Some(item));
                        }
                    } else {
                        reply.bulk(items.first().map(Vec::as_slice));
                    }
                }
            }
        }
    }
}

/// Go `streamRedisSubscription`: channel messages out, `PING`, `UNSUBSCRIBE` and
/// `QUIT` in, until either side ends.
async fn stream<R, W>(
    mut reader: BufReader<R>,
    mut writer: BufWriter<W>,
    channel: &str,
    mut subscription: crate::observability::usage::Subscription,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (tx, mut commands) = tokio::sync::mpsc::channel::<Result<Vec<String>, String>>(1);
    // Scope both halves to this connection so listener shutdown drops the reader too.
    let read_commands = async move {
        loop {
            match read_command(&mut reader).await {
                Ok(args) => {
                    if tx.send(Ok(args)).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    if let Some(message) = e.message() {
                        let _ = tx.send(Err(message)).await;
                    }
                    return;
                }
            }
        }
    };
    let write_replies = async move {
        let mut reply = Reply(Vec::new());
        loop {
            tokio::select! {
                message = subscription.messages.recv() => {
                    let Some(payload) = message else { break };
                    reply.pubsub("message", channel, PubSub::Payload(&payload));
                    if !flush(&mut writer, &mut reply).await {
                        break;
                    }
                }
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    let keep_open = subscribed_reply(&mut reply, channel, command);
                    if !flush(&mut writer, &mut reply).await || !keep_open {
                        break;
                    }
                }
            }
        }
    };
    tokio::pin!(write_replies);
    tokio::select! {
        () = read_commands => write_replies.await,
        () = &mut write_replies => {},
    }
}

/// The reply to what a subscriber sent; false when the subscription ends with it.
fn subscribed_reply(reply: &mut Reply, channel: &str, command: Result<Vec<String>, String>) -> bool {
    match command {
        Err(message) => {
            reply.error(&format!("ERR {message}"));
            false
        }
        Ok(args) => match args.first().map(|c| c.trim().go_upper()) {
            None => {
                reply.error("ERR empty command");
                true
            }
            Some(cmd) if cmd == "PING" => {
                reply.array(2);
                reply.bulk(Some(b"pong"));
                reply.bulk(args.get(1).map(String::as_bytes));
                true
            }
            Some(cmd) if cmd == "UNSUBSCRIBE" => {
                reply.pubsub("unsubscribe", channel, PubSub::Count(0));
                false
            }
            Some(cmd) if cmd == "QUIT" => {
                reply.simple("OK");
                false
            }
            Some(cmd) => {
                reply.error(&format!("ERR unknown command '{}'", cmd.go_lower()));
                true
            }
        },
    }
}

#[cfg(test)]
mod tests;
