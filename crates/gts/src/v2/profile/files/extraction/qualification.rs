// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Execute the portable PF-files safe extraction cases without opening a destination.

use super::{
    Error, Input, Mapping, Metadata, NameError, Object, Operation, Plan, Problem, Restricted,
    Source, TermId, authorize,
};
use crate::v2::publication::{
    DirectoryId, ExchangePlan, GuardError, Observations, ObservedTree, ReplacementGrant, TreePin,
    Verification,
};
use purrdf_hash::{blake3, hex};
use purrdf_lex::json::Value as Json;
use std::io;

fn text(value: &Json) -> &str {
    value.as_str().unwrap()
}

fn array(value: &Json) -> &[Json] {
    value.as_array().unwrap()
}

fn flag(input: &Json, name: &str) -> bool {
    input.get(name).is_some_and(|v| v.as_bool().unwrap())
}

fn stored(path: &[&[u8]]) -> Json {
    Json::array(path.iter().map(|p| Json::from(hex::encode(p))))
}

fn refusal(code: &str, path: &[&[u8]], detail: &str) -> Json {
    Json::object([
        ("code", Json::from(code)),
        ("path", stored(path)),
        ("detail", Json::from(detail)),
    ])
}

fn refused(reasons: impl IntoIterator<Item = Json>) -> Json {
    Json::object([
        ("decision", Json::from("refused")),
        ("refusals", Json::array(reasons)),
    ])
}

fn report(plan: &Plan<'_>) -> Json {
    let host = |i: usize| {
        Json::array(
            plan.entries()[i]
                .path
                .iter()
                .map(|s| Json::from(s.as_str())),
        )
    };
    let mapping = plan.entries().iter().enumerate().map(|(index, entry)| {
        for (bytes, name) in entry.stored.iter().zip(&entry.path) {
            assert_eq!(plan.mapping().decode(name, &mut [0; 255]).unwrap(), *bytes);
        }
        Json::object([("stored", stored(&entry.stored)), ("host", host(index))])
    });
    let operations = plan.operations().iter().map(|op| {
        let (kind, index) = match *op {
            Operation::Metadata(i) => ("metadata", i),
            Operation::Create(i) => (
                match plan.entries()[i].object {
                    Object::Directory => "directory",
                    Object::Regular(_) => "regular",
                    Object::SymbolicLink(_) => "symlink",
                    Object::HardLink(source) => {
                        return Json::object([
                            ("kind", Json::from("hardlink")),
                            ("path", host(i)),
                            ("source", host(source)),
                        ]);
                    }
                },
                i,
            ),
        };
        Json::object([("kind", Json::from(kind)), ("path", host(index))])
    });
    Json::object([
        ("decision", Json::from("planned")),
        ("mapping", Json::array(mapping)),
        ("operations", Json::array(operations)),
    ])
}

fn denied() -> Json {
    use super::{Kind, Request};
    use Restricted::{Acl, Attribute, Owner, SetId, Special};
    refused(
        [
            Request::Create(Kind::Device),
            Request::Record(b"system.posix_acl_access"),
            Request::Owner,
            Request::Record(b"security.capability"),
            Request::Permissions(0o4000),
        ]
        .into_iter()
        .filter_map(|property| {
            let Problem::Authority(reason) = authorize(property).err()? else {
                panic!("wrong policy refusal")
            };
            let code = match reason {
                Special => {
                    return Some(refusal("special_refused", &[b"device"], "character_device"));
                }
                Acl => "acl_refused",
                Owner => "privileged_owner_refused",
                Attribute => "security_xattr_refused",
                SetId => "setid_refused",
            };
            Some(refusal(code, &[b"privileged"], ""))
        }),
    )
}

fn explain(problem: Problem, path: &[&[u8]]) -> Json {
    let (code, detail) = match problem {
        Problem::Name(NameError::Collision(keys)) => {
            return refused(
                keys.rules()
                    .map(|rule| refusal("host_collision", path, rule)),
            );
        }
        Problem::Name(name) => (
            match name {
                NameError::Forbidden { .. } => "host_forbidden_byte",
                NameError::Device => "host_reserved_name",
                NameError::Control => "adapter_reserved_name",
                _ => panic!("unexpected refusal {name:?}"),
            },
            hex::encode(path.last().unwrap()),
        ),
        Problem::Escape => ("symlink_escape", String::new()),
        Problem::Target | Problem::TargetUtf8(_) => ("symlink_target_not_plain", String::new()),
        Problem::HardLink => ("hardlink_target_not_regular", String::new()),
        _ => panic!("unexpected problem {problem:?}"),
    };
    refused([refusal(code, path, &detail)])
}

