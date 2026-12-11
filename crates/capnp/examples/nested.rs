// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Adapt an independent recursive schema to the native RDF term contract.

use purrdf_capnp::{
    Error, Limits, Position, Term, TermSource, TermTarget, TermValueSource, import_nested,
    write_nested,
};
use purrdf_core::datatype::XSD_INTEGER;
use purrdf_events::TextDirection;

#[path = "support/generated/nested_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::expl_impl_clone_on_copy,
    clippy::needless_pass_by_ref_mut,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    clippy::used_underscore_binding,
    reason = "These are generated bindings. The schema documents transport members."
)]
mod nested_capnp;

use nested_capnp::{Orientation, expression};

struct Reader;

impl<'message> TermSource<'message> for Reader {
    type Node = expression::Reader<'message>;

    fn term(&self, node: Self::Node) -> Result<Term<'message, Self::Node>, Error> {
        use expression::Which;
        match node.which()? {
            Which::Absent(()) => Err(Error::Missing("application expression")),
            Which::Resource(iri) => Ok(Term::Iri(iri?.to_str()?)),
            Which::Node(blank) => {
                let blank = blank?;
                Ok(Term::Blank {
                    label: blank.get_name()?.to_str()?,
                    scope: blank.get_document(),
                })
            }
            Which::Scalar(value) => {
                let scalar = value?;
                let tag = scalar.get_tag()?.to_str()?;
                Ok(Term::Literal {
                    lexical: scalar.get_spelling()?.to_str()?,
                    datatype: scalar.get_type_iri()?.to_str()?,
                    language: (!tag.is_empty()).then_some(tag),
                    direction: match scalar.get_orientation()? {
                        Orientation::Undirected => None,
                        Orientation::LeftToRight => Some(TextDirection::Ltr),
                        Orientation::RightToLeft => Some(TextDirection::Rtl),
                    },
                })
            }
            Which::Quoted(triple) => {
                let triple = triple?;
                Ok(Term::Triple([
                    triple.get_source()?,
                    triple.get_relation()?,
                    triple.get_destination()?,
                ]))
            }
        }
    }
}

struct Writer<'builder>(expression::Builder<'builder>);

impl TermTarget for Writer<'_> {
    fn put(&mut self, path: &[Position], term: Term<'_, ()>) -> Result<(), Error> {
        let mut node = self.0.reborrow();
        for position in path {
            let expression::Which::Quoted(parent) = node.which()? else {
                return Err(Error::Missing("application expression parent"));
            };
            let parent = parent?;
            node = match position {
                Position::Subject => parent.get_source()?,
                Position::Predicate => parent.get_relation()?,
                Position::Object => parent.get_destination()?,
                _ => return Err(Error::Kind(*position)),
            };
        }
        match term {
            Term::Iri(iri) => node.set_resource(iri),
            Term::Blank { label, scope } => {
                let mut blank = node.init_node();
                blank.set_name(label);
                blank.set_document(scope);
            }
            Term::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let mut value = node.init_scalar();
                value.set_spelling(lexical);
                value.set_type_iri(datatype);
                if let Some(language) = language {
                    value.set_tag(language);
                }
                value.set_orientation(match direction {
                    None => Orientation::Undirected,
                    Some(TextDirection::Ltr) => Orientation::LeftToRight,
                    Some(TextDirection::Rtl) => Orientation::RightToLeft,
                });
            }
            Term::Triple(_) => {
                node.init_quoted();
            }
        }
        Ok(())
    }
}

const LINK: &str = "https://example.org/related";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let limits = Limits::default();
    let mut message = capnp::message::Builder::new_default();
    let mut root = message.init_root::<expression::Builder<'_>>().init_quoted();
    let mut blank = root.reborrow().init_source().init_node();
    blank.set_name("subject");
    blank.set_document(41);
    root.reborrow().init_relation().set_resource(LINK);
    let mut inner = root.init_destination().init_quoted();
    let mut blank = inner.reborrow().init_source().init_node();
    blank.set_name("subject");
    blank.set_document(41);
    inner.reborrow().init_relation().set_resource(LINK);
    let mut number = inner.init_destination().init_scalar();
    number.set_type_iri(XSD_INTEGER);
    number.set_spelling("007");

    let owned = import_nested(&Reader, message.get_root_as_reader()?, limits)?;
    drop(message);
    let mut output = capnp::message::Builder::new_default();
    let mut target = Writer(output.init_root());
    let receipt = write_nested(&TermValueSource, &owned, &mut target, limits)?;
    assert_eq!(receipt.terms, 7);
    let recovered = import_nested(&Reader, output.get_root_as_reader()?, limits)?;
    assert_eq!(recovered, owned);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_capnp::{Dimension, WriteError};
    use purrdf_core::ir::TermValue;

    #[test]
    fn unrelated_generated_reader_and_builder_round_trip_nested_terms() {
        main().unwrap();
    }

    #[test]
    fn target_is_untouched_on_preflight_and_has_no_receipt_after_callback_failure() {
        struct Refusing(bool);
        impl TermTarget for Refusing {
            fn put(&mut self, _: &[Position], _: Term<'_, ()>) -> Result<(), Error> {
                self.0 = true;
                Err(Error::Missing("native application output field"))
            }
        }
        let iri = TermValue::iri(LINK);
        let mut target = Refusing(false);
        let small = Limits {
            expanded_nodes: 0,
            ..Limits::default()
        };
        assert!(matches!(
            write_nested(&TermValueSource, &iri, &mut target, small),
            Err(WriteError::Preflight(Error::Limit {
                dimension: Dimension::ExpandedNodes,
                ..
            }))
        ));
        assert!(!target.0);
        assert!(matches!(
            write_nested(&TermValueSource, &iri, &mut target, Limits::default()),
            Err(WriteError::Emission(Error::Missing(_)))
        ));
        assert!(target.0);
    }
}
