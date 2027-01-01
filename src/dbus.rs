//! A small D-Bus 1.0 client over a Unix socket: session bus address, EXTERNAL login, the
//! little-endian wire format, calls, replies and signals. No file descriptors are passed.

use crate::vk::R;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::time::{Duration, Instant};

/// Largest message sent or accepted. The protocol allows 128 MiB; menus and icons need a few KiB.
const MAX_MESSAGE: usize = 1 << 20;
/// Deepest nesting of arrays, structs and variants accepted.
const MAX_DEPTH: usize = 16;
/// How long the bus may take to accept a write or to answer the login.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a call that may be given up asks whether it should be.
const GIVE_UP_POLL: Duration = Duration::from_millis(250);
/// Receive buffer kept between messages.
const RX_KEEP: usize = 4096;
const HEADER_LEN: usize = 16;
const NO_REPLY_EXPECTED: u8 = 1;
const NO_AUTO_START: u8 = 2;

/// The bus itself.
pub const BUS: &str = "org.freedesktop.DBus";
pub const BUS_PATH: &str = "/org/freedesktop/DBus";

unsafe extern "C" {
    fn getuid() -> u32;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(String),
    Path(String),
    Signature(String),
    /// `ay`, kept as plain bytes.
    Bytes(Vec<u8>),
    /// Any other array: the signature of one element, then the elements.
    Array(String, Vec<Value>),
    /// A dictionary entry, only valid inside an array.
    Entry(Box<Value>, Box<Value>),
    Struct(Vec<Value>),
    Variant(Box<Value>),
}

impl Value {
    pub fn variant(v: Value) -> Self {
        Self::Variant(Box::new(v))
    }

    pub fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> Self {
        Self::Array("s".into(), items.into_iter().map(|s| Self::Str(s.into())).collect())
    }

    /// An `a{sv}`.
    pub fn dict<'a>(entries: impl IntoIterator<Item = (&'a str, Value)>) -> Self {
        Self::Array("{sv}".into(), entries.into_iter().map(|(k, v)| Self::Entry(Box::new(Self::Str(k.into())), Box::new(Self::variant(v)))).collect())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Self::I32(n) => Some(*n),
            _ => None,
        }
    }

    /// An object path, or None when `text` is not one.
    pub fn path(text: &str) -> Option<Self> {
        valid_path(text).then(|| Self::Path(text.into()))
    }

    /// What an `a{sv}` holds for `key`, out of its variant.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.items().iter().find_map(|entry| match entry {
            Self::Entry(k, v) if k.as_str() == Some(key) => match &**v {
                Self::Variant(inner) => Some(&**inner),
                _ => None,
            },
            _ => None,
        })
    }

    /// The elements of an array or struct; empty for anything else.
    pub fn items(&self) -> &[Value] {
        match self {
            Self::Array(_, v) | Self::Struct(v) => v,
            _ => &[],
        }
    }

    fn push_signature(&self, out: &mut String) {
        match self {
            Self::Byte(_) => out.push('y'),
            Self::Bool(_) => out.push('b'),
            Self::I16(_) => out.push('n'),
            Self::U16(_) => out.push('q'),
            Self::I32(_) => out.push('i'),
            Self::U32(_) => out.push('u'),
            Self::I64(_) => out.push('x'),
            Self::U64(_) => out.push('t'),
            Self::F64(_) => out.push('d'),
            Self::Str(_) => out.push('s'),
            Self::Path(_) => out.push('o'),
            Self::Signature(_) => out.push('g'),
            Self::Bytes(_) => out.push_str("ay"),
            Self::Array(elem, _) => {
                out.push('a');
                out.push_str(elem);
            }
            Self::Entry(k, v) => {
                out.push('{');
                k.push_signature(out);
                v.push_signature(out);
                out.push('}');
            }
            Self::Struct(fields) => {
                out.push('(');
                fields.iter().for_each(|f| f.push_signature(out));
                out.push(')');
            }
            Self::Variant(_) => out.push('v'),
        }
    }

    fn signature(&self) -> String {
        let mut out = String::new();
        self.push_signature(&mut out);
        out
    }
}

fn align_of(type_code: u8) -> usize {
    match type_code {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 4,
    }
}

fn pad(buf: &mut Vec<u8>, align: usize) {
    buf.resize(buf.len().next_multiple_of(align), 0);
}

/// Append a number at its natural alignment.
fn put<const N: usize>(buf: &mut Vec<u8>, bytes: [u8; N]) {
    pad(buf, N);
    buf.extend_from_slice(&bytes);
}

fn put_len(buf: &mut Vec<u8>, len: usize) -> R<()> {
    put(buf, u32::try_from(len)?.to_le_bytes());
    Ok(())
}

