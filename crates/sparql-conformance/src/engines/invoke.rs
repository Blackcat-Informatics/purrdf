// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The process protocol: one JSON request on stdin, one JSON reply on stdout.

use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use purrdf_lex::json::{self, Value};

use super::{EngineError, sha256_file, text};

/// Every environment variable an engine's HTTP stack may read to choose a proxy.
/// The runner sets all of them to its endpoint, or removes all of them when a
/// request names none, so an inherited setting never routes a request elsewhere.
const PROXY_VARIABLES: [&str; 6] = [
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
];

/// How a request gets answered. The production implementation is [`Engine`]; a
/// grader test supplies a recorded reply instead.
pub trait Adapter {
    /// The stable engine name used in surfaces and file names.
    fn name(&self) -> &str;
    /// True when the engine declares the catalog profile.
    fn supports(&self, profile: &str) -> bool;
    /// True when the engine declares the operation (the case kind) it is asked
    /// to perform.
    fn performs(&self, operation: &str) -> bool;
    /// Send one request and return the reply.
    ///
    /// # Errors
    /// Returns host errors for process or pipe failures. The process adapter
    /// reports timeouts and exits without a JSON reply as engine outcomes.
    fn invoke(&self, request: &Value) -> Result<Reply, EngineError>;
}

/// One engine reply after the transport has checked the process outcome.
#[derive(Debug, Clone)]
pub struct Reply {
    /// The reply document.
    pub value: Value,
}

/// One acquired engine and the capabilities it declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engine {
    /// Stable name, such as `jena-6.2.0`.
    pub name: String,
    /// Human-readable engine and version.
    pub label: String,
    /// The executable that hosts the adapter.
    pub program: PathBuf,
    /// Arguments that select the adapter.
    pub args: Vec<String>,
    /// The file whose digest identifies the adapter that runs.
    pub adapter: PathBuf,
    /// The catalog profiles the engine declares it implements.
    pub profiles: Vec<String>,
    /// The case kinds the engine declares it can perform. A reply of
    /// `unsupported` to an operation listed here is a disagreement.
    pub operations: Vec<String>,
    /// Wall-clock limit for one request. Never zero: `timeout(1)` reads zero as
    /// no limit.
    pub timeout_seconds: NonZeroU64,
}

/// The engines acquired into one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engines {
    /// Every engine, in run order.
    pub engines: Vec<Engine>,
}

fn strings(value: &Value, name: &str) -> Result<Vec<String>, EngineError> {
    value
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| EngineError::Pins(format!("engine `{name}` is absent")))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| EngineError::Pins(format!("engine `{name}` holds a non-string")))
        })
        .collect()
}

impl Engine {
    pub(crate) fn to_json(&self) -> Value {
        Value::object([
            ("name", Value::from(self.name.as_str())),
            ("label", Value::from(self.label.as_str())),
            (
                "program",
                Value::from(self.program.to_string_lossy().as_ref()),
            ),
            ("args", Value::array(self.args.iter().map(String::as_str))),
            (
                "adapter",
                Value::from(self.adapter.to_string_lossy().as_ref()),
            ),
            (
                "profiles",
                Value::array(self.profiles.iter().map(String::as_str)),
            ),
            (
                "operations",
                Value::array(self.operations.iter().map(String::as_str)),
            ),
            ("timeoutSeconds", Value::from(self.timeout_seconds.get())),
        ])
    }

    /// The SHA-256 of the launch description: the program and every argument,
    /// each followed by a NUL, so the digest names exactly what `invoke` runs.
    #[must_use]
    pub fn launch_sha256(&self) -> String {
        let mut hasher = purrdf_hash::sha2::Sha256::new();
        for part in std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned())
        {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
        purrdf_hash::hex::encode(&hasher.finalize())
    }

    fn from_json(value: &Value) -> Result<Self, EngineError> {
        Ok(Self {
            name: text(value, "name")?,
            label: text(value, "label")?,
            program: PathBuf::from(text(value, "program")?),
            args: strings(value, "args")?,
            adapter: PathBuf::from(text(value, "adapter")?),
            profiles: strings(value, "profiles")?,
            operations: strings(value, "operations")?,
            timeout_seconds: value
                .get("timeoutSeconds")
                .and_then(Value::as_u64)
                .and_then(NonZeroU64::new)
                .ok_or_else(|| {
                    EngineError::Pins("engine `timeoutSeconds` is absent or zero".to_owned())
                })?,
        })
    }
}

impl Engines {
    /// The file name the acquisition writes inside its directory.
    pub const FILE: &'static str = "engines.json";

