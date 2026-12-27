// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The `purrdf` command line as a contract: the help and version text, the usage errors,
//! and the refusals each paired with the neighbouring input that must still be accepted.
//!
//! The command line is read in process through `purrdf_cli::check_command_line`, which
//! reads only the arguments it is given, so every case is independent of the host.

use std::ffi::OsString;

use purrdf_cli::{CommandLineExit, check_command_line};

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// The ending of a command line that does not run a command.
fn ends(args: &[&str]) -> CommandLineExit {
    match check_command_line(&os(args)) {
        Err(exit) => exit,
        Ok(()) => panic!("{args:?} was accepted but ends the process"),
    }
}

fn block(args: &[OsString], exit: &CommandLineExit) -> String {
    let shown: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    format!(
        "argv: {}\nstatus: {}\n--- stdout\n{}--- stderr\n{}\n",
        shown.join(" "),
        exit.status,
        exit.stdout,
        exit.stderr
    )
}

/// Every command path, found by following the `Commands:` list of each command's help.
fn command_paths() -> Vec<Vec<String>> {
    let mut paths = vec![Vec::new()];
    let mut next = 0;
    while next < paths.len() {
        let path = paths[next].clone();
        next += 1;
        let mut args: Vec<&str> = path.iter().map(String::as_str).collect();
        args.push("--help");
        let help = ends(&args).stdout;
        let names = help
            .lines()
            .skip_while(|line| *line != "Commands:")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_whitespace().next())
            .filter(|name| *name != "help");
        for name in names {
            let mut child = path.clone();
            child.push(name.to_owned());
            paths.push(child);
        }
    }
    paths
}

/// The `-h`, `--help`, `--version` and `help` text of every command, frozen. The text a
/// person reads is the interface, so a change to it is reviewed as a golden difference.
#[test]
fn help_and_version_text_of_every_command_is_frozen() {
    let mut out = String::new();
    for path in command_paths() {
        for flag in ["-h", "--help"] {
            let mut args = os(&path.iter().map(String::as_str).collect::<Vec<_>>());
            args.push(OsString::from(flag));
            out.push_str(&block(
                &args,
                &ends(
                    &args
                        .iter()
                        .map(|a| a.to_str().unwrap_or(""))
                        .collect::<Vec<_>>(),
                ),
            ));
        }
    }
    for args in [
        &["--version"][..],
        &["-V"],
        &["convert", "--version"],
        &["pack", "verify", "--version"],
        &["help"],
        &["help", "convert"],
        &["help", "pack", "verify"],
        &["pack"],
        &["word-id"],
    ] {
        out.push_str(&block(&os(args), &ends(args)));
    }
    purrdf_testkit::assert_golden!("command_line_help.txt", &out);
}

/// Every command named in the root help is reachable through the `help` subcommand and
/// prints what `--help` prints.
#[test]
fn help_subcommand_prints_what_help_flag_prints() {
    for path in command_paths() {
        let names: Vec<&str> = path.iter().map(String::as_str).collect();
        let mut via_flag = names.clone();
        via_flag.push("--help");
        let mut via_word = vec!["help"];
        via_word.extend(&names);
        if names.is_empty() {
            continue;
        }
        let flag = ends(&via_flag);
        let word = ends(&via_word);
        assert_eq!(word.stdout, flag.stdout, "help for {names:?}");
        assert_eq!(word.status, 0);
    }
}

