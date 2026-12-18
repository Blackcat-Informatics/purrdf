// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fetching the pinned corpus and extracting its four raw arrays.
//!
//! The HDF5 container is read only by the host's `h5dump`; no HDF5 parsing happens in Rust.
//! Every byte the lane measures passed a SHA-256 comparison against the committed pins: the
//! whole file first, then each raw little-endian array `h5dump` wrote.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use purrdf_hash::sha2::Sha256;

use super::error::{LaneError, LaneResult};
use super::pins::{ArrayPin, Pins};

/// The corpus, decoded from its verified raw arrays.
#[derive(Debug)]
pub struct Dataset {
    /// Row-major `train` vectors, `train_rows x dims`.
    pub train: Vec<f32>,
    /// Row-major held-out `test` queries, `test_rows x dims`.
    pub test: Vec<f32>,
    /// The producer's `neighbors`: `test_rows x depth` indexes into `train`.
    pub neighbors: Vec<i32>,
    /// The producer's `distances`: `test_rows x depth`.
    pub distances: Vec<f32>,
    /// Vector width.
    pub dims: usize,
    /// Number of `train` rows.
    pub train_rows: usize,
    /// Number of `test` queries.
    pub test_rows: usize,
    /// Ground-truth depth per query.
    pub depth: usize,
}

/// What acquisition did, for the report.
#[derive(Debug, Clone)]
pub struct Provenance {
    /// Whether the whole file came from the arena rather than the network.
    pub file_was_cached: bool,
    /// The whole file's verified SHA-256.
    pub file_sha256: String,
    /// The host `h5dump` banner line.
    pub h5dump_version: String,
}

/// SHA-256 of a file, streamed.
///
/// # Errors
///
/// [`LaneError::Io`] when the file cannot be read.
pub fn sha256_file(path: &Path) -> LaneResult<(String, u64)> {
    let mut file = File::open(path)
        .map_err(|error| LaneError::io(format!("opening {}", path.display()), error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    let mut total = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| LaneError::io(format!("reading {}", path.display()), error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((purrdf_hash::hex::encode(&hasher.finalize()), total))
}

/// Refuse a digest that differs from its pin.
///
/// # Errors
///
/// [`LaneError::Digest`] when `actual` is not `expected`.
pub fn require_digest(object: &str, expected: &str, actual: &str) -> LaneResult<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(LaneError::Digest {
            object: object.to_owned(),
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        })
    }
}

fn run_tool(tool: &'static str, context: &str, command: &mut Command) -> LaneResult<String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| LaneError::io(format!("starting {tool} while {context}"), error))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(LaneError::Tool {
            tool,
            context: context.to_owned(),
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// Fetch (when absent) and verify the whole file inside `arena`, returning its path.
fn fetch_verified_file(arena: &Path, pins: &Pins) -> LaneResult<(PathBuf, bool)> {
    let file = arena.join(format!("{}.hdf5", pins.corpus));
    if file.exists() {
        let (digest, bytes) = sha256_file(&file)?;
        if bytes != pins.file_bytes {
            return Err(LaneError::shape(
                file.display().to_string(),
                format!("{bytes} bytes, but the pin records {}", pins.file_bytes),
            ));
        }
        require_digest(&file.display().to_string(), &pins.file_sha256, &digest)?;
        return Ok((file, true));
    }
    let partial = arena.join(format!("{}.hdf5.partial", pins.corpus));
    run_tool(
        "curl",
        &format!("fetching {}", pins.url),
        Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--output",
            ])
            .arg(&partial)
            .arg(&pins.url),
    )?;
    let (digest, bytes) = sha256_file(&partial)?;
    let verdict = if bytes == pins.file_bytes {
        require_digest(&pins.url, &pins.file_sha256, &digest)
    } else {
        Err(LaneError::shape(
            pins.url.clone(),
            format!(
                "{bytes} bytes fetched, but the pin records {}",
                pins.file_bytes
            ),
        ))
    };
    if let Err(error) = verdict {
        // The refused bytes are not the corpus; leave nothing that a later run could trust.
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    fs::rename(&partial, &file)
        .map_err(|error| LaneError::io(format!("renaming {}", partial.display()), error))?;
    Ok((file, false))
}

/// Extract one array with the host `h5dump` and verify its raw bytes against its pin.
fn extract_verified(file: &Path, raw_dir: &Path, array: &ArrayPin) -> LaneResult<PathBuf> {
    let target = raw_dir.join(format!("{}.bin", array.name));
    run_tool(
        "h5dump",
        &format!("extracting /{}", array.name),
        Command::new("h5dump")
            .args(["-b", "LE", "-d"])
            .arg(format!("/{}", array.name))
            .arg("-o")
            .arg(&target)
            .arg(file),
    )?;
    let (digest, bytes) = sha256_file(&target)?;
    let expected_bytes = array.byte_length().unwrap_or(u64::MAX);
    if bytes != expected_bytes {
        return Err(LaneError::shape(
            format!("raw array {}", array.name),
            format!(
                "{bytes} bytes, but {} x {} elements need {expected_bytes}",
                array.rows, array.columns
            ),
        ));
    }
    require_digest(&format!("raw array {}", array.name), &array.sha256, &digest)?;
    Ok(target)
}

fn read_f32(path: &Path) -> LaneResult<Vec<f32>> {
    let bytes = fs::read(path)
        .map_err(|error| LaneError::io(format!("reading {}", path.display()), error))?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect())
}