    /// Read the description an acquisition wrote.
    ///
    /// # Errors
    /// Refuses an unreadable or malformed description.
    pub fn load(directory: &Path) -> Result<Self, EngineError> {
        let path = directory.join(Self::FILE);
        let bytes = std::fs::read(&path)
            .map_err(|error| EngineError::io(format!("read {}", path.display()), error))?;
        let root = json::read_slice(&bytes, json::Limits::DEFAULT)
            .map_err(|error| EngineError::Pins(error.to_string()))?;
        let engines = root
            .get("engines")
            .and_then(Value::as_array)
            .ok_or_else(|| EngineError::Pins("`engines` is absent".to_owned()))?
            .iter()
            .map(Engine::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        if engines.is_empty() {
            return Err(EngineError::Pins("no engine is described".to_owned()));
        }
        Ok(Self { engines })
    }

    /// Refuse an arena whose adapters or launch descriptions are not the ones its
    /// acquisition recorded.
    ///
    /// # Errors
    /// Refuses a missing identity, an adapter or launch description with no
    /// recorded digest, and an adapter file or launch description whose digest
    /// differs from the recorded one.
    pub fn verify(&self, directory: &Path) -> Result<(), EngineError> {
        let path = directory.join("identity.json");
        let bytes = std::fs::read(&path)
            .map_err(|error| EngineError::io(format!("read {}", path.display()), error))?;
        let identity = json::read_slice(&bytes, json::Limits::DEFAULT)
            .map_err(|error| EngineError::Pins(error.to_string()))?;
        for engine in &self.engines {
            let recorded = identity
                .get("adapters")
                .and_then(|adapters| adapters.get(&engine.name))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    EngineError::Pins(format!("no adapter digest is recorded for {}", engine.name))
                })?;
            let actual = sha256_file(&engine.adapter)?;
            if actual != recorded {
                return Err(EngineError::Digest {
                    artifact: format!("the {} adapter", engine.name),
                    expected: recorded.to_owned(),
                    actual,
                });
            }
            let launch = identity
                .get("launches")
                .and_then(|launches| launches.get(&engine.name))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    EngineError::Pins(format!("no launch digest is recorded for {}", engine.name))
                })?;
            let actual = engine.launch_sha256();
            if actual != launch {
                return Err(EngineError::Digest {
                    artifact: format!("the {} launch description", engine.name),
                    expected: launch.to_owned(),
                    actual,
                });
            }
        }
        Ok(())
    }
}

impl Adapter for Engine {
    fn name(&self) -> &str {
        &self.name
    }

    fn supports(&self, profile: &str) -> bool {
        self.profiles.iter().any(|declared| declared == profile)
    }

    fn performs(&self, operation: &str) -> bool {
        self.operations.iter().any(|declared| declared == operation)
    }

    /// Run the adapter process under `timeout(1)`, so a hung engine is killed and
    /// recorded rather than waited for.
    fn invoke(&self, request: &Value) -> Result<Reply, EngineError> {
        self.invoke_with_output_limit(request, u64::MAX)
    }
}

/// Drain excess bytes too, so an oversized response cannot block the child.
fn capture(mut pipe: impl Read, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    pipe.by_ref().take(limit).read_to_end(&mut bytes)?;
    let excess = io::copy(&mut pipe, &mut io::sink())?;
    Ok((excess == 0).then_some(bytes))
}

impl Engine {
    /// Invoke the adapter with an 8 MiB ceiling on each output pipe.
    /// Exceeding either ceiling yields an engine failure before JSON decoding.
    ///
    /// # Errors
    /// Returns a host error for process, thread or pipe failures.
    pub fn invoke_bounded(&self, request: &Value) -> Result<Reply, EngineError> {
        self.invoke_with_output_limit(request, 8 << 20)
    }

