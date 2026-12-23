// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PF-files exchange and recovery on two independently observed tree names.

use super::{Json, array, text};
use crate::v2::publication::{
    DirectoryId, ExchangeHost, ExchangePlan, ExchangeReply, Observations, ObservedTree,
    Orientation, Publication, RecoveryGrant, ReplacementGrant, TreePin, publish,
};
use std::cell::Cell;
use std::io;

pub(super) const ENTRY: &str = "PF-files/publication.json";

const fn id(inode: u64) -> DirectoryId {
    DirectoryId { device: 1, inode }
}

const ORIGINAL: TreePin = TreePin {
    root: id(7),
    digest: [7; 32],
};
const PLANNED: TreePin = TreePin {
    root: id(10),
    digest: [10; 32],
};
const PLAN: ExchangePlan<'static> = ExchangePlan {
    parent: id(1),
    destination: "destination",
    staging: "stage",
    algorithm: "symbolic PF-files trees",
    original: ORIGINAL,
    planned: PLANNED,
};
const GRANT: ReplacementGrant<'static> = ReplacementGrant {
    parent: id(1),
    destination: "destination",
    algorithm: PLAN.algorithm,
    original: ORIGINAL,
};

/// A name exchange changes the orientation of two trees. Faults affect
/// acknowledgement, evidence or the ability to reverse, independently.
struct Pair<'a> {
    destination: &'a Cell<TreePin>,
    staging: &'a Cell<TreePin>,
    released: &'a Cell<bool>,
    fault: &'a str,
    attempts: &'a Cell<u64>,
    mutations: &'a Cell<u64>,
    recovering: bool,
}

impl Drop for Pair<'_> {
    fn drop(&mut self) {
        self.released.set(true);
    }
}

fn unavailable() -> io::Error {
    io::Error::other("tree observation unavailable")
}

impl ExchangeHost for Pair<'_> {
    fn prepare(&mut self, plan: ExchangePlan<'_>) -> io::Result<()> {
        assert_eq!(plan, PLAN);
        Ok(())
    }

    fn observe(&mut self, _: ExchangePlan<'_>) -> Observations {
        let seen = |p: TreePin| {
            Ok(ObservedTree {
                root: p.root,
                recheck: Ok(p.root),
                digest: Ok(p.digest),
            })
        };
        let mut pair = Observations {
            destination: seen(self.destination.get()),
            staging: seen(self.staging.get()),
        };
        if !self.recovering {
            match (self.attempts.get(), self.fault) {
                (1, "restored" | "failed" | "unverified") => pair.staging = Err(unavailable()),
                (2, "unverified") => pair.destination = Err(unavailable()),
                _ => {}
            }
        }
        pair
    }

    fn exchange(&mut self, permit: crate::v2::publication::ExchangePermit<'_>) -> ExchangeReply {
        let (plan, before) = permit.into_parts();
        assert_eq!(plan, PLAN);
        self.attempts.set(self.attempts.get() + 1);
        let (left, right) = match before {
            Orientation::Original => (ORIGINAL, PLANNED),
            Orientation::Replaced => (PLANNED, ORIGINAL),
        };
        if self.destination.get().root != left.root
            || self.staging.get().root != right.root
            || (before == Orientation::Replaced && self.fault == "failed")
        {
            return ExchangeReply::Unchanged(unavailable());
        }
        self.destination.swap(self.staging);
        self.mutations.set(self.mutations.get() + 1);
        match self.fault {
            "identity-changed" => {
                self.staging.set(TreePin {
                    root: id(8),
                    digest: [8; 32],
                });
            }
            "lost-exchange-reply" => return ExchangeReply::Unknown(unavailable()),
            _ => {}
        }
        ExchangeReply::Completed
    }

    fn recover(&mut self, _: ExchangePlan<'_>) -> io::Result<()> {
        self.recovering = true;
        Ok(())
    }
}

pub(super) fn observe(job: &Json, case: &Json, suite: &str, measured: &str) -> Json {
    assert_eq!(text(&job["access"]), "operation");
    let fault = match text(&case["start"]) {
        "failed" | "unverified" => text(&case["start"]),
        "replacement-verification-omitted" => match text(&case["reverse"]) {
            "failed" => "failed",
            "completed" if case["verified_destination"] == Json::Null => "unverified",
            "completed" => "restored",
            other => panic!("unexpected reversal {other}"),
        },
        "replacement-displaced-tree-mismatch" => "identity-changed",
        "replacement-verified-after-exchange" if case.get("edit").is_some() => {
            "lost-exchange-reply"
        }
        other => panic!("unexpected starting state {other}"),
    };
    let attempts = Cell::new(0);
    let mutations = Cell::new(0);
    let released = Cell::new(false);
    let destination = Cell::new(ORIGINAL);
    let staging = Cell::new(PLANNED);
    let pair = Pair {
        destination: &destination,
        staging: &staging,
        released: &released,
        fault,
        attempts: &attempts,
        mutations: &mutations,
        recovering: false,
    };
    let mut outcome = publish(pair, PLAN, Some(GRANT));
    if let Some(authority) = case.get("recovery_authority") {
        let Publication::Indeterminate(pending) = outcome else {
            panic!("recovery must begin with a pending exchange")
        };
        let orientation = match fault {
            "unverified" => Orientation::Original,
            "failed" => Orientation::Replaced,
            _ => panic!("unknown recovery control"),
        };
        let recovery = authority.as_bool().unwrap().then_some(RecoveryGrant {
            plan: PLAN,
            orientation,
        });
        let replacement = case
            .get("replacement_authority")
            .is_some_and(|value| value.as_bool().unwrap())
            .then_some(GRANT);
        let before = mutations.get();
        let prior = attempts.get();
        outcome = pending.recover(recovery, replacement);
        assert_eq!(prior, attempts.get());
        assert_eq!(
            mutations.get(),
            before,
            "recovery must never mutate either tree"
        );
    }
    let pins = (destination.get(), staging.get());
    let result = match &outcome {
        Publication::Restored(..) => {
            assert_eq!(pins, (ORIGINAL, PLANNED));
            "refused"
        }
        Publication::Published(..) => {
            assert_eq!(pins, (PLANNED, ORIGINAL));
            "publish_exchange_retain_displaced"
        }
        Publication::Indeterminate(pending) => {
            assert_eq!(pending.plan(), PLAN);
            assert!(pending.evidence().failure.is_some());
            assert!(!released.get());
            assert_eq!(mutations.get(), if fault == "unverified" { 2 } else { 1 });
            "indeterminate"
        }
        Publication::Refused(..) => panic!("exchange was required"),
    };
    let mut fields = vec![
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ];
    for field in array(&job["fields"]) {
        let key = text(field);
        let retained = !released.get() && matches!(pins, (ORIGINAL, PLANNED) | (PLANNED, ORIGINAL));
        let value = match key {
            "result" => Json::from(result),
            "retain_both" => Json::from(retained),
            "cleanup" => Json::from(!retained),
            "exchange_attempts_after_mismatch" => Json::from(attempts.get() - 1),
            other => panic!("unexpected publication field {other}"),
        };
        fields.push((key, value));
    }
    Json::object(fields)
}