const USAGE_ERRORS: &[&[&str]] = &[
    &[],
    &["--bogus"],
    &["bogus"],
    &["-x"],
    &["convert", "--nonexistent-flag"],
    &["convert", "-x"],
    &["convert", "a", "b", "c"],
    &["convert", "--from"],
    &["convert", "--from", "notaformat"],
    &["convert", "--from", "turtle", "--from", "trig"],
    &["convert", "--to", "nope"],
    &["convert", "--gts-safe-read=1"],
    &[
        "convert",
        "--entailment",
        "rdfs",
        "--report=out.json",
        "--report=again.json",
    ],
    &["convert", "--transport", "zip"],
    &["convert", "--canonical-search", "5"],
    &["convert", "--canonicalization-receipts", "-"],
    &[
        "convert",
        "--canonical-search",
        "5",
        "--canonicalization-receipts",
        "-",
        "--canonical-search",
        "6",
    ],
    &["--loss-ledger", "x", "convert"],
    &["query"],
    &["query", "--data"],
    &["query", "--data", "x.ttl"],
    &["query", "--data", "x.ttl", "--data", "y.ttl", "q"],
    &["query", "--data", "x.ttl", "q", "--fuel", "notanumber"],
    &["query", "--data", "x.ttl", "q", "--fuel", "-1"],
    &["query", "--data", "x.ttl", "q", "--results-format", "nope"],
    &["query", "--data", "x.ttl", "q", "--max-answers"],
    &["query", "--data", "x.ttl", "q", "extra"],
    &["query", "--data", "x.ttl", "q", "--", "extra"],
    &["query", "--data", "x.ttl", "q", "--xpath-regex", "nope"],
    &["query", "--data", "x.ttl", "q", "--explain="],
    &["entails", "--regime", "rdfs"],
    &["entails", "--premise", "p.ttl"],
    &["entails", "--regime", "nope", "--premise", "p.ttl"],
    &[
        "entails",
        "--regime",
        "rdfs",
        "--premise",
        "p.ttl",
        "--conclusion",
        "c.ttl",
        "--pattern",
        "q.ttl",
    ],
    &["pack"],
    &["pack", "bogus"],
    &["shacl"],
    &["shacl", "bogus"],
    &["word-id"],
    &["word-id", "encode", "--from"],
    &["word-id", "encode", "--to", "nope"],
    &["word-id", "shorten", "--from", "hex"],
    &["word-id", "help", "nope"],
    &["help", "nope"],
    &["node-expr", "--shapes", "s.ttl", "--focus", "x"],
    &[
        "node-expr",
        "--shapes",
        "s.ttl",
        "--focus",
        "x",
        "--expr",
        "a",
        "--expr-at",
        "b",
    ],
    &[
        "glob-set",
        "--mode",
        "text",
        "--surface",
        "literal",
        "--max-work",
        "5",
    ],
    &[
        "glob-set",
        "--mode",
        "nope",
        "--surface",
        "literal",
        "--max-work",
        "5",
        "v",
    ],
    &[
        "glob-set",
        "--mode",
        "text",
        "--surface",
        "literal",
        "--max-work",
        "x",
        "v",
    ],
    &["convert", "--help", "--nonexistent"],
    &["validate", "--shapes", "s.ttl", "--shapes-from"],
];

/// The text and status of a corpus of malformed command lines, frozen: the option, the
/// offending value and the legal values each diagnostic names, and status 2 for all.
#[test]
fn usage_errors_are_frozen_and_exit_two() {
    let mut out = String::new();
    for args in USAGE_ERRORS {
        let os_args = os(args);
        let Err(exit) = check_command_line(&os_args) else {
            panic!("{args:?} is a well-formed command line; the corpus holds only refusals");
        };
        out.push_str(&block(&os_args, &exit));
    }
    purrdf_testkit::assert_golden!("command_line_usage_errors.txt", &out);
}

/// The values an option accepts, read from the refusal of a value outside its set.
fn allowed(command: &str, option: &str) -> Vec<String> {
    let exit = ends(&[command, option, "no-such-value"]);
    let Some((_, listed)) = exit.stderr.split_once("allowed: ") else {
        panic!("{command} {option} lists no values: {}", exit.stderr);
    };
    let listed = listed.lines().next().unwrap_or_default();
    listed.split(", ").map(str::to_owned).collect()
}

