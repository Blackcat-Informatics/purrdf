// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native LinkML 1.11 to the shared deterministic schema-import model.

use crate::schema_catalog::{SchemaPath, definition_path};
use std::collections::{BTreeMap, BTreeSet};

use crate::json_model::{Map, Object, Value, ValueKind};
use ::purrdf_rdf::RdfTextDirection;
use ::purrdf_rdf::loss::{LossEntry, LossLedger, check_ledger_sound, schema_to_shacl_loss_ledger};

use super::{
    LinkmlDocument, LinkmlError, LinkmlPackage, LinkmlSlotDisposition, is_linkml_identifier,
    parse_linkml, projection, required_string, write_linkml,
};
use crate::schema_import::{ImportedShapes, SchemaImportConfig, import_schema_value_with_fields};
use crate::term::Term;

const SOURCE: &str = "linkml-1.11";
const TARGET: &str = "shacl";
const LOSS_CONTEXT: &str = "shapes:linkml-import";
const MAX_ELEMENT_DEPTH: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ElementKind {
    Class,
    Enum,
    Type,
}

pub(super) fn import_package(
    package: &LinkmlPackage,
    config: &SchemaImportConfig,
) -> Result<ImportedShapes, LinkmlError> {
    let canonical = write_linkml(&package.document)?;
    if canonical != package.yaml {
        return Err(LinkmlError::new(
            "LinkML package YAML differs from its canonical validated document",
        ));
    }
    if parse_linkml(&package.yaml)? != package.document {
        return Err(LinkmlError::new(
            "LinkML package YAML does not parse back to its validated document",
        ));
    }
    let visible = verify_element_names(package)?;
    verify_slot_reports(package)?;
    let generated = verify_generated_fields(package)?;
    import_pivot(&package.document, config, Some(&visible), &generated)
}

/// The element names of the package's generated shared field definitions.
fn verify_generated_fields(package: &LinkmlPackage) -> Result<BTreeSet<String>, LinkmlError> {
    if package.generated_fields != package.canonical_generated_fields {
        return Err(LinkmlError::new(
            "LinkML package generated field set differs from its retained emitted set",
        ));
    }
    package
        .generated_fields
        .iter()
        .map(|key| {
            package.element_names.get(key).cloned().ok_or_else(|| {
                LinkmlError::new(format!(
                    "LinkML package generated field {key:?} is not an emitted element"
                ))
            })
        })
        .collect()
}

pub(super) fn import_document(
    document: &LinkmlDocument,
    config: &SchemaImportConfig,
    visible_classes: Option<&BTreeSet<String>>,
) -> Result<ImportedShapes, LinkmlError> {
    import_pivot(document, config, visible_classes, &BTreeSet::new())
}

/// Import `document`, reading the classes named in `generated_fields` as
/// property schemas used where they are referenced.
fn import_pivot(
    document: &LinkmlDocument,
    config: &SchemaImportConfig,
    visible_classes: Option<&BTreeSet<String>>,
    generated_fields: &BTreeSet<String>,
) -> Result<ImportedShapes, LinkmlError> {
    let mut importer = NativeImporter::new(document)?;
    let (pivot, ignored_class_iris) = importer.build_pivot(visible_classes)?;
    let fields = generated_fields
        .iter()
        .filter_map(|name| importer.identities.get(name).cloned())
        .collect();
    let mut imported = import_schema_value_with_fields(SOURCE, &pivot, config, &fields)
        .map_err(LinkmlError::import)?;

    if !ignored_class_iris.is_empty() {
        imported.shapes.node_shapes.retain(|shape| {
            let Term::NamedNode(identity) = &shape.id else {
                return true;
            };
            !ignored_class_iris.contains(identity.as_str())
        });
    }

    let mut losses = importer.losses;
    for entry in imported.losses.entries() {
        let mut remapped = entry.clone();
        if let purrdf_core::LossSubject::Pointer(tokens) = &remapped.subject {
            remapped.subject =
                purrdf_core::LossSubject::Pointer(remap_location(tokens, &importer.locations));
        }
        remapped.site = purrdf_core::LossSite::Stage {
            name: LOSS_CONTEXT.to_owned(),
        };
        losses.record(remapped);
    }
    check_ledger_sound(&losses, SOURCE, TARGET).map_err(LinkmlError::from)?;
    imported.losses = losses;
    Ok(imported)
}

fn verify_element_names(package: &LinkmlPackage) -> Result<BTreeSet<String>, LinkmlError> {
    if package.yaml != package.canonical_yaml {
        return Err(LinkmlError::new(
            "LinkML package YAML differs from its retained emitted artifact",
        ));
    }
    if package.element_names != package.canonical_element_names {
        return Err(LinkmlError::new(
            "LinkML package element map differs from its retained emitted map",
        ));
    }
    let root = package
        .document
        .as_value()
        .as_object()
        .expect("LinkmlDocument validates an object root");
    let mut available = BTreeSet::new();
    for section in ["classes", "enums", "types"] {
        if let Some(elements) = root.get(section).and_then(Value::as_object) {
            available.extend(elements.keys().cloned());
        }
    }
    let classes = class_index(root);
    let mut reverse = BTreeMap::new();
    for (source_key, element_name) in &package.element_names {
        if projection::element_name(source_key) != *element_name {
            return Err(LinkmlError::new(format!(
                "LinkML package source key {source_key:?} does not normalize to element {element_name:?}"
            )));
        }
        if !available.contains(element_name) {
            return Err(LinkmlError::new(format!(
                "LinkML package element map targets missing element {element_name:?}"
            )));
        }
        if let Some(previous) = reverse.insert(element_name.clone(), source_key.clone()) {
            return Err(LinkmlError::new(format!(
                "LinkML package source keys {previous:?} and {source_key:?} target the same element {element_name:?}"
            )));
        }
        if let Some(class) = classes
            .get(element_name.as_str())
            .and_then(|class| class.as_object())
        {
            let alias = class.get("alias").and_then(Value::as_str);
            if source_key != element_name && alias != Some(source_key.as_str()) {
                return Err(LinkmlError::new(format!(
                    "LinkML package class {element_name:?} does not retain source alias {source_key:?}"
                )));
            }
            if alias.is_some_and(|alias| alias != source_key) {
                return Err(LinkmlError::new(format!(
                    "LinkML package class {element_name:?} alias disagrees with its source map"
                )));
            }
        }
    }
    Ok(reverse.into_keys().collect())
}

fn verify_slot_reports(package: &LinkmlPackage) -> Result<(), LinkmlError> {
    if package.losses != package.canonical_losses {
        return Err(LinkmlError::new(
            "LinkML package loss ledger differs from its retained emitted ledger",
        ));
    }
    if package.slot_renames != package.canonical_slot_renames {
        return Err(LinkmlError::new(
            "LinkML package slot-rename report differs from its retained emitted report",
        ));
    }
    if package.slot_diagnostics != package.canonical_slot_diagnostics {
        return Err(LinkmlError::new(
            "LinkML package slot diagnostic report differs from its retained emitted report",
        ));
    }
    check_ledger_sound(&package.losses, "json-schema", "linkml-1.11").map_err(LinkmlError::from)?;

    verify_report_order(&package.slot_renames, |row| {
        (
            row.source_class.as_str(),
            row.source_path.as_str(),
            row.source_name.as_str(),
        )
    })?;
    verify_report_order(&package.slot_diagnostics, |row| {
        (
            row.source_class.as_str(),
            row.source_path.as_str(),
            row.source_name.as_str(),
        )
    })?;

    let root = package
        .document
        .as_value()
        .as_object()
        .expect("LinkmlDocument validates an object root");
    let prefixes = document_prefixes(root)?;
    let classes = class_index(root);
    let mut report_paths = BTreeSet::new();
    let mut expected_losses = BTreeSet::new();

    for rename in &package.slot_renames {
        if !report_paths.insert(rename.source_path.clone()) {
            return Err(LinkmlError::new(format!(
                "LinkML package repeats slot report location {:?}",
                rename.source_path
            )));
        }
        let class = verify_source_context(
            package,
            &rename.source_class,
            &rename.emitted_class,
            &rename.source_path,
            &rename.source_name,
            &classes,
        )?;
        let attribute = class_slot(root, class, &rename.new_slot_name).ok_or_else(|| {
            LinkmlError::new(format!(
                "LinkML package rename at {:?} targets missing slot {:?} on class {:?}",
                rename.source_path, rename.new_slot_name, rename.emitted_class
            ))
        })?;
        if rename.source_name == rename.new_slot_name {
            return Err(LinkmlError::new(format!(
                "LinkML package rename at {:?} does not change the source spelling",
                rename.source_path
            )));
        }
        verify_generated_slot_name(&rename.new_slot_name, &prefixes, &rename.source_path)?;
        if attribute.get("alias").and_then(Value::as_str) != Some(rename.source_name.as_str()) {
            return Err(LinkmlError::new(format!(
                "LinkML package rename at {:?} does not retain source alias {:?}",
                rename.source_path, rename.source_name
            )));
        }
        if attribute.get("slot_uri").and_then(Value::as_str)
            != Some(rename.emitted_slot_uri.as_str())
        {
            return Err(LinkmlError::new(format!(
                "LinkML package rename at {:?} disagrees with emitted slot_uri {:?}",
                rename.source_path, rename.emitted_slot_uri
            )));
        }
        if rename.reasons.is_empty() {
            return Err(LinkmlError::new(format!(
                "LinkML package rename at {:?} has no naming reason",
                rename.source_path
            )));
        }
        match rename.disposition {
            LinkmlSlotDisposition::IdentityPreserved => {
                if rename.old_slot_uri.as_deref() != Some(rename.emitted_slot_uri.as_str()) {
                    return Err(LinkmlError::new(format!(
                        "LinkML package identity-preserving rename at {:?} does not retain its exact source slot URI",
                        rename.source_path
                    )));
                }
            }
            LinkmlSlotDisposition::IdentityRehomed => {
                if rename.old_slot_uri.is_some() || rename.emitted_slot_uri != rename.new_slot_name
                {
                    return Err(LinkmlError::new(format!(
                        "LinkML package identity re-home at {:?} is not explicit in its generated name and URI",
                        rename.source_path
                    )));
                }
                expected_losses.insert((
                    "slot-identity-rehomed".to_owned(),
                    source_pointer(&rename.source_path)?,
                ));
            }
            LinkmlSlotDisposition::Skipped => {
                return Err(LinkmlError::new(format!(
                    "LinkML package rename at {:?} has skipped disposition",
                    rename.source_path
                )));
            }
        }
    }

    for diagnostic in &package.slot_diagnostics {
        if !report_paths.insert(diagnostic.source_path.clone()) {
            return Err(LinkmlError::new(format!(
                "LinkML package repeats slot report location {:?}",
                diagnostic.source_path
            )));
        }
        let class = verify_source_context(
            package,
            &diagnostic.source_class,
            &diagnostic.emitted_class,
            &diagnostic.source_path,
            &diagnostic.source_name,
            &classes,
        )?;
        if diagnostic.disposition != LinkmlSlotDisposition::Skipped
            || diagnostic.new_slot_name.is_some()
            || diagnostic.emitted_slot_uri.is_some()
            || diagnostic.reasons.is_empty()
            || diagnostic.detail.trim().is_empty()
        {
            return Err(LinkmlError::new(format!(
                "LinkML package diagnostic at {:?} is not a complete skipped-slot record",
                diagnostic.source_path
            )));
        }
        if class_slots(root, class).any(|slot| {
            slot.get("alias").and_then(Value::as_str) == Some(diagnostic.source_name.as_str())
        }) {
            return Err(LinkmlError::new(format!(
                "LinkML package diagnostic at {:?} names a slot that is still emitted",
                diagnostic.source_path
            )));
        }
        expected_losses.insert((
            "slot-name-policy-dropped".to_owned(),
            source_pointer(&diagnostic.source_path)?,
        ));
    }

    let mut observed_losses = BTreeMap::<(String, Vec<String>), usize>::new();
    for entry in package.losses.entries() {
        if !matches!(
            entry.code.as_ref(),
            "slot-identity-rehomed" | "slot-name-policy-dropped"
        ) {
            continue;
        }
        if entry.site
            != (purrdf_core::LossSite::Stage {
                name: "shapes:linkml".to_owned(),
            })
        {
            return Err(LinkmlError::new(format!(
                "LinkML package loss {:?} has the wrong logical source",
                entry.code
            )));
        }
        let purrdf_core::LossSubject::Pointer(tokens) = &entry.subject else {
            return Err(LinkmlError::new(format!(
                "LinkML package loss {:?} lacks its source JSON Pointer",
                entry.code
            )));
        };
        *observed_losses
            .entry((entry.code.to_string(), tokens.clone()))
            .or_default() += 1;
    }
    if observed_losses.len() != expected_losses.len()
        || observed_losses
            .iter()
            .any(|(entry, count)| *count != 1 || !expected_losses.contains(entry))
    {
        return Err(LinkmlError::new(
            "LinkML package slot reports disagree with the retained slot-policy loss entries",
        ));
    }
    Ok(())
}

