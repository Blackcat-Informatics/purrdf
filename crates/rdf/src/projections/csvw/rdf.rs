// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Normative CSVW-to-RDF conversion.

use super::table::{resolve_term, table_fragment_iri};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use purrdf_core::collections::{ListVocab, try_build_rdf_list};
use purrdf_core::{BlankScope, RdfDataset, RdfDatasetBuilder, RdfLiteral, TermId};
use purrdf_iri::percent;
use purrdf_lex::json::{Object, Value};

use super::super::{ProjectionError, ProjectionErrorKind};
use super::config::{CsvwConfig, CsvwMode};
use super::model::{CsvwAnnotations, CsvwCell, CsvwRow, CsvwTable, CsvwTableGroup};

pub(crate) fn table_group_to_rdf(
    group: &CsvwTableGroup,
    config: &CsvwConfig,
) -> Result<Arc<RdfDataset>, ProjectionError> {
    let mut converter = Converter {
        builder: RdfDatasetBuilder::new(),
        config,
        blank_counter: 0,
    };
    converter.convert(group)?;
    converter.builder.freeze().map_err(ProjectionError::from)
}

struct Converter<'a> {
    builder: RdfDatasetBuilder,
    config: &'a CsvwConfig,
    blank_counter: u64,
}

impl Converter<'_> {
    fn convert(&mut self, group: &CsvwTableGroup) -> Result<(), ProjectionError> {
        let standard = self.config.mode() == CsvwMode::Standard;
        let group_node = if standard {
            Some(match &group.rdf_id {
                Some(id) => self.builder.intern_iri(id)?,
                None => self.blank("group")?,
            })
        } else {
            None
        };
        if let Some(group_node) = group_node {
            self.type_quad(group_node, "TableGroup")?;
            self.emit_annotations(group_node, &group.annotations)?;
        }
        for (table_index, table) in group.tables.iter().enumerate() {
            if table.suppress_output {
                continue;
            }
            let table_node = if standard {
                Some(match &table.id {
                    Some(id) => self.builder.intern_iri(id)?,
                    None => self.blank(&format!("table-{table_index}"))?,
                })
            } else {
                None
            };
            if let (Some(group_node), Some(table_node)) = (group_node, table_node) {
                let table_predicate = self.csvw("table")?;
                self.quad(group_node, table_predicate, table_node)?;
                self.type_quad(table_node, "Table")?;
                let url = self.builder.intern_iri(&table.url)?;
                let url_predicate = self.csvw("url")?;
                self.quad(table_node, url_predicate, url)?;
                for comment in &table.comments {
                    let literal = self.simple_literal(comment)?;
                    let comment_predicate = self.rdfs("comment")?;
                    self.quad(table_node, comment_predicate, literal)?;
                }
                self.emit_annotations(table_node, &table.annotations)?;
            }
            for row in &table.rows {
                self.convert_row(table, row, table_node, table_index)?;
            }
        }
        Ok(())
    }

    fn convert_row(
        &mut self,
        table: &CsvwTable,
        row: &CsvwRow,
        table_node: Option<TermId>,
        table_index: usize,
    ) -> Result<(), ProjectionError> {
        let standard = self.config.mode() == CsvwMode::Standard;
        let row_node = standard
            .then(|| self.blank(&format!("row-{table_index}-{}", row.number)))
            .transpose()?;
        if let (Some(table_node), Some(row_node)) = (table_node, row_node) {
            let row_predicate = self.csvw("row")?;
            self.quad(table_node, row_predicate, row_node)?;
            self.type_quad(row_node, "Row")?;
            let rownum = self.typed_literal(
                &row.number.to_string(),
                self.config.vocabulary().xsd("integer"),
            )?;
            let rownum_predicate = self.csvw("rownum")?;
            self.quad(row_node, rownum_predicate, rownum)?;
            let url = self.builder.intern_iri(&row.url)?;
            let url_predicate = self.csvw("url")?;
            self.quad(row_node, url_predicate, url)?;
            for title in &row.titles {
                let title = self.simple_literal(title)?;
                let title_predicate = self.csvw("title")?;
                self.quad(row_node, title_predicate, title)?;
            }
        }
        let variables = row_variables(table, row);
        let default_subject = self.blank(&format!("subject-{table_index}-{}", row.number))?;
        let mut described = BTreeSet::new();
        for (column, cell) in table.schema.columns.iter().zip(&row.cells) {
            if column.suppress_output {
                continue;
            }
            let mut cell_variables = variables.clone();
            cell_variables.insert("_name".to_owned(), column.name.clone());
            cell_variables.insert("_column".to_owned(), (column.number + 1).to_string());
            cell_variables.insert(
                "_sourceColumn".to_owned(),
                (column.number + 1 + table.dialect.skip_columns).to_string(),
            );
            let subject = match &column.inherited.about_url {
                Some(template) => {
                    let iri = expand_url(template, &cell_variables, &table.url, self.config)?;
                    self.builder.intern_iri(&iri)?
                }
                None => default_subject,
            };
            if let Some(row_node) = row_node
                && described.insert(subject)
            {
                let describes_predicate = self.csvw("describes")?;
                self.quad(row_node, describes_predicate, subject)?;
            }
            let predicate_iri = match &column.inherited.property_url {
                Some(template) => expand_url(template, &cell_variables, &table.url, self.config)?,
                None => table_fragment_iri(&table.url, &column.name)?,
            };
            let predicate = self.builder.intern_iri(&predicate_iri)?;
            if cell.is_null && !(column.virtual_column && column.inherited.value_url.is_some()) {
                continue;
            }
            if let Some(template) = &column.inherited.value_url {
                if cell.values.is_empty() {
                    let value = expand_url(template, &cell_variables, &table.url, self.config)?;
                    let object = self.builder.intern_iri(&value)?;
                    self.quad(subject, predicate, object)?;
                } else {
                    let mut component_variables = cell_variables.clone();
                    for component in &cell.values {
                        let component_variable =
                            component_variables.get_mut(&column.name).ok_or_else(|| {
                                ProjectionError::integrity(
                                    "CSVW component variable is absent from its row",
                                )
                            })?;
                        component_variable.clone_from(&component.source);
                        let value =
                            expand_url(template, &component_variables, &table.url, self.config)?;
                        let object = self.builder.intern_iri(&value)?;
                        self.quad(subject, predicate, object)?;
                    }
                }
            } else if column.inherited.separator.is_some() && column.inherited.ordered {
                if !cell.values.is_empty() {
                    let head = self.emit_list(cell, table_index, row.number, column.number)?;
                    self.quad(subject, predicate, head)?;
                }
            } else {
                for value in &cell.values {
                    let object = self.value_literal(value)?;
                    self.quad(subject, predicate, object)?;
                }
            }
        }
        Ok(())
    }

    fn emit_list(
        &mut self,
        cell: &CsvwCell,
        table: usize,
        row: usize,
        column: usize,
    ) -> Result<TermId, ProjectionError> {
        let nil = self.rdf("nil")?;
        let vocab = ListVocab {
            first: self.rdf("first")?,
            rest: self.rdf("rest")?,
            nil,
        };
        let cells: Vec<TermId> = (0..cell.values.len())
            .map(|index| self.blank(&format!("list-{table}-{row}-{column}-{index}")))
            .collect::<Result<_, _>>()?;
        let members: Vec<TermId> = cell
            .values
            .iter()
            .map(|value| self.value_literal(value))
            .collect::<Result<_, _>>()?;
        let builder = &mut self.builder;
        Ok(try_build_rdf_list(
            members,
            &vocab,
            |index| Ok(cells[index]),
            |subject, predicate, object| builder.push_quad(subject, predicate, object, None),
        )?)
    }

    fn emit_annotations(
        &mut self,
        subject: TermId,
        annotations: &CsvwAnnotations,
    ) -> Result<(), ProjectionError> {
        for (property, value) in annotations {
            let predicate = self.builder.intern_iri(property)?;
            let objects = self.annotation_objects(value)?;
            for object in objects {
                self.quad(subject, predicate, object)?;
            }
        }
        Ok(())
    }

    fn annotation_objects(&mut self, value: &Value) -> Result<Vec<TermId>, ProjectionError> {
        match value {
            Value::Array(values) => {
                let mut objects = Vec::new();
                for value in values {
                    objects.extend(self.annotation_objects(value)?);
                }
                Ok(objects)
            }
            Value::Object(object) if object.contains_key("@value") => {
                Ok(vec![self.annotation_literal(object)?])
            }
            Value::Object(object) => {
                let node = match object.get("@id") {
                    Some(Value::String(id)) => {
                        let iri = expand_jsonld_iri(id, self.config)?;
                        self.builder.intern_iri(&iri)?
                    }
                    Some(_) => {
                        return Err(ProjectionError::integrity(
                            "CSVW annotation @id must be a string",
                        ));
                    }
                    None => self.blank("annotation")?,
                };
                if let Some(types) = object.get("@type") {
                    let values: Vec<&Value> = match types {
                        Value::Array(values) => values.iter().collect(),
                        value => vec![value],
                    };
                    for value in values {
                        let Value::String(value) = value else {
                            return Err(ProjectionError::integrity(
                                "CSVW annotation @type must contain strings",
                            ));
                        };
                        let object = self
                            .builder
                            .intern_iri(&expand_jsonld_iri(value, self.config)?)?;
                        let type_predicate = self.rdf("type")?;
                        self.quad(node, type_predicate, object)?;
                    }
                }
                // Properties in name order, whatever order a caller-built model
                // holds them in, so node allocation is a function of content.
                let mut members = object.iter().collect::<Vec<_>>();
                members.sort_by(|left, right| left.0.cmp(right.0));
                for (property, value) in members {
                    if property.starts_with('@') {
                        continue;
                    }
                    let property = if property == "notes" {
                        self.config.vocabulary().csvw("notes")
                    } else {
                        expand_jsonld_iri(property, self.config)?
                    };
                    let predicate = self.builder.intern_iri(&property)?;
                    for object in self.annotation_objects(value)? {
                        self.quad(node, predicate, object)?;
                    }
                }
                Ok(vec![node])
            }
            Value::String(value) => Ok(vec![self.simple_literal(value)?]),
            Value::Bool(value) => Ok(vec![self.typed_literal(
                if *value { "true" } else { "false" },
                self.config.vocabulary().xsd("boolean"),
            )?]),
            Value::Number(number) => {
                let datatype = if number.as_i64().is_some() || number.as_u64().is_some() {
                    self.config.vocabulary().xsd("integer")
                } else {
                    self.config.vocabulary().xsd("double")
                };
                let lexical = crate::json_number::binary64_lexeme(number).map_err(|error| {
                    ProjectionError::integrity(format!("CSVW numeric annotation: {error}"))
                })?;
                Ok(vec![self.typed_literal(&lexical, datatype)?])
            }
            Value::Null => Ok(Vec::new()),
        }
    }

    fn annotation_literal(&mut self, object: &Object) -> Result<TermId, ProjectionError> {
        let value = object.get("@value").ok_or_else(|| {
            ProjectionError::integrity("CSVW annotation value object lacks @value")
        })?;
        let lexical = match value {
            Value::String(value) => value.clone(),
            Value::Bool(value) => value.to_string(),
            Value::Number(number) => {
                crate::json_number::binary64_lexeme(number).map_err(|error| {
                    ProjectionError::integrity(format!("CSVW numeric annotation: {error}"))
                })?
            }
            _ => {
                return Err(ProjectionError::integrity(
                    "CSVW annotation @value is not atomic",
                ));
            }
        };
        let language = object
            .get("@language")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let datatype = if language.is_some() {
            None
        } else if let Some(Value::String(datatype)) = object.get("@type") {
            Some(expand_jsonld_iri(datatype, self.config)?)
        } else if matches!(value, Value::Bool(_)) {
            Some(self.config.vocabulary().xsd("boolean"))
        } else if matches!(value, Value::Number(_)) {
            Some(if value.as_i64().is_some() || value.as_u64().is_some() {
                self.config.vocabulary().xsd("integer")
            } else {
                self.config.vocabulary().xsd("double")
            })
        } else {
            None
        };
        Ok(self.builder.intern_literal(RdfLiteral {
            lexical_form: lexical,
            datatype,
            language,
            direction: None,
        })?)
    }

    fn value_literal(
        &mut self,
        value: &super::model::CsvwValue,
    ) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder.intern_literal(RdfLiteral {
            lexical_form: value.lexical.clone(),
            datatype: value.language.is_none().then(|| value.datatype.clone()),
            language: value.language.clone(),
            // The CSVW Recommendation's RDF conversion targets RDF 1.1 and has no
            // directional-literal mapping. Direction remains exact in CsvwValue and
            // the annotated table model instead of silently changing W3C output.
            direction: None,
        })
    }

    fn simple_literal(
        &mut self,
        value: &str,
    ) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder.intern_literal(RdfLiteral::simple(value))
    }

    fn typed_literal(
        &mut self,
        lexical: &str,
        datatype: String,
    ) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder
            .intern_literal(RdfLiteral::typed(lexical, datatype))
    }

    fn type_quad(
        &mut self,
        subject: TermId,
        csvw_type: &str,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        let predicate = self.rdf("type")?;
        let object = self.csvw(csvw_type)?;
        self.quad(subject, predicate, object)
    }

    fn csvw(&mut self, local: &str) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder
            .intern_iri(&self.config.vocabulary().csvw(local))
    }

    fn rdf(&mut self, local: &str) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder
            .intern_iri(&self.config.vocabulary().rdf(local))
    }

    fn rdfs(&mut self, local: &str) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        self.builder
            .intern_iri(&self.config.vocabulary().rdfs(local))
    }

    fn blank(&mut self, role: &str) -> Result<TermId, purrdf_lex::allocation::StorageError> {
        let label = format!("csvw-{role}-{}", self.blank_counter);
        let next = self
            .blank_counter
            .checked_add(1)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        let id = self.builder.intern_blank(&label, BlankScope(0))?;
        self.blank_counter = next;
        Ok(id)
    }

    fn quad(
        &mut self,
        subject: TermId,
        predicate: TermId,
        object: TermId,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.builder.push_quad(subject, predicate, object, None)
    }
}

