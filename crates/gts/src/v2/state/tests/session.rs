// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare a protected writer with independent all-page verification.

use super::{
    super::{Method, Session},
    Change, Error, Failure, File, Ledger, Meter, Mode, Protection, ReadLimits, Release, Request,
    Resource, edit, epoch, fixture, meter,
};

#[test]
fn protected_edits_preserve_the_publication_and_full_budget() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(initial.bytes(), &base.head());
    file.fence = Some(1);
    let mut full = file.clone();
    let mut session = Session::new(1 << 20);
    let mut exact = None;
    for (i, value) in [Some([46, 0]), Some([46, 0]), None, Some([48, 0])]
        .iter()
        .enumerate()
    {
        let changes = [Change {
            field: 1,
            index: 7,
            value: value.as_ref().map(<[u8; 2]>::as_slice),
        }];
        let request = Request {
            invocation: [u8::try_from(i + 1).unwrap(); 32],
            expected: i as u64,
            ..edit(pins, &changes)
        };
        let mut control = meter();
        let expected = release
            .transact(
                &mut full,
                &request,
                Mode::Submit,
                Protection::Clear,
                &mut control,
            )
            .unwrap();
        let before = file.reads;
        let mut cost = meter();
        let actual = session
            .transact(
                &release,
                &mut file,
                &request,
                Mode::Submit,
                Protection::Clear,
                &mut cost,
            )
            .unwrap();
        let traffic = session.traffic();
        assert_eq!(actual.head, expected.head);
        assert_eq!(file.data, full.data);
        assert_eq!(actual.changed, [2, 0, 2, 2][i]);
        assert_eq!(actual.written, traffic.written);
        assert_eq!(traffic.read, file.reads - before);
        assert!(traffic.retained > 0 && traffic.retained <= 1 << 20);
        assert_eq!(
            traffic.method,
            if i == 0 {
                Method::Establish
            } else {
                Method::Reuse
            }
        );
        if i > 0 {
            assert!(traffic.read < full.reads);
            assert!(traffic.hashed < control.charges()[Resource::Hashed]);
        }
        assert!(
            cost.charges()
                .values
                .into_iter()
                .zip(control.charges().values)
                .all(|(a, b)| a >= b)
        );
        if i == 0 {
            exact = Some(cost.charges());
        }
        full.head = expected.head;
        full.reads = 0;
        file.head = actual.head;
    }
    let mut request = edit(
        pins,
        &[Change {
            field: 1,
            index: 7,
            value: Some(&[46, 0]),
        }],
    );
    request.invocation = [1; 32];
    for short in [false, true] {
        let mut session = Session::new(1 << 20);
        let mut new = File::new(initial.bytes(), &base.head());
        new.fence = Some(2);
        let mut limits = exact.unwrap();
        if short {
            limits[Resource::Hashed] -= 1;
        }
        let result = session.transact(
            &release,
            &mut new,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut Meter::new(limits),
        );
        assert_eq!(session.traffic().method, Method::Establish);
        if short {
            assert!(matches!(
                result,
                Err(Failure::Refused(Error::Capacity {
                    resource: Resource::Hashed,
                    ..
                }))
            ));
            assert_eq!(new.writes, 0);
            assert_eq!(session.traffic().retained, 0);
        } else {
            assert_eq!(result.unwrap().changed, 2);
        }
    }
}