/// The slot `name` of `class`, whether the class declares it as an attribute
/// or lists the global slot of that name among its `slots`.
fn class_slot<'a>(root: &'a Object, class: &'a Object, name: &str) -> Option<&'a Object> {
    let attribute = class
        .get("attributes")
        .and_then(Value::as_object)
        .and_then(|attributes| attributes.get(name));
    let global = || {
        class
            .get("slots")
            .and_then(Value::as_array)?
            .iter()
            .any(|slot| slot.as_str() == Some(name))
            .then(|| root.get("slots")?.as_object()?.get(name))
            .flatten()
    };
    attribute.or_else(global)?.as_object()
}

/// Every slot definition of `class`: its attributes and the global slots it lists.
fn class_slots<'a>(root: &'a Object, class: &'a Object) -> impl Iterator<Item = &'a Object> {
    let attributes = class
        .get("attributes")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Object::values);
    let global = class
        .get("slots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|name| root.get("slots")?.as_object()?.get(name));
    attributes.chain(global).filter_map(Value::as_object)
}

/// The reference tokens of a slot report's `#/...` source path.
fn source_pointer(source_path: &str) -> Result<Vec<String>, LinkmlError> {
    source_path
        .strip_prefix('#')
        .and_then(purrdf_iri::json_pointer::JsonPointer::parse)
        .map(|pointer| pointer.tokens().to_vec())
        .ok_or_else(|| {
            LinkmlError::new(format!(
                "LinkML package slot report path {source_path:?} is not a JSON Pointer"
            ))
        })
}

fn verify_report_order<T, F>(rows: &[T], key: F) -> Result<(), LinkmlError>
where
    F: for<'a> Fn(&'a T) -> (&'a str, &'a str, &'a str),
{
    for pair in rows.windows(2) {
        if key(&pair[0]) >= key(&pair[1]) {
            return Err(LinkmlError::new(
                "LinkML package slot report is duplicated or out of canonical order",
            ));
        }
    }
    Ok(())
}

fn verify_source_context<'a>(
    package: &LinkmlPackage,
    source_class: &str,
    emitted_class: &str,
    source_path: &str,
    source_name: &str,
    classes: &BTreeMap<&'a str, &'a Value>,
) -> Result<&'a Object, LinkmlError> {
    let suffix = format!(
        "/properties/{}",
        purrdf_iri::json_pointer::escape_token(source_name)
    );
    if !source_path.ends_with(&suffix) {
        return Err(LinkmlError::new(format!(
            "LinkML package slot report path {source_path:?} does not name source property {source_name:?}"
        )));
    }
    if let Some(mapped_class) = package.element_names.get(source_class) {
        let prefix = definition_path(source_class);
        if mapped_class != emitted_class || !source_path.starts_with(&format!("{prefix}/")) {
            return Err(LinkmlError::new(format!(
                "LinkML package slot report at {source_path:?} disagrees with source class {source_class:?}"
            )));
        }
    } else if !source_class.starts_with("#/")
        || !source_path.starts_with(&format!("{source_class}/"))
    {
        return Err(LinkmlError::new(format!(
            "LinkML package slot report at {source_path:?} has unknown source class {source_class:?}"
        )));
    }
    classes
        .get(emitted_class)
        .and_then(|class| class.as_object())
        .ok_or_else(|| {
            LinkmlError::new(format!(
                "LinkML package slot report targets missing emitted class {emitted_class:?}"
            ))
        })
}

fn verify_generated_slot_name(
    name: &str,
    prefixes: &BTreeMap<String, String>,
    source_path: &str,
) -> Result<(), LinkmlError> {
    let Some((prefix, local)) = name.split_once(':') else {
        return Err(LinkmlError::new(format!(
            "LinkML package generated slot name {name:?} at {source_path:?} lacks a prefix"
        )));
    };
    if !prefixes.contains_key(prefix)
        || !is_linkml_identifier(prefix)
        || !is_linkml_identifier(local)
    {
        return Err(LinkmlError::new(format!(
            "LinkML package generated slot name {name:?} at {source_path:?} is not a declared-prefix NCName"
        )));
    }
    Ok(())
}

/// One section of a LinkML document (`classes`, `slots`, …): its members in
/// document order, and the position of each name's first member, so that a
/// lookup by name costs a map search rather than a scan of the section.
#[derive(Clone)]
struct Section {
    members: Vec<(String, Value)>,
    first: BTreeMap<String, usize>,
}

impl Section {
    fn new(object: Object) -> Self {
        let members = object.into_members();
        let mut first = BTreeMap::new();
        for (index, (name, _)) in members.iter().enumerate() {
            first.entry(name.clone()).or_insert(index);
        }
        Self { members, first }
    }

    /// The first member named `name`, as [`Object::get`] reads it.
    fn get(&self, name: &str) -> Option<&Value> {
        self.first.get(name).map(|&index| &self.members[index].1)
    }

    fn keys(&self) -> impl Iterator<Item = &String> {
        self.members.iter().map(|(name, _)| name)
    }
}

struct NativeImporter {
    root: Object,
    prefixes: BTreeMap<String, String>,
    default_prefix: String,
    classes: Section,
    enums: Section,
    types: Section,
    slots: Section,
    kinds: BTreeMap<String, ElementKind>,
    identities: BTreeMap<String, String>,
    reverse_identities: BTreeMap<String, String>,
    class_cache: BTreeMap<String, Value>,
    type_cache: BTreeMap<String, Value>,
    ignored_class_names: BTreeSet<String>,
    used_slots: BTreeSet<String>,
    locations: BTreeMap<Vec<String>, Vec<String>>,
    contract: LossLedger,
    losses: LossLedger,
    recorded_losses: BTreeSet<(String, SchemaPath)>,
}

impl NativeImporter {
    fn new(document: &LinkmlDocument) -> Result<Self, LinkmlError> {
        let root = document
            .as_value()
            .as_object()
            .expect("LinkmlDocument validates an object root")
            .clone();
        let prefixes = document_prefixes(&root)?;
        let default_prefix = required_string(
            &root,
            "default_prefix",
            &SchemaPath::root().child("default_prefix"),
        )?
        .to_owned();
        let classes = Section::new(section(&root, "classes")?.clone());
        let enums = Section::new(section(&root, "enums")?.clone());
        let types = Section::new(section(&root, "types")?.clone());
        let slots = Section::new(section(&root, "slots")?.clone());
        // The document is already in memory, so its elements are bounded by
        // its own size, and no fixed element count is set (QUDT's has
        // 90,765). Each section is indexed by name once, so resolving an
        // element name costs a map search, not a scan of its section.
        let mut importer = Self {
            root,
            prefixes,
            default_prefix,
            classes,
            enums,
            types,
            slots,
            kinds: BTreeMap::new(),
            identities: BTreeMap::new(),
            reverse_identities: BTreeMap::new(),
            class_cache: BTreeMap::new(),
            type_cache: BTreeMap::new(),
            ignored_class_names: BTreeSet::new(),
            used_slots: BTreeSet::new(),
            locations: BTreeMap::new(),
            contract: schema_to_shacl_loss_ledger(SOURCE),
            losses: LossLedger::new(),
            recorded_losses: BTreeSet::new(),
        };
        importer.prepare_elements()?;
        Ok(importer)
    }

    fn prepare_elements(&mut self) -> Result<(), LinkmlError> {
        for (kind, section_name, elements, identity_field) in [
            (
                ElementKind::Class,
                "classes",
                self.classes.clone(),
                "class_uri",
            ),
            (ElementKind::Enum, "enums", self.enums.clone(), "enum_uri"),
            (ElementKind::Type, "types", self.types.clone(), "uri"),
        ] {
            for (name, value) in elements.members {
                let path = element_path(section_name, &name);
                let object = value
                    .as_object()
                    .ok_or_else(|| LinkmlError::new(format!("{path} must be a mapping")))?;
                if self.kinds.insert(name.clone(), kind).is_some() {
                    return Err(LinkmlError::new(format!(
                        "LinkML element name {name:?} occurs in more than one section"
                    )));
                }
                let identity = object
                    .get(identity_field)
                    .map(|value| {
                        value.as_str().ok_or_else(|| {
                            LinkmlError::new(format!("{path}/{identity_field} must be a string"))
                        })
                    })
                    .transpose()?
                    .unwrap_or(&name);
                let identity = self.expand_iri(identity, &path)?;
                if let Some(previous) = self
                    .reverse_identities
                    .insert(identity.clone(), format!("{section_name}/{name}"))
                {
                    return Err(LinkmlError::new(format!(
                        "LinkML elements {previous:?} and {section_name}/{name} resolve to the same IRI {identity:?}"
                    )));
                }
                self.identities.insert(name, identity);
            }
        }
        Ok(())
    }