fn row_variables(table: &CsvwTable, row: &CsvwRow) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::from([
        ("_row".to_owned(), row.number.to_string()),
        ("_sourceRow".to_owned(), row.source_number.to_string()),
    ]);
    for (column, cell) in table.schema.columns.iter().zip(&row.cells) {
        variables.insert(column.name.clone(), cell.string_value.clone());
    }
    variables
}

fn expand_url(
    template: &str,
    variables: &BTreeMap<String, String>,
    table_url: &str,
    config: &CsvwConfig,
) -> Result<String, ProjectionError> {
    let mut output = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after
            .find('}')
            .ok_or_else(|| ProjectionError::syntax("unterminated CSVW URI-template expression"))?;
        let expression = &after[..close];
        let (operator, name) = expression.strip_prefix('#').map_or_else(
            || {
                expression
                    .strip_prefix('+')
                    .map_or((None, expression), |name| (Some('+'), name))
            },
            |name| (Some('#'), name),
        );
        let value = variables.get(name).map_or("", String::as_str);
        if operator == Some('#') && !value.is_empty() {
            output.push('#');
        }
        if name == "_name" {
            output.push_str(value);
        } else if operator == Some('+') {
            percent::push_encoded(&mut output, value, percent::URI_TEMPLATE_RESERVED);
        } else {
            percent::push_encoded(&mut output, value, percent::UNRESERVED);
        }
        rest = &after[close + 1..];
    }
    output.push_str(rest);
    if output.contains(['{', '}']) {
        return Err(ProjectionError::syntax(
            "unsupported nested CSVW URI-template expression",
        ));
    }
    if let Ok(iri) = config.context().expand_iri(&output) {
        return Ok(iri);
    }
    resolve_term(
        table_url,
        &output,
        (ProjectionErrorKind::Term, "CSVW table URL"),
        "expanded CSVW URL",
    )
}