fn encode(buf: &mut Vec<u8>, value: &Value) -> R<()> {
    match value {
        Value::Byte(n) => buf.push(*n),
        Value::Bool(b) => put(buf, u32::from(*b).to_le_bytes()),
        Value::I16(n) => put(buf, n.to_le_bytes()),
        Value::U16(n) => put(buf, n.to_le_bytes()),
        Value::I32(n) => put(buf, n.to_le_bytes()),
        Value::U32(n) => put(buf, n.to_le_bytes()),
        Value::I64(n) => put(buf, n.to_le_bytes()),
        Value::U64(n) => put(buf, n.to_le_bytes()),
        Value::F64(n) => put(buf, n.to_le_bytes()),
        Value::Str(s) | Value::Path(s) => {
            // The bus drops a client that sends a NUL inside a string.
            if s.contains('\0') {
                return Err("D-Bus string holds a NUL".into());
            }
            put_len(buf, s.len())?;
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        Value::Signature(s) => {
            buf.push(u8::try_from(s.len())?);
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        Value::Bytes(b) => {
            put_len(buf, b.len())?;
            buf.extend_from_slice(b);
        }
        Value::Array(elem, items) => {
            debug_assert!(items.iter().all(|i| i.signature() == *elem), "array of {elem} holds another type");
            put_len(buf, 0)?;
            let len_at = buf.len() - 4;
            // The length does not count the padding before the first element, which is there even
            // when the array is empty.
            pad(buf, align_of(elem.as_bytes().first().copied().unwrap_or_default()));
            let start = buf.len();
            for item in items {
                encode(buf, item)?;
            }
            let len = u32::try_from(buf.len() - start)?;
            buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
        }
        Value::Entry(k, v) => {
            pad(buf, 8);
            encode(buf, k)?;
            encode(buf, v)?;
        }
        Value::Struct(fields) => {
            pad(buf, 8);
            for field in fields {
                encode(buf, field)?;
            }
        }
        Value::Variant(v) => {
            encode(buf, &Value::Signature(v.signature()))?;
            encode(buf, v)?;
        }
    }
    Ok(())
}

/// Length of the first complete type in `sig`.
fn type_len(sig: &[u8], depth: usize) -> R<usize> {
    if depth > MAX_DEPTH {
        return Err("D-Bus signature nests too deep".into());
    }
    match sig.first() {
        Some(b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g' | b'v') => Ok(1),
        Some(b'a') if sig.get(1) == Some(&b'{') => {
            if !matches!(sig.get(2), Some(b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g')) {
                return Err("bad D-Bus dictionary key".into());
            }
            let end = 3 + type_len(&sig[3..], depth + 1)?;
            if sig.get(end) != Some(&b'}') {
                return Err("bad D-Bus dictionary entry".into());
            }
            Ok(end + 1)
        }
        Some(b'a') => Ok(1 + type_len(&sig[1..], depth + 1)?),
        Some(b'(') => {
            let mut at = 1;
            while sig.get(at) != Some(&b')') {
                at += type_len(&sig[at..], depth + 1)?;
            }
            if at == 1 {
                return Err("empty D-Bus struct".into());
            }
            Ok(at + 1)
        }
        _ => Err("bad D-Bus signature".into()),
    }
}

fn valid_path(path: &str) -> bool {
    path == "/" || path.strip_prefix('/').is_some_and(|rest| rest.split('/').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')))
}

/// A bus name such as `:1.23` as the portals write it in object paths: `1_23`.
pub fn path_element(name: &str) -> String {
    name.strip_prefix(':').unwrap_or(name).replace('.', "_")
}

/// Reads values from `buf`, whose start must be 8-byte aligned within the message.
struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, len: usize) -> R<&'a [u8]> {
        let end = self.pos.checked_add(len).filter(|&e| e <= self.buf.len()).ok_or("D-Bus message is cut short")?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn align(&mut self, align: usize) -> R<()> {
        let padding = self.take(self.pos.next_multiple_of(align) - self.pos)?;
        if padding.iter().any(|&b| b != 0) {
            return Err("D-Bus padding is not zero".into());
        }
        Ok(())
    }

    fn number<const N: usize>(&mut self) -> R<[u8; N]> {
        self.align(N)?;
        Ok(self.take(N)?.try_into()?)
    }

    fn len(&mut self) -> R<usize> {
        Ok(u32::from_le_bytes(self.number()?) as usize)
    }

    /// `len` bytes of UTF-8 and their terminator.
    fn text(&mut self, len: usize) -> R<String> {
        let bytes = self.take(len)?;
        if bytes.contains(&0) || self.take(1)? != [0] {
            return Err("D-Bus string has a misplaced NUL".into());
        }
        Ok(std::str::from_utf8(bytes)?.to_string())
    }

    fn signature(&mut self) -> R<String> {
        let len = usize::from(self.take(1)?[0]);
        self.text(len)
    }

    /// Every value of `sig`, one after the other.
    fn values(&mut self, sig: &str) -> R<Vec<Value>> {
        let mut sig = sig.as_bytes();
        let mut out = Vec::new();
        while !sig.is_empty() {
            let (first, rest) = sig.split_at(type_len(sig, 0)?);
            out.push(self.value(first, 0)?);
            sig = rest;
        }
        Ok(out)
    }

    /// One value of the complete type `sig`, which `type_len` has checked.
    fn value(&mut self, sig: &[u8], depth: usize) -> R<Value> {
        if depth > MAX_DEPTH {
            return Err("D-Bus value nests too deep".into());
        }
        Ok(match sig[0] {
            b'y' => Value::Byte(self.take(1)?[0]),
            b'b' => match self.len()? {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                _ => return Err("bad D-Bus boolean".into()),
            },
            b'n' => Value::I16(i16::from_le_bytes(self.number()?)),
            b'q' => Value::U16(u16::from_le_bytes(self.number()?)),
            b'i' => Value::I32(i32::from_le_bytes(self.number()?)),
            b'u' => Value::U32(u32::from_le_bytes(self.number()?)),
            b'x' => Value::I64(i64::from_le_bytes(self.number()?)),
            b't' => Value::U64(u64::from_le_bytes(self.number()?)),
            b'd' => Value::F64(f64::from_le_bytes(self.number()?)),
            b's' => {
                let len = self.len()?;
                Value::Str(self.text(len)?)
            }
            b'o' => {
                let len = self.len()?;
                let path = self.text(len)?;
                if !valid_path(&path) {
                    return Err("bad D-Bus object path".into());
                }
                Value::Path(path)
            }
            b'g' => Value::Signature(self.signature()?),
            b'v' => {
                let inner = self.signature()?;
                if type_len(inner.as_bytes(), 0)? != inner.len() {
                    return Err("D-Bus variant does not hold one value".into());
                }
                Value::variant(self.value(inner.as_bytes(), depth + 1)?)
            }
            b'a' => {
                let len = self.len()?;
                let elem = &sig[1..];
                self.align(align_of(elem[0]))?;
                let bytes = self.take(len)?;
                if elem == b"y" {
                    return Ok(Value::Bytes(bytes.to_vec()));
                }
                let end = self.pos;
                let mut inner = Decoder { buf: &self.buf[..end], pos: end - len };
                let mut items = Vec::new();
                while inner.pos < end {
                    items.push(inner.value(elem, depth + 1)?);
                }
                Value::Array(std::str::from_utf8(elem)?.to_string(), items)
            }
            b'{' => {
                self.align(8)?;
                let key = self.value(&sig[1..2], depth + 1)?;
                Value::Entry(Box::new(key), Box::new(self.value(&sig[2..sig.len() - 1], depth + 1)?))
            }
            b'(' => {
                self.align(8)?;
                let mut fields = Vec::new();
                let mut rest = &sig[1..sig.len() - 1];
                while !rest.is_empty() {
                    let (first, next) = rest.split_at(type_len(rest, 0)?);
                    fields.push(self.value(first, depth + 1)?);
                    rest = next;
                }
                Value::Struct(fields)
            }
            _ => return Err("bad D-Bus signature".into()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Call = 1,
    Return = 2,
    Error = 3,
    Signal = 4,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: Kind,
    flags: u8,
    serial: u32,
    /// The call this answers; 0 for calls and signals.
    reply_serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    error: Option<String>,
    destination: Option<String>,
    pub sender: Option<String>,
    pub body: Vec<Value>,
}

impl Message {
    fn new(kind: Kind, body: Vec<Value>) -> Self {
        Self { kind, flags: 0, serial: 0, reply_serial: 0, path: None, interface: None, member: None, error: None, destination: None, sender: None, body }
    }

    /// A method call. It never starts the service it is meant for.
    pub fn call(destination: &str, path: &str, interface: &str, member: &str, body: Vec<Value>) -> Self {
        Self {
            flags: NO_AUTO_START,
            destination: Some(destination.into()),
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            ..Self::new(Kind::Call, body)
        }
    }

    /// Let the bus start the service this call is for when it does not run yet.
    pub fn starting_service(mut self) -> Self {
        self.flags &= !NO_AUTO_START;
        self
    }

    /// Ask for no reply, not even an error.
    pub fn without_reply(mut self) -> Self {
        self.flags |= NO_REPLY_EXPECTED;
        self
    }

    pub fn signal(path: &str, interface: &str, member: &str, body: Vec<Value>) -> Self {
        Self { path: Some(path.into()), interface: Some(interface.into()), member: Some(member.into()), ..Self::new(Kind::Signal, body) }
    }

    pub fn wants_reply(&self) -> bool {
        self.kind == Kind::Call && self.flags & NO_REPLY_EXPECTED == 0
    }

    /// The return of this call.
    pub fn reply(&self, body: Vec<Value>) -> Self {
        Self { flags: NO_REPLY_EXPECTED, reply_serial: self.serial, destination: self.sender.clone(), ..Self::new(Kind::Return, body) }
    }

    /// An error in answer to this call.
    pub fn reply_error(&self, name: &str, text: &str) -> Self {
        Self { kind: Kind::Error, error: Some(name.into()), ..self.reply(vec![Value::Str(text.into())]) }
    }

    fn encode(&self, serial: u32) -> R<Vec<u8>> {
        let (mut sig, mut body) = (String::new(), Vec::new());
        for value in &self.body {
            value.push_signature(&mut sig);
            encode(&mut body, value)?;
        }
        let text = |s: &Option<String>| s.clone().map(Value::Str);
        let fields = [
            (1, self.path.clone().map(Value::Path)),
            (2, text(&self.interface)),
            (3, text(&self.member)),
            (4, text(&self.error)),
            (5, (self.reply_serial != 0).then_some(Value::U32(self.reply_serial))),
            (6, text(&self.destination)),
            (7, text(&self.sender)),
            (8, (!sig.is_empty()).then_some(Value::Signature(sig))),
        ];
        let fields = fields.into_iter().filter_map(|(code, v)| Some(Value::Struct(vec![Value::Byte(code), Value::variant(v?)]))).collect();
        let mut out = vec![b'l', self.kind as u8, self.flags, 1];
        put_len(&mut out, body.len())?;
        put(&mut out, serial.to_le_bytes());
        encode(&mut out, &Value::Array("(yv)".into(), fields))?;
        pad(&mut out, 8);
        out.extend_from_slice(&body);
        if out.len() > MAX_MESSAGE {
            return Err("D-Bus message is too large".into());
        }
        Ok(out)
    }

    /// Decode one whole frame, as measured by [`frame_len`].
    fn decode(frame: &[u8]) -> R<Self> {
        let mut d = Decoder { buf: frame, pos: 0 };
        let fixed = d.take(4)?;
        let kind = match fixed[1] {
            1 => Kind::Call,
            2 => Kind::Return,
            3 => Kind::Error,
            4 => Kind::Signal,
            _ => return Err("unknown D-Bus message type".into()),
        };
        let mut msg = Self { flags: fixed[2], ..Self::new(kind, Vec::new()) };
        let body_len = d.len()?;
        msg.serial = u32::from_le_bytes(d.number()?);
        let mut sig = String::new();
        for field in d.value(b"a(yv)", 0)?.items() {
            let [Value::Byte(code), Value::Variant(value)] = field.items() else {
                return Err("bad D-Bus header field".into());
            };
            match (code, &**value) {
                (1, Value::Path(s)) => msg.path = Some(s.clone()),
                (2, Value::Str(s)) => msg.interface = Some(s.clone()),
                (3, Value::Str(s)) => msg.member = Some(s.clone()),
                (4, Value::Str(s)) => msg.error = Some(s.clone()),
                (5, Value::U32(n)) => msg.reply_serial = *n,
                (6, Value::Str(s)) => msg.destination = Some(s.clone()),
                (7, Value::Str(s)) => msg.sender = Some(s.clone()),
                (8, Value::Signature(s)) => sig.clone_from(s),
                (1..=8, _) => return Err("D-Bus header field has the wrong type".into()),
                _ => {}
            }
        }
        d.align(8)?;
        let complete = match kind {
            Kind::Call => msg.path.is_some() && msg.member.is_some(),
            Kind::Return => msg.reply_serial != 0,
            Kind::Error => msg.reply_serial != 0 && msg.error.is_some(),
            Kind::Signal => msg.path.is_some() && msg.interface.is_some() && msg.member.is_some(),
        };
        if !complete || msg.serial == 0 || frame.len() - d.pos != body_len {
            return Err("bad D-Bus header".into());
        }
        // The header ends on a multiple of 8, so the body keeps its own alignment.
        let mut body = Decoder { buf: &frame[d.pos..], pos: 0 };
        msg.body = body.values(&sig)?;
        if body.pos != body_len {
            return Err("D-Bus body does not match its signature".into());
        }
        Ok(msg)
    }
}

/// Size of the message at the start of `rx`, or None while its fixed header is incomplete. An error
/// means the stream cannot be followed any further.
fn frame_len(rx: &[u8]) -> R<Option<usize>> {
    let Some(header) = rx.get(..HEADER_LEN) else { return Ok(None) };
    if header[0] != b'l' || header[3] != 1 {
        return Err("not a little-endian D-Bus 1.0 message".into());
    }
    let word = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]) as usize;
    let (body, fields) = (word(4), word(12));
    if body > MAX_MESSAGE || fields > MAX_MESSAGE || HEADER_LEN + fields.next_multiple_of(8) + body > MAX_MESSAGE {
        return Err("D-Bus message is too large".into());
    }
    Ok(Some(HEADER_LEN + fields.next_multiple_of(8) + body))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Address {
    Path(OsString),
    Abstract(Vec<u8>),
}

fn unescape(raw: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let mut hex = || char::from(bytes.next()?).to_digit(16);
        out.push((hex()? * 16 + hex()?) as u8);
    }
    Some(out)
}

fn parse_address(raw: &str) -> Option<Address> {
    let mut found = None;
    for pair in raw.strip_prefix("unix:")?.split(',') {
        let (key, value) = pair.split_once('=')?;
        let value = unescape(value)?;
        let address = match key {
            "path" if !value.is_empty() && !value.contains(&0) => Address::Path(OsString::from_vec(value)),
            "abstract" if !value.is_empty() => Address::Abstract(value),
            "path" | "abstract" => return None,
            _ => continue,
        };
        if found.replace(address).is_some() {
            return None;
        }
    }
    found
}

/// The usable addresses of a `DBUS_SESSION_BUS_ADDRESS` list, in order.
fn parse_addresses(list: &str) -> Vec<Address> {
    list.split(';').filter_map(parse_address).collect()
}

impl Address {
    fn connect(&self) -> std::io::Result<UnixStream> {
        match self {
            Self::Path(path) => UnixStream::connect(path),
            Self::Abstract(name) => UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?),
        }
    }
}

fn login(stream: &mut UnixStream) -> R<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    // SAFETY: plain libc call that cannot fail.
    let uid = unsafe { getuid() };
    let hex: String = uid.to_string().bytes().map(|b| format!("{b:02x}")).collect();
    stream.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        if line.len() >= 512 {
            return Err("D-Bus login answer is too long".into());
        }
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    if !line.starts_with(b"OK ") {
        return Err("D-Bus login refused".into());
    }
    stream.write_all(b"BEGIN\r\n")?;
    Ok(())
}

/// Whether this process was told where the session bus is.
pub fn has_session_bus() -> bool {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|a| !a.is_empty())
}

pub struct Connection {
    stream: UnixStream,
    /// The unique name the bus gave this connection, such as `:1.23`.
    name: String,
    rx: Vec<u8>,
    /// Messages that came in while a call waited for its reply.
    pending: VecDeque<Message>,
    serial: u32,
}

impl Connection {
    /// Connect to the session bus and say hello.
    pub fn session() -> R<Self> {
        let list = std::env::var("DBUS_SESSION_BUS_ADDRESS")?;
        let mut stream = parse_addresses(&list).iter().find_map(|a| a.connect().ok()).ok_or("no session bus")?;
        login(&mut stream)?;
        let mut conn = Self::over(stream);
        let hello = conn.call(&Message::call(BUS, BUS_PATH, BUS, "Hello", vec![]), IO_TIMEOUT)?;
        conn.name = hello.first().and_then(Value::as_str).unwrap_or_default().to_string();
        Ok(conn)
    }

    /// Speak messages over a stream that is already logged in.
    pub(crate) fn over(stream: UnixStream) -> Self {
        Self { stream, name: String::new(), rx: Vec::new(), pending: VecDeque::new(), serial: 0 }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ask the bus for the signals that `rule` matches.
    pub fn add_match(&mut self, rule: &str) -> R<()> {
        self.call(&Message::call(BUS, BUS_PATH, BUS, "AddMatch", vec![Value::Str(rule.into())]), IO_TIMEOUT)?;
        Ok(())
    }

    /// Send `msg` and return its serial.
    pub fn send(&mut self, msg: &Message) -> R<u32> {
        let serial = self.serial.wrapping_add(1).max(1);
        let bytes = msg.encode(serial)?;
        self.stream.write_all(&bytes)?;
        self.serial = serial;
        Ok(serial)
    }

    /// Send a method call and wait for the body of its return. Other messages are kept for `recv`.
    pub fn call(&mut self, msg: &Message, timeout: Duration) -> R<Vec<Value>> {
        self.call_while(msg, timeout, || true)
    }

    /// [`Self::call`] that also gives up soon after `wanted` turns false.
    pub fn call_while(&mut self, msg: &Message, timeout: Duration, wanted: impl Fn() -> bool) -> R<Vec<Value>> {
        let serial = self.send(msg)?;
        let deadline = Instant::now() + timeout;
        loop {
            if !wanted() {
                return Err("D-Bus call cancelled".into());
            }
            let Some(m) = self.read_message(deadline.min(Instant::now() + GIVE_UP_POLL))? else {
                if Instant::now() >= deadline || !wanted() {
                    return Err("D-Bus call timed out".into());
                }
                continue;
            };
            match m.kind {
                Kind::Return if m.reply_serial == serial => return Ok(m.body),
                Kind::Error if m.reply_serial == serial => {
                    let text = m.body.first().and_then(Value::as_str).unwrap_or_default();
                    return Err(format!("{}: {text}", m.error.unwrap_or_default()).into());
                }
                _ => self.pending.push_back(m),
            }
        }
    }

    /// Keep only queued messages matching `keep`.
    pub fn retain_pending(&mut self, mut keep: impl FnMut(&Message) -> bool) {
        self.pending.retain(|m| keep(m));
    }

    /// The next message, or None when none came within `timeout`. After an error the connection is
    /// of no further use.
    pub fn recv(&mut self, timeout: Duration) -> R<Option<Message>> {
        match self.pending.pop_front() {
            Some(m) => Ok(Some(m)),
            None => self.read_message(Instant::now() + timeout),
        }
    }

    fn read_message(&mut self, deadline: Instant) -> R<Option<Message>> {
        loop {
            if let Some(len) = frame_len(&self.rx)?
                && self.rx.len() >= len
            {
                let msg = Message::decode(&self.rx[..len]);
                self.rx.drain(..len);
                self.rx.shrink_to(RX_KEEP);
                // A message this module cannot read does not disturb the ones after it.
                match msg {
                    Ok(m) => return Ok(Some(m)),
                    Err(_) => continue,
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream.set_read_timeout(Some(left))?;
            let mut chunk = [0; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("the bus closed the connection".into()),
                Ok(n) => self.rx.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_of(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode(&mut out, value).unwrap();
        out
    }

    fn decode_all(sig: &str, bytes: &[u8]) -> R<Vec<Value>> {
        let mut d = Decoder { buf: bytes, pos: 0 };
        let out = d.values(sig)?;
        if d.pos == bytes.len() { Ok(out) } else { Err("bytes left over".into()) }
    }

    fn round_trip(value: Value) {
        assert_eq!(decode_all(&value.signature(), &bytes_of(&value)).unwrap(), [value]);
    }

    fn s(text: &str) -> Value {
        Value::Str(text.into())
    }

    /// A `GetLayout` return: `(u(ia{sv}av))`.
    fn layout_body() -> Vec<Value> {
        let child = Value::Struct(vec![Value::I32(2), Value::dict([("label", s("Quit"))]), Value::Array("v".into(), vec![])]);
        let root = Value::Struct(vec![Value::I32(0), Value::dict([("children-display", s("submenu"))]), Value::Array("v".into(), vec![Value::variant(child)])]);
        vec![Value::U32(3), root]
    }

    fn layout_return() -> Message {
        let call = Message { serial: 7, sender: Some(":1.5".into()), ..Message::call("a.B", "/MenuBar", "a.B", "GetLayout", vec![]) };
        call.reply(layout_body())
    }

    /// [`layout_return`] with serial 9, as GLib's `g_dbus_message_to_blob` writes it.
    const GLIB_LAYOUT: &str = "6c02010170000000090000003000000006017300040000003a312e3500000000080167000b752869617b73767d6176290000000000000000050175000700000003000000000000000000000024000000100000006368696c6472656e2d646973706c617900017300070000007375626d656e7500380000000a2869617b73767d61762900000000000200000019000000050000006c6162656c0001730000000004000000517569740000000000000000";

    fn unhex(hex: &str) -> Vec<u8> {
        hex.as_bytes().chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap()).collect()
    }

    #[test]
    fn wire_format_matches_glib() {
        let glib = unhex(GLIB_LAYOUT);
        assert_eq!(frame_len(&glib).unwrap(), Some(glib.len()));
        assert_eq!(Message::decode(&glib).unwrap(), Message { serial: 9, ..layout_return() });
        // GLib orders the header fields differently, so only the bodies compare byte for byte.
        let ours = layout_return().encode(9).unwrap();
        let body = u32::from_le_bytes(ours[4..8].try_into().unwrap()) as usize;
        assert_eq!(ours[ours.len() - body..], glib[glib.len() - body..]);
    }

    #[test]
    fn values_round_trip() {
        round_trip(Value::Byte(7));
        round_trip(Value::Bool(true));
        round_trip(Value::I16(-2));
        round_trip(Value::U16(2));
        round_trip(Value::I32(-3));
        round_trip(Value::U32(3));
        round_trip(Value::I64(-4));
        round_trip(Value::U64(4));
        round_trip(Value::F64(0.5));
        round_trip(s("héllo"));
        round_trip(Value::Path("/MenuBar".into()));
        round_trip(Value::Signature("a{sv}".into()));
        round_trip(Value::Bytes(vec![1, 2, 3]));
        round_trip(Value::strings(["a", "", "long enough to pad"]));
        round_trip(Value::dict([("one", Value::I32(1)), ("two", Value::strings(["x"]))]));
        round_trip(Value::Array("(iiay)".into(), vec![Value::Struct(vec![Value::I32(1), Value::I32(1), Value::Bytes(vec![255; 5])]); 2]));
        round_trip(Value::Array("(ia{sv})".into(), vec![Value::Struct(vec![Value::I32(4), Value::dict([("enabled", Value::Bool(false))])])]));
        round_trip(Value::Struct(vec![Value::Byte(1), Value::Struct(vec![Value::Byte(2), Value::U64(3)])]));
        round_trip(Value::variant(Value::variant(Value::I32(1))));
    }

    #[test]
    fn containers_align_to_eight_even_when_empty() {
        assert_eq!(bytes_of(&Value::dict([])), [0; 8]);
        assert_eq!(bytes_of(&Value::Array("v".into(), vec![])), [0; 4]);
        // The array's length leaves out the padding in front of its first element.
        let one = bytes_of(&Value::Array("(y)".into(), vec![Value::Struct(vec![Value::Byte(9)])]));
        assert_eq!(one, [1, 0, 0, 0, 0, 0, 0, 0, 9]);
    }

    #[test]
    fn a_u64_aligns_to_eight_as_in_an_activated_signal() {
        let time = 0x0102_0304_0506_0708;
        let bytes = bytes_of(&Value::Struct(vec![s("ab"), Value::U64(time)]));
        // Length, "ab" and its terminator are 7 bytes; one byte of padding follows.
        assert_eq!(bytes[..8], [2, 0, 0, 0, b'a', b'b', 0, 0]);
        assert_eq!(bytes[8..], time.to_le_bytes());

        let session = Value::path("/org/freedesktop/portal/desktop/session/1_23/t").unwrap();
        let activated = Message::signal("/x", "a.B", "Activated", vec![session, s("pause"), Value::U64(u64::MAX), Value::dict([])]);
        assert_eq!(Message::decode(&activated.encode(5).unwrap()).unwrap().body, activated.body);
        assert!(decode_all("yt", &[1, 0, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]).is_err(), "padding is not zero");
    }

    #[test]
    fn named_dictionaries_round_trip_and_are_looked_up() {
        let entry = |id: &str, trigger: &str| Value::Struct(vec![s(id), Value::dict([("description", s("D")), ("preferred_trigger", s(trigger))])]);
        let list = Value::Array("(sa{sv})".into(), vec![entry("pause", "CTRL+ALT+p"), entry("playlist:Night mix", "")]);
        assert_eq!(list.signature(), "a(sa{sv})");
        round_trip(list.clone());
        round_trip(Value::Array("(sa{sv})".into(), vec![]));

        let options = &list.items()[0].items()[1];
        assert_eq!(options.get("preferred_trigger"), Some(&s("CTRL+ALT+p")));
        assert_eq!(options.get("nope"), None);
        assert_eq!(s("x").get("x"), None);
    }

    #[test]
    fn sender_names_become_path_elements() {
        assert_eq!(path_element(":1.23"), "1_23");
        assert_eq!(path_element("org.a.B"), "org_a_B");
        assert!(Value::path(&format!("/session/{}/t", path_element(":1.23"))).is_some());
        for bad in ["", "x", "/a/", "/session/:1.23/t"] {
            assert_eq!(Value::path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_call_no_longer_wanted_ends_before_its_timeout() {
        let (client, _bus) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let call = Message::call("a.B", "/x", "a.B", "Do", vec![]);
        assert_eq!(call.flags & NO_AUTO_START, NO_AUTO_START);
        assert_eq!(call.clone().starting_service().flags & NO_AUTO_START, 0);
        assert!(Connection::over(client).call_while(&call, Duration::from_secs(60), || false).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn messages_round_trip() {
        let call = Message::call("org.a.B", "/x", "org.a.B", "Do", vec![s("hi"), Value::I32(1)]);
        let signal = Message::signal("/x", "org.a.B", "Did", vec![]);
        let error = Message { serial: 3, sender: Some(":1.1".into()), ..call.clone() }.reply_error("org.a.Bad", "no");
        for msg in [call, signal, layout_return(), error] {
            let bytes = msg.encode(5).unwrap();
            assert_eq!(frame_len(&bytes).unwrap(), Some(bytes.len()));
            assert_eq!(Message::decode(&bytes).unwrap(), Message { serial: 5, ..msg });
        }
    }

    #[test]
    fn replies_go_to_the_caller_only_when_wanted() {
        let call = Message { serial: 3, sender: Some(":1.1".into()), ..Message::call("a.B", "/x", "a.B", "Do", vec![]) };
        assert!(call.wants_reply());
        assert!(!call.clone().without_reply().wants_reply());
        assert!(!Message::signal("/x", "a.B", "Did", vec![]).wants_reply());
        let reply = call.reply(vec![]);
        assert_eq!((reply.reply_serial, reply.destination.as_deref()), (3, Some(":1.1")));
    }

    #[test]
    fn every_truncation_and_corruption_is_an_error_not_a_panic() {
        let good = layout_return().encode(9).unwrap();
        for len in 0..good.len() {
            assert!(Message::decode(&good[..len]).is_err(), "{len}");
        }
        for at in 0..good.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                let _ = frame_len(&bad);
                let _ = Message::decode(&bad);
            }
        }
    }

    #[test]
    fn malformed_values_are_rejected() {
        for (sig, bytes) in [
            ("b", vec![2, 0, 0, 0]),
            ("s", vec![1, 0, 0, 0, b'a', 1]),          // no terminator
            ("s", vec![2, 0, 0, 0, b'a', 0, 0]),       // NUL inside
            ("s", vec![1, 0, 0, 0, 0xff, 0]),          // not UTF-8
            ("s", vec![255, 255, 255, 255, 0]),        // longer than the message
            ("o", vec![1, 0, 0, 0, b'x', 0]),          // not a path
            ("yi", vec![1, 0, 9, 0, 1, 0, 0, 0]),      // padding is not zero
            ("ai", vec![3, 0, 0, 0, 0, 0, 0]),         // not a whole number of elements
            ("v", vec![0, 0]),                         // empty variant
            ("v", vec![2, b'y', b'y', 0, 1, 1]),       // two values in one variant
            ("()", vec![]),
            ("(i", vec![0; 8]),
            ("a", vec![0; 4]),
            ("a{vs}", vec![0; 8]),
            ("{sv}", vec![0; 8]),
            ("h", vec![0; 4]),
        ] {
            assert!(decode_all(sig, &bytes).is_err(), "{sig} {bytes:?}");
        }
    }

    #[test]
    fn nesting_is_capped() {
        let nest = |n: usize| (0..n).fold(Value::Byte(1), |v, _| Value::variant(v));
        assert!(decode_all("v", &bytes_of(&nest(MAX_DEPTH))).is_ok());
        assert!(decode_all("v", &bytes_of(&nest(MAX_DEPTH + 1))).is_err());
        assert!(type_len("a".repeat(255).as_bytes(), 0).is_err());
        assert!(type_len("(".repeat(255).as_bytes(), 0).is_err());
    }

    #[test]
    fn oversized_and_foreign_frames_are_rejected() {
        let mut header = [0; HEADER_LEN];
        header[0] = b'l';
        header[1] = 1;
        header[3] = 1;
        assert_eq!(frame_len(&header).unwrap(), Some(HEADER_LEN));
        assert_eq!(frame_len(&header[..15]).unwrap(), None);
        for at in [4, 12] {
            let mut big = header;
            big[at..at + 4].copy_from_slice(&(MAX_MESSAGE as u32).to_le_bytes());
            assert!(frame_len(&big).is_err());
            big[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(frame_len(&big).is_err());
        }
        assert!(frame_len(&[b'B'; HEADER_LEN]).is_err());
        assert!(Message::signal("/x", "a.B", "Did", vec![Value::Bytes(vec![0; MAX_MESSAGE])]).encode(1).is_err());
        assert!(Message::signal("/x", "a.B", "Did", vec![s("a\0b")]).encode(1).is_err());
    }

    #[test]
    fn session_bus_addresses_are_parsed() {
        let path = |p: &str| Address::Path(p.into());
        assert_eq!(parse_addresses("unix:path=/run/user/1000/bus"), [path("/run/user/1000/bus")]);
        assert_eq!(parse_addresses("unix:path=/tmp/a%20b%2cc,guid=00ff"), [path("/tmp/a b,c")]);
        assert_eq!(parse_addresses("unix:guid=1,abstract=/tmp/dbus-x"), [Address::Abstract(b"/tmp/dbus-x".to_vec())]);
        assert_eq!(parse_addresses("tcp:host=localhost,port=1;unix:path=/a;;unix:path=/b;"), [path("/a"), path("/b")]);
        for bad in ["", "unix:", "unix:path=", "unix:path", "unix:path=/a%2", "unix:path=/a%zz", "unix:path=/a%00b", "unix:path=/a,abstract=b", "unix:tmpdir=/tmp", "path=/a", "launchd:env=X"] {
            assert!(parse_addresses(bad).is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn login_sends_the_hex_uid_and_begins() {
        let (mut client, mut bus) = UnixStream::pair().unwrap();
        bus.write_all(b"OK 1234deadbeef\r\n").unwrap();
        login(&mut client).unwrap();
        drop(client);
        let mut sent = String::new();
        bus.read_to_string(&mut sent).unwrap();
        // SAFETY: plain libc call that cannot fail.
        let uid = unsafe { getuid() }.to_string();
        let (auth, rest) = sent.strip_prefix("\0AUTH EXTERNAL ").unwrap().split_once("\r\n").unwrap();
        assert_eq!(unhex(auth), uid.as_bytes());
        assert_eq!(rest, "BEGIN\r\n");

        let (mut client, mut bus) = UnixStream::pair().unwrap();
        bus.write_all(b"REJECTED EXTERNAL\r\n").unwrap();
        assert!(login(&mut client).is_err());
    }

    #[test]
    fn a_call_keeps_other_messages_for_later_and_reports_errors() {
        let (client, bus) = UnixStream::pair().unwrap();
        let (mut client, mut bus) = (Connection::over(client), Connection::over(bus));
        let call = Message::call("a.B", "/x", "a.B", "Do", vec![]);
        let signal = Message::signal("/x", "a.B", "Did", vec![Value::I32(1)]);
        // Serials count from 1, so these answer the client's first two calls.
        bus.send(&signal).unwrap();
        bus.send(&Message { serial: 1, ..call.clone() }.reply(vec![s("done")])).unwrap();
        bus.send(&Message { serial: 2, ..call.clone() }.reply_error("a.Bad", "no")).unwrap();
        assert_eq!(client.call(&call, IO_TIMEOUT).unwrap(), [s("done")]);
        assert_eq!(client.call(&call, IO_TIMEOUT).unwrap_err().to_string(), "a.Bad: no");
        assert_eq!(client.recv(Duration::ZERO).unwrap().unwrap().body, signal.body);
        assert_eq!(client.recv(Duration::from_millis(1)).unwrap(), None);
        assert!(client.call(&call, Duration::from_millis(1)).is_err());
        drop(bus);
        assert!(client.recv(IO_TIMEOUT).is_err());
    }

    #[test]
    fn split_and_unreadable_messages_do_not_break_the_stream() {
        let (client, mut bus) = UnixStream::pair().unwrap();
        let mut client = Connection::over(client);
        let signal = Message::signal("/x", "a.B", "Did", vec![s("hello")]);
        let bytes = signal.encode(1).unwrap();
        bus.write_all(&bytes[..20]).unwrap();
        assert_eq!(client.recv(Duration::from_millis(1)).unwrap(), None);
        bus.write_all(&bytes[20..]).unwrap();
        assert_eq!(client.recv(IO_TIMEOUT).unwrap().unwrap().body, signal.body);

        let mut unknown = bytes.clone();
        unknown[1] = 9;
        bus.write_all(&unknown).unwrap();
        bus.write_all(&bytes).unwrap();
        assert_eq!(client.recv(IO_TIMEOUT).unwrap().unwrap().body, signal.body);
    }

    #[test]
    fn glib_golden_bytes_match_u64_and_array_of_struct_alignment() {
        let encode_body = |vals: &[Value]| {
            let mut out = Vec::new();
            for v in vals {
                encode(&mut out, v).unwrap();
            }
            out
        };
        // Verified against Gio.DBusMessage.to_blob() for GlobalShortcuts Activated (osta{sv})
        // and BindShortcuts (oa(sa{sv})sa{sv}) with 0 (mod-0 and mod-4), 1, and 2 entries.
        let cases: [(&str, Vec<Value>, &str); 5] = [
            (
                "osta{sv}",
                vec![Value::Path("/s/1".into()), s("pause"), Value::U64(0x0102_0304_0506_0708), Value::dict([])],
                "040000002f732f310000000005000000706175736500000008070605040302010000000000000000",
            ),
            (
                "oa(sa{sv})sa{sv}",
                vec![Value::Path("/s/1".into()), Value::Array("(sa{sv})".into(), vec![]), s(""), Value::dict([])],
                "040000002f732f31000000000000000000000000000000000000000000000000",
            ),
            (
                "oa(sa{sv})sa{sv}",
                vec![Value::Path("/a".into()), Value::Array("(sa{sv})".into(), vec![]), s("x"), Value::dict([])],
                "020000002f610000000000000000000001000000780000000000000000000000",
            ),
            (
                "oa(sa{sv})sa{sv}",
                vec![
                    Value::Path("/s/1".into()),
                    Value::Array("(sa{sv})".into(), vec![Value::Struct(vec![s("pause"), Value::dict([("description", s("Pause"))])])]),
                    s(""),
                    Value::dict([]),
                ],
                "040000002f732f31000000002e0000000500000070617573650000001e0000000b0000006465736372697074696f6e000173000005000000506175736500000000000000000000000000000000000000",
            ),
            (
                "oa(sa{sv})sa{sv}",
                vec![
                    Value::Path("/s/1".into()),
                    Value::Array(
                        "(sa{sv})".into(),
                        vec![
                            Value::Struct(vec![s("p"), Value::dict([("d", s("A"))])]),
                            Value::Struct(vec![s("m"), Value::dict([("d", s("B"))])]),
                        ],
                    ),
                    s(""),
                    Value::dict([]),
                ],
                "040000002f732f31000000004a00000001000000700000001200000000000000010000006400017300000000010000004100000000000000010000006d00000012000000000000000100000064000173000000000100000042000000000000000000000000000000",
            ),
        ];
        for (sig, vals, hex) in cases {
            let expected = unhex(hex);
            let actual = encode_body(&vals);
            assert_eq!(actual, expected, "encode mismatch for {sig}");
            assert_eq!(decode_all(sig, &expected).unwrap(), vals, "decode mismatch for {sig}");
        }
    }
}