    fn build_pivot(
        &mut self,
        visible_classes: Option<&BTreeSet<String>>,
    ) -> Result<(Value, BTreeSet<String>), LinkmlError> {
        self.audit_root()?;
        let mut definitions = Map::new();
        let ignored_class_names = visible_classes.map_or_else(BTreeSet::new, |visible| {
            self.classes
                .keys()
                .filter(|name| !visible.contains(*name) || self.is_package_infrastructure(name))
                .cloned()
                .collect()
        });
        self.ignored_class_names.clone_from(&ignored_class_names);

        let enum_names = self.enums.keys().cloned().collect::<Vec<_>>();
        for name in enum_names {
            let identity = self.identity(&name)?.to_owned();
            let schema = self.enum_schema(&name)?;
            self.map_location(&definition_path(&identity), &element_path("enums", &name));
            definitions.insert(identity, schema);
        }
        let mut visiting = BTreeSet::new();
        let type_names = self.types.keys().cloned().collect::<Vec<_>>();
        for name in type_names {
            visiting.clear();
            let identity = self.identity(&name)?.to_owned();
            let schema = self.type_schema(&name, &mut visiting, 0)?;
            self.map_location(&definition_path(&identity), &element_path("types", &name));
            definitions.insert(identity, schema);
        }
        let class_names = self.classes.keys().cloned().collect::<Vec<_>>();
        for name in class_names {
            visiting.clear();
            let identity = self.identity(&name)?.to_owned();
            let schema = self.class_schema(&name, &mut visiting, 0)?;
            if ignored_class_names.contains(&name) {
                continue;
            }
            self.map_location(&definition_path(&identity), &element_path("classes", &name));
            definitions.insert(identity, schema);
        }

        let slot_names = self.slots.keys().cloned().collect::<Vec<_>>();
        for name in slot_names {
            if !self.used_slots.contains(&name) {
                self.record(
                    "non-object-definition-dropped",
                    &element_path("slots", &name),
                );
            }
        }

        let ignored_class_iris = ignored_class_names
            .iter()
            .filter_map(|name| self.identities.get(name).cloned())
            .collect();
        Ok((
            crate::json_model::object(Map::from_iter([(
                "$defs".to_owned(),
                crate::json_model::object(definitions),
            )])),
            ignored_class_iris,
        ))
    }