fn read_i32(path: &Path) -> LaneResult<Vec<i32>> {
    let bytes = fs::read(path)
        .map_err(|error| LaneError::io(format!("reading {}", path.display()), error))?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| i32::from_le_bytes(*chunk))
        .collect())
}

fn to_usize(object: &str, value: u64) -> LaneResult<usize> {
    usize::try_from(value).map_err(|_| LaneError::shape(object, "does not fit this host's usize"))
}

/// Acquire the corpus into `arena` and return it with its provenance.
///
/// # Errors
///
/// [`LaneError::Tool`] when `curl` or `h5dump` fails or is absent, [`LaneError::Digest`] when
/// the whole file or any raw array differs from its pin, and [`LaneError::Shape`] when an
/// array's shape disagrees with the pins or the arrays disagree with each other.
pub fn acquire(arena: &Path, pins: &Pins) -> LaneResult<(Dataset, Provenance)> {
    fs::create_dir_all(arena)
        .map_err(|error| LaneError::io(format!("creating {}", arena.display()), error))?;
    let (file, file_was_cached) = fetch_verified_file(arena, pins)?;
    let raw_dir = arena.join("raw");
    fs::create_dir_all(&raw_dir)
        .map_err(|error| LaneError::io(format!("creating {}", raw_dir.display()), error))?;
    let version = run_tool(
        "h5dump",
        "reading its version",
        Command::new("h5dump").arg("--version"),
    )?;

    let train_pin = pins.array("train")?;
    let test_pin = pins.array("test")?;
    let neighbors_pin = pins.array("neighbors")?;
    let distances_pin = pins.array("distances")?;
    for (pin, dtype) in [
        (train_pin, "f32"),
        (test_pin, "f32"),
        (neighbors_pin, "i32"),
        (distances_pin, "f32"),
    ] {
        if pin.dtype != dtype {
            return Err(LaneError::shape(
                format!("the pin for array {}", pin.name),
                format!("element type {}, but the lane reads {dtype}", pin.dtype),
            ));
        }
    }
    if train_pin.columns != test_pin.columns
        || neighbors_pin.rows != test_pin.rows
        || distances_pin.rows != test_pin.rows
        || neighbors_pin.columns != distances_pin.columns
    {
        return Err(LaneError::shape(
            "the pins",
            "train, test, neighbors and distances do not describe one corpus",
        ));
    }

    let train = read_f32(&extract_verified(&file, &raw_dir, train_pin)?)?;
    let test = read_f32(&extract_verified(&file, &raw_dir, test_pin)?)?;
    let neighbors = read_i32(&extract_verified(&file, &raw_dir, neighbors_pin)?)?;
    let distances = read_f32(&extract_verified(&file, &raw_dir, distances_pin)?)?;
    let dataset = Dataset {
        train,
        test,
        neighbors,
        distances,
        dims: to_usize("train columns", train_pin.columns)?,
        train_rows: to_usize("train rows", train_pin.rows)?,
        test_rows: to_usize("test rows", test_pin.rows)?,
        depth: to_usize("neighbors columns", neighbors_pin.columns)?,
    };
    let provenance = Provenance {
        file_was_cached,
        file_sha256: pins.file_sha256.clone(),
        h5dump_version: version.lines().next().unwrap_or("").trim().to_owned(),
    };
    Ok((dataset, provenance))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A digest that differs from its pin is refused, and the pinned digest itself is accepted.
    #[test]
    fn a_digest_differing_from_its_pin_is_refused() {
        let pinned = "0".repeat(64);
        let other = format!("{}1", "0".repeat(63));
        assert!(matches!(
            require_digest("object", &pinned, &other),
            Err(LaneError::Digest { .. })
        ));
        assert!(require_digest("object", &pinned, &pinned).is_ok());
    }

    /// A file whose bytes are not the pinned corpus is refused before `h5dump` ever reads it:
    /// a cached file of the right size but other bytes fails on its digest.
    #[test]
    fn a_cached_file_with_other_bytes_is_refused() {
        let arena = std::env::temp_dir().join(format!("purrdf-vector-lane-{}", std::process::id()));
        fs::create_dir_all(&arena).expect("scratch arena");
        let mut pins = Pins::committed().expect("committed pins");
        let file = arena.join(format!("{}.hdf5", pins.corpus));
        fs::write(&file, b"not the corpus").expect("write stand-in");
        pins.file_bytes = 14;
        let verdict = fetch_verified_file(&arena, &pins);
        fs::remove_file(&file).expect("remove stand-in");
        fs::remove_dir(&arena).expect("remove scratch arena");
        assert!(matches!(verdict, Err(LaneError::Digest { .. })));
    }
}