fn preflight(label: &str, input: &Json) -> Json {
    let mapping = match input.get("mapping").map(text) {
        Some("reversible") => Mapping::Reversible,
        None | Some("exact") => Mapping::Exact,
        _ => panic!("unknown mapping"),
    };
    let controls: Vec<_> = input
        .get("reserved_names")
        .into_iter()
        .flat_map(array)
        .map(text)
        .collect();
    let file = Source::File(b"verified");
    let mut paths: Vec<Vec<&[u8]>> = Vec::new();
    let mut entries = Vec::new();
    let mut add = |path: Vec<&'static [u8]>, kind| {
        let term = TermId::from_index(paths.len());
        paths.push(path.clone());
        entries.push(Input {
            term,
            path,
            kind,
            metadata: Metadata::default(),
        });
        term
    };
    let names: Vec<_> = input
        .get("path")
        .into_iter()
        .chain(input.get("paths").into_iter().flat_map(array))
        .map(|path| hex::decode(text(&path[0])).unwrap())
        .collect();
    if !names.is_empty() {
        for (i, name) in names.iter().enumerate() {
            paths.push(vec![name]);
            entries.push(Input {
                term: TermId::from_index(i),
                path: vec![name],
                kind: file,
                metadata: Metadata::default(),
            });
        }
    } else {
        // The description supplies partial inputs for the named tree fixtures.
        match label {
            "casefold-collision" => {
                add(vec![b"Readme"], file);
                add(vec![b"readme"], file);
            }
            "normalization-collision" => {
                add(vec!["é".as_bytes()], file);
                add(vec!["e\u{301}".as_bytes()], file);
            }
            "safe-operation-order" => {
                add(vec![b"docs"], Source::Directory);
                let regular = add(vec![b"docs", b"a"], file);
                add(vec![b"docs", b"b"], Source::Link(regular));
                add(vec![b"docs", b"c"], Source::Symbolic(b"a"));
            }
            "symbolic-link-escape" => {
                add(vec![b"docs"], Source::Directory);
                add(
                    vec![b"docs", b"link"],
                    Source::Symbolic(text(&input["target"]).as_bytes()),
                );
            }
            "symbolic-link-chain" => {
                add(vec![b"docs"], Source::Directory);
                add(vec![b"docs", b"a"], file);
                add(vec![b"docs", b"l1"], Source::Symbolic(b"a"));
                add(
                    vec![b"docs", b"l2"],
                    Source::Symbolic(text(&input["target"]).as_bytes()),
                );
            }
            "hard-link-to-symbolic-link" => {
                add(vec![b"docs"], Source::Directory);
                add(vec![b"docs", b"a"], file);
                assert_eq!(input["target"], stored(&[b"docs", b"link"]));
                let link = add(vec![b"docs", b"link"], Source::Symbolic(b"a"));
                add(vec![b"docs", b"hard"], Source::Link(link));
            }
            _ => panic!("unknown preflight input {label}"),
        }
    }
    match Plan::build(entries, mapping, &controls, flag(input, "symlinks")) {
        Ok(plan) => report(&plan),
        Err(Error::Entry { term, problem }) => explain(problem, &paths[term.index()]),
        Err(error) => panic!("{error}"),
    }
}

fn identity(name: &str) -> DirectoryId {
    DirectoryId {
        device: 1,
        inode: if name == "stage" {
            10
        } else {
            name.strip_prefix("dev1:ino").unwrap().parse().unwrap()
        },
    }
}

fn digest(name: &str) -> [u8; 32] {
    *blake3::hash(name.as_bytes()).as_bytes()
}

fn pin(value: &Json) -> TreePin {
    TreePin {
        root: identity(text(&value[0])),
        digest: digest(text(&value[1])),
    }
}

fn seen(tree: TreePin) -> ObservedTree {
    ObservedTree {
        root: tree.root,
        recheck: Ok(tree.root),
        digest: Ok(tree.digest),
    }
}

fn operation(input: &Json) -> &'static str {
    if let Some(expected) = input.get("expected") {
        return match identity(text(expected)).guard(
            identity(text(&input["observed"])),
            flag(input, "handle_relative"),
            flag(input, "no_follow"),
            flag(input, "child_is_symlink"),
        ) {
            Err(GuardError::Changed { .. }) => "directory_changed",
            Err(GuardError::Link) => "symlink_encountered",
            _ => panic!("unexpected resolution"),
        };
    }
    let primitives = &input["primitives"];
    if let Some(initial) = input.get("initial") {
        assert_eq!(text(initial), "absent");
        let atomic = flag(primitives, "no_replace");
        crate::v2::publication::require_fresh(false, atomic).unwrap();
        let present = input.get("publish").filter(|p| **p != Json::Null).map(pin);
        return match crate::v2::publication::require_fresh(present.is_some(), atomic) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => "destination_changed",
            _ => panic!("unexpected fresh publication decision"),
        };
    }
    assert!(flag(primitives, "exchange"));
    let original = pin(&input["authority"]);
    let planned = TreePin {
        root: identity("stage"),
        digest: digest(
            input
                .get("planned_staging_tree_digest")
                .map_or("new-tree", text),
        ),
    };
    let plan = ExchangePlan {
        parent: identity("dev1:ino1"),
        destination: "destination",
        staging: "private",
        algorithm: "symbolic",
        original,
        planned,
    };
    if flag(input, "exchange_performed") {
        let after = Observations {
            destination: Ok(seen(pin(&input["post_destination"]))),
            staging: match &input["displaced"] {
                Json::Null => Err(io::Error::other("verification omitted")),
                other => Ok(seen(pin(other))),
            },
        };
        // This checkpoint requests reversal. The subsequent identity guard
        // decides whether it is safe to attempt one.
        return match after.verification(plan) {
            Verification::Published => "publish_exchange_retain_displaced",
            Verification::Missing => "reverse_exchange_verification_missing",
            Verification::IdentityChanged | Verification::Mismatch => "reverse_exchange",
        };
    }
    let grant = ReplacementGrant {
        parent: plan.parent,
        destination: plan.destination,
        algorithm: plan.algorithm,
        original,
    };
    let staged = TreePin {
        digest: digest(
            input
                .get("observed_staging_tree_digest")
                .map_or("new-tree", text),
        ),
        ..planned
    };
    let before = Observations {
        destination: Ok(seen(original)),
        staging: Ok(seen(staged)),
    };
    if before.admits(plan, Some(grant)) {
        "exchange_authorized"
    } else {
        "staged_tree_mismatch"
    }
}

pub(in crate::v2) fn observe(case: &Json) -> Json {
    let input = &case["input"];
    if flag(input, "default_policy") {
        denied()
    } else if input.get("expected").is_some() || input.get("primitives").is_some() {
        Json::object([("decision", Json::from(operation(input)))])
    } else {
        preflight(text(&case["label"]), input)
    }
}
