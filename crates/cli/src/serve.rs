// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native loopback HTTP host for a pinned release behind an authenticating proxy.

mod export;
use purrdf::gts::v2::{
    self,
    sealing::{SealingInputs, SegmentInput},
    snapshot::HttpRead,
};
use purrdf_lex::allocation::{Shared, SharedAllocError, StorageError, string_with_reserve};
use purrdf_lex::json::record::{DecodeError, from_slice};
use purrdf_validate::site::{Policy, Release, Response};
use std::io::{self, IsTerminal, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{RwLock, mpsc};
use std::time::{Duration, Instant};

use crate::{CliError, cli::ServeArgs, source::read_snapshot_file};

const TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTIONS_PER_LISTENER: usize = 4;
const CONTROL_LIMIT: usize = 1 << 20;
type Active = Shared<RwLock<Shared<Release>>>;
type HostResult<T> = Result<T, HostError>;

#[derive(Debug)]
enum HostError {
    Configuration(&'static str),
    KeyLength(usize),
    Cause(Box<dyn thin_rust_error::NativeError>),
    Allocation(std::collections::TryReserveError),
    Shared(SharedAllocError),
}

thin_rust_error::variant_from!(HostError { Configuration(&'static str), Allocation(std::collections::TryReserveError), Shared(SharedAllocError) });
macro_rules! host_causes {
    ($($kind:ty),+ $(,)?) => {$(
        impl From<$kind> for HostError {
            fn from(error: $kind) -> Self {
                purrdf_lex::allocation::try_boxed(error).map_or_else(Self::Allocation, |cause|Self::Cause(cause))
            }
        }
    )+};
}
host_causes! {
    io::Error, DecodeError,
    purrdf_hash::hex::HexError, v2::sealing::InputError, purrdf::shapes::ShapesError, purrdf_validate::site::Refusal,
    v2::ReadError,v2::snapshot::ProjectionError,purrdf_core::RdfDiagnostic,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(message) => f.write_str(message),
            Self::KeyLength(n) => write!(
                f,
                "expected a {}-byte publisher key, received {n} bytes",
                purrdf::gts::cose::composite::PUBLIC_KEY_LENGTH
            ),
            Self::Cause(cause) => cause.fmt(f),
            Self::Allocation(cause) => cause.fmt(f),
            Self::Shared(cause) => cause.fmt(f),
        }
    }
}
purrdf_lex::error_source!(HostError => {
    Self::Cause(cause)=>cause.as_ref(),
    Self::Allocation(cause)=>cause,
    Self::Shared(cause)=>cause,
});
impl thin_rust_error::StructuredError for HostError {
    thin_rust_error::error_visit! {
        Configuration(message)=>"site-configuration"{"message"=>Text(message)},
        KeyLength(n)=>"site-publisher-key-length"{"observed"=>ByteCount(*n as u128),"expected"=>ByteCount(purrdf::gts::cose::composite::PUBLIC_KEY_LENGTH as u128)},
        Cause(cause)=>"site-host"{"cause"=>Cause(cause.as_ref())},
        Allocation(cause)=>"site-host-allocation"{"cause"=>Cause(cause)},
        Shared(cause)=>"site-host-shared-allocation"{"cause"=>Cause(cause)},
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Channel {
    grant: String,
    socket: String,
}
purrdf_lex::json_record!(impl FromJson for Channel as "private site listener" {
    "grant"=>grant:required,"socket"=>socket:required,
});

struct Config {
    policy: Policy,
    public_key: String,
    segment_id: Option<String>,
    shapes: String,
    channels: Vec<Channel>,
    exports: Vec<export::Export>,
    max_body: usize,
}
purrdf_lex::json_record!(impl FromJson for Config as "site host" {
    "policy"=>policy:required,"public_key"=>public_key:required,"segment_id"=>segment_id:optional,
    "exports"=>exports:defaulted,"shapes"=>shapes:required,"channels"=>channels:required,"max_body"=>max_body:required,
});

impl Config {
    fn read(args: &ServeArgs) -> HostResult<Self> {
        if args.archive == "-" || args.policy == "-" {
            return Err("standard input is reserved for site control".into());
        }
        let bytes = read_snapshot_file(&args.policy, CONTROL_LIMIT)?;
        let config: Self = from_slice(&bytes)?;
        if config.max_body == 0 || config.policy.max_archive == 0 {
            return Err("site limits must be positive".into());
        }
        for (i, ch) in config.channels.iter().enumerate() {
            if ch.grant == "public"
                || ch.grant == "disabled"
                || config.channels[..i]
                    .iter()
                    .any(|prev| prev.grant == ch.grant || prev.socket == ch.socket)
            {
                return Err("invalid private listener".into());
            }
        }
        if config.policy.mounts.iter().any(|m| {
            m.authority.is_some()
                && m.request != "public"
                && !config.channels.iter().any(|ch| ch.grant == m.request)
        }) {
            return Err("no protected listener for enabled site role".into());
        }
        Ok(config)
    }

    fn keys(&self, key: &[u8; 32]) -> HostResult<Option<SealingInputs>> {
        let Some(id) = &self.segment_id else {
            return Ok(None);
        };
        let id = purrdf_hash::hex::decode_32_canonical(id).ok_or("invalid segment identifier")?;
        Ok(Some(SealingInputs::new(&[SegmentInput { id, key }], &[])?))
    }

    fn admit(
        &self,
        args: &ServeArgs,
        keys: Option<&SealingInputs>,
        limits: v2::ReadLimits,
    ) -> HostResult<Release> {
        let public = purrdf_hash::hex::decode_canonical(&self.public_key)?;
        let publisher = v2::HeldKey::composite(
            public
                .as_slice()
                .try_into()
                .map_err(|_| HostError::KeyLength(public.len()))?,
        );
        let shapes = purrdf::shapes::engine::parse_shapes(&self.shapes, None)?;
        let bytes = read_snapshot_file(
            &args.archive,
            self.policy
                .max_archive
                .min(limits.first_generation.encoded_input_bytes),
        )?;
        let mut release = Release::admit(&bytes, &self.policy, &shapes, publisher, keys, limits)?;
        for export in &self.exports {
            release = export.publish(release, limits)?;
        }
        Ok(release)
    }
}

pub(crate) fn run(
    args: &ServeArgs,
    budget: purrdf::gts::reader::GtsReadLimits,
) -> Result<(), CliError> {
    let mut limits = purrdf::gts::authenticated_gts_read_limits_v1(budget);
    limits.work.labelling_units = budget.work as u64;
    limits.work.cryptographic_units = budget.work as u64;
    listen(args, limits).map_err(|error| {
        let storage = match &error {
            HostError::Cause(cause) => {
                let cause: &dyn std::error::Error = cause.as_ref();
                cause
                    .downcast_ref::<DecodeError>()
                    .and_then(DecodeError::storage_error)
                    .or_else(|| {
                        cause
                            .downcast_ref::<purrdf_core::RdfDiagnostic>()
                            .and_then(purrdf_core::RdfDiagnostic::storage_error)
                    })
            }
            HostError::Allocation(_) | HostError::Shared(_) => Some(StorageError::AllocationFailed),
            _ => None,
        };
        CliError::Diagnostic(purrdf_validate::native_error::diagnostic(
            "site-host",
            error,
            storage,
        ))
    })
}

fn listen(args: &ServeArgs, limits: v2::ReadLimits) -> HostResult<()> {
    let config = Config::read(args)?;
    let keyed = config.segment_id.is_some();
    let load = move |config: &Config, args: &ServeArgs, key: &[u8; 32]| {
        config
            .keys(key)
            .and_then(|keys| config.admit(args, keys.as_ref(), limits))
    };
    let read_key = move || -> HostResult<_> {
        let mut key = purrdf_hash::SecretArray::new([0; 32]);
        if keyed {
            if io::stdin().is_terminal() {
                return Err("provide the segment key over a protected binary pipe".into());
            }
            io::stdin().read_exact(&mut key[..])?;
        }
        Ok(key)
    };
    let initial = Shared::try_new(load(&config, args, &*read_key()?)?)?;
    let active = Shared::try_new(RwLock::new(initial))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))?;
    let addr = listener.local_addr()?;
    let max_body = config.max_body;
    #[cfg(not(unix))]
    if !config.channels.is_empty() {
        return Err("private site channels require Unix sockets".into());
    }
    #[cfg(unix)]
    let channels = bind_private(&config.channels)?;
    let reload = active.clone();
    let args = ServeArgs {
        archive: string_with_reserve(&args.archive, String::try_reserve_exact)?,
        policy: string_with_reserve(&args.policy, String::try_reserve_exact)?,
        port: args.port,
    };
    std::thread::Builder::new()
        .name("site-control".into())
        .spawn(move || {
            let mut command = [0];
            loop {
                match io::stdin().read(&mut command) {
                    Ok(0) => return,
                    Ok(_) if command == *b"r" => {
                        let attempt = (|| -> HostResult<()> {
                            let key = read_key()?;
                            let candidate = Config::read(&args)?;
                            if candidate.channels != config.channels
                                || candidate.segment_id.is_some() != keyed
                                || candidate.max_body != max_body
                            {
                                return Err("listener or key changes require restart".into());
                            }
                            let next = Shared::try_new(load(&candidate, &args, &key)?)?;
                            // Retire the old table outside the write lock.
                            let old = {
                                let mut current =
                                    reload.write().map_err(|_| "site table poisoned")?;
                                std::mem::replace(&mut *current, next)
                            };
                            drop(old);
                            Ok(())
                        })();
                        match attempt {
                            Ok(()) => eprintln!("site release active"),
                            Err(err) => eprintln!("site release rejected: {err}"),
                        }
                    }
                    Ok(_) => eprintln!("unsupported site control byte"),
                    Err(e) => {
                        eprintln!("site control failed: {e}");
                        return;
                    }
                }
            }
        })?;
    let (failed, failures) = mpsc::channel();
    #[cfg(unix)]
    for (grant, socket) in channels {
        use std::os::unix::net::UnixStream;
        let private = active.clone();
        workers(&failed, move || {
            let (client, _) = socket.accept()?;
            let mut stream = Connection::new(
                client,
                UnixStream::set_read_timeout,
                UnixStream::set_write_timeout,
            );
            if let Err(err) = handle(&mut stream, &private, &grant, None, max_body) {
                eprintln!("private site request failed: {err}");
            }
            Ok(())
        })?;
    }
    workers(&failed, move || {
        let (client, _) = listener.accept()?;
        let mut stream = Connection::new(
            client,
            TcpStream::set_read_timeout,
            TcpStream::set_write_timeout,
        );
        if let Err(err) = handle(&mut stream, &active, "public", Some(addr.port()), max_body) {
            eprintln!("site request failed: {err}");
        }
        Ok(())
    })?;
    drop(failed);
    eprintln!("site listener {addr}");
    Err(failures.recv().map_err(|_| "site workers stopped")?.into())
}

// Each worker accepts one connection at a time on its own grant's listener.
// Leave excess connections in the kernel backlog. A listener failure reaches
// the main thread so the service cannot silently lose a grant.
fn workers(
    failed: &mpsc::Sender<io::Error>,
    serve: impl Fn() -> io::Result<()> + Send + Sync + 'static,
) -> HostResult<()> {
    let serve = Shared::try_new(serve)?;
    for _ in 0..CONNECTIONS_PER_LISTENER {
        let serve = serve.clone();
        let failed = failed.clone();
        std::thread::Builder::new()
            .name("site-request".into())
            .spawn(move || {
                loop {
                    match serve() {
                        Ok(()) => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                            ) => {}
                        Err(err) => {
                            if let Err(unsent) = failed.send(err) {
                                eprintln!("site listener failed: {}", unsent.0);
                            }
                            return;
                        }
                    }
                }
            })?;
    }
    Ok(())
}

#[cfg(unix)]
fn bind_private(
    channels: &[Channel],
) -> HostResult<Vec<(String, std::os::unix::net::UnixListener)>> {
    use std::os::unix::{fs::PermissionsExt as _, net::UnixListener};
    let mut sockets = Vec::new();
    sockets.try_reserve_exact(channels.len())?;
    for channel in channels {
        let path = std::path::Path::new(&channel.socket);
        let dir = path
            .parent()
            .ok_or("missing private socket directory")?
            .symlink_metadata()?;
        if !path.is_absolute() || !dir.is_dir() || dir.permissions().mode() & 0o077 != 0 {
            return Err("use an absolute socket path inside an owner-only directory".into());
        }
        let grant = string_with_reserve(&channel.grant, String::try_reserve_exact)?;
        sockets.push((grant, UnixListener::bind(path)?));
    }
    Ok(sockets)
}

// Both socket types expose the same timeout setters as inherent methods.
// Recompute the remaining budget at each syscall, including partial writes
// made by write_all and buffered header flushes.
type SetTimeout<S> = fn(&S, Option<Duration>) -> io::Result<()>;

struct Connection<S> {
    socket: S,
    started: Instant,
    read_timeout: SetTimeout<S>,
    write_timeout: SetTimeout<S>,
}

impl<S> Connection<S> {
    fn new(socket: S, read_timeout: SetTimeout<S>, write_timeout: SetTimeout<S>) -> Self {
        Self {
            socket,
            started: Instant::now(),
            read_timeout,
            write_timeout,
        }
    }

    fn limit(&self, set: SetTimeout<S>) -> io::Result<()> {
        let remaining = TIMEOUT.saturating_sub(self.started.elapsed());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        set(&self.socket, Some(remaining))
    }
}

impl<S: Read> Read for Connection<S> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.limit(self.read_timeout)?;
        self.socket.read(bytes)
    }
}

