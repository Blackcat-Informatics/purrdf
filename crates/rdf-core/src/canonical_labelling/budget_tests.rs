// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The labelling credit: the debit schedule of one quad charged exactly, the
//! failing debit one unit short of it, and the signal observed at a debit.

use std::sync::atomic::{AtomicBool, Ordering};

use super::budget::Meter;
use super::tests::two_cycles;
use super::{Halt, Limit, Line, Term, admit, optimised};
use crate::StopSignal;

#[derive(Debug, Default)]
struct Latch(AtomicBool);

impl StopSignal for Latch {
    fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

fn one_quad() -> Vec<Line> {
    vec![Line::Quad {
        subject: Term::blank(b"a"),
        predicate: Term::iri(b"urn:p"),
        object: Term::iri(b"urn:o"),
        graph: None,
    }]
}

fn run(lines: &[Line], credit: u64) -> (Result<(), Halt>, u64) {
    let set = admit(lines).unwrap();
    let meter = Meter::new(credit, None);
    let result = optimised::label_set(&set, Limit::ENGINE.get(), false, None, Some(&meter));
    (result.map(|_| ()), meter.remaining())
}

/// The worked example of the schedule: the total of one quad is 55; the credit
/// 54 completes the walk with 5 units left and fails at the 6 units of the
/// canonical line sequence, before any final line is formed.
#[test]
fn one_quad_costs_its_scheduled_total_and_one_unit_short_fails_at_the_last_debit() {
    let (result, remaining) = run(&one_quad(), 55);
    assert!(result.is_ok());
    assert_eq!(remaining, 0);
    let (result, remaining) = run(&one_quad(), 54);
    assert!(matches!(result, Err(Halt::Exhausted)));
    assert_eq!(remaining, 5);
}

/// A ground input has no blank node and still pays the canonical line sequence.
#[test]
fn a_ground_line_pays_only_the_canonical_line_sequence() {
    let ground = [Line::Quad {
        subject: Term::iri(b"urn:s"),
        predicate: Term::iri(b"urn:p"),
        object: Term::iri(b"urn:o"),
        graph: None,
    }];
    let (result, remaining) = run(&ground, 7);
    assert!(result.is_ok());
    assert_eq!(
        remaining, 0,
        "(1 + R(1)) * (1 + ceil(b / 8)) with b = 44 is 7"
    );
    assert!(matches!(run(&ground, 6).0, Err(Halt::Exhausted)));
    assert!(run(&[], 0).0.is_ok(), "an empty input has no debit");
}

/// A signal observed at a debit stops the run, whatever the credit.
#[test]
fn a_signal_observed_before_a_debit_stops_the_run_and_makes_no_debit() {
    let set = admit(&one_quad()).unwrap();
    let latch = Latch(AtomicBool::new(true));
    let meter = Meter::new(u64::MAX, Some(&latch));
    let result = optimised::label_set(&set, Limit::ENGINE.get(), false, Some(&latch), Some(&meter));
    assert!(matches!(result, Err(Halt::Stopped)));
    assert_eq!(meter.remaining(), u64::MAX);
}

/// The credit decides whether a run completes and nothing else: a run that
/// has the whole credit gives the result of an unmetered run, and the debit
/// total is the same for the same input however it is repeated.
#[test]
fn an_input_with_symmetry_charges_a_stable_total_and_labels_as_unmetered() {
    let lines = two_cycles();
    let set = admit(&lines).unwrap();
    let plain = optimised::label_set(&set, Limit::ENGINE.get(), false, None, None).unwrap();
    let meter = Meter::new(u64::MAX, None);
    let metered =
        optimised::label_set(&set, Limit::ENGINE.get(), false, None, Some(&meter)).unwrap();
    assert_eq!(plain.digest, metered.digest);
    let total = u64::MAX - meter.remaining();
    assert!(total > 0);
    let (exact, left) = run(&lines, total);
    assert!(exact.is_ok());
    assert_eq!(left, 0);
    assert!(matches!(run(&lines, total - 1).0, Err(Halt::Exhausted)));
}

// Three equal nested certificates make two exchanges. L1 §8.6 items
// 11 and 12 debit both checks in each pass, including a replayed walk.
#[test]
fn exchanges_spend_credit_in_both_passes() {
    let lines = [b"b01", b"b02", b"b03"].map(|leaf| Line::Quad {
        subject: Term::blank(b"b00"),
        predicate: Term::iri(b"p"),
        object: Term::blank(leaf),
        graph: None,
    });
    // Rank, input split, start and final emission cost 77. Each pass
    // costs 368, including two map checks of nine units each.
    // The first map spends the nine units left after 354. The second
    // cannot be checked and the successful debit stays spent.
    // Credit 406 pays the first replay pop but cannot cover its split.
    for credit in [363, 406, 363 + 368] {
        let (partial, left) = run(&lines, credit);
        assert!(matches!(partial, Err(Halt::Exhausted)));
        assert_eq!(left, 0);
    }
    let (result, left) = run(&lines, 813);
    assert!(result.is_ok());
    assert_eq!(left, 0);
    assert!(matches!(run(&lines, 812).0, Err(Halt::Exhausted)));
}
