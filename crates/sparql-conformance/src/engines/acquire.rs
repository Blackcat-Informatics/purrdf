// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fetch the pinned engines by digest, authenticate them and install them into
//! one new directory.

use std::io::Read;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Command;

use purrdf_hash::hex;
use purrdf_hash::sha2::Sha256;
use purrdf_lex::json::{self, Value};

use super::pins::{Archive, Pins};
use super::{Engine, EngineError, Engines};

/// The shims the engines are driven through, relative to the pin directory.
const PYTHON_SHIM: &str = "shims/pyshacl_adapter.py";
const JAVA_SHIM: &str = "shims/JenaAdapter.java";

/// The wall-clock limit for one engine request.
const REQUEST_TIMEOUT_SECONDS: NonZeroU64 = NonZeroU64::MIN.saturating_add(119);

/// The SHA-256 of a file, streamed.
///
/// # Errors
/// Returns the read failure with the path.
pub fn sha256_file(path: &Path) -> Result<String, EngineError> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| EngineError::io(format!("open {}", path.display()), error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| EngineError::io(format!("read {}", path.display()), error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(&hasher.finalize()))
}

fn tool_failure(program: &str, detail: String) -> EngineError {
    EngineError::Tool {
        program: PathBuf::from(program),
        detail,
    }
}

/// Run a host tool to completion, returning its stdout and refusing a failure
/// with the tool's own output.
fn run(program: &str, arguments: &[&str]) -> Result<String, EngineError> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| {
            EngineError::io(
                format!("start `{program}`; the lane needs it installed"),
                error,
            )
        })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(tool_failure(
            program,
            format!(
                "exited {:?}: {}{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        ))
    }
}

fn path_text(path: &Path) -> Result<&str, EngineError> {
    path.to_str()
        .ok_or_else(|| EngineError::Pins(format!("{} is not UTF-8", path.display())))
}

fn mkdir(path: &Path) -> Result<(), EngineError> {
    std::fs::create_dir(path)
        .map_err(|error| EngineError::io(format!("create {}", path.display()), error))
}

/// Fetch `url` to `destination` and refuse it unless it has the pinned digest.
fn fetch(url: &str, destination: &Path, sha256: &str) -> Result<(), EngineError> {
    let target = path_text(destination)?;
    run(
        "curl",
        &[
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
            target,
            url,
        ],
    )?;
    let actual = sha256_file(destination)?;
    if actual == sha256 {
        Ok(())
    } else {
        Err(EngineError::Digest {
            artifact: url.to_owned(),
            expected: sha256.to_owned(),
            actual,
        })
    }
}

fn extract(archive: &Archive, directory: &Path) -> Result<PathBuf, EngineError> {
    let file = directory.join(&archive.archive);
    run(
        "tar",
        &["-xzf", path_text(&file)?, "-C", path_text(directory)?],
    )?;
    let extracted = directory.join(&archive.directory);
    if extracted.is_dir() {
        Ok(extracted)
    } else {
        Err(EngineError::Pins(format!(
            "{} did not extract to {}",
            archive.archive, archive.directory
        )))
    }
}

fn digest_text(path: &Path) -> Result<Value, EngineError> {
    Ok(Value::from(sha256_file(path)?.as_str()))
}

/// Run `build` in a staging directory beside `destination` and publish it as
/// `destination` only when `build` succeeds, so a failed acquisition leaves no
/// arena behind and a later one is not refused for an incomplete one.
///
/// # Errors
/// Refuses an existing destination or staging directory, and returns `build`'s
/// failure after removing the staging directory.
fn publish<T>(
    destination: &Path,
    build: impl FnOnce(&Path) -> Result<T, EngineError>,
) -> Result<T, EngineError> {
    let name = destination
        .file_name()
        .ok_or_else(|| EngineError::Pins(format!("{} has no name", destination.display())))?;
    let mut staging_name = std::ffi::OsString::from(".");
    staging_name.push(name);
    staging_name.push(".staging");
    let staging = destination.with_file_name(staging_name);
    if destination.exists() {
        return Err(EngineError::io(
            format!("create {}", destination.display()),
            std::io::ErrorKind::AlreadyExists.into(),
        ));
    }
    mkdir(&staging)?;
    let built = build(&staging).and_then(|built| {
        std::fs::rename(&staging, destination).map_err(|error| {
            EngineError::io(
                format!("publish {} as {}", staging.display(), destination.display()),
                error,
            )
        })?;
        Ok(built)
    });
    match built {
        Ok(value) => Ok(value),
        Err(error) => match std::fs::remove_dir_all(&staging) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(EngineError::io(
                format!(
                    "remove {} after a failed acquisition ({error})",
                    staging.display()
                ),
                cleanup,
            )),
        },
    }
}

