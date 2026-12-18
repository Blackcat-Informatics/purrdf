// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared COSE header label, duplicate and common-value judgments.

use purrdf_lex::cbor::{self, Integer, Value};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HeaderProfile {
    Generic,
    GtsV1,
}

pub(super) const V1_MAX_CONTAINERS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum HeaderLabel<'a> {
    Integer(Integer),
    Text(&'a str),
}
impl<'a> HeaderLabel<'a> {
    pub(super) fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::Integer(integer) => Some(Self::Integer(*integer)),
            Value::Text(text) => Some(Self::Text(text)),
            _ => None,
        }
    }
}

pub(super) fn header_labels(
    headers: &[(Value, Value)],
    profile: HeaderProfile,
) -> Option<BTreeSet<HeaderLabel<'_>>> {
    let labels = unique_labels(headers)?;
    for (label, value) in headers {
        // RFC 9052 common-header value types, even for ignored metadata.
        match label.as_integer().map(Integer::get) {
            // RFC 9052 section 3.1: `alg` is an integer or a text string.
            Some(1) if value.as_integer().is_none() && !matches!(value, Value::Text(_)) => {
                return None;
            }
            Some(2) if value.as_array().is_none_or(Vec::is_empty) => {
                return None;
            }
            Some(3) if !valid_content_type(value, profile) => {
                return None;
            }
            Some(4..=6) if value.as_bytes().is_none() => return None,
            Some(7)
                if profile != HeaderProfile::GtsV1
                    || !(countersignature(value)
                        || value.as_array().is_some_and(|list| {
                            !list.is_empty() && list.iter().all(countersignature)
                        })) =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(labels)
}

fn unique_labels(headers: &[(Value, Value)]) -> Option<BTreeSet<HeaderLabel<'_>>> {
    let mut labels = BTreeSet::new();
    for (label, _) in headers {
        if !labels.insert(HeaderLabel::from_value(label)?) {
            return None;
        }
    }
    Some(labels)
}

fn countersignature(value: &Value) -> bool {
    let Some(
        [
            Value::Bytes(protected),
            Value::Map(unprotected),
            Value::Bytes(_),
        ],
    ) = value.as_array().map(Vec::as_slice)
    else {
        return false;
    };
    if unique_labels(unprotected).is_none() {
        return false;
    }
    // A COSE_Signature carries an empty or serialized protected header map.
    // Decode its shape without interpreting its countersignature parameters.
    protected.is_empty()
        || cbor::decode(protected, cbor::Limits::DEFAULT)
            .ok()
            .and_then(|value| value.into_map().ok())
            .is_some_and(|headers| unique_labels(&headers).is_some())
}

/// S1 §9.2 limits both integers and container depth, including in private
/// values. Only the surrounding header maps assign types to integer labels.
pub(super) fn valid_v1_protected(value: &Value, containers: usize) -> bool {
    match value {
        Value::Integer(integer) => i64::try_from(integer.get()).is_ok(),
        Value::Bytes(_) | Value::Text(_) | Value::Bool(_) | Value::Null => true,
        Value::Array(items) => containers.checked_sub(1).is_some_and(|remaining| {
            items
                .iter()
                .all(|item| valid_v1_protected(item, remaining))
        }),
        Value::Map(entries) => containers.checked_sub(1).is_some_and(|remaining| {
            entries.iter().all(|(key, value)| {
                (matches!(key, Value::Text(_))
                    || matches!(key, Value::Integer(integer) if i64::try_from(integer.get()).is_ok()))
                    && valid_v1_protected(value, remaining)
            })
        }),
        Value::Float(_) | Value::Simple(_) | Value::Tag(..) => false,
    }
}

/// RFC 9052 §3.1: a nonnegative CoAP content format, or exactly two
/// RFC 6838 §4.2 restricted names. Parameter syntax is not part of this
/// COSE textual pair. S1 §9.2 checks the text or unsigned integer type.
fn valid_content_type(value: &Value, profile: HeaderProfile) -> bool {
    match value {
        Value::Integer(integer) => integer.get() >= 0,
        Value::Text(text) => {
            profile == HeaderProfile::GtsV1
                || text.split_once('/').is_some_and(|(kind, subtype)| {
                    restricted_name(kind) && restricted_name(subtype)
                })
        }
        _ => false,
    }
}

/// The exact ABNF `ALPHA / DIGIT` followed by up to 126 of those characters
/// or `! # $ & - ^ _ . +`. Length is bytes; every admitted byte is ASCII.
fn restricted_name(name: &str) -> bool {
    let Some((first, rest)) = name.as_bytes().split_first() else {
        return false;
    };
    name.len() <= 127
        && first.is_ascii_alphanumeric()
        && rest.iter().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'&' | b'-' | b'^' | b'_' | b'.' | b'+'
                )
        })
}

pub(super) fn header_value(headers: &[(Value, Value)], label: i64) -> Option<&Value> {
    headers
        .iter()
        .find(|(key, _)| key.as_integer() == Some(label.into()))
        .map(|(_, value)| value)
}

pub(super) fn critical_labels<'a>(
    protected: &'a [(Value, Value)],
    labels: &BTreeSet<HeaderLabel<'a>>,
) -> Option<BTreeSet<HeaderLabel<'a>>> {
    let mut critical = BTreeSet::new();
    if let Some(value) = header_value(protected, 2) {
        let values = value.as_array()?;
        if values.is_empty() {
            return None;
        }
        for value in values {
            let label = HeaderLabel::from_value(value)?;
            if !critical.insert(label) || !labels.contains(&label) {
                return None;
            }
        }
    }
    Some(critical)
}