    fn audit_root(&mut self) -> Result<(), LinkmlError> {
        for key in ["id", "name"] {
            if self.root.contains_key(key) {
                self.record("schema-identity-dropped", &SchemaPath::root().child(key));
            }
        }
        if self.root.contains_key("description") {
            self.record(
                "annotation-dropped",
                &SchemaPath::root().child("description"),
            );
        }
        if let Some(imports) = self.root.get("imports") {
            let values: Vec<String> = match imports {
                Value::String(value) => vec![value.clone()],
                Value::Array(values) => values
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| LinkmlError::new("#/imports must contain only strings"))
                    })
                    .collect::<Result<_, _>>()?,
                _ => {
                    return Err(LinkmlError::new(
                        "#/imports must be a string or string array",
                    ));
                }
            };
            for (index, import) in values.into_iter().enumerate() {
                if import != "linkml:types" {
                    self.record(
                        "schema-identity-dropped",
                        &SchemaPath::root().child("imports").child_index(index),
                    );
                }
            }
        }
        if let Some(prefixes) = self
            .root
            .get("prefixes")
            .and_then(Value::as_object)
            .cloned()
        {
            for (prefix, definition) in prefixes {
                let Some(definition) = definition.as_object() else {
                    continue;
                };
                for key in definition.keys() {
                    if !matches!(key.as_str(), "prefix_prefix" | "prefix_reference") {
                        self.record(
                            "unknown-keyword-dropped",
                            &SchemaPath::root()
                                .child("prefixes")
                                .child(&prefix)
                                .child(key),
                        );
                    }
                }
            }
        }
        for (key, _) in self.root.clone() {
            if !matches!(
                key.as_str(),
                "id" | "name"
                    | "description"
                    | "metamodel_version"
                    | "prefixes"
                    | "default_prefix"
                    | "imports"
                    | "classes"
                    | "enums"
                    | "types"
                    | "slots"
            ) {
                self.record("unknown-keyword-dropped", &SchemaPath::root().child(&key));
            }
        }
        Ok(())
    }

    fn class_schema(
        &mut self,
        name: &str,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<Value, LinkmlError> {
        if let Some(schema) = self.class_cache.get(name) {
            return Ok(schema.clone());
        }
        self.enter_element("class", name, visiting, depth)?;
        let path = element_path("classes", name);
        let object = self
            .classes
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| LinkmlError::new(format!("{path} must be a mapping")))?
            .clone();

        let mut schema = Map::from_iter([("type".to_owned(), Value::String("object".to_owned()))]);
        let mut properties = Map::new();
        let mut required = BTreeSet::new();

        let mut local_slots = BTreeMap::<String, (Object, SchemaPath)>::new();
        if let Some(names) = object.get("slots") {
            let names = names
                .as_array()
                .ok_or_else(|| LinkmlError::new(format!("{path}/slots must be an array")))?;
            for (index, slot_name) in names.iter().enumerate() {
                let slot_name = slot_name.as_str().ok_or_else(|| {
                    LinkmlError::new(format!("{path}/slots/{index} must be a string"))
                })?;
                let slot = self
                    .slots
                    .get(slot_name)
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        LinkmlError::new(format!(
                            "{path}/slots/{index} targets missing global slot {slot_name:?}"
                        ))
                    })?
                    .clone();
                self.used_slots.insert(slot_name.to_owned());
                if local_slots
                    .insert(
                        slot_name.to_owned(),
                        (slot, element_path("slots", slot_name)),
                    )
                    .is_some()
                {
                    return Err(LinkmlError::new(format!(
                        "{path}/slots contains duplicate slot {slot_name:?}"
                    )));
                }
            }
        }
        if let Some(usages) = object.get("slot_usage") {
            let usages = usages
                .as_object()
                .ok_or_else(|| LinkmlError::new(format!("{path}/slot_usage must be a mapping")))?;
            for (slot_name, usage) in usages {
                let usage = usage.as_object().ok_or_else(|| {
                    LinkmlError::new(format!(
                        "{path}/slot_usage/{} must be a mapping",
                        purrdf_iri::json_pointer::escape_token(slot_name)
                    ))
                })?;
                let usage_path = path.child("slot_usage").child(slot_name);
                if let Some((slot, slot_path)) = local_slots.get_mut(slot_name) {
                    for (key, value) in usage {
                        crate::json_model::insert_sorted(slot, key.clone(), value.clone());
                    }
                    *slot_path = usage_path;
                } else if object.contains_key("is_a") || object.contains_key("mixins") {
                    // LinkML permits slot_usage to override an inherited slot,
                    // but its inherited slot_uri is not necessarily derivable
                    // from this local name. Validate the complete expression,
                    // retain the ancestor contract, and ledger the override
                    // rather than inventing a predicate identity.
                    let _ = self.slot_schema(usage, &usage_path, visiting, depth + 1)?;
                    self.record("schema-applicator-dropped", &usage_path);
                } else {
                    return Err(LinkmlError::new(format!(
                        "{path}/slot_usage names {slot_name:?}, absent from this class's slots or ancestors"
                    )));
                }
            }
        }
        if let Some(attributes) = object.get("attributes") {
            let attributes = attributes
                .as_object()
                .ok_or_else(|| LinkmlError::new(format!("{path}/attributes must be a mapping")))?;
            for (slot_name, slot) in attributes {
                let slot = slot.as_object().ok_or_else(|| {
                    LinkmlError::new(format!(
                        "{path}/attributes/{} must be a mapping",
                        purrdf_iri::json_pointer::escape_token(slot_name)
                    ))
                })?;
                if local_slots
                    .insert(
                        slot_name.clone(),
                        (slot.clone(), path.child("attributes").child(slot_name)),
                    )
                    .is_some()
                {
                    return Err(LinkmlError::new(format!(
                        "{path} defines slot {slot_name:?} in both slots and attributes"
                    )));
                }
            }
        }

        let mut property_identities = BTreeMap::new();
        for (slot_name, (slot, slot_path)) in local_slots {
            if matches!(
                slot_name.as_str(),
                "@id" | "@type" | "@annotation" | "@value" | "@language" | "@list" | "@direction"
            ) {
                self.record("value-term-kind-widened", &slot_path);
                continue;
            }
            let (property_schema, is_required) =
                self.slot_schema(&slot, &slot_path, visiting, depth + 1)?;
            let property_identity = self.slot_identity(&slot_name, &slot, &slot_path)?;
            if let Some(previous) =
                property_identities.insert(property_identity.clone(), slot_path.clone())
            {
                return Err(LinkmlError::new(format!(
                    "{slot_path} and {previous} resolve to the same slot IRI {property_identity:?}"
                )));
            }
            let pivot_path = definition_path(self.identity(name)?)
                .child("properties")
                .child(&property_identity);
            self.map_location(&pivot_path, &slot_path);
            self.map_expression_locations(&pivot_path, &slot_path, &slot, &property_schema);
            for (native, schema_keyword) in [
                ("minimum_cardinality", "minItems"),
                ("maximum_cardinality", "maxItems"),
                ("list_elements_unique", "uniqueItems"),
                ("has_member", "contains"),
            ] {
                if slot.contains_key(native) {
                    self.map_location(&pivot_path.child(schema_keyword), &slot_path.child(native));
                }
            }
            properties.insert(property_identity.clone(), property_schema);
            if is_required {
                required.insert(property_identity);
            }
        }
        schema.insert(
            "properties".to_owned(),
            crate::json_model::object(properties),
        );
        if !required.is_empty() {
            schema.insert(
                "required".to_owned(),
                Value::Array(required.into_iter().map(Value::String).collect()),
            );
            self.map_location(
                &definition_path(self.identity(name)?).child("required"),
                &path.child("attributes"),
            );
        }

        if let Some(extra) = object.get("extra_slots") {
            let extra = extra
                .as_object()
                .ok_or_else(|| LinkmlError::new(format!("{path}/extra_slots must be a mapping")))?;
            let allowed = required_bool(
                extra,
                "allowed",
                &path.child("extra_slots").child("allowed"),
            )?;
            if let Some(expression) = extra.get("range_expression") {
                if !allowed {
                    return Err(LinkmlError::new(format!(
                        "{path}/extra_slots cannot carry range_expression when allowed is false"
                    )));
                }
                let expression = expression.as_object().ok_or_else(|| {
                    LinkmlError::new(format!(
                        "{path}/extra_slots/range_expression must be a mapping"
                    ))
                })?;
                let expression_path = path.child("extra_slots").child("range_expression");
                schema.insert(
                    "additionalProperties".to_owned(),
                    self.expression_schema(expression, &expression_path, visiting, depth + 1)?,
                );
                self.audit_expression_fields(expression, &expression_path)?;
            } else {
                schema.insert("additionalProperties".to_owned(), Value::Bool(allowed));
            }
            for key in extra.keys() {
                if !matches!(key.as_str(), "allowed" | "range_expression") {
                    self.record(
                        "unknown-keyword-dropped",
                        &path.child("extra_slots").child(key),
                    );
                }
            }
            self.map_location(
                &definition_path(self.identity(name)?).child("additionalProperties"),
                &path.child("extra_slots"),
            );
        }

        let mut inherited = Vec::new();
        if let Some(parent) = object.get("is_a") {
            let parent = parent
                .as_str()
                .ok_or_else(|| LinkmlError::new(format!("{path}/is_a must be a string")))?;
            inherited.push(self.class_schema(parent, visiting, depth + 1)?);
            self.record("schema-identity-dropped", &path.child("is_a"));
        }
        if let Some(mixins) = object.get("mixins") {
            let mixins = mixins
                .as_array()
                .ok_or_else(|| LinkmlError::new(format!("{path}/mixins must be an array")))?;
            for (index, mixin) in mixins.iter().enumerate() {
                let mixin = mixin.as_str().ok_or_else(|| {
                    LinkmlError::new(format!("{path}/mixins/{index} must be a string"))
                })?;
                inherited.push(self.class_schema(mixin, visiting, depth + 1)?);
                self.record(
                    "schema-identity-dropped",
                    &path.child("mixins").child_index(index),
                );
            }
        }
        let mut target = Object::from_iter(std::mem::take(&mut schema));
        self.apply_compositions(&object, &path, visiting, depth, &mut target, true)?;
        schema = target.into_iter().collect();
        if !inherited.is_empty() {
            let existing = schema
                .remove("allOf")
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            inherited.extend(existing);
            schema.insert("allOf".to_owned(), Value::Array(inherited));
        }

        self.audit_element_fields(
            &object,
            &path,
            &[
                "class_uri",
                "alias",
                "title",
                "description",
                "slots",
                "slot_usage",
                "attributes",
                "extra_slots",
                "is_a",
                "mixins",
                "any_of",
                "all_of",
                "exactly_one_of",
                "none_of",
            ],
        )?;
        self.map_expression_locations(
            &definition_path(self.identity(name)?),
            &path,
            &object,
            &crate::json_model::object(schema.clone()),
        );
        visiting.remove(&format!("class:{name}"));
        let value = crate::json_model::object(schema);
        self.class_cache.insert(name.to_owned(), value.clone());
        Ok(value)
    }

    fn slot_schema(
        &mut self,
        slot: &Object,
        path: &SchemaPath,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<(Value, bool), LinkmlError> {
        let required = optional_bool(slot, "required", path)?.unwrap_or(false);
        let minimum = optional_u64(slot, "minimum_cardinality", path)?;
        let maximum = optional_u64(slot, "maximum_cardinality", path)?;
        let multivalued = optional_bool(slot, "multivalued", path)?.unwrap_or(false);
        let scalar = self.expression_schema(slot, path, visiting, depth)?;
        let wrap = multivalued || minimum.is_some() || maximum.is_some();
        let schema = if wrap {
            let mut array = Map::from_iter([
                ("type".to_owned(), Value::String("array".to_owned())),
                ("items".to_owned(), scalar),
            ]);
            if let Some(value) = minimum {
                array.insert("minItems".to_owned(), Value::from(value));
            }
            if let Some(value) = maximum {
                array.insert("maxItems".to_owned(), Value::from(value));
            }
            if let Some(unique) = optional_bool(slot, "list_elements_unique", path)? {
                array.insert("uniqueItems".to_owned(), Value::Bool(unique));
            }
            // `has_member` is JSON Schema's `contains`: some member satisfies it.
            if let Some(member) = slot.get("has_member") {
                let member_path = path.child("has_member");
                let member = member
                    .as_object()
                    .ok_or_else(|| LinkmlError::new(format!("{member_path} must be a mapping")))?;
                let contained =
                    self.expression_schema(member, &member_path, visiting, depth + 1)?;
                self.audit_expression_fields(member, &member_path)?;
                array.insert("contains".to_owned(), contained);
            }
            if optional_bool(slot, "list_elements_ordered", path)?.unwrap_or(false) {
                self.record(
                    "value-term-kind-widened",
                    &path.child("list_elements_ordered"),
                );
            }
            crate::json_model::object(array)
        } else {
            if slot.contains_key("list_elements_unique")
                || slot.contains_key("list_elements_ordered")
            {
                return Err(LinkmlError::new(format!(
                    "{path} applies list semantics to a non-multivalued slot"
                )));
            }
            // A single value is no JSON array, so no `contains` judges it.
            if slot.contains_key("has_member") {
                self.record("schema-applicator-dropped", &path.child("has_member"));
            }
            scalar
        };
        for field in ["inlined", "inlined_as_list"] {
            if optional_bool(slot, field, path)?.is_some() {
                self.record("value-term-kind-widened", &path.child(field));
            }
        }
        self.audit_slot_fields(slot, path)?;
        Ok((schema, required || minimum.is_some_and(|value| value > 0)))
    }

    fn expression_schema(
        &mut self,
        expression: &Object,
        path: &SchemaPath,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<Value, LinkmlError> {
        if depth > MAX_ELEMENT_DEPTH {
            return Err(LinkmlError::new(format!(
                "{path} exceeds LinkML expression depth {MAX_ELEMENT_DEPTH}"
            )));
        }
        let mut schema = match expression.get("range") {
            Some(range) => {
                let range = range
                    .as_str()
                    .ok_or_else(|| LinkmlError::new(format!("{path}/range must be a string")))?;
                self.range_schema(range, visiting, depth + 1, &path.child("range"))?
            }
            None => crate::json_model::object(Map::new()),
        };
        let object = schema.as_object_mut().ok_or_else(|| {
            LinkmlError::new(format!(
                "{path} range cannot be combined with this expression"
            ))
        })?;
        self.apply_scalar_fields(expression, object, path)?;
        self.apply_compositions(expression, path, visiting, depth, object, false)?;
        Ok(schema)
    }

    fn range_schema(
        &mut self,
        range: &str,
        visiting: &mut BTreeSet<String>,
        depth: usize,
        path: &SchemaPath,
    ) -> Result<Value, LinkmlError> {
        let scalar = match range {
            "string" | "ncname" | "nodeidentifier" | "objectidentifier" | "jsonpath"
            | "jsonpointer" | "sparqlpath" => Some(("string", None)),
            "boolean" => Some(("boolean", None)),
            "integer" => Some(("integer", None)),
            "float" | "double" | "decimal" => Some(("number", None)),
            "datetime" => Some(("string", Some("date-time"))),
            "date" => Some(("string", Some("date"))),
            "time" => Some(("string", Some("time"))),
            "uri" => Some(("string", Some("uri"))),
            "uriorcurie" => {
                self.record("format-validation-widened", path);
                Some(("string", None))
            }
            "Any" | "any" => {
                self.record("value-term-kind-widened", path);
                return Ok(crate::json_model::object(Map::new()));
            }
            _ => None,
        };
        if let Some((kind, format)) = scalar {
            let mut schema = Map::from_iter([("type".to_owned(), Value::String(kind.to_owned()))]);
            if let Some(format) = format {
                schema.insert("format".to_owned(), Value::String(format.to_owned()));
            }
            return Ok(crate::json_model::object(schema));
        }
        match self.kinds.get(range).copied() {
            Some(ElementKind::Class) if self.ignored_class_names.contains(range) => {
                if let Some(carrier) = self.list_carrier_schema(range, visiting, depth, path)? {
                    Ok(carrier)
                } else if let Some(carrier) = self.package_carrier_schema(range)? {
                    Ok(carrier)
                } else {
                    self.class_schema(range, visiting, depth)
                }
            }
            Some(ElementKind::Class | ElementKind::Enum) => {
                Ok(crate::json_model::object(Map::from_iter([(
                    "$ref".to_owned(),
                    Value::String(format!(
                        "#/$defs/{}",
                        purrdf_iri::json_pointer::escape_token(self.identity(range)?)
                    )),
                )])))
            }
            Some(ElementKind::Type) => self.type_schema(range, visiting, depth),
            None => Err(LinkmlError::new(format!(
                "{path} names unknown LinkML range {range:?}"
            ))),
        }
    }

    fn type_schema(
        &mut self,
        name: &str,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<Value, LinkmlError> {
        if let Some(schema) = self.type_cache.get(name) {
            return Ok(schema.clone());
        }
        self.enter_element("type", name, visiting, depth)?;
        let path = element_path("types", name);
        let object = self
            .types
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| LinkmlError::new(format!("{path} must be a mapping")))?
            .clone();
        let base = required_string(&object, "typeof", &path.child("typeof"))?;
        let mut schema = self.range_schema(base, visiting, depth + 1, &path.child("typeof"))?;
        let schema_object = schema.as_object_mut().ok_or_else(|| {
            LinkmlError::new(format!("{path}/typeof does not form a scalar schema"))
        })?;
        self.apply_scalar_fields(&object, schema_object, &path)?;
        self.apply_compositions(&object, &path, visiting, depth, schema_object, false)?;
        self.audit_element_fields(
            &object,
            &path,
            &[
                "uri",
                "typeof",
                "title",
                "description",
                "pattern",
                "minimum_value",
                "maximum_value",
                "equals_string",
                "equals_number",
                "any_of",
                "all_of",
                "exactly_one_of",
                "none_of",
            ],
        )?;
        self.map_expression_locations(
            &definition_path(self.identity(name)?),
            &path,
            &object,
            &schema,
        );
        visiting.remove(&format!("type:{name}"));
        self.type_cache.insert(name.to_owned(), schema.clone());
        Ok(schema)
    }

    fn enum_schema(&mut self, name: &str) -> Result<Value, LinkmlError> {
        let path = element_path("enums", name);
        let object = self
            .enums
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| LinkmlError::new(format!("{path} must be a mapping")))?
            .clone();
        let values = object
            .get("permissible_values")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                LinkmlError::new(format!("{path}/permissible_values must be a mapping"))
            })?;
        if values.is_empty() {
            return Err(LinkmlError::new(format!(
                "{path}/permissible_values cannot be empty"
            )));
        }
        let mut members = Vec::new();
        for (text, definition) in values {
            let member_path = path.child("permissible_values").child(text);
            let member = match definition {
                Value::Null => Value::String(text.clone()),
                Value::String(description) => {
                    if !description.trim().is_empty() {
                        self.record("enum-metadata-dropped", &member_path);
                    }
                    Value::String(text.clone())
                }
                Value::Object(definition) => {
                    let value = if let Some(meaning) = definition.get("meaning") {
                        let meaning = meaning.as_str().ok_or_else(|| {
                            LinkmlError::new(format!("{member_path}/meaning must be a string"))
                        })?;
                        crate::json_model::object(Map::from_iter([(
                            "@id".to_owned(),
                            Value::String(self.expand_iri(meaning, &member_path)?),
                        )]))
                    } else {
                        Value::String(text.clone())
                    };
                    for (key, value) in definition {
                        if matches!(key.as_str(), "title" | "description") {
                            if !value.is_string() {
                                return Err(LinkmlError::new(format!(
                                    "{member_path}/{} must be a string",
                                    purrdf_iri::json_pointer::escape_token(key)
                                )));
                            }
                            self.record("enum-metadata-dropped", &member_path.child(key));
                        } else if key != "meaning" {
                            self.record("unknown-keyword-dropped", &member_path.child(key));
                        }
                    }
                    value
                }
                _ => {
                    return Err(LinkmlError::new(format!(
                        "{member_path} must be null, a string, or a mapping"
                    )));
                }
            };
            members.push(member);
        }
        for (key, value) in &object {
            if matches!(key.as_str(), "title" | "description") {
                if !value.is_string() {
                    return Err(LinkmlError::new(format!(
                        "{path}/{} must be a string",
                        purrdf_iri::json_pointer::escape_token(key)
                    )));
                }
                self.record("annotation-dropped", &path.child(key));
            } else if !matches!(key.as_str(), "enum_uri" | "permissible_values") {
                self.record("unknown-keyword-dropped", &path.child(key));
            }
        }
        Ok(crate::json_model::object(Map::from_iter([(
            "enum".to_owned(),
            Value::Array(members),
        )])))
    }

    fn apply_scalar_fields(
        &self,
        source: &Object,
        target: &mut Object,
        path: &SchemaPath,
    ) -> Result<(), LinkmlError> {
        if let Some(pattern) = source.get("pattern") {
            let pattern = pattern
                .as_str()
                .ok_or_else(|| LinkmlError::new(format!("{path}/pattern must be a string")))?;
            crate::json_model::insert_sorted(target, "pattern", Value::String(pattern.to_owned()));
        }
        for (native, schema) in [("minimum_value", "minimum"), ("maximum_value", "maximum")] {
            if let Some(value) = source.get(native) {
                if !value.is_number() {
                    return Err(LinkmlError::new(format!(
                        "{path}/{native} must be a number"
                    )));
                }
                crate::json_model::insert_sorted(target, schema, value.clone());
            }
        }
        let equality = match (source.get("equals_string"), source.get("equals_number")) {
            (Some(_), Some(_)) => {
                return Err(LinkmlError::new(format!(
                    "{path} cannot declare both equals_string and equals_number"
                )));
            }
            (Some(value), None) => {
                if !value.is_string() {
                    return Err(LinkmlError::new(format!(
                        "{path}/equals_string must be a string"
                    )));
                }
                Some(value.clone())
            }
            (None, Some(value)) => {
                if !value.is_number() {
                    return Err(LinkmlError::new(format!(
                        "{path}/equals_number must be a number"
                    )));
                }
                Some(value.clone())
            }
            (None, None) => None,
        };
        if let Some(equality) = equality {
            crate::json_model::insert_sorted(target, "const", equality);
        }
        Ok(())
    }

    fn apply_compositions(
        &mut self,
        source: &Object,
        path: &SchemaPath,
        visiting: &mut BTreeSet<String>,
        depth: usize,
        target: &mut Object,
        class_expression: bool,
    ) -> Result<(), LinkmlError> {
        for (native, schema) in [
            ("any_of", "anyOf"),
            ("all_of", "allOf"),
            ("exactly_one_of", "oneOf"),
        ] {
            let Some(branches) = source.get(native) else {
                continue;
            };
            let branches = branches
                .as_array()
                .ok_or_else(|| LinkmlError::new(format!("{path}/{native} must be an array")))?;
            if branches.is_empty() {
                return Err(LinkmlError::new(format!("{path}/{native} cannot be empty")));
            }
            let mut translated = Vec::new();
            for (index, branch) in branches.iter().enumerate() {
                let branch_path = path.child(native).child_index(index);
                let branch = branch
                    .as_object()
                    .ok_or_else(|| LinkmlError::new(format!("{branch_path} must be a mapping")))?;
                translated.push(if class_expression {
                    self.class_expression_schema(branch, &branch_path, visiting, depth + 1)?
                } else {
                    let translated =
                        self.expression_schema(branch, &branch_path, visiting, depth + 1)?;
                    self.audit_expression_fields(branch, &branch_path)?;
                    translated
                });
            }
            crate::json_model::insert_sorted(target, schema, Value::Array(translated));
        }
        if let Some(branches) = source.get("none_of") {
            let branches = branches
                .as_array()
                .ok_or_else(|| LinkmlError::new(format!("{path}/none_of must be an array")))?;
            if branches.is_empty() {
                return Err(LinkmlError::new(format!("{path}/none_of cannot be empty")));
            }
            let mut translated = Vec::new();
            for (index, branch) in branches.iter().enumerate() {
                let branch_path = path.child("none_of").child_index(index);
                let branch = branch
                    .as_object()
                    .ok_or_else(|| LinkmlError::new(format!("{branch_path} must be a mapping")))?;
                translated.push(if class_expression {
                    self.class_expression_schema(branch, &branch_path, visiting, depth + 1)?
                } else {
                    let translated =
                        self.expression_schema(branch, &branch_path, visiting, depth + 1)?;
                    self.audit_expression_fields(branch, &branch_path)?;
                    translated
                });
            }
            let negated = if translated.len() == 1 {
                translated.pop().expect("length checked")
            } else {
                crate::json_model::object(Map::from_iter([(
                    "anyOf".to_owned(),
                    Value::Array(translated),
                )]))
            };
            crate::json_model::insert_sorted(target, "not", negated);
        }
        Ok(())
    }

    fn class_expression_schema(
        &mut self,
        expression: &Object,
        path: &SchemaPath,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<Value, LinkmlError> {
        let parent = if let Some(parent) = expression.get("is_a") {
            let parent = parent
                .as_str()
                .ok_or_else(|| LinkmlError::new(format!("{path}/is_a must be a string")))?;
            self.record("schema-identity-dropped", &path.child("is_a"));
            Some(self.class_schema(parent, visiting, depth + 1)?)
        } else {
            None
        };
        let mut target = Object::new().with("type", "object");
        self.apply_compositions(expression, path, visiting, depth, &mut target, true)?;
        let own: Map<String, Value> = target.into_iter().collect();
        if let Some(slot_conditions) = expression.get("slot_conditions") {
            let slot_conditions = slot_conditions.as_object().ok_or_else(|| {
                LinkmlError::new(format!("{path}/slot_conditions must be a mapping"))
            })?;
            for (slot, condition) in slot_conditions {
                if !condition.is_object() {
                    return Err(LinkmlError::new(format!(
                        "{path}/slot_conditions/{} must be a mapping",
                        purrdf_iri::json_pointer::escape_token(slot)
                    )));
                }
            }
            self.record("schema-applicator-dropped", &path.child("slot_conditions"));
        }
        self.audit_element_fields(
            expression,
            path,
            &[
                "is_a",
                "slot_conditions",
                "any_of",
                "all_of",
                "exactly_one_of",
                "none_of",
            ],
        )?;
        let has_own_semantics = own.len() > 1;
        if parent.is_none() && !has_own_semantics && !expression.contains_key("slot_conditions") {
            self.record("schema-applicator-dropped", path);
        }
        if let Some(parent) = parent {
            if has_own_semantics {
                Ok(crate::json_model::object(Map::from_iter([
                    (
                        "allOf".to_owned(),
                        Value::Array(vec![parent, crate::json_model::object(own)]),
                    ),
                    ("type".to_owned(), Value::String("object".to_owned())),
                ])))
            } else {
                Ok(parent)
            }
        } else {
            Ok(crate::json_model::object(own))
        }
    }

    fn slot_identity(
        &self,
        name: &str,
        slot: &Object,
        path: &SchemaPath,
    ) -> Result<String, LinkmlError> {
        if name.starts_with('@') {
            if slot.contains_key("slot_uri") {
                return Err(LinkmlError::new(format!(
                    "{path} reserved JSON-LD slot {name:?} cannot declare slot_uri"
                )));
            }
            return Ok(name.to_owned());
        }
        let identity = slot
            .get("slot_uri")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| LinkmlError::new(format!("{path}/slot_uri must be a string")))
            })
            .transpose()?
            .unwrap_or(name);
        self.expand_iri(identity, path)
    }

    fn expand_iri(&self, value: &str, path: &SchemaPath) -> Result<String, LinkmlError> {
        if let Some((prefix, local)) = value.split_once(':')
            && let Some(namespace) = self.prefixes.get(prefix)
        {
            if local.is_empty() {
                return Err(LinkmlError::new(format!(
                    "{path} CURIE {value:?} has an empty local part"
                )));
            }
            return validate_absolute(&format!("{namespace}{local}"), path);
        }
        if purrdf_iri::parse(value).is_ok_and(|iri| iri.has_scheme()) {
            return Ok(value.to_owned());
        }
        if value.is_empty() || value.contains(':') {
            return Err(LinkmlError::new(format!(
                "{path} identity {value:?} is neither an absolute IRI nor a declared CURIE"
            )));
        }
        let namespace = self.prefixes.get(&self.default_prefix).ok_or_else(|| {
            LinkmlError::new("LinkML default prefix is missing from the validated prefix map")
        })?;
        validate_absolute(&format!("{namespace}{value}"), path)
    }

    fn identity(&self, name: &str) -> Result<&str, LinkmlError> {
        self.identities
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| LinkmlError::new(format!("unknown LinkML element reference {name:?}")))
    }

    fn enter_element(
        &self,
        kind: &str,
        name: &str,
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<(), LinkmlError> {
        if depth > MAX_ELEMENT_DEPTH {
            return Err(LinkmlError::new(format!(
                "LinkML {kind} {name:?} exceeds reference depth {MAX_ELEMENT_DEPTH}"
            )));
        }
        if !visiting.insert(format!("{kind}:{name}")) {
            return Err(LinkmlError::new(format!(
                "cyclic LinkML {kind} reference includes {name:?}"
            )));
        }
        Ok(())
    }

    fn is_package_infrastructure(&self, name: &str) -> bool {
        let Some(class) = self.classes.get(name).and_then(Value::as_object) else {
            return false;
        };
        if name == "Node" {
            return class
                .get("attributes")
                .and_then(Value::as_object)
                .is_some_and(|attributes| {
                    ["@id", "@type", "@annotation"]
                        .iter()
                        .all(|key| attributes.contains_key(key))
                });
        }
        name == "Annotation"
            && class.get("title").and_then(Value::as_str)
                == Some("RDF-1.2 statement metadata (reifier annotation)")
    }

    /// The projection of a list, `{"@list": [...]}`, whose one attribute is
    /// the ordered, multivalued `@list` slot: its cardinality bounds, element
    /// uniqueness and range state the members' array schema exactly (the
    /// members of a JSON-LD list are ordered, so `list_elements_ordered`
    /// widens nothing here).
    fn list_carrier_schema(
        &mut self,
        name: &str,
        visiting: &mut BTreeSet<String>,
        depth: usize,
        path: &SchemaPath,
    ) -> Result<Option<Value>, LinkmlError> {
        let Some(slot) = self
            .classes
            .get(name)
            .and_then(Value::as_object)
            .and_then(|class| class.get("attributes"))
            .and_then(Value::as_object)
            .filter(|attributes| attributes.len() == 1)
            .and_then(|attributes| attributes.get("@list"))
            .and_then(Value::as_object)
            .cloned()
        else {
            return Ok(None);
        };
        let slot_path = path.child("attributes").child("@list");
        if optional_bool(&slot, "required", &slot_path)? != Some(true)
            || optional_bool(&slot, "multivalued", &slot_path)? != Some(true)
        {
            return Ok(None);
        }
        let mut members = Map::from_iter([("type".to_owned(), Value::String("array".to_owned()))]);
        if let Some(value) = optional_u64(&slot, "minimum_cardinality", &slot_path)? {
            members.insert("minItems".to_owned(), Value::from(value));
        }
        if let Some(value) = optional_u64(&slot, "maximum_cardinality", &slot_path)? {
            members.insert("maxItems".to_owned(), Value::from(value));
        }
        if optional_bool(&slot, "list_elements_unique", &slot_path)? == Some(true) {
            members.insert("uniqueItems".to_owned(), Value::Bool(true));
        }
        let mut item_fields = slot;
        for field in [
            "alias",
            "required",
            "multivalued",
            "minimum_cardinality",
            "maximum_cardinality",
            "list_elements_ordered",
            "list_elements_unique",
            "inlined",
            "inlined_as_list",
        ] {
            item_fields.remove(field);
        }
        // An empty list (`rdf:nil`'s) has no member for a range to judge; the
        // range the emitter wrote is its fallback carrier, not a constraint.
        if members.get("maxItems") != Some(&Value::from(0_u64)) {
            let items = self.expression_schema(&item_fields, &slot_path, visiting, depth + 1)?;
            if items.as_object().is_none_or(|object| !object.is_empty()) {
                members.insert("items".to_owned(), items);
            }
        }
        Ok(Some(crate::json_model::json!({
            "type": "object",
            "properties": { "@list": crate::json_model::object(members) },
            "required": ["@list"]
        })))
    }

    fn package_carrier_schema(&self, name: &str) -> Result<Option<Value>, LinkmlError> {
        let Some(class) = self.classes.get(name).and_then(Value::as_object) else {
            return Ok(None);
        };
        let Some(attributes) = class.get("attributes").and_then(Value::as_object) else {
            return Ok(None);
        };
        let attributes_path = element_path("classes", name).child("attributes");
        if attributes.len() == 1 && attributes.contains_key("@id") {
            let id = attributes["@id"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@id")
                ))
            })?;
            if optional_bool(id, "required", &attributes_path.child("@id"))? == Some(true) {
                // An IRI or blank-node reference states its `@id` label pattern.
                let mut id_schema = crate::json_model::json!({ "type": "string" });
                if let Some(pattern) = id.get("pattern") {
                    let pattern = pattern.as_str().ok_or_else(|| {
                        LinkmlError::new(format!(
                            "{}/pattern must be a string",
                            attributes_path.child("@id")
                        ))
                    })?;
                    crate::json_model::set_member(
                        &mut id_schema,
                        "pattern",
                        Value::String(pattern.to_owned()),
                    );
                }
                return Ok(Some(crate::json_model::json!({
                    "type": "object",
                    "properties": { "@id": id_schema },
                    "required": ["@id"]
                })));
            }
        }
        if attributes.len() == 2
            && attributes.contains_key("@value")
            && attributes.contains_key("@type")
            && let Some(datatype) = attributes["@type"]
                .get("equals_string")
                .and_then(Value::as_str)
        {
            // One datatype's typed-literal object: `@type` is the datatype, and
            // `@value` a string carrying the datatype's format or lexical pattern.
            let value = attributes["@value"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@value")
                ))
            })?;
            let mut value_schema = crate::json_model::json!({ "type": "string" });
            match value.get("range").and_then(Value::as_str) {
                Some("string") | None => {}
                Some("datetime") => {
                    crate::json_model::set_member(&mut value_schema, "format", "date-time");
                }
                Some("date") => crate::json_model::set_member(&mut value_schema, "format", "date"),
                Some("time") => crate::json_model::set_member(&mut value_schema, "format", "time"),
                Some("uri") => crate::json_model::set_member(&mut value_schema, "format", "uri"),
                Some(_) => return Ok(None),
            }
            if let Some(pattern) = value.get("pattern") {
                let pattern = pattern.as_str().ok_or_else(|| {
                    LinkmlError::new(format!(
                        "{}/pattern must be a string",
                        attributes_path.child("@value")
                    ))
                })?;
                crate::json_model::set_member(
                    &mut value_schema,
                    "pattern",
                    Value::String(pattern.to_owned()),
                );
            }
            return Ok(Some(crate::json_model::json!({
                "type": "object",
                "properties": {
                    "@value": value_schema,
                    "@type": { "const": datatype }
                },
                "required": ["@value", "@type"]
            })));
        }
        if attributes.len() == 2
            && attributes.contains_key("@value")
            && attributes.contains_key("@type")
        {
            let value = attributes["@value"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@value")
                ))
            })?;
            let datatype = attributes["@type"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@type")
                ))
            })?;
            if optional_bool(value, "required", &attributes_path.child("@value"))? == Some(true)
                && datatype.get("range").and_then(Value::as_str) == Some("string")
            {
                return Ok(Some(crate::json_model::json!({
                    "type": "object",
                    "properties": {
                        "@value": {},
                        "@type": { "type": "string" }
                    },
                    "required": ["@value"]
                })));
            }
        }
        if attributes.len() == 3
            && attributes.contains_key("@value")
            && attributes.contains_key("@language")
            && attributes.contains_key("@direction")
        {
            // A directional language-tagged literal (`rdf:dirLangString`).
            return Ok(Some(crate::json_model::json!({
                "type": "object",
                "properties": {
                    "@value": { "type": "string" },
                    "@language": { "type": "string" },
                    "@direction": {
                        "enum": [RdfTextDirection::Ltr.as_str(), RdfTextDirection::Rtl.as_str()]
                    }
                },
                "required": ["@value", "@language", "@direction"]
            })));
        }
        if attributes.len() == 2
            && attributes.contains_key("@value")
            && attributes.contains_key("@language")
        {
            let value = attributes["@value"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@value")
                ))
            })?;
            let language = attributes["@language"].as_object().ok_or_else(|| {
                LinkmlError::new(format!(
                    "{} must be a mapping",
                    attributes_path.child("@language")
                ))
            })?;
            if optional_bool(value, "required", &attributes_path.child("@value"))? == Some(true)
                && optional_bool(language, "required", &attributes_path.child("@language"))?
                    == Some(true)
            {
                // A `sh:languageIn` object states its tag pattern; the object of
                // any language-tagged literal (`rdf:langString`) states none.
                let mut language_schema = crate::json_model::json!({ "type": "string" });
                if let Some(pattern) = language.get("pattern") {
                    let pattern = pattern.as_str().ok_or_else(|| {
                        LinkmlError::new(format!(
                            "{}/pattern must be a string",
                            attributes_path.child("@language")
                        ))
                    })?;
                    crate::json_model::set_member(
                        &mut language_schema,
                        "pattern",
                        Value::String(pattern.to_owned()),
                    );
                }
                return Ok(Some(crate::json_model::json!({
                    "type": "object",
                    "properties": {
                        "@value": { "type": "string" },
                        "@language": language_schema
                    },
                    "required": ["@value", "@language"]
                })));
            }
        }
        Ok(None)
    }

    fn audit_element_fields(
        &mut self,
        object: &Object,
        path: &SchemaPath,
        known: &[&str],
    ) -> Result<(), LinkmlError> {
        for (key, value) in object {
            if matches!(key.as_str(), "title" | "description") {
                if !value.is_string() {
                    return Err(LinkmlError::new(format!(
                        "{path}/{} must be a string",
                        purrdf_iri::json_pointer::escape_token(key)
                    )));
                }
                self.record("annotation-dropped", &path.child(key));
            } else if key == "alias" {
                if !value.is_string() {
                    return Err(LinkmlError::new(format!("{path}/alias must be a string")));
                }
                self.record("schema-identity-dropped", &path.child("alias"));
            } else if !known.contains(&key.as_str()) {
                self.record("unknown-keyword-dropped", &path.child(key));
            }
        }
        Ok(())
    }

    fn audit_slot_fields(&mut self, object: &Object, path: &SchemaPath) -> Result<(), LinkmlError> {
        let known = [
            "slot_uri",
            "alias",
            "title",
            "description",
            "range",
            "required",
            "multivalued",
            "minimum_cardinality",
            "maximum_cardinality",
            "list_elements_ordered",
            "list_elements_unique",
            "has_member",
            "inlined",
            "inlined_as_list",
            "pattern",
            "minimum_value",
            "maximum_value",
            "equals_string",
            "equals_number",
            "any_of",
            "all_of",
            "exactly_one_of",
            "none_of",
        ];
        self.audit_element_fields(object, path, &known)
    }

    fn audit_expression_fields(
        &mut self,
        object: &Object,
        path: &SchemaPath,
    ) -> Result<(), LinkmlError> {
        self.audit_element_fields(
            object,
            path,
            &[
                "range",
                "pattern",
                "minimum_value",
                "maximum_value",
                "equals_string",
                "equals_number",
                "any_of",
                "all_of",
                "exactly_one_of",
                "none_of",
            ],
        )
    }

    fn map_expression_locations(
        &mut self,
        pivot_path: &SchemaPath,
        native_path: &SchemaPath,
        source: &Object,
        translated: &Value,
    ) {
        let scalar_path = if translated
            .as_object()
            .and_then(|object| object.get("type"))
            .and_then(Value::as_str)
            == Some("array")
        {
            pivot_path.child("items")
        } else {
            pivot_path.clone()
        };
        if source.contains_key("range") {
            for keyword in ["type", "format", "$ref"] {
                self.map_location(&scalar_path.child(keyword), &native_path.child("range"));
            }
        }
        for (native, schema) in [
            ("pattern", "pattern"),
            ("minimum_value", "minimum"),
            ("maximum_value", "maximum"),
            ("equals_string", "const"),
            ("equals_number", "const"),
            ("any_of", "anyOf"),
            ("all_of", "allOf"),
            ("exactly_one_of", "oneOf"),
            ("none_of", "not"),
        ] {
            if source.contains_key(native) {
                self.map_location(&scalar_path.child(schema), &native_path.child(native));
            }
        }
    }

    fn record(&mut self, code: &str, path: &SchemaPath) {
        if !self.recorded_losses.insert((code.to_owned(), path.clone())) {
            return;
        }
        let contract = self
            .contract
            .entries()
            .iter()
            .find(|entry| entry.code == code)
            .unwrap_or_else(|| panic!("unregistered LinkML import loss code `{code}`"));
        self.losses.record(LossEntry {
            code: code.to_owned().into(),
            from: SOURCE.to_owned().into(),
            to: TARGET.to_owned().into(),
            note: contract.note.to_string().into(),
            site: purrdf_core::LossSite::Stage {
                name: LOSS_CONTEXT.to_owned(),
            },
            subject: path.to_loss_subject(),
            detail: Vec::new(),
        });
    }

    fn map_location(&mut self, pivot: &SchemaPath, native: &SchemaPath) {
        self.locations
            .insert(pivot.tokens().to_vec(), native.tokens().to_vec());
    }
}