fn expand_jsonld_iri(value: &str, config: &CsvwConfig) -> Result<String, ProjectionError> {
    // CSVW's fixed class names and metadata-base fallback are profile rules layered
    // above the caller-supplied context; compact-IRI processing stays in CsvwContext.
    if matches!(
        value,
        "TableGroup" | "Table" | "Schema" | "Column" | "Dialect" | "Template"
    ) {
        return Ok(config.vocabulary().csvw(value));
    }
    if let Ok(expanded) = config.context().expand_iri(value) {
        return Ok(expanded);
    }
    resolve_term(
        config.metadata_base_iri(),
        value,
        (ProjectionErrorKind::Configuration, "CSVW base"),
        "CSVW JSON-LD IRI",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn csvw_resolution_preserves_the_native_iri_refusal() {
        let resolve = |base, reference| {
            resolve_term(
                base,
                reference,
                (ProjectionErrorKind::Configuration, "CSVW base"),
                "CSVW JSON-LD IRI",
            )
        };
        let valid = "https://example.org/";
        assert_eq!(
            resolve(valid, "row%20id").unwrap(),
            "https://example.org/row%20id"
        );
        for (base, reference, kind) in [
            (valid, "row%2", ProjectionErrorKind::Term),
            (
                "https://example.org/%2",
                "row%20id",
                ProjectionErrorKind::Configuration,
            ),
        ] {
            let error = resolve(base, reference).unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(
                error
                    .source()
                    .unwrap()
                    .source()
                    .unwrap()
                    .is::<purrdf_iri::IriError>()
            );
        }
    }
}