/// The conversions the command offers are a contract: a script names these formats and
/// profiles, so a set that shrinks or grows is a change of the interface.
#[test]
fn the_offered_conversions_are_the_complete_set() {
    const RDF: [&str; 9] = [
        "turtle",
        "trig",
        "ntriples",
        "nquads",
        "rdfxml",
        "trix",
        "hextuples",
        "jsonld",
        "yamlld",
    ];
    const LIFT: [&str; 10] = [
        "lpg-csv",
        "neo4j-csv",
        "open-cypher",
        "graphml",
        "csvw-exact",
        "croissant-1.1",
        "ro-crate-1.3",
        "datacite-4.6",
        "dcat-3",
        "frictionless-data-package-1",
    ];
    // These profiles are written only; no lift reads them.
    const WRITE_ONLY: [&str; 6] = [
        "csvw-terms",
        "okf-terms",
        "obo-graphs",
        "skos",
        "dcat-rdf",
        "void",
    ];
    let set = |parts: &[&[&str]]| {
        let mut names: Vec<String> = parts.concat().into_iter().map(str::to_owned).collect();
        names.sort_unstable();
        names
    };
    let carriers = set(&[&RDF, &["pack", "gts"]]);
    for (command, option, expected) in [
        ("convert", "--from", carriers.clone()),
        ("convert", "--to", carriers.clone()),
        (
            "query",
            "--results-format",
            set(&[&["json", "xml", "csv", "tsv"], &RDF]),
        ),
        ("validate", "--from", carriers.clone()),
        ("validate", "--format", set(&[&RDF, &["sarif"]])),
        ("project", "--from", carriers),
        ("project", "--profile", set(&[&LIFT, &WRITE_ONLY])),
        ("lift", "--profile", set(&[&LIFT])),
        ("lift", "--to", set(&[&RDF])),
    ] {
        let mut offered = allowed(command, option);
        offered.sort_unstable();
        assert_eq!(offered, expected, "{command} {option}");
    }
    let yaml_source: Vec<Vec<String>> = command_paths()
        .into_iter()
        .filter(|path| path.len() == 2 && path[0] == "yaml-source")
        .collect();
    assert_eq!(
        yaml_source,
        [
            ["yaml-source", "export"].map(str::to_owned),
            ["yaml-source", "reconstruct"].map(str::to_owned),
        ]
    );
}

/// One refusal and the neighbouring valid input that must still be accepted.
struct Pair {
    refusal: &'static str,
    invalid: &'static [&'static str],
    /// A fragment of the refusal's text: the option, the value or the legal values.
    names: &'static [&'static str],
    valid: &'static [&'static str],
}

const PAIRS: &[Pair] = &[
    Pair {
        refusal: "an unknown option",
        invalid: &["convert", "--nonexistent-flag"],
        names: &["unknown argument '--nonexistent-flag'"],
        valid: &["convert", "--canonical"],
    },
    Pair {
        refusal: "a missing required option",
        invalid: &["query", "ASK {}"],
        names: &["missing required arguments", "--data <DATA>"],
        valid: &["query", "--data", "d.ttl", "ASK {}"],
    },
    Pair {
        refusal: "a conflicting pair",
        invalid: &[
            "entails",
            "--regime",
            "rdfs",
            "--premise",
            "p.ttl",
            "--conclusion",
            "c.ttl",
            "--pattern",
            "q.ttl",
        ],
        names: &["cannot be used together", "--pattern <FILE>"],
        valid: &[
            "entails",
            "--regime",
            "rdfs",
            "--premise",
            "p.ttl",
            "--conclusion",
            "c.ttl",
        ],
    },
    Pair {
        refusal: "an out-of-set enum value",
        invalid: &["convert", "--to", "nope"],
        names: &["the value 'nope' for --to <TO>", "allowed: turtle, trig,"],
        valid: &["convert", "--to", "turtle"],
    },
    Pair {
        refusal: "an alias of an enum value",
        invalid: &["convert", "--to", "TTL"],
        names: &["the value 'TTL' for --to <TO>"],
        valid: &["convert", "--to", "ttl"],
    },
    Pair {
        refusal: "a repeated single-valued option",
        invalid: &["convert", "--from", "turtle", "--from", "trig"],
        names: &["the option --from <FROM> may be given only once"],
        valid: &["convert", "--from", "turtle"],
    },
    Pair {
        refusal: "a repeated optional-value option",
        invalid: &[
            "convert",
            "--entailment",
            "rdfs",
            "--report=a",
            "--report=b",
        ],
        names: &["the option --report[=<PATH>] may be given only once"],
        valid: &["convert", "--entailment", "rdfs", "--report=a"],
    },
    Pair {
        refusal: "a missing value after an option",
        invalid: &["query", "--data"],
        names: &["no value was given for --data <DATA>"],
        valid: &["query", "--data", "d.ttl", "ASK {}"],
    },
    Pair {
        refusal: "a missing value before the next option",
        invalid: &["convert", "--from", "--canonical"],
        names: &["no value was given for --from <FROM>", "allowed:"],
        valid: &["convert", "--from", "turtle", "--canonical"],
    },
    Pair {
        refusal: "a value attached to a switch",
        invalid: &["convert", "--canonical=yes"],
        names: &["the option --canonical takes no value, but 'yes' was given"],
        valid: &["convert", "--canonical"],
    },
    Pair {
        refusal: "an optional value taking the next word",
        invalid: &["--loss-ledger", "out.txt", "convert"],
        names: &["no subcommand is named 'out.txt'"],
        valid: &["--loss-ledger=out.txt", "convert"],
    },
    Pair {
        refusal: "a malformed number",
        invalid: &["query", "--data", "d.ttl", "ASK {}", "--fuel", "many"],
        names: &["the value 'many' for --fuel <UNITS>", "invalid digit"],
        valid: &["query", "--data", "d.ttl", "ASK {}", "--fuel", "10"],
    },
    Pair {
        refusal: "a surplus positional argument",
        invalid: &["convert", "a", "b", "c"],
        names: &["unknown argument 'c'"],
        valid: &["convert", "a", "b"],
    },
    Pair {
        refusal: "a dangling option after the terminator is not one",
        invalid: &["query", "--data", "d.ttl", "-q"],
        names: &["unknown argument '-q'"],
        valid: &["query", "--data", "d.ttl", "--", "-q"],
    },
    Pair {
        refusal: "a subcommand that does not exist",
        invalid: &["pack", "bogus"],
        names: &["no subcommand is named 'bogus'"],
        valid: &["pack", "verify", "p.pack"],
    },
    Pair {
        refusal: "a relation between two options",
        invalid: &["convert", "--canonical-search", "5"],
        names: &[
            "the option --canonical-search <CANONICAL_SEARCH> needs",
            "--canonicalization-receipts <DEST>",
        ],
        valid: &[
            "convert",
            "--canonical-search",
            "5",
            "--canonicalization-receipts",
            "-",
        ],
    },
];