/// The document's classes by name, first member first, so that each slot
/// report finds its class by a map search.
fn class_index(root: &Object) -> BTreeMap<&str, &Value> {
    let mut index = BTreeMap::new();
    if let Some(classes) = root.get("classes").and_then(Value::as_object) {
        for (name, class) in classes.iter() {
            index.entry(name.as_str()).or_insert(class);
        }
    }
    index
}

fn section<'a>(root: &'a Object, name: &str) -> Result<&'a Object, LinkmlError> {
    static EMPTY: std::sync::OnceLock<Object> = std::sync::OnceLock::new();
    root.get(name)
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| LinkmlError::new(format!("#/{name} must be a mapping")))
        })
        .transpose()
        .map(|value| value.unwrap_or_else(|| EMPTY.get_or_init(Object::new)))
}

fn document_prefixes(root: &Object) -> Result<BTreeMap<String, String>, LinkmlError> {
    let prefixes = root
        .get("prefixes")
        .and_then(Value::as_object)
        .ok_or_else(|| LinkmlError::new("#/prefixes must be a mapping"))?;
    prefixes
        .iter()
        .map(|(prefix, value)| {
            let namespace = match value {
                Value::String(namespace) => namespace,
                Value::Object(object) => object
                    .get("prefix_reference")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        LinkmlError::new(format!(
                            "#/prefixes/{} requires string prefix_reference",
                            purrdf_iri::json_pointer::escape_token(prefix)
                        ))
                    })?,
                _ => {
                    return Err(LinkmlError::new(format!(
                        "#/prefixes/{} must be a string or mapping",
                        purrdf_iri::json_pointer::escape_token(prefix)
                    )));
                }
            };
            Ok((prefix.clone(), namespace.to_owned()))
        })
        .collect()
}