    fn invoke_with_output_limit(&self, request: &Value, limit: u64) -> Result<Reply, EngineError> {
        let mut command = Command::new("timeout");
        command
            .arg("--kill-after=5")
            .arg(self.timeout_seconds.to_string())
            .arg(&self.program)
            .args(&self.args)
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match request.get("proxy").and_then(Value::as_str) {
            Some(proxy) => {
                let url = format!("http://{proxy}");
                command.envs(PROXY_VARIABLES.iter().map(|name| (name, url.as_str())));
            }
            None => {
                for name in PROXY_VARIABLES {
                    command.env_remove(name);
                }
            }
        }
        let mut child = command
            .spawn()
            .map_err(|error| EngineError::io(format!("start {}", self.name), error))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| protocol(self, "no stdin pipe"))?;
        let body = json::write_compact(request);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| protocol(self, "no stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| protocol(self, "no stderr pipe"))?;
        let pipes = std::thread::scope(|scope| {
            let sender = std::thread::Builder::new()
                .spawn_scoped(scope, move || stdin.write_all(body.as_bytes()))?;
            let errors =
                std::thread::Builder::new().spawn_scoped(scope, move || capture(stderr, limit))?;
            let response = capture(stdout, limit);
            let sent = sender
                .join()
                .map_err(|_| io::Error::other("adapter sender panicked"))?;
            let diagnostics = errors
                .join()
                .map_err(|_| io::Error::other("adapter reader panicked"))?;
            Ok((sent, response?, diagnostics?))
        });
        let status = child
            .wait()
            .map_err(|error| EngineError::io(format!("wait for {}", self.name), error))?;
        let (sent, response, diagnostics) = pipes.map_err(|error| {
            EngineError::io(format!("collect output from {}", self.name), error)
        })?;
        let (Some(stdout), Some(stderr)) = (response, diagnostics) else {
            return Ok(Reply {
                value: Value::object([
                    ("kind", Value::from("engine-failure")),
                    ("exception", Value::from("OutputLimitExceeded")),
                    (
                        "message",
                        Value::from(format!("adapter output exceeded {limit} bytes").as_str()),
                    ),
                ]),
            });
        };
        if matches!(status.code(), Some(124 | 137)) {
            return Ok(Reply {
                value: Value::object([
                    ("kind", Value::from("timeout")),
                    (
                        "message",
                        Value::from(
                            format!("no reply within {} seconds", self.timeout_seconds).as_str(),
                        ),
                    ),
                ]),
            });
        }
        exited(&self.name, sent, status.code(), &stdout, &stderr)
    }
}

fn exited(
    engine: &str,
    sent: io::Result<()>,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Reply, EngineError> {
    if let Err(error) = sent
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(EngineError::io(format!("send request to {engine}"), error));
    }
    let detail = match json::read_slice(stdout, json::Limits::DEFAULT) {
        // A nonzero exit can carry a structured refusal or crash.
        // Only a clean exit can deliver a result to a grader.
        Ok(value) => {
            let failure = matches!(
                value.get("kind").and_then(Value::as_str),
                Some("refusal" | "crash" | "syntax-rejection" | "unsupported" | "timeout")
            );
            if code == Some(0) || (code.is_some() && failure) {
                return Ok(Reply { value });
            }
            "process failed after a JSON reply".to_owned()
        }
        Err(error) => format!("no JSON reply ({error})"),
    };
    let diagnostics = String::from_utf8_lossy(stderr);
    let message = format!("exit {code:?}, {detail}; stderr: {}", tail(&diagnostics));
    Ok(Reply {
        value: Value::object([
            ("kind", Value::from("crash")),
            ("message", Value::from(message.as_str())),
        ]),
    })
}

fn protocol(engine: &Engine, detail: &str) -> EngineError {
    EngineError::Protocol {
        engine: engine.name.clone(),
        detail: detail.to_owned(),
    }
}

fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(600);
    let start = (start..=text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(text.len());
    text[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{EngineError, Value, capture, exited};
    use std::io::{self, ErrorKind};

    #[test]
    fn capture_drains_excess_without_grading_a_valid_json_prefix() {
        let reply = br#"{"kind":"refusal"}"#;
        let limit = reply.len() as u64;
        assert_eq!(
            capture(reply.as_slice(), limit).unwrap().as_deref(),
            Some(reply.as_slice())
        );
        let mut excess = reply.as_slice().to_vec();
        excess.extend_from_slice(b"   ");
        let mut pipe = io::Cursor::new(&excess);
        assert!(capture(&mut pipe, limit).unwrap().is_none());
        assert_eq!(pipe.position(), excess.len() as u64);
    }

    #[test]
    fn an_early_exit_is_graded_even_if_the_child_closed_stdin() {
        let reply = |sent, bytes: &[u8]| exited("peer", sent, Some(1), bytes, b"");
        for sent in [Ok(()), Err(ErrorKind::BrokenPipe.into())] {
            let value = reply(sent, b"").expect("collected exit").value;
            assert_eq!(value.get("kind").and_then(Value::as_str), Some("crash"));
        }
        let refusal = reply(Err(ErrorKind::BrokenPipe.into()), br#"{"kind":"refusal"}"#)
            .expect("parsed reply");
        assert_eq!(
            refusal.value.get("kind").and_then(Value::as_str),
            Some("refusal")
        );
        for (code, kind) in [(Some(0), "report"), (Some(1), "crash"), (None, "crash")] {
            let report = exited("peer", Ok(()), code, br#"{"kind":"report"}"#, b"")
                .expect("collected report");
            assert_eq!(report.value.get("kind").and_then(Value::as_str), Some(kind));
        }
        for bytes in [b"".as_slice(), br#"{"kind":"refusal"}"#] {
            assert!(matches!(
                reply(Err(ErrorKind::PermissionDenied.into()), bytes),
                Err(EngineError::Io { .. })
            ));
        }
    }
}