#[test]
fn only_a_continuous_authorized_version_can_skip_full_reads() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let head = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let mut file = File::new(initial.bytes(), &head);
    file.fence = Some(1);
    let mut session = Session::new(1 << 20);
    let changes = [Change {
        field: 2,
        index: 7,
        value: Some(&[46, 0]),
    }];
    let submit = |writer: &mut Session, storage: &mut File, request: &Request<'_>| {
        writer.transact(
            &release,
            storage,
            request,
            Mode::Submit,
            Protection::Clear,
            &mut meter(),
        )
    };
    let first = edit(pins, &changes);
    let mut short = Session::new(1);
    let mut control = file.clone();
    let expected = submit(&mut short, &mut control, &first).unwrap();
    assert_eq!(short.traffic().method, Method::Full);
    assert_eq!(short.traffic().retained, 0);
    file.head = submit(&mut session, &mut file, &first).unwrap().head;
    assert_eq!(expected.head, file.head);
    assert_eq!(file.data, control.data);
    // A fresh session can recognize a retry only after its first read.
    // Loss of protection at the barrier must never restart submission.
    let mut retry = Session::new(1 << 20);
    let mut reopened = file.clone();
    reopened.lose_on_barrier = Some(reopened.flushes + 1);
    assert!(matches!(
        submit(&mut retry, &mut reopened, &first),
        Err(Failure::Indeterminate(Error::ContinuityLost))
    ));
    assert_eq!(retry.traffic().method, Method::Full);
    assert_eq!(reopened.writes, file.writes);
    assert!(submit(&mut retry, &mut file, &first).unwrap().recovered);
    assert_eq!(retry.traffic().method, Method::Full);
    assert_eq!(retry.traffic().retained, 0);
    assert_eq!(file.writes, reopened.writes);
    let second = Request {
        invocation: [2; 32],
        expected: 1,
        ..first
    };
    file.lose_on_barrier = Some(file.flushes + 1);
    file.head = submit(&mut session, &mut file, &second).unwrap().head;
    assert_eq!(session.traffic().method, Method::Full);
    assert_eq!(session.traffic().retained, 0);
    assert!(session.traffic().read >= 3 * file.data.len() as u64);
    file.fence = Some(2);
    for generation in 2_u8..5 {
        let next = Request {
            invocation: [generation + 1; 32],
            expected: u64::from(generation),
            ..first
        };
        if generation == 3 {
            file.identity += 1;
        }
        if generation == 4 {
            file.fence = Some(3);
        }
        file.head = submit(&mut session, &mut file, &next).unwrap().head;
        assert_eq!(session.traffic().method, Method::Establish);
        assert!(session.traffic().read >= 2 * file.data.len() as u64);
        if generation == 4 {
            let written = file.writes;
            assert!(submit(&mut session, &mut file, &next).unwrap().recovered);
            assert_eq!(session.traffic().method, Method::Full);
            assert_eq!(session.traffic().read, 2 * file.data.len() as u64);
            assert_eq!(file.writes, written);
        }
    }
    let next = Request {
        invocation: [6; 32],
        expected: 5,
        ..first
    };
    file.head = submit(&mut session, &mut file, &next).unwrap().head;
    // An inactive slot can change without changing the witnessed head.
    // It still invalidates the protected version of the entire object.
    let recovery = release.recover(&file.data, None, &mut meter()).unwrap();
    let unused = recovery.extents.get(super::Bank::Zero, 0).unwrap().payload;
    file.data[unused] ^= 1;
    let after_change = Request {
        invocation: [7; 32],
        expected: 6,
        ..first
    };
    file.head = submit(&mut session, &mut file, &after_change).unwrap().head;
    assert_eq!(session.traffic().method, Method::Establish);
    let revoked = Request {
        actor: [0; 32],
        invocation: [8; 32],
        expected: 7,
        ..first
    };
    let writes = file.writes;
    assert!(matches!(
        submit(&mut session, &mut file, &revoked),
        Err(Failure::Refused(Error::Denied))
    ));
    assert_eq!(session.traffic().retained, 0);
    assert_eq!(file.writes, writes);
    let restored = Request {
        actor: first.actor,
        ..revoked
    };
    file.head = submit(&mut session, &mut file, &restored).unwrap().head;
    assert_eq!(session.traffic().method, Method::Establish);
    let last = Request {
        invocation: [9; 32],
        expected: 8,
        ..first
    };
    file.lose_on_write = Some(file.writes + 1);
    assert!(matches!(
        submit(&mut session, &mut file, &last),
        Err(Failure::Indeterminate(Error::ContinuityLost))
    ));
    assert_eq!(session.traffic().retained, 0);
    assert_eq!(Some(file.writes), file.lose_on_write);
}

#[test]
fn interrupted_protected_publication_discards_all_evidence() {
    for private in [false, true] {
        let (prefix, pins) = fixture(private);
        let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
        let mut ledger = Ledger::default();
        let mut salt = 0;
        let mut entropy = || {
            salt += 1;
            Ok([salt; 32])
        };
        let mut key = epoch(&mut ledger);
        let initial = release
            .initialize(
                if private {
                    Protection::Private {
                        key: &mut key,
                        entropy: &mut entropy,
                    }
                } else {
                    Protection::Clear
                },
                &mut meter(),
            )
            .unwrap();
        let base = release
            .recover(initial.bytes(), private.then_some(&mut key), &mut meter())
            .unwrap();
        let mut file = File::new(initial.bytes(), &base.head());
        file.fence = Some(8);
        let first = edit(
            pins,
            &[Change {
                field: 2,
                index: 7,
                value: Some(&[46, 0]),
            }],
        );
        let second = Request {
            expected: 1,
            invocation: [0x52; 32],
            action: super::super::Action::Changes(&[Change {
                field: 2,
                index: 7,
                value: Some(&[48, 0]),
            }]),
            ..first
        };
        let mut session = Session::new(1 << 20);
        let mut submit = |session: &mut Session, file: &mut File, request: &Request<'_>, mode| {
            let protection = if private {
                Protection::Private {
                    key: &mut key,
                    entropy: &mut entropy,
                }
            } else {
                Protection::Clear
            };
            session.transact(&release, file, request, mode, protection, &mut meter())
        };
        file.head = submit(&mut session, &mut file, &first, Mode::Submit)
            .unwrap()
            .head;
        file.fail_flush = Some(file.flushes + 2);
        assert!(matches!(
            submit(&mut session, &mut file, &second, Mode::Submit),
            Err(Failure::Indeterminate(_))
        ));
        assert_eq!(session.traffic().method, Method::Reuse);
        assert_eq!(session.traffic().retained, 0);
        let writes = file.writes;
        assert!(matches!(
            submit(&mut session, &mut file, &second, Mode::Resolve),
            Err(Failure::Indeterminate(Error::Unproven))
        ));
        assert_eq!(file.writes, writes);
        assert_eq!(session.traffic().read, file.data.len() as u64);
        let selected = release
            .recover(&file.data, private.then_some(&mut key), &mut meter())
            .unwrap();
        assert_eq!(selected.head(), file.head);
        assert_eq!(selected.image.as_bytes()[30], 46);
        assert_eq!(ledger.encryptions, if private { 10 } else { 0 });
    }
}