fn validate_absolute(value: &str, path: &SchemaPath) -> Result<String, LinkmlError> {
    match purrdf_iri::BaseIri::parse(value) {
        Ok(_) => Ok(value.to_owned()),
        Err(purrdf_iri::IriError::NonAbsoluteBase(_)) => Err(LinkmlError::new(format!(
            "{path} forms relative IRI {value:?}"
        ))),
        Err(error) => Err(LinkmlError::new(format!(
            "{path} forms invalid IRI {value:?}: {error}"
        ))),
    }
}

fn required_bool(object: &Object, key: &str, path: &SchemaPath) -> Result<bool, LinkmlError> {
    object
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| LinkmlError::new(format!("{path} must be a boolean")))
}

fn optional_bool(
    object: &Object,
    key: &str,
    path: &SchemaPath,
) -> Result<Option<bool>, LinkmlError> {
    object
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| LinkmlError::new(format!("{path}/{key} must be a boolean")))
        })
        .transpose()
}

fn optional_u64(object: &Object, key: &str, path: &SchemaPath) -> Result<Option<u64>, LinkmlError> {
    object
        .get(key)
        .map(|value| {
            value.as_u64().ok_or_else(|| {
                LinkmlError::new(format!("{path}/{key} must be a non-negative integer"))
            })
        })
        .transpose()
}