#[test]
fn every_refusal_names_its_cause_and_its_valid_neighbour_is_accepted() {
    for pair in PAIRS {
        let exit = ends(pair.invalid);
        assert_eq!(exit.status, 2, "{}: a refusal exits 2", pair.refusal);
        assert!(
            exit.stdout.is_empty(),
            "{}: a refusal writes no stdout",
            pair.refusal
        );
        for name in pair.names {
            assert!(
                exit.stderr.contains(name),
                "{}: the diagnostic names `{name}`; got:\n{}",
                pair.refusal,
                exit.stderr
            );
        }
        if let Err(exit) = check_command_line(&os(pair.valid)) {
            panic!(
                "{}: the neighbouring input {:?} was refused:\n{}",
                pair.refusal, pair.valid, exit.stderr
            );
        }
    }
}

/// A value that begins with a hyphen is the value of an option declared to take one, and
/// everything after `--` is positional.
#[test]
fn hyphen_values_and_the_terminator_are_values() {
    for args in [
        &["query", "--data", "d.ttl", "ASK {}", "--entropy-seed", "-1"][..],
        &[
            "query",
            "--data",
            "d.ttl",
            "ASK {}",
            "--now=-0001-01-01T00:00:00Z",
        ],
        &["convert", "--", "-in.ttl", "-out.nt"],
    ] {
        if let Err(exit) = check_command_line(&os(args)) {
            panic!("{args:?} was refused:\n{}", exit.stderr);
        }
    }
    let exit = ends(&["convert", "-in.ttl"]);
    assert!(exit.stderr.contains("unknown argument '-in.ttl'"));
}

#[cfg(unix)]
mod non_utf8 {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn bytes(raw: &[u8]) -> OsString {
        OsString::from_vec(raw.to_vec())
    }

    /// A text option refuses an argument that is not UTF-8, naming the option.
    #[test]
    fn a_text_value_must_be_utf8() {
        let args = vec![
            OsString::from("convert"),
            OsString::from("--from"),
            bytes(b"tur\xffle"),
        ];
        let exit = check_command_line(&args).expect_err("refused");
        assert_eq!(exit.status, 2);
        assert!(
            exit.stderr
                .contains("the value for --from <FROM> is not valid UTF-8 text"),
            "{}",
            exit.stderr
        );
    }

    /// A path option takes the same bytes: a file name need not be text.
    #[test]
    fn a_path_value_need_not_be_utf8() {
        let args = vec![
            OsString::from("--jsonld-options"),
            bytes(b"options\xff.json"),
            OsString::from("convert"),
        ];
        if let Err(exit) = check_command_line(&args) {
            panic!("a non-UTF-8 path was refused:\n{}", exit.stderr);
        }
    }
}