impl<S: Write> Write for Connection<S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.limit(self.write_timeout)?;
        self.socket.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

struct Request<'a> {
    host: &'a str,
    target: &'a str,
    read: HttpRead<'a>,
    none_match: Option<&'a str>,
}

fn request(bytes: &[u8], port: Option<u16>) -> Option<Request<'_>> {
    let mut fields = str::from_utf8(bytes)
        .ok()?
        .strip_suffix("\r\n\r\n")?
        .split("\r\n");
    let (method, target) = fields.next()?.strip_suffix(" HTTP/1.1")?.split_once(' ')?;
    if !matches!(method, "GET" | "HEAD") || !target.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let mut read = HttpRead {
        head: method == "HEAD",
        ..HttpRead::default()
    };
    let mut host = None;
    let mut none_match = None;
    for field in fields {
        let (name, value) = field.split_once(':')?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !value
                .bytes()
                .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'))
        {
            return None;
        }
        let slot = if name.eq_ignore_ascii_case("host") {
            &mut host
        } else if name.eq_ignore_ascii_case("range") {
            &mut read.range
        } else if name.eq_ignore_ascii_case("if-match") {
            &mut read.if_match
        } else if name.eq_ignore_ascii_case("if-range") {
            &mut read.if_range
        } else if name.eq_ignore_ascii_case("if-none-match") {
            &mut none_match
        } else if [
            "transfer-encoding",
            "content-length",
            "expect",
            "upgrade",
            "service-worker",
        ]
        .iter()
        .any(|field| name.eq_ignore_ascii_case(field))
        {
            return None;
        } else {
            continue;
        };
        if slot.replace(value.trim_ascii()).is_some() {
            return None;
        }
    }
    let mut host = host?;
    if let Some((name, number)) = host.rsplit_once(':') {
        let value = purrdf_lex::integer_text::parse_u128(number.as_bytes(), 10).ok()?;
        if (number.len() > 1 && number.starts_with('0')) || value != u128::from(port?) {
            return None;
        }
        host = name;
    }
    Some(Request {
        host,
        target,
        read,
        none_match,
    })
}