/// Acquire every pinned engine into the new directory `destination`.
///
/// The engines are built in a staging directory beside `destination` and the
/// directory is published only when acquisition and both identity files are
/// complete. The directory receives each archive, its verified extraction, a Python
/// environment installed from the hash lock, the compiled Java shim, an
/// `identity.json` recording the digests of what was fetched and of the adapters that run, and the
/// `engines.json` description a run reads. `pin_directory` holds `pins.json`, the
/// lock and the shims.
///
/// # Errors
/// Refuses an existing destination, an absent host tool (`curl`, `tar`, `gpg`,
/// `uv`, `timeout`), a pin whose artifact has another digest, a signature that
/// does not name the pinned signer, and any tool failure.
pub fn acquire(pin_directory: &Path, destination: &Path) -> Result<Engines, EngineError> {
    // The engine description holds absolute paths, so a run does not depend on
    // the directory it starts in.
    let absolute = |path: &Path| {
        std::path::absolute(path)
            .map_err(|error| EngineError::io(format!("resolve {}", path.display()), error))
    };
    let (pin_directory, destination) = (absolute(pin_directory)?, absolute(destination)?);
    let (pin_directory, destination) = (pin_directory.as_path(), destination.as_path());
    let preflight = preflight(pin_directory)?;
    publish(destination, |staging| {
        install(pin_directory, destination, staging, preflight)
    })
}

/// What the checks before any download produce.
struct Preflight {
    pins: Pins,
    pins_path: PathBuf,
    lock: PathBuf,
    lock_digest: String,
}

fn preflight(pin_directory: &Path) -> Result<Preflight, EngineError> {
    let pins_path = pin_directory.join("pins.json");
    let pins = Pins::parse(
        &std::fs::read(&pins_path)
            .map_err(|error| EngineError::io(format!("read {}", pins_path.display()), error))?,
    )?;
    if pins.platform != "linux-x86_64"
        || std::env::consts::OS != "linux"
        || std::env::consts::ARCH != "x86_64"
    {
        return Err(EngineError::Pins(
            "the pinned JDK is a linux-x86_64 artifact".to_owned(),
        ));
    }
    let lock = pin_directory.join(&pins.python.requirements);
    let lock_digest = sha256_file(&lock)?;
    if lock_digest != pins.python.requirements_sha256 {
        return Err(EngineError::Digest {
            artifact: pins.python.requirements.clone(),
            expected: pins.python.requirements_sha256,
            actual: lock_digest,
        });
    }
    for tool in ["curl", "tar", "gpg", "uv", "timeout"] {
        run(tool, &["--version"])?;
    }
    Ok(Preflight {
        pins,
        pins_path,
        lock,
        lock_digest,
    })
}

