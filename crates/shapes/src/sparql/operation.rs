// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original native failures of standalone SHACL SPARQL operations.

use purrdf_core::RdfDiagnostic;
use purrdf_sparql_eval::EvalError;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

use crate::error::{FailureClass, ShapesError};
use crate::shapes::ExpressionField;
use crate::term::Term;

/// The query rejected while loading a SHACL declaration. Byte offsets in the
/// native parser error refer to the complete query, including generated text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    declaration: QuerySite,
    query: String,
    cause: purrdf_sparql_algebra::ParseError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuerySite {
    Function {
        node: Term,
    },
    Validator {
        component: Term,
        node: Term,
        attachment: &'static str,
    },
    Constraint {
        shape: Term,
        node: Term,
    },
    Target {
        shape: Term,
        node: Term,
    },
    AskTarget {
        shape: Term,
        node: Term,
    },
    TargetType {
        node: Term,
    },
    Instance {
        shape: Term,
        node: Term,
        target_type: Term,
    },
    Rule {
        node: Term,
        has_focus: bool,
    },
    Expression {
        node: Term,
        key: &'static str,
        owner: Option<(ExpressionField, Term)>,
    },
}

impl StructuredError for QuerySite {
    thin_rust_error::error_visit! {
        Function { node } => "shacl-query-function" { "node" => Record(node), "rule" => Code("SPARQLFunction-query") },
        Validator { component, node, attachment } => "shacl-query-validator" { "component" => Record(component), "node" => Record(node), "attachment" => Identifier(attachment) },
        Constraint { shape, node } => "shacl-query-constraint" { "shape" => Record(shape), "node" => Record(node) },
        Target { shape, node } => "shacl-query-target" { "shape" => Record(shape), "node" => Record(node) },
        AskTarget { shape, node } => "shacl-query-target-ask" { "shape" => Record(shape), "node" => Record(node) },
        TargetType { node } => "shacl-query-target-declaration" { "node" => Record(node) },
        Instance { shape, node, target_type } => "shacl-query-target-instance" { "shape" => Record(shape), "node" => Record(node), "target_type" => Record(target_type) },
        Rule { node, has_focus } => "shacl-query-rule" { "node" => Record(node), "has_focus" => Boolean(*has_focus) },
        Expression { node, key, owner } => "shacl-query-expression" {
            "node" => Record(node),
            "key" => Code(key),
            "predicate" => Value(owner.as_ref().map_or(ErrorValue::Absent, |(field, _)| ErrorValue::Code(field.key()))),
            "owner" => Value(owner.as_ref().map_or(ErrorValue::Absent, |(_, term)| ErrorValue::Record(term))),
        },
    }
}

impl SyntaxError {
    pub(crate) fn capture(
        query: String,
        cause: purrdf_sparql_algebra::ParseError,
        site: impl FnOnce() -> Result<QuerySite, purrdf_lex::allocation::StorageError>,
    ) -> Result<Box<Self>, purrdf_lex::allocation::StorageError> {
        use purrdf_lex::allocation::{Memory, Resident};
        if let purrdf_sparql_algebra::ParseError::Storage(error) = cause {
            return Err(error);
        }
        Memory::new(&mut Resident).boxed(Self {
            declaration: site()?,
            query,
            cause,
        })
    }

    pub(crate) fn input(&self) -> (&str, &purrdf_sparql_algebra::ParseError) {
        (&self.query, &self.cause)
    }

    pub(crate) fn attach_expression_owner(&mut self, field: ExpressionField, shape: Term) {
        if let QuerySite::Expression { owner, .. } = &mut self.declaration {
            // Nested expressions keep the innermost declaration that owns the query.
            owner.get_or_insert((field, shape));
        }
    }
}

impl StructuredError for SyntaxError {
    thin_rust_error::error_visit! {
        @record self { declaration, query, cause } => "shacl-query-syntax" {
            "declaration" => Record(&self.declaration),
            "query" => Text(&self.query),
            "cause" => Cause(&self.cause),
        }
    }
}

impl std::error::Error for SyntaxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.declaration {
            QuerySite::Function { node } => {
                return write!(
                    f,
                    "the sh:SPARQLFunction {node}: sh:SPARQLFunction <{node}> has an unparsable body query: {} [syntax rule SPARQLFunction-query]",
                    self.cause
                );
            }
            QuerySite::Validator {
                component, node, ..
            } => write!(
                f,
                "component {component} validator {node} has an unparsable query"
            )?,
            QuerySite::Constraint { shape, .. } => write!(
                f,
                "sh:sparql constraint on shape {shape} has an unparsable sh:select query"
            )?,
            QuerySite::Target { shape, .. } => write!(
                f,
                "sh:SPARQLTarget on shape {shape} has an unparsable sh:select query"
            )?,
            QuerySite::AskTarget { shape, node } => write!(
                f,
                "sh:SPARQLTarget {node} on shape {shape} has an unparsable sh:ask query"
            )?,
            QuerySite::TargetType { node } => write!(
                f,
                "sh:SPARQLTargetType {node} has an unparsable sh:select query"
            )?,
            QuerySite::Instance {
                shape, target_type, ..
            } => write!(
                f,
                "sh:target instance of {target_type} on shape {shape} has an unparsable sh:select query"
            )?,
            QuerySite::Rule { node, .. } => {
                write!(f, "SPARQL rule {node} has an unparsable sh:construct query")?;
            }
            QuerySite::Expression { node, key, owner } => {
                if let Some((field, shape)) = owner {
                    write!(f, "{field} {shape} is not a well-formed node expression: ")?;
                }
                write!(f, "{key} node expression on {node} has an unparsable query")?;
            }
        }
        write!(f, ": {}", self.cause)
    }
}

