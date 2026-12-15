// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A plain typed literal as a caller-supplied term value.

use purrdf_core::TermValue;
use purrdf_xsd::XsdDatatype;

/// The literal `lexical` of `datatype`, with no language tag or direction.
pub(crate) fn literal(lexical: &str, datatype: XsdDatatype) -> TermValue {
    TermValue::Literal {
        lexical_form: lexical.to_owned(),
        datatype: datatype.iri().to_owned(),
        language: None,
        direction: None,
    }
}