/// Fetch and install every engine under `staging`, describing each by the path it
/// has once `staging` is published as `destination`.
fn install(
    pin_directory: &Path,
    destination: &Path,
    staging: &Path,
    preflight: Preflight,
) -> Result<Engines, EngineError> {
    let Preflight {
        pins,
        pins_path,
        lock,
        lock_digest,
    } = preflight;
    // A path inside the staging directory as it will be named once published.
    let published = |path: &Path| {
        path.strip_prefix(staging).map_or_else(
            |_| path.to_path_buf(),
            |relative| destination.join(relative),
        )
    };
    let jena_dir = staging.join("jena");
    mkdir(&jena_dir)?;
    let jena = &pins.jena;

    // Jena: digest, signature and signer, then extraction.
    fetch(
        &jena.archive.url,
        &jena_dir.join(&jena.archive.archive),
        &jena.archive.sha256,
    )?;
    let signature = jena_dir.join("archive.asc");
    fetch(&jena.signature_url, &signature, &jena.signature_sha256)?;
    let keys = jena_dir.join("KEYS");
    fetch(&jena.keys_url, &keys, &jena.keys_sha256)?;
    let gnupg = jena_dir.join("gnupg");
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&gnupg)
            .map_err(|error| EngineError::io(format!("create {}", gnupg.display()), error))?;
    }
    let home = path_text(&gnupg)?;
    run(
        "gpg",
        &["--homedir", home, "--batch", "--import", path_text(&keys)?],
    )?;
    let verdict = run(
        "gpg",
        &[
            "--homedir",
            home,
            "--batch",
            "--status-fd=1",
            "--verify",
            path_text(&signature)?,
            path_text(&jena_dir.join(&jena.archive.archive))?,
        ],
    )?;
    if !verdict.contains(&format!("[GNUPG:] VALIDSIG {} ", jena.signer)) {
        return Err(EngineError::Pins(
            "the Jena signature is not by the pinned signer".to_owned(),
        ));
    }
    let jena_root = extract(&jena.archive, &jena_dir)?;

    // The JDK that runs Jena and compiles its shim.
    fetch(
        &pins.jdk.url,
        &jena_dir.join(&pins.jdk.archive),
        &pins.jdk.sha256,
    )?;
    let jdk_root = extract(&pins.jdk, &jena_dir)?;
    let classes = jena_dir.join("adapter-classes");
    mkdir(&classes)?;
    let shim = pin_directory.join(JAVA_SHIM);
    let classpath = format!("{}/lib/*", path_text(&jena_root)?);
    run(
        path_text(&jdk_root.join("bin/javac"))?,
        &[
            "-proc:none",
            "-Xlint:all",
            "-Werror",
            "-classpath",
            &classpath,
            "-d",
            path_text(&classes)?,
            path_text(&shim)?,
        ],
    )?;

    // pySHACL, RDFLib and OWL-RL from the hash lock only.
    let python_dir = staging.join("pyshacl");
    mkdir(&python_dir)?;
    let environment = python_dir.join("venv");
    run(
        "uv",
        &[
            "venv",
            "--python-preference",
            "only-system",
            path_text(&environment)?,
        ],
    )?;
    let python = environment.join("bin/python");
    run(
        "uv",
        &[
            "pip",
            "sync",
            "--python",
            path_text(&python)?,
            "--require-hashes",
            "--only-binary",
            ":all:",
            "--default-index",
            &pins.python.index,
            path_text(&lock)?,
        ],
    )?;
    // The Python adapter runs from a copy inside the arena, so the digest recorded
    // below is the digest of the file that runs.
    let python_shim = python_dir.join("pyshacl_adapter.py");
    std::fs::copy(pin_directory.join(PYTHON_SHIM), &python_shim)
        .map_err(|error| EngineError::io("copy the Python adapter into the arena", error))?;
    let (published_classes, published_shim) = (published(&classes), published(&python_shim));
    let engines = Engines {
        engines: vec![
            Engine {
                name: format!("jena-{}", jena.archive.version),
                label: format!(
                    "Apache Jena {} on {}",
                    jena.archive.version, pins.jdk.version
                ),
                program: published(&jdk_root.join("bin/java")),
                args: vec![
                    "-cp".to_owned(),
                    format!(
                        "{}:{}/lib/*",
                        path_text(&published_classes)?,
                        path_text(&published(&jena_root))?
                    ),
                    "JenaAdapter".to_owned(),
                ],
                adapter: published_classes.join("JenaAdapter.class"),
                profiles: profiles(),
                // The Jena adapter has no SHACL-AF rules operation.
                operations: OPERATIONS
                    .iter()
                    .filter(|operation| **operation != "rules")
                    .map(|operation| (*operation).to_owned())
                    .collect(),
                timeout_seconds: REQUEST_TIMEOUT_SECONDS,
            },
            Engine {
                name: "pyshacl-0.40.1".to_owned(),
                label: pins.python.engine.clone(),
                program: published(&python),
                args: vec!["-I".to_owned(), path_text(&published_shim)?.to_owned()],
                adapter: published_shim.clone(),
                profiles: profiles(),
                operations: OPERATIONS
                    .iter()
                    .map(|operation| (*operation).to_owned())
                    .collect(),
                timeout_seconds: REQUEST_TIMEOUT_SECONDS,
            },
        ],
    };
    // The adapters are read where they are built; the description names them
    // where they will be.
    let adapters = engines
        .engines
        .iter()
        .map(|engine| {
            let built = staging.join(engine.adapter.strip_prefix(destination).map_err(|_| {
                EngineError::Pins(format!("{} is outside the arena", engine.adapter.display()))
            })?);
            Ok((engine.name.clone(), digest_text(&built)?))
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    let launches = engines
        .engines
        .iter()
        .map(|engine| {
            (
                engine.name.clone(),
                Value::from(engine.launch_sha256().as_str()),
            )
        })
        .collect::<Vec<_>>();
    let identity = Value::object([
        ("pinsSha256", digest_text(&pins_path)?),
        (
            "jenaArchiveSha256",
            Value::from(jena.archive.sha256.as_str()),
        ),
        ("jdkArchiveSha256", Value::from(pins.jdk.sha256.as_str())),
        ("requirementsSha256", Value::from(lock_digest.as_str())),
        ("adapters", Value::object(adapters)),
        ("launches", Value::object(launches)),
        (
            "shimSources",
            Value::object([
                ("JenaAdapter.java", digest_text(&shim)?),
                (
                    "pyshacl_adapter.py",
                    digest_text(&pin_directory.join(PYTHON_SHIM))?,
                ),
            ]),
        ),
    ]);
    write(
        &staging.join("identity.json"),
        &json::write_pretty(&identity),
    )?;
    write(
        &staging.join(Engines::FILE),
        &json::write_pretty(&Value::object([(
            "engines",
            Value::array(engines.engines.iter().map(Engine::to_json)),
        )])),
    )?;
    Ok(engines)
}

/// The case kinds an engine can be asked to perform.
const OPERATIONS: [&str; 3] = ["query-evaluation", "validation", "rules"];

fn profiles() -> Vec<String> {
    vec![
        "sparql11-query-over-rdf12".to_owned(),
        "shacl-20170720".to_owned(),
    ]
}

fn write(path: &Path, text: &str) -> Result<(), EngineError> {
    std::fs::write(path, format!("{text}\n"))
        .map_err(|error| EngineError::io(format!("write {}", path.display()), error))
}

#[cfg(test)]
mod tests {
    use super::{EngineError, publish};

    /// A failed build leaves neither the destination nor its staging directory, so
    /// the next acquisition is not refused for an incomplete arena; a successful
    /// build is published whole; an existing destination is refused untouched.
    #[test]
    fn a_failed_acquisition_publishes_nothing() {
        let root =
            purrdf_testkit::TempDir::with_prefix_in("acquire-publish-", std::env::temp_dir())
                .expect("directory");
        let destination = root.path().join("arena");
        let failed = publish(&destination, |staging| {
            std::fs::write(staging.join("partial"), "x").expect("write");
            Err::<(), _>(EngineError::Pins("the build failed".to_owned()))
        });
        assert!(failed.is_err());
        assert!(!destination.exists(), "a partial arena was published");
        assert!(!root.path().join(".arena.staging").exists());

        publish(&destination, |staging| {
            std::fs::write(staging.join("complete"), "x").expect("write");
            Ok(())
        })
        .expect("published");
        assert!(destination.join("complete").is_file());
        assert!(!root.path().join(".arena.staging").exists());

        let refused = publish(&destination, |_| Ok(()));
        assert!(refused.is_err());
        assert!(destination.join("complete").is_file());
    }
}