impl crate::shapes::Parser<'_> {
    pub(crate) fn refuse_syntax(
        &self,
        query: &str,
        cause: purrdf_sparql_algebra::ParseError,
        site: impl FnOnce() -> Result<QuerySite, purrdf_lex::allocation::StorageError>,
    ) -> String {
        if let purrdf_sparql_algebra::ParseError::Storage(error) = cause {
            return self.retain_native_refusal(ShapesError::Storage(error));
        }
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        let refusal = memory
            .string(query)
            .and_then(|query| SyntaxError::capture(query, cause, site));
        self.retain_native_refusal(
            refusal.map_or_else(ShapesError::Storage, ShapesError::SparqlSyntax),
        )
    }
}

/// A native SPARQL failure together with the SHACL operation that encountered it.
/// The original cause remains available through standard error sources and
/// borrowed structured inspection, including after the input owners are dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationError {
    operation: Operation,
    cause: Cause,
    class: FailureClass,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Operation {
    Aggregate(String),
    ValueComparison(&'static str),
    Environment,
    Binding,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Cause {
    Evaluation(EvalError),
    Binding(RdfDiagnostic),
}

impl OperationError {
    pub(super) fn aggregate(name: &str, cause: EvalError) -> ShapesError {
        Self::evaluation(Operation::Aggregate(name.to_owned()), cause)
    }

    pub(super) fn environment(cause: EvalError) -> ShapesError {
        Self::evaluation(Operation::Environment, cause)
    }

    pub(super) fn value_comparison(name: &'static str, cause: EvalError) -> ShapesError {
        Self::evaluation(Operation::ValueComparison(name), cause)
    }

    fn evaluation(operation: Operation, cause: EvalError) -> ShapesError {
        let class = if cause.is_native_storage_failure()
            || cause
                .code()
                .is_some_and(EvalError::diagnostic_requires_propagation)
        {
            FailureClass::Processor
        } else {
            FailureClass::Evaluation
        };
        ShapesError::SparqlOperation(Box::new(Self {
            operation,
            cause: Cause::Evaluation(cause),
            class,
        }))
    }

    pub(super) fn binding(cause: RdfDiagnostic) -> ShapesError {
        let class = if cause.storage_error().is_some()
            || EvalError::diagnostic_requires_propagation(&cause.code)
        {
            FailureClass::Processor
        } else {
            FailureClass::Evaluation
        };
        ShapesError::SparqlOperation(Box::new(Self {
            operation: Operation::Binding,
            cause: Cause::Binding(cause),
            class,
        }))
    }

    pub(crate) const fn failure_class(&self) -> FailureClass {
        self.class
    }
}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.operation {
            Operation::Aggregate(name) => write!(f, "aggregate {name} evaluation error: ")?,
            Operation::ValueComparison(name) => write!(f, "{name} evaluation error: ")?,
            Operation::Environment => f.write_str("extension environment: ")?,
            Operation::Binding => {}
        }
        match &self.cause {
            Cause::Evaluation(cause) => cause.fmt(f),
            Cause::Binding(cause) => cause.fmt(f),
        }
    }
}

impl std::error::Error for OperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match &self.cause {
            Cause::Evaluation(cause) => cause,
            Cause::Binding(cause) => cause,
        })
    }
}

impl StructuredError for OperationError {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        match &self.operation {
            Operation::Aggregate(name) => {
                visitor.variant("shapes-sparql-aggregate");
                visitor.value(Some("aggregate"), ErrorValue::Text(name));
            }
            Operation::Environment => visitor.variant("shapes-sparql-environment"),
            Operation::ValueComparison(name) => {
                visitor.variant("shapes-sparql-value-comparison");
                visitor.value(Some("function"), ErrorValue::Text(name));
            }
            Operation::Binding => visitor.variant("shapes-sparql-function-binding"),
        }
        visitor.value(
            Some("cause"),
            ErrorValue::Cause(match &self.cause {
                Cause::Evaluation(cause) => cause,
                Cause::Binding(cause) => cause,
            }),
        );
    }
}