fn element_path(section: &str, name: &str) -> SchemaPath {
    SchemaPath::root().child(section).child(name)
}

/// `subject` with its longest mapped pivot prefix (the whole path, or the
/// leading tokens of it) replaced by the pivot's native location. Candidates
/// are looked up longest first, so each subject costs one lookup per token.
fn remap_location(
    subject: &[String],
    mappings: &BTreeMap<Vec<String>, Vec<String>>,
) -> Vec<String> {
    for end in (0..=subject.len()).rev() {
        if let Some(native) = mappings.get(&subject[..end]) {
            let mut remapped = native.clone();
            remapped.extend_from_slice(&subject[end..]);
            return remapped;
        }
    }
    subject.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_model::json;
    use crate::json_schema::{CompiledSchema, Namespaces};
    use crate::linkml::{LinkmlConfig, emit_linkml};
    use crate::schema_import::SchemaDatatypeMap;
    use crate::shapes::{Constraint, Path};

    use purrdf_xsd::datatype::XSD_NS as XSD;

    fn config() -> SchemaImportConfig {
        let namespaces = Namespaces::new(
            "ex",
            &[("ex".to_owned(), "https://example.org/".to_owned())],
        )
        .expect("namespaces");
        let datatypes = SchemaDatatypeMap::new(
            format!("{XSD}string"),
            format!("{XSD}boolean"),
            format!("{XSD}integer"),
            format!("{XSD}decimal"),
            format!("{XSD}dateTime"),
            format!("{XSD}date"),
            format!("{XSD}time"),
            format!("{XSD}anyURI"),
        )
        .expect("datatypes");
        SchemaImportConfig::new(namespaces, datatypes)
    }

    fn linkml_config() -> LinkmlConfig {
        LinkmlConfig::new(
            "https://example.org/schema/linkml",
            "Example-Schema",
            "Caller document.",
            "ex",
            BTreeMap::from([
                ("ex".to_owned(), "https://example.org/".to_owned()),
                ("linkml".to_owned(), "https://w3id.org/linkml/".to_owned()),
            ]),
        )
        .expect("LinkML config")
    }

    fn native_document() -> LinkmlDocument {
        LinkmlDocument::from_value(json!({
            "id": "https://example.org/schema/linkml",
            "name": "Example-Schema",
            "description": "Native source.",
            "metamodel_version": "1.11.0",
            "prefixes": {
                "ex": "https://example.org/",
                "linkml": "https://w3id.org/linkml/"
            },
            "default_prefix": "ex",
            "imports": ["linkml:types"],
            "types": {
                "PositiveInteger": {
                    "uri": "ex:PositiveInteger",
                    "typeof": "integer",
                    "minimum_value": 0
                }
            },
            "enums": {
                "Color": {
                    "enum_uri": "ex:Color",
                    "permissible_values": {
                        "red": { "meaning": "ex:red", "title": "Red" },
                        "plain": {}
                    }
                }
            },
            "slots": {
                "name": {
                    "slot_uri": "ex:name",
                    "range": "string",
                    "required": true,
                    "pattern": "^[A-Z]"
                }
            },
            "classes": {
                "Address": {
                    "class_uri": "ex:Address",
                    "attributes": {
                        "city": {
                            "slot_uri": "ex:city",
                            "range": "string",
                            "required": true
                        }
                    },
                    "extra_slots": { "allowed": false }
                },
                "Person": {
                    "class_uri": "ex:Person",
                    "slots": ["name"],
                    "attributes": {
                        "age": {
                            "slot_uri": "ex:age",
                            "range": "PositiveInteger",
                            "required": true
                        },
                        "color": {
                            "slot_uri": "ex:color",
                            "range": "Color"
                        },
                        "friend": {
                            "slot_uri": "ex:friend",
                            "range": "Person",
                            "inlined": true
                        },
                        "tags": {
                            "slot_uri": "ex:tags",
                            "range": "string",
                            "multivalued": true,
                            "minimum_cardinality": 2,
                            "maximum_cardinality": 4,
                            "list_elements_unique": true
                        }
                    },
                    "extra_slots": { "allowed": false }
                }
            }
        }))
        .expect("native LinkML")
    }

    fn compile_turtle(body: &str) -> CompiledSchema {
        let source = format!(
            r"
            @prefix ex:  <https://example.org/> .
            @prefix sh:  <http://www.w3.org/ns/shacl#> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
            {body}
            "
        );
        let dataset = crate::text_ingest::parse_turtle_to_dataset(&source, None).expect("parse");
        let shapes = crate::shapes::from_dataset(&dataset).expect("shapes");
        crate::json_schema::compile(&shapes, config().namespaces()).expect("schema compilation")
    }

    #[test]
    fn native_classes_slots_types_and_enums_import_deterministically() {
        let document = native_document();
        let imported = import_document(&document, &config(), None).expect("import");
        assert_eq!(imported.shapes.node_shapes.len(), 2);
        let person = imported
            .shapes
            .node_shapes
            .iter()
            .find(|shape| shape.id.to_string().contains("Person"))
            .expect("Person shape");
        let tags = person
            .property_shapes
            .iter()
            .find(|property| {
                matches!(&property.path, Path::Predicate(predicate) if predicate.as_str() == "https://example.org/tags")
            })
            .expect("tags");
        assert!(
            tags.constraints
                .iter()
                .any(|constraint| matches!(constraint, Constraint::MinCount(2)))
        );
        assert!(
            tags.constraints
                .iter()
                .any(|constraint| matches!(constraint, Constraint::MaxCount(4)))
        );
        let observed = imported
            .losses
            .entries()
            .iter()
            .map(|entry| (entry.code.as_ref(), entry.subject.clone()))
            .collect::<BTreeSet<_>>();
        assert!(observed.contains(&(
            "unique-items-validation-dropped",
            crate::schema_catalog::pointer_subject(
                "#/classes/Person/attributes/tags/list_elements_unique"
            )
        )));
        assert!(observed.contains(&(
            "enum-metadata-dropped",
            crate::schema_catalog::pointer_subject("#/enums/Color/permissible_values/red/title")
        )));
        check_ledger_sound(&imported.losses, SOURCE, TARGET).expect("sound ledger");

        let repeated = import_document(&document, &config(), None).expect("repeat import");
        assert_eq!(imported.losses.render_json(), repeated.losses.render_json());
        let first = crate::json_schema::compile(&imported.shapes, config().namespaces())
            .expect("schema compilation");
        let second = crate::json_schema::compile(&repeated.shapes, config().namespaces())
            .expect("schema compilation");
        assert_eq!(first.schema_json, second.schema_json);

        let yaml = write_linkml(&document).expect("canonical YAML");
        let reparsed = parse_linkml(&yaml).expect("parse canonical YAML");
        let from_yaml = import_document(&reparsed, &config(), None).expect("import YAML");
        assert_eq!(
            imported.losses.render_json(),
            from_yaml.losses.render_json()
        );
        let yaml_compiled = crate::json_schema::compile(&from_yaml.shapes, config().namespaces())
            .expect("schema compilation");
        assert_eq!(first.schema_json, yaml_compiled.schema_json);
    }

    #[test]
    fn emitted_package_verifies_artifacts_and_imports_without_helpers() {
        let compiled = compile_turtle(
            r#"
            ex:AddressShape a sh:NodeShape ;
                sh:targetClass ex:Address ;
                sh:closed true ;
                sh:property [
                    sh:path ex:city ;
                    sh:datatype xsd:string ;
                    sh:minCount 1 ;
                    sh:maxCount 1 ;
                    sh:pattern "^[A-Z]"
                ] .

            ex:PersonShape a sh:NodeShape ;
                sh:targetClass ex:Person ;
                sh:closed true ;
                sh:property [
                    sh:path ex:name ;
                    sh:datatype xsd:string ;
                    sh:minCount 1 ;
                    sh:maxCount 1 ;
                    sh:pattern "^[A-Z]"
                ] ;
                sh:property [
                    sh:path ex:address ;
                    sh:class ex:Address ;
                    sh:maxCount 1
                ] ;
                sh:property [
                    sh:path ex:age ;
                    sh:datatype xsd:integer ;
                    sh:maxCount 1 ;
                    sh:minInclusive 0 ;
                    sh:maxInclusive 130
                ] ;
                sh:property [
                    sh:path ex:tags ;
                    sh:datatype xsd:string ;
                    sh:minCount 2 ;
                    sh:maxCount 4
                ] ;
                sh:property [
                    sh:path ex:state ;
                    sh:maxCount 1 ;
                    sh:in ( ex:active "inactive" )
                ] .
            "#,
        );
        let package = emit_linkml(&compiled, &linkml_config()).expect("emit LinkML");
        let imported = import_package(&package, &config()).expect("import package");
        assert_eq!(imported.shapes.node_shapes.len(), 2);
        assert!(
            imported
                .shapes
                .node_shapes
                .iter()
                .any(|shape| shape.id.to_string().contains("Person"))
        );
        let recompiled = crate::json_schema::compile(&imported.shapes, config().namespaces())
            .expect("schema compilation");
        assert_eq!(recompiled.schema_json, compiled.schema_json);

        let mut bad_yaml = package.clone();
        bad_yaml.yaml.push_str("# drift\n");
        assert!(import_package(&bad_yaml, &config()).is_err());

        let mut bad_map = package;
        *bad_map
            .element_names
            .values_mut()
            .next()
            .expect("element map") = "MissingElement".to_owned();
        assert!(import_package(&bad_map, &config()).is_err());
    }

    #[test]
    fn renamed_package_verifies_reports_and_reconstructs_source_predicates() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "Carrier": {
                    "type": "object",
                    "properties": {
                        "ex:a/b": { "type": "string" },
                        "https://outside.example/path/value": { "type": "integer" },
                        "custom:value/path": { "type": "boolean" },
                        "skos:definition": { "type": "string" }
                    },
                    "required": ["ex:a/b"]
                }
            }
        });
        let compiled = CompiledSchema {
            schema_json: format!("{}\n", crate::json_model::write_pretty(&schema)),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        };
        let linkml = linkml_config()
            .with_slot_rehomes(BTreeSet::from(["skos:definition".to_owned()]))
            .expect("exact re-home config");
        let package = emit_linkml(&compiled, &linkml).expect("renamed package");
        assert_eq!(package.slot_renames.len(), 4);

        let imported = import_package(&package, &config()).expect("verified reverse import");
        let predicates = imported
            .shapes
            .node_shapes
            .iter()
            .flat_map(|shape| &shape.property_shapes)
            .filter_map(|property| match &property.path {
                Path::Predicate(predicate) => Some(predicate.as_str()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            predicates,
            BTreeSet::from([
                "custom:value/path",
                "https://example.org/a/b",
                "https://example.org/definition",
                "https://outside.example/path/value",
            ])
        );

        let mut bad_report = package.clone();
        bad_report.slot_renames[0].new_slot_name.push_str("_drift");
        assert!(
            import_package(&bad_report, &config())
                .expect_err("public report drift rejected")
                .detail()
                .contains("retained emitted report")
        );

        let mut bad_order = package.clone();
        bad_order.slot_renames.swap(0, 1);
        assert!(import_package(&bad_order, &config()).is_err());

        let mut bad_losses = package.clone();
        bad_losses.losses = LossLedger::new();
        assert!(
            import_package(&bad_losses, &config())
                .expect_err("loss drift rejected")
                .detail()
                .contains("retained emitted ledger")
        );

        let mut bad_document = package;
        let renamed = bad_document.slot_renames[0].clone();
        let mut value = bad_document.document.as_value().clone();
        value["classes"][renamed.emitted_class.as_str()]["attributes"]
            [renamed.new_slot_name.as_str()]["slot_uri"] = Value::String("ex:tampered".to_owned());
        bad_document.document = LinkmlDocument::from_value(value).expect("valid tampered document");
        bad_document.yaml = write_linkml(&bad_document.document).expect("tampered YAML");
        bad_document.canonical_yaml.clone_from(&bad_document.yaml);
        assert!(
            import_package(&bad_document, &config())
                .expect_err("slot identity drift rejected")
                .detail()
                .contains("disagrees with emitted slot_uri")
        );

        let skipped = emit_linkml(
            &compiled,
            &linkml.with_sanitize_policy(super::super::SanitizePolicy::Skip),
        )
        .expect("skip package");
        let mut bad_diagnostic = skipped;
        bad_diagnostic.slot_diagnostics[0].detail.push_str(" drift");
        assert!(import_package(&bad_diagnostic, &config()).is_err());
    }

    /// A renamed field shared through one global slot still verifies against
    /// its slot report and reads back as the source predicate in every class
    /// that lists the slot.
    #[test]
    fn renamed_shared_global_slot_verifies_and_reconstructs_the_source_predicate() {
        let carrier = json!({
            "type": "object",
            "properties": {"ex:a/b": {"$ref": "#/$defs/Target"}}
        });
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"First": carrier, "Second": carrier, "Target": {"type": "object"}}
        });
        let compiled = CompiledSchema {
            schema_json: format!("{}\n", crate::json_model::write_pretty(&schema)),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        };
        let package = emit_linkml(&compiled, &linkml_config()).expect("renamed shared package");
        let root = package.document.as_value();
        assert!(root["slots"]["ex:a_b"].is_object(), "one global slot");
        for class in ["First", "Second"] {
            assert_eq!(
                root["classes"][class]["slots"],
                json!(["ex:a_b"]),
                "{class}"
            );
        }

        let imported = import_package(&package, &config()).expect("verified reverse import");
        let paths = imported
            .shapes
            .node_shapes
            .iter()
            .flat_map(|shape| &shape.property_shapes)
            .filter_map(|property| match &property.path {
                Path::Predicate(predicate) => Some(predicate.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(paths, ["https://example.org/a/b"; 2]);
    }

    /// The package's generated field set is checked against the retained
    /// emitted set, and each member must be an emitted element. A set that
    /// names an emitted element is accepted.
    #[test]
    fn generated_field_set_tampering_is_refused() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"Carrier": {"type": "object", "properties": {"ex:a": {"type": "string"}}}}
        });
        let compiled = CompiledSchema {
            schema_json: format!("{}\n", crate::json_model::write_pretty(&schema)),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        };
        let package = emit_linkml(&compiled, &linkml_config()).expect("package");
        import_package(&package, &config()).expect("the emitted set imports");

        let mut changed = package.clone();
        changed.generated_fields.insert("Carrier".to_owned());
        assert!(
            import_package(&changed, &config())
                .expect_err("a changed generated field set is rejected")
                .detail()
                .contains("differs from its retained emitted set")
        );

        let mut missing = package.clone();
        missing.generated_fields.insert("Absent".to_owned());
        missing
            .canonical_generated_fields
            .insert("Absent".to_owned());
        assert!(
            import_package(&missing, &config())
                .expect_err("a generated field that is no emitted element is rejected")
                .detail()
                .contains("is not an emitted element")
        );

        let mut named = package;
        named.generated_fields.insert("Carrier".to_owned());
        named
            .canonical_generated_fields
            .insert("Carrier".to_owned());
        import_package(&named, &config()).expect("an emitted element is accepted");
    }

    #[test]
    fn has_member_on_a_list_is_contains_and_on_a_single_value_is_recorded() {
        let tags_has_value = |document: &LinkmlDocument| {
            let imported = import_document(document, &config(), None).expect("import");
            let has_value = imported
                .shapes
                .node_shapes
                .iter()
                .flat_map(|shape| &shape.property_shapes)
                .filter(|property| {
                    matches!(&property.path, Path::Predicate(predicate) if predicate.as_str() == "https://example.org/tags")
                })
                .flat_map(|property| &property.constraints)
                .filter_map(|constraint| match constraint {
                    Constraint::HasValue(term) => Some(format!("{term:?}")),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (has_value, imported.losses)
        };
        let (control, _) = tags_has_value(&native_document());
        assert!(control.is_empty(), "{control:?}");

        let mut value = native_document().into_value();
        value["classes"]["Person"]["attributes"]["tags"]["has_member"] =
            json!({ "equals_string": "urgent" });
        value["classes"]["Person"]["attributes"]["color"]["has_member"] =
            json!({ "equals_string": "red" });
        let document = LinkmlDocument::from_value(value).expect("has_member document");
        let (has_value, losses) = tags_has_value(&document);
        assert_eq!(has_value.len(), 1, "{has_value:?}");
        assert!(has_value[0].contains("urgent"), "{has_value:?}");
        let observed = losses
            .entries()
            .iter()
            .filter(|entry| {
                crate::schema_catalog::pointer_tokens(&entry.subject)
                    .is_some_and(|tokens| tokens.iter().any(|token| token == "has_member"))
            })
            .map(|entry| (entry.code.to_string(), entry.subject.clone()))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            observed,
            BTreeSet::from([(
                "schema-applicator-dropped".to_owned(),
                crate::schema_catalog::pointer_subject(
                    "#/classes/Person/attributes/color/has_member"
                )
            )])
        );
        check_ledger_sound(&losses, SOURCE, TARGET).expect("sound ledger");
    }

    #[test]
    fn accepted_native_omissions_are_located_and_malformed_fields_fail_closed() {
        let mut value = native_document().into_value();
        value["prefixes"]["ex"] = json!({
            "prefix_prefix": "ex",
            "prefix_reference": "https://example.org/",
            "x-prefix-extension": true
        });
        value["classes"]["Child"] = json!({
            "class_uri": "ex:Child",
            "is_a": "Person",
            "slot_usage": {
                "name": { "required": false }
            },
            "extra_slots": {
                "allowed": true,
                "range_expression": {
                    "range": "string",
                    "x-range-extension": true
                },
                "x-extra-extension": true
            },
            "any_of": [{
                "slot_conditions": {
                    "name": { "required": true }
                },
                "x-branch-extension": true
            }]
        });
        let document = LinkmlDocument::from_value(value).expect("extended native document");
        let imported = import_document(&document, &config(), None).expect("ledgered import");
        assert_eq!(imported.shapes.node_shapes.len(), 3);
        let observed = imported
            .losses
            .entries()
            .iter()
            .map(|entry| (entry.code.as_ref(), entry.subject.clone()))
            .collect::<BTreeSet<_>>();
        for expected in [
            (
                "unknown-keyword-dropped",
                "#/prefixes/ex/x-prefix-extension",
            ),
            (
                "schema-applicator-dropped",
                "#/classes/Child/slot_usage/name",
            ),
            (
                "schema-applicator-dropped",
                "#/classes/Child/any_of/0/slot_conditions",
            ),
            (
                "unknown-keyword-dropped",
                "#/classes/Child/any_of/0/x-branch-extension",
            ),
            (
                "unknown-keyword-dropped",
                "#/classes/Child/extra_slots/range_expression/x-range-extension",
            ),
            (
                "unknown-keyword-dropped",
                "#/classes/Child/extra_slots/x-extra-extension",
            ),
        ] {
            let (code, location) = expected;
            assert!(
                observed.contains(&(code, crate::schema_catalog::pointer_subject(location))),
                "missing {expected:?}"
            );
        }
        check_ledger_sound(&imported.losses, SOURCE, TARGET).expect("sound ledger");

        let mut value = native_document().into_value();
        value["classes"]["Person"]["attributes"]["tags"]["inlined"] = json!("yes");
        let document = LinkmlDocument::from_value(value).expect("valid envelope");
        assert!(
            import_document(&document, &config(), None)
                .expect_err("malformed inlined flag")
                .to_string()
                .contains("must be a boolean")
        );

        let mut value = native_document().into_value();
        value["enums"]["Color"]["permissible_values"]["red"]["title"] = json!(7);
        let document = LinkmlDocument::from_value(value).expect("valid envelope");
        assert!(
            import_document(&document, &config(), None)
                .expect_err("malformed enum title")
                .to_string()
                .contains("must be a string")
        );
    }

    /// A carrier class named with `/` or `~` is reported at the member it
    /// names: the location holds the class name as one escaped token, and the
    /// name is neither split nor replaced by a placeholder.
    #[test]
    fn carrier_class_location_addresses_the_class_with_slash_or_tilde_names() {
        for (class, spelled) in [("A/B", "A~1B"), ("C~D", "C~0D")] {
            let mut value = native_document().into_value();
            value["classes"][class] = json!({
                "attributes": { "@id": { "required": "yes" } }
            });
            value["classes"]["Person"]["attributes"]["friend"]["range"] =
                Value::String(class.to_owned());
            let document = LinkmlDocument::from_value(value).expect("envelope remains valid");
            let visible = BTreeSet::from(["Person".to_owned()]);
            let message = import_document(&document, &config(), Some(&visible))
                .expect_err("a non-boolean required is refused")
                .to_string();
            assert_eq!(
                message,
                format!("#/classes/{spelled}/attributes/@id/required must be a boolean")
            );
        }
    }

    #[test]
    fn malformed_native_references_and_identity_collisions_fail_closed() {
        let mut value = native_document().into_value();
        value["classes"]["Person"]["attributes"]["friend"]["range"] =
            Value::String("Missing".to_owned());
        let document = LinkmlDocument::from_value(value).expect("envelope remains valid");
        assert!(
            import_document(&document, &config(), None)
                .expect_err("missing range")
                .to_string()
                .contains("unknown LinkML range")
        );

        let mut value = native_document().into_value();
        value["classes"]["Address"]["class_uri"] = Value::String("ex:Person".to_owned());
        let document = LinkmlDocument::from_value(value).expect("envelope remains valid");
        assert!(
            import_document(&document, &config(), None)
                .expect_err("identity collision")
                .to_string()
                .contains("same IRI")
        );
    }
}
