// SPDX-License-Identifier: BSD-3-Clause

//! QMP session framing, message parsing, and command/event correlation.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_JSON_DEPTH: usize = 64;

#[derive(Debug)]
pub(super) enum QmpConnectError {
    NotListening,
    /// The peer was launched for another VM or owner.
    Foreign,
    Other(String),
}

/// The name that QEMU was launched with, which says whom the process belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LaunchName {
    pub(super) name: String,
    /// Whether a peer without a name is refused as well.
    pub(super) required: bool,
}

impl LaunchName {
    fn matches(&self, reported: Option<&str>) -> bool {
        reported.map_or(!self.required, |reported| reported == self.name)
    }
}

#[derive(Debug)]
pub(super) enum QmpError {
    Io(ErrorKind, String),
    /// The deadline passed. The session stays usable.
    Timeout,
    /// The peer sent something that is not a valid QMP message.
    Protocol(String),
    /// QEMU returned an error for the command.
    Response(String),
    /// QEMU reported that the guest refused to release the device.
    UnplugRejected,
}

impl QmpError {
    pub(super) fn is_disconnect(&self) -> bool {
        matches!(
            self,
            Self::Io(
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::NotConnected,
                _
            )
        )
    }
}

impl From<std::io::Error> for QmpError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind(), error.to_string())
    }
}

impl std::fmt::Display for QmpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(_, message) | Self::Protocol(message) | Self::Response(message) => {
                formatter.write_str(message)
            }
            Self::Timeout => formatter.write_str("QMP response timed out"),
            Self::UnplugRejected => formatter.write_str("guest rejected the unplug request"),
        }
    }
}

/// One negotiated QMP connection.
///
/// Every message read by any command passes through [`Self::next_message`], so a
/// device removal is remembered even if it arrives after its request timed out.
pub(super) struct QmpSession {
    stream: UnixStream,
    /// Bytes received but not yet parsed, including partial messages.
    received: Vec<u8>,
    next_command: u64,
    /// Devices named by `DEVICE_DELETED`. Fole never adds devices at runtime, so
    /// an ID is not reused within one QEMU process.
    deleted_devices: BTreeSet<String>,
}

impl QmpSession {
    /// Connects only to a QEMU that was launched as `expected`. Any other peer is
    /// asked for its name and nothing else.
    pub(super) fn connect(path: &Path, expected: &LaunchName) -> Result<Self, QmpConnectError> {
        Self::connect_until(path, expected, Instant::now() + COMMAND_TIMEOUT)
    }

    /// Like [`Self::connect`], but waits for the greeting until `greeted_by`.
    ///
    /// QEMU listens before it sets up its devices and greets afterwards. It queues
    /// few connections meanwhile, so retrying with new ones could block in `connect`.
    pub(super) fn connect_until(
        path: &Path,
        expected: &LaunchName,
        greeted_by: Instant,
    ) -> Result<Self, QmpConnectError> {
        let stream = UnixStream::connect(path).map_err(|error| match error.kind() {
            ErrorKind::ConnectionRefused | ErrorKind::NotFound => QmpConnectError::NotListening,
            _ => QmpConnectError::Other(error.to_string()),
        })?;
        let mut session = Self {
            stream,
            received: Vec::new(),
            next_command: 1,
            deleted_devices: BTreeSet::new(),
        };
        let name = session
            .negotiate(greeted_by)
            .and_then(|()| session.query("query-name", "name", None))
            .map_err(|error| QmpConnectError::Other(error.to_string()))?;
        if !expected.matches(name.as_deref()) {
            return Err(QmpConnectError::Foreign);
        }
        Ok(session)
    }

    fn negotiate(&mut self, greeted_by: Instant) -> Result<(), QmpError> {
        self.stream.set_write_timeout(Some(COMMAND_TIMEOUT))?;
        let greeting = self.read_line(greeted_by)?;
        if !parse_object(&greeting)?.contains_key("QMP") {
            return Err(QmpError::Protocol("invalid QMP greeting".into()));
        }
        self.execute("qmp_capabilities")
    }

    /// Runs a command without arguments and waits for its own response.
    pub(super) fn execute(&mut self, command: &str) -> Result<(), QmpError> {
        self.query(command, "", None).map(|_| ())
    }

    /// Asks the guest to power off as [`Self::execute`] does with `system_powerdown`,
    /// after waking it if it is suspended. A suspended guest cannot see the request.
    ///
    /// A failed status query or wakeup does not prevent the request. No response is
    /// awaited after `until`, if given, but the request is still sent.
    pub(super) fn request_powerdown(&mut self, until: Option<Instant>) -> Result<(), QmpError> {
        let status = self.query("query-status", "status", until);
        if matches!(status, Ok(Some(status)) if status == "suspended") {
            let _ = self.query("system_wakeup", "", until);
        }
        self.query("system_powerdown", "", until).map(|_| ())
    }

