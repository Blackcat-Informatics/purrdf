// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A private local test object with exactly two cooperating participants.
//! Hold the same exclusive descriptor across all synchronous writes and
//! barriers. Do not infer a cross-host fence or power-loss safety from this.

use super::{
    Access, Change, Error, Failure, FilePin, Head, Mode, Protection, ReadLimits, Release, Request,
    Storage, edit, fixture, meter,
};
use crate::v2::state::Authority;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsFd as _,
        unix::fs::{FileExt as _, MetadataExt as _},
    },
    process::{self, Command},
};

const STEP: &str = "PURRDF_STATE_INTERRUPT_STEP";
const INDEX: &str = "PURRDF_STATE_CHANGE_INDEX";
const LOST: i32 = 31;
const WON: i32 = 32;
const INTERRUPTED: i32 = 33;
const RECOVERED: i32 = 34;
const UNCERTAIN: i32 = 35;

struct Local {
    file: File,
    witnessed: Head,
    step: usize,
    interrupt: usize,
    protected: u64,
}

impl Local {
    fn pin(&self) -> io::Result<FilePin> {
        let meta = self.file.metadata()?;
        let mut identity = [0; 32];
        identity[..8].copy_from_slice(&meta.dev().to_le_bytes());
        identity[8..16].copy_from_slice(&meta.ino().to_le_bytes());
        Ok(FilePin {
            identity,
            length: meta.len(),
            protected: self.protected,
        })
    }

    fn guard(&mut self, pin: FilePin) -> io::Result<bool> {
        if self.pin()? != pin {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.step += 1;
        Ok(self.step == self.interrupt)
    }
}

impl Storage for Local {
    fn check(&self, authority: Authority<'_>) -> Result<FilePin, Error> {
        let Authority::Edit(request) = authority else {
            return Err(Error::Denied);
        };
        if request.release != self.witnessed.release
            || request.definition != self.witnessed.definition
            || request.actor != [0x42; 32]
            || request.audience != [0x43; 32]
        {
            return Err(Error::Denied);
        }
        Ok(self.pin()?)
    }

    fn grant(&self, _: &Request<'_>, access: Access) -> Result<(), Error> {
        if access.field == 1
            && access.index < 2
            && access.value.bits == 16
            && access.presence.is_some()
        {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    fn current(&self, head: &Head) -> Result<(), Error> {
        if self.witnessed == *head {
            Ok(())
        } else {
            Err(Error::Mismatch)
        }
    }

    fn read(&mut self, position: u64, output: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(output, position)
    }

    fn write(&mut self, pin: FilePin, position: u64, bytes: &[u8]) -> io::Result<()> {
        assert!(position >= self.protected);
        if self.guard(pin)? {
            self.file
                .write_all_at(&bytes[..bytes.len() / 2], position)?;
            process::exit(INTERRUPTED);
        }
        self.file.write_all_at(bytes, position)
    }

    fn barrier(&mut self, pin: FilePin) -> io::Result<()> {
        let stop = self.guard(pin)?;
        self.file.sync_all()?;
        if stop {
            process::exit(INTERRUPTED);
        }
        Ok(())
    }
}

fn run_child(release: &Release<'_>, pins: super::Admission, head: &Head, protected: u64) -> ! {
    let file = File::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    file.lock().unwrap();
    let step = std::env::var(STEP).unwrap().parse::<usize>().unwrap();
    let index = std::env::var(INDEX).unwrap().parse::<u8>().unwrap();
    let mut host = Local {
        file,
        witnessed: *head,
        step: 0,
        interrupt: step,
        protected,
    };
    let changes = [Change {
        field: 1,
        index: u64::from(index),
        value: Some(&[17, 0]),
    }];
    let request = Request {
        invocation: [index + 1; 32],
        ..edit(pins, &changes)
    };
    let mode = if step == usize::MAX {
        Mode::Resolve
    } else {
        Mode::Submit
    };
    let outcome = release.transact(&mut host, &request, mode, Protection::Clear, &mut meter());
    let status = match (mode, outcome) {
        (Mode::Submit, Ok(published)) if published.changed == 2 => WON,
        (Mode::Submit, Err(Failure::Refused(Error::Stale))) => LOST,
        (Mode::Resolve, Ok(found)) if found.recovered && host.step == 1 => RECOVERED,
        (Mode::Resolve, Err(Failure::Indeterminate(Error::Unproven))) if host.step == 1 => {
            UNCERTAIN
        }
        unexpected => panic!("{unexpected:?}"),
    };
    process::exit(status)
}

#[test]
fn adjacent_presence_bits_and_restart() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let witnessed = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap()
        .head();
    if std::env::var_os(STEP).is_some() {
        run_child(&release, pins, &witnessed, prefix.len() as u64);
    }
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let path = dir.path().join("state.gts");
    let child = |step: usize, index: u8| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "v2::state::tests::host::adjacent_presence_bits_and_restart",
            ])
            .stdin(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap(),
            )
            .env(STEP, step.to_string())
            .env(INDEX, index.to_string())
            .spawn()
            .unwrap()
    };
    let file = File::create_new(&path).unwrap();
    let reset = || {
        file.write_all_at(initial.bytes(), 0).unwrap();
        file.sync_all().unwrap();
    };
    reset();
    file.lock().unwrap();
    let mut left = child(0, 0);
    let mut right = child(0, 1);
    file.unlock().unwrap();
    let statuses = (left.wait().unwrap().code(), right.wait().unwrap().code());
    let winner = match statuses {
        (Some(WON), Some(LOST)) => 0,
        (Some(LOST), Some(WON)) => 1,
        _ => panic!("{statuses:?}"),
    };
    let read = || {
        release
            .recover(&std::fs::read(&path).unwrap(), None, &mut meter())
            .unwrap()
    };
    let result = read();
    assert_eq!(result.head().generation, 1);
    assert_eq!(result.image.as_bytes()[128], 1 << winner);
    assert_eq!(result.image.as_bytes()[winner * 4], 17);
    assert_eq!(result.image.as_bytes()[(1 - winner) * 4], 0);
    // Three barriers surround six page fields and three decision fields.
    for step in 1..=12 {
        reset();
        assert_eq!(child(step, 0).wait().unwrap().code(), Some(INTERRUPTED));
        let expected = if step == 12 { RECOVERED } else { UNCERTAIN };
        assert_eq!(child(usize::MAX, 0).wait().unwrap().code(), Some(expected));
        let selected = read();
        let committed = u8::from(step == 12);
        assert_eq!(selected.head().generation, u64::from(committed));
        assert_eq!(selected.image.as_bytes()[128], committed);
        assert_eq!(selected.image.as_bytes()[0], committed * 17);
    }
}
