// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Borrowed inspection of original rejected catalog data.

use super::{
    FnBlank, FnFunction, FnImpl, FnMapping, FnOutput, FnParam, FnParamMapping, FnReturnMapping,
    FnoCatalogInput,
};
use thin_rust_error::ErrorValue as V;

impl thin_rust_error::StructuredError for FnBlank {
    thin_rust_error::error_visit! {
        @record self { label, scope } => "fno-blank" {
            "label" => Text(&self.label), "scope" => Unsigned(u128::from(self.scope.ordinal())),
        }
    }
}

impl thin_rust_error::StructuredError for FnoCatalogInput {
    thin_rust_error::error_visit! {
        @record self { ontology_iri, document_iri, doc_label, banner, functions, params, implementations, mappings } => "fno-catalog-input" {
            "ontology_iri" => Identifier(&self.ontology_iri), "document_iri" => Identifier(&self.document_iri),
            "doc_label" => Record(&self.doc_label), "banner" => Record(&self.banner),
            "functions" => List(self.functions.iter().map(|item| V::Record(item))),
            "params" => List(self.params.iter().map(|item| V::Record(item))),
            "implementations" => List(self.implementations.iter().map(|item| V::Record(item))),
            "mappings" => List(self.mappings.iter().map(|item| V::Record(item))),
        }
    }
}

impl thin_rust_error::StructuredError for FnFunction {
    thin_rust_error::error_visit! {
        @record self { iri, label, description, kind_types, see_also, expects, output } => "fno-function" {
            "iri" => Identifier(&self.iri), "label" => Record(&self.label),
            "description" => Value(self.description.as_ref().map_or(V::Absent, |value| V::Record(value))),
            "kind_types" => List(self.kind_types.iter().map(|value| V::Identifier(value))),
            "see_also" => Value(self.see_also.as_deref().map_or(V::Absent, V::Identifier)),
            "expects" => List(self.expects.iter().map(|value| V::Identifier(value))), "output" => Record(&self.output),
        }
    }
}

impl thin_rust_error::StructuredError for FnOutput {
    thin_rust_error::error_visit! {
        @record self { iri, predicate, r#type, label, description } => "fno-output" {
            "iri" => Identifier(&self.iri), "predicate" => Value(self.predicate.as_deref().map_or(V::Absent, V::Identifier)),
            "type" => Identifier(&self.r#type), "label" => Value(self.label.as_ref().map_or(V::Absent, |value| V::Record(value))),
            "description" => Value(self.description.as_ref().map_or(V::Absent, |value| V::Record(value))),
        }
    }
}

impl thin_rust_error::StructuredError for FnParam {
    thin_rust_error::error_visit! {
        @record self { iri, predicate, r#type, required, label, description } => "fno-param" {
            "iri" => Identifier(&self.iri), "predicate" => Value(self.predicate.as_deref().map_or(V::Absent, V::Identifier)),
            "type" => Identifier(&self.r#type), "required" => Boolean(self.required),
            "label" => Value(self.label.as_ref().map_or(V::Absent, |value| V::Record(value))),
            "description" => Value(self.description.as_ref().map_or(V::Absent, |value| V::Record(value))),
        }
    }
}

impl thin_rust_error::StructuredError for FnImpl {
    thin_rust_error::error_visit! {
        @record self { iri, format, see_also } => "fno-implementation" {
            "iri" => Identifier(&self.iri), "format" => Text(&self.format), "see_also" => Identifier(&self.see_also),
        }
    }
}

impl thin_rust_error::StructuredError for FnMapping {
    thin_rust_error::error_visit! {
        @record self { node, label, function, implementation, parameter_mappings, return_mappings } => "fno-mapping" {
            "node" => Record(&self.node), "label" => Record(&self.label),
            "function" => Identifier(&self.function), "implementation" => Identifier(&self.implementation),
            "parameter_mappings" => List(self.parameter_mappings.iter().map(|item| V::Record(item))),
            "return_mappings" => List(self.return_mappings.iter().map(|item| V::Record(item))),
        }
    }
}

impl thin_rust_error::StructuredError for FnParamMapping {
    thin_rust_error::error_visit! {
        @record self { node, label, function_parameter, implementation_property } => "fno-param-mapping" {
            "node" => Record(&self.node), "label" => Record(&self.label),
            "function_parameter" => Identifier(&self.function_parameter), "implementation_property" => Text(&self.implementation_property),
        }
    }
}

impl thin_rust_error::StructuredError for FnReturnMapping {
    thin_rust_error::error_visit! {
        @record self { node, label, function_output, implementation_property } => "fno-return-mapping" {
            "node" => Record(&self.node), "label" => Record(&self.label),
            "function_output" => Identifier(&self.function_output), "implementation_property" => Text(&self.implementation_property),
        }
    }
}