    /// Like [`Self::execute`], and returns the string `member` of the response, if any.
    /// Waits for the response until `until` at most, if that is earlier than usual.
    fn query(
        &mut self,
        command: &str,
        member: &str,
        until: Option<Instant>,
    ) -> Result<Option<String>, QmpError> {
        let timeout = Instant::now() + COMMAND_TIMEOUT;
        let deadline = until.map_or(timeout, |until| until.min(timeout));
        let id = self.send(command, None)?;
        loop {
            match self.next_message(deadline)? {
                Message::Return { reply, mut result } if reply.as_ref() == Some(&id) => {
                    return Ok(result.remove(member).and_then(Json::into_string))
                }
                Message::Error { reply, text } if answers(&reply, &id) => {
                    return Err(QmpError::Response(text))
                }
                _ => {}
            }
        }
    }

    /// Requests removal and waits for both acceptance and the matching
    /// `DEVICE_DELETED` event.
    ///
    /// Returns at once if this session already received that event.
    pub(super) fn unplug(&mut self, device: &str, deadline: Instant) -> Result<(), QmpError> {
        if self.deleted_devices.contains(device) {
            return Ok(());
        }
        let id = self.send("device_del", Some(device))?;
        let mut accepted = false;
        while !(accepted && self.deleted_devices.contains(device)) {
            match self.next_message(deadline)? {
                Message::Return { reply, .. } if reply.as_ref() == Some(&id) => accepted = true,
                Message::Error { reply, text } if answers(&reply, &id) => {
                    // A removal still pending from an earlier request can finish
                    // first, which makes this request fail with DeviceNotFound.
                    if self.deleted_devices.contains(device) {
                        return Ok(());
                    }
                    return Err(QmpError::Response(text));
                }
                Message::UnplugRejected(rejected) if rejected == device => {
                    return Err(QmpError::UnplugRejected)
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn send(&mut self, command: &str, device: Option<&str>) -> Result<String, QmpError> {
        let id = format!("fole-{}", self.next_command);
        self.next_command += 1;
        self.stream
            .write_all(encode_command(command, device, &id).as_bytes())?;
        Ok(id)
    }

    fn next_message(&mut self, deadline: Instant) -> Result<Message, QmpError> {
        let line = self.read_line(deadline)?;
        let message = parse_message(line)?;
        if let Message::DeviceDeleted(device) = &message {
            self.deleted_devices.insert(device.clone());
        }
        Ok(message)
    }

    fn read_line(&mut self, deadline: Instant) -> Result<String, QmpError> {
        loop {
            // Checked before buffered data so event traffic cannot extend it.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(QmpError::Timeout);
            }
            if let Some(end) = self.received.iter().position(|byte| *byte == b'\n') {
                let line = self.received.drain(..=end).collect();
                return String::from_utf8(line)
                    .map_err(|error| QmpError::Protocol(error.to_string()));
            }
            if self.received.len() > MAX_MESSAGE_BYTES {
                return Err(QmpError::Protocol("QMP message is too long".into()));
            }
            self.stream.set_read_timeout(Some(remaining))?;
            let mut chunk = [0; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(QmpError::Io(
                        ErrorKind::UnexpectedEof,
                        "QMP connection closed".into(),
                    ))
                }
                Ok(count) => self.received.extend_from_slice(&chunk[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// QEMU omits the ID only when it could not read the request, so an error
/// without one also fails the pending command.
fn answers(reply: &Option<String>, id: &str) -> bool {
    reply.as_deref().is_none_or(|reply| reply == id)
}

fn encode_command(command: &str, device: Option<&str>, id: &str) -> String {
    let arguments = device
        .map(|device| format!(",\"arguments\":{{\"id\":{}}}", encode_string(device)))
        .unwrap_or_default();
    format!(
        "{{\"execute\":{}{arguments},\"id\":{}}}\r\n",
        encode_string(command),
        encode_string(id)
    )
}

fn encode_string(value: &str) -> String {
    let mut encoded = String::from("\"");
    for character in value.chars() {
        match character {
            '"' | '\\' => encoded.extend(['\\', character]),
            control if control.is_ascii_control() => {
                encoded.push_str(&format!("\\u{:04x}", u32::from(control)));
            }
            other => encoded.push(other),
        }
    }
    encoded.push('"');
    encoded
}

enum Message {
    Return {
        reply: Option<String>,
        /// Empty if the command returned something other than an object.
        result: BTreeMap<String, Json>,
    },
    Error {
        reply: Option<String>,
        text: String,
    },
    DeviceDeleted(String),
    UnplugRejected(String),
    Unrelated,
}

fn parse_message(line: String) -> Result<Message, QmpError> {
    let mut object = parse_object(&line)?;
    let reply = object.remove("id").and_then(Json::into_string);
    if object.contains_key("error") {
        return Ok(Message::Error { reply, text: line });
    }
    if let Some(result) = object.remove("return") {
        let result = match result {
            Json::Object(result) => result,
            _ => BTreeMap::new(),
        };
        return Ok(Message::Return { reply, result });
    }
    let event = object.remove("event").and_then(Json::into_string);
    // QEMU also reports internal child devices, which have a path but no ID.
    let device = match object.remove("data") {
        Some(Json::Object(mut data)) => data.remove("device").and_then(Json::into_string),
        _ => None,
    };
    Ok(match (event.as_deref(), device) {
        (Some("DEVICE_DELETED"), Some(device)) => Message::DeviceDeleted(device),
        (Some("DEVICE_UNPLUG_GUEST_ERROR"), Some(device)) => Message::UnplugRejected(device),
        _ => Message::Unrelated,
    })
}

/// JSON value reduced to the types that QMP correlation reads.
enum Json {
    Object(BTreeMap<String, Json>),
    String(String),
    Other,
}

impl Json {
    fn into_string(self) -> Option<String> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

fn parse_object(line: &str) -> Result<BTreeMap<String, Json>, QmpError> {
    let mut parser = JsonParser {
        text: line,
        offset: 0,
    };
    match parser.value(0) {
        Some(Json::Object(object)) if parser.peek().is_none() => Ok(object),
        _ => Err(QmpError::Protocol("malformed QMP message".into())),
    }
}

/// Minimal JSON reader. Every method returns `None` on malformed input.
struct JsonParser<'a> {
    text: &'a str,
    offset: usize,
}

impl JsonParser<'_> {
    /// Skips whitespace and returns the next byte without consuming it.
    fn peek(&mut self) -> Option<u8> {
        let rest = &self.text.as_bytes()[self.offset..];
        let skipped = rest
            .iter()
            .take_while(|byte| b" \t\r\n".contains(byte))
            .count();
        self.offset += skipped;
        rest.get(skipped).copied()
    }

    fn take(&mut self, expected: u8) -> Option<()> {
        (self.peek()? == expected).then(|| self.offset += 1)
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Json::String),
            _ => self.scalar(),
        }
    }

    fn object(&mut self, depth: usize) -> Option<Json> {
        self.take(b'{')?;
        let mut members = BTreeMap::new();
        if self.peek()? == b'}' {
            self.offset += 1;
            return Some(Json::Object(members));
        }
        loop {
            self.peek()?;
            let key = self.string()?;
            self.take(b':')?;
            members.insert(key, self.value(depth + 1)?);
            if self.peek()? == b'}' {
                self.offset += 1;
                return Some(Json::Object(members));
            }
            self.take(b',')?;
        }
    }

    fn array(&mut self, depth: usize) -> Option<Json> {
        self.take(b'[')?;
        if self.peek()? == b']' {
            self.offset += 1;
            return Some(Json::Other);
        }
        loop {
            self.value(depth + 1)?;
            if self.peek()? == b']' {
                self.offset += 1;
                return Some(Json::Other);
            }
            self.take(b',')?;
        }
    }

    fn scalar(&mut self) -> Option<Json> {
        let rest = &self.text[self.offset..];
        let end = rest
            .find(|character: char| {
                !character.is_ascii_alphanumeric() && !"+-.".contains(character)
            })
            .unwrap_or(rest.len());
        let token = &rest[..end];
        let number = token.starts_with(|first: char| first == '-' || first.is_ascii_digit())
            && token.parse::<f64>().is_ok();
        if !number && !matches!(token, "true" | "false" | "null") {
            return None;
        }
        self.offset += end;
        Some(Json::Other)
    }

    fn string(&mut self) -> Option<String> {
        self.take(b'"')?;
        let mut value = String::new();
        loop {
            match self.next_character()? {
                '"' => return Some(value),
                '\\' => value.push(self.escape()?),
                control if control < ' ' => return None,
                other => value.push(other),
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        Some(match self.next_character()? {
            escaped @ ('"' | '\\' | '/') => escaped,
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => {
                let mut units = vec![self.hex_unit()?];
                if (0xd800..0xdc00).contains(&units[0]) {
                    if (self.next_character()?, self.next_character()?) != ('\\', 'u') {
                        return None;
                    }
                    units.push(self.hex_unit()?);
                }
                char::decode_utf16(units).next()?.ok()?
            }
            _ => return None,
        })
    }

    fn hex_unit(&mut self) -> Option<u16> {
        (0..4).try_fold(0, |unit, _| {
            let digit = self.next_character()?.to_digit(16)?;
            Some(unit << 4 | digit as u16)
        })
    }

    fn next_character(&mut self) -> Option<char> {
        let character = self.text[self.offset..].chars().next()?;
        self.offset += character.len_utf8();
        Some(character)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_json_escapes_the_device_id() {
        assert_eq!(
            encode_command("query-version", None, "fole-1"),
            "{\"execute\":\"query-version\",\"id\":\"fole-1\"}\r\n"
        );
        assert_eq!(
            encode_command("device_del", Some("a\"b\\c\n\u{1}\u{e9}"), "fole-2"),
            "{\"execute\":\"device_del\",\"arguments\":{\"id\":\"a\\\"b\\\\c\\u000a\\u0001\u{e9}\"},\"id\":\"fole-2\"}\r\n"
        );
    }
}
