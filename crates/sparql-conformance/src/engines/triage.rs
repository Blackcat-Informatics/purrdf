// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The triage ledger: every run result that is not a pass names where the fault
//! lies and the specification clause that decides it.

use std::collections::BTreeMap;

use purrdf_conformance_kit::outcome::{OutcomeKind, Record};
use purrdf_lex::json::{self, Value};

use super::EngineError;

/// Where a disagreement is decided to lie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Classification {
    /// PurRDF departs from the cited clause.
    PurrdfDefect,
    /// The engine departs from the cited clause.
    EngineDefect,
    /// The cited clause permits both behaviours.
    SpecificationAllowed,
}

impl Classification {
    /// The spelling the ledger and reports use.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::PurrdfDefect => "purrdf-defect",
            Self::EngineDefect => "engine-defect",
            Self::SpecificationAllowed => "specification-allowed",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        [
            Self::PurrdfDefect,
            Self::EngineDefect,
            Self::SpecificationAllowed,
        ]
        .into_iter()
        .find(|classification| classification.token() == token)
    }
}

/// One run result that is not a pass: the engine, the case under one profile and
/// the observed category.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Disagreement {
    /// Engine name.
    pub engine: String,
    /// Case IRI.
    pub case: String,
    /// Catalog profile.
    pub profile: String,
    /// The SHA-256 of the normalized difference the run observed.
    pub difference: String,
}

/// One ledger entry: a decision covering every named case under one profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    engine: String,
    profile: String,
    cases: Vec<(String, String)>,
    /// The decision.
    pub classification: Classification,
    /// The specification clause that decides it.
    pub clause: String,
    /// Why the clause decides it.
    pub rationale: String,
}

/// The parsed ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triage {
    entries: Vec<Entry>,
}

fn text(value: &Value, name: &str) -> Result<String, EngineError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Triage(format!("entry field `{name}` is absent or empty")))
}

fn cases(entry: &Value) -> Result<Vec<(String, String)>, EngineError> {
    let cases = entry
        .get("cases")
        .and_then(Value::as_array)
        .ok_or_else(|| EngineError::Triage("entry `cases` is absent".to_owned()))?
        .iter()
        .map(|case| Ok((text(case, "case")?, text(case, "difference")?)))
        .collect::<Result<Vec<_>, EngineError>>()?;
    if cases.is_empty() {
        return Err(EngineError::Triage("an entry covers no case".to_owned()));
    }
    Ok(cases)
}

impl Triage {
    /// Refuse a ledger that holds entries for an engine the run does not include.
    ///
    /// # Errors
    /// Names the first ledger engine that is not among `engines`.
    pub fn require_runs<'a>(
        &self,
        engines: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), EngineError> {
        let known: Vec<&str> = engines.into_iter().collect();
        match self
            .entries
            .iter()
            .find(|entry| !known.contains(&entry.engine.as_str()))
        {
            Some(entry) => Err(EngineError::Triage(format!(
                "the triage ledger names {}, which has no run",
                entry.engine
            ))),
            None => Ok(()),
        }
    }

    /// Read the ledger.
    ///
    /// # Errors
    /// Refuses malformed JSON, an unknown classification, an empty rationale or a
    /// clause that is not a specification URL.
    pub fn parse(bytes: &[u8]) -> Result<Self, EngineError> {
        let root = json::read_slice(bytes, json::Limits::DEFAULT)
            .map_err(|error| EngineError::Triage(error.to_string()))?;
        let entries = root
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| EngineError::Triage("`entries` is absent".to_owned()))?
            .iter()
            .map(|entry| {
                let token = text(entry, "classification")?;
                let clause = text(entry, "clause")?;
                if !clause.starts_with("https://www.w3.org/") {
                    return Err(EngineError::Triage(format!(
                        "`{clause}` is not a W3C specification clause"
                    )));
                }
                Ok(Entry {
                    engine: text(entry, "engine")?,
                    profile: text(entry, "profile")?,
                    cases: cases(entry)?,
                    classification: Classification::parse(&token).ok_or_else(|| {
                        EngineError::Triage(format!("unknown classification `{token}`"))
                    })?,
                    clause,
                    rationale: text(entry, "rationale")?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { entries })
    }

    /// Match every disagreement of one run to exactly one entry.
    ///
    /// An entry names each case with the digest of the normalized difference the
    /// run observed, so a failure that changes no longer matches its rationale.
    ///
    /// # Errors
    /// Refuses a disagreement with no entry, a disagreement covered twice, an
    /// entry naming a case that did not disagree, and an entry whose recorded
    /// difference is not the one observed.
    pub fn assign<'a>(
        &'a self,
        engine: &str,
        disagreements: &[Disagreement],
    ) -> Result<BTreeMap<Disagreement, &'a Entry>, EngineError> {
        let mut assigned = BTreeMap::new();
        for entry in self.entries.iter().filter(|entry| entry.engine == engine) {
            for (case, difference) in &entry.cases {
                let Some(found) = disagreements
                    .iter()
                    .find(|found| found.case == *case && found.profile == entry.profile)
                else {
                    return Err(EngineError::Triage(format!(
                        "{engine}: {case} under {} did not disagree, so no entry may name it",
                        entry.profile
                    )));
                };
                if found.difference != *difference {
                    return Err(EngineError::Triage(format!(
                        "{engine}: {case} under {} now differs as {} where the entry recorded {difference}",
                        entry.profile, found.difference
                    )));
                }
                if assigned.insert(found.clone(), entry).is_some() {
                    return Err(EngineError::Triage(format!(
                        "{engine}: {case} under {} is triaged twice",
                        entry.profile
                    )));
                }
            }
        }
        let missing: Vec<String> = disagreements
            .iter()
            .filter(|disagreement| !assigned.contains_key(*disagreement))
            .map(|missing| {
                format!(
                    "{} under {} ({})",
                    missing.case, missing.profile, missing.difference
                )
            })
            .collect();
        if !missing.is_empty() {
            return Err(EngineError::Triage(format!(
                "{engine}: {} disagreements have no triage entry:\n{}",
                missing.len(),
                missing.join("\n")
            )));
        }
        Ok(assigned)
    }
}

/// The disagreements of one engine run: every record that did not establish its
/// declared outcome and was not an honest report of a capability the engine does
/// not declare.
#[must_use]
pub fn disagreements(engine: &str, records: &[Record]) -> Vec<Disagreement> {
    records
        .iter()
        .filter(|record| !record.passed && record.observed.kind != OutcomeKind::Unsupported)
        .map(|record| Disagreement {
            engine: engine.to_owned(),
            case: record.case.clone(),
            profile: record.profile.clone(),
            difference: record
                .artifacts
                .iter()
                .find_map(|artifact| artifact.strip_prefix("sha256:"))
                .unwrap_or_default()
                .to_owned(),
        })
        .collect()
}