fn handle(
    stream: &mut (impl Read + Write),
    active: &Active,
    grant: &str,
    port: Option<u16>,
    max_body: usize,
) -> io::Result<()> {
    let mut header = [0; 16384];
    let mut used = 0;
    while !header[..used].ends_with(b"\r\n\r\n") {
        if used == header.len() {
            return stream.write_all(DENIED);
        }
        let n = stream.read(&mut header[used..])?;
        if n == 0 {
            return Ok(());
        }
        used += n;
    }
    let Some(request) = request(&header[..used], port) else {
        return stream.write_all(DENIED);
    };
    let table = active.read().map_err(|_| io::ErrorKind::Other)?.clone();
    let Some(response) = table.plan(
        request.host,
        request.target,
        grant,
        request.read,
        request.none_match,
        max_body,
    ) else {
        return stream.write_all(DENIED);
    };
    reply(stream, response)
}

const DENIED:&[u8]=b"HTTP/1.1 404 Not Found\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn reply(stream: &mut impl Write, response: Response<'_>) -> io::Result<()> {
    let workers = if response.static_only {
        "'none'"
    } else {
        "'self'"
    };
    let scripts = if response.static_only {
        "'none'"
    } else {
        "'self' 'wasm-unsafe-eval'"
    };
    let r = response.reply;
    let headers = |out: &mut dyn Write| -> io::Result<()> {
        write!(
            out,
            "HTTP/1.1 {} \r\nConnection: close\r\nCache-Control: private, no-store\r\nAccept-Ranges: bytes\r\nContent-Type: {}\r\nX-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; script-src {scripts}; object-src 'none'; worker-src {workers}; frame-ancestors 'none'; base-uri 'none'; form-action 'self'\r\n",
            r.status, response.media
        )?;
        if r.status != 304 {
            write!(out, "Content-Length: {}\r\n", r.length)?;
        }
        if let Some(etag) = r.etag {
            write!(out, "ETag: {etag}\r\n")?;
        }
        if let Some(range) = r.content_range {
            write!(out, "Content-Range: {range}\r\n")?;
        }
        out.write_all(b"\r\n")
    };
    // The media type can exceed the buffer. Nothing has reached the socket
    // on a short write into the slice, so stream those headers directly.
    let mut bytes = [0; 1024];
    let mut remaining = bytes.as_mut_slice();
    match headers(&mut remaining) {
        Ok(()) => {
            let unused = remaining.len();
            stream.write_all(&bytes[..bytes.len() - unused])?;
        }
        Err(error) if error.kind() == io::ErrorKind::WriteZero => headers(stream)?,
        Err(error) => return Err(error),
    }
    stream.write_all(r.body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mixed-case header has the same authority, port spelling and
    /// duplicate policy as its lowercase form.
    #[test]
    fn the_host_port_must_name_the_listener_exactly() {
        let parse = |header| request(header, Some(80)).map(|r| r.host);
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nhOsT: a.example:80\r\n\r\n"),
            Some("a.example")
        );
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nHost: a.example:080\r\n\r\n"),
            None
        );
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nHost: a.example:+80\r\n\r\n"),
            None
        );
        assert_eq!(parse(b"GET / HTTP/1.1\r\nHost: a.example:81\r\n\r\n"), None);
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nHost: a.example\r\nHOST: a.example\r\n\r\n"),
            None
        );
    }

    #[test]
    fn long_media_types_leave_one_complete_header_and_body() {
        use purrdf::gts::v2::snapshot::HttpReply;

        let media = format!("application/{}", "x".repeat(1024));
        let mut out = Vec::new();
        reply(
            &mut out,
            Response {
                static_only: true,
                media: &media,
                reply: HttpReply {
                    status: 200,
                    length: 2,
                    body: b"ok",
                    etag: None,
                    content_range: None,
                },
            },
        )
        .unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        assert_eq!(text.matches("HTTP/1.1").count(), 1);
        assert!(text.contains(&format!("Content-Type: {media}\r\n")));
        assert!(text.ends_with("Content-Length: 2\r\n\r\nok"));
    }

    #[test]
    fn a_response_cannot_renew_the_request_deadline() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut stream = Connection::new(
            socket,
            TcpStream::set_read_timeout,
            TcpStream::set_write_timeout,
        );
        peer.write_all(b"Q").unwrap();
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        stream.write_all(b"A").unwrap();
        stream.started -= TIMEOUT;
        assert_eq!(
            stream.write_all(b"B").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            stream.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(stream);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"A");
    }
}
