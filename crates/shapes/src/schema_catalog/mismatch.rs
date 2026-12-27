// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare schema package records by value, retaining only the first differing entry.

use super::SchemaEmissionError;
use crate::{GraphqlDefinitionMap, GraphqlEnumValueMap, GraphqlNameMap, GraphqlUnionMemberMap};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::collections::BTreeMap;
use thin_rust_error::{ErrorValue, StructuredError};

/// The first map entry whose presence or value differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapDifference {
    component: &'static str,
    key: Option<String>,
    expected: Option<Entry>,
    actual: Option<Entry>,
}
impl StructuredError for MapDifference {
    thin_rust_error::error_visit! {
        @record self {component,key,expected,actual}=>"schema-entry-mismatch"{
            "component"=>Code(self.component),
            "key"=>Value(self.key.as_deref().map_or(ErrorValue::Absent,ErrorValue::Text)),
            "expected"=>Value(self.expected.as_ref().map_or(ErrorValue::Absent,|value|ErrorValue::Record(value))),
            "actual"=>Value(self.actual.as_ref().map_or(ErrorValue::Absent,|value|ErrorValue::Record(value))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Name(String),
    Definition(GraphqlDefinitionMap),
    Fields(Vec<Field>),
    Values(Vec<GraphqlEnumValueMap>),
    Members(Vec<GraphqlUnionMemberMap>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    property: String,
    name: String,
}
impl StructuredError for Field {
    thin_rust_error::error_visit! {
        @record self {property,name}=>"schema-graphql-field"{"property"=>Text(&self.property),"name"=>Text(&self.name)}
    }
}
impl StructuredError for GraphqlDefinitionMap {
    thin_rust_error::error_visit! {
        @record self {output_type,input_type}=>"schema-graphql-definition"{"output_type"=>Text(&self.output_type),"input_type"=>Text(&self.input_type)}
    }
}
impl StructuredError for GraphqlEnumValueMap {
    thin_rust_error::error_visit! {
        @record self {source_value,graphql_name}=>"schema-graphql-value"{"source_value"=>Record(&self.source_value),"graphql_name"=>Text(&self.graphql_name)}
    }
}
impl StructuredError for GraphqlUnionMemberMap {
    thin_rust_error::error_visit! {
        @record self {branch,input_field,output_type,wrapped}=>"schema-graphql-member"{
            "branch"=>Unsigned(self.branch as u128),"input_field"=>Text(&self.input_field),"output_type"=>Text(&self.output_type),"wrapped"=>Boolean(self.wrapped)
        }
    }
}
impl StructuredError for Entry {
    thin_rust_error::error_visit! {
        Name(name)=>"schema-entry-name"{"name"=>Text(name)},
        Definition(value)=>"schema-entry-definition"{"definition"=>Record(value)},
        Fields(values)=>"schema-entry-fields"{"fields"=>List(values.iter().map(|entry|ErrorValue::Record(entry)))},
        Values(values)=>"schema-entry-values"{"values"=>List(values.iter().map(|entry|ErrorValue::Record(entry)))},
        Members(values)=>"schema-entry-members"{"members"=>List(values.iter().map(|entry|ErrorValue::Record(entry)))},
    }
}

trait Retain: Eq {
    fn agrees(
        &self,
        other: &Self,
        _memory: &mut Memory<'_, Resident>,
    ) -> Result<bool, StorageError> {
        Ok(self == other)
    }
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError>;
}

impl Retain for String {
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError> {
        Ok(Entry::Name(memory.string(self)?))
    }
}

impl Retain for GraphqlDefinitionMap {
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError> {
        Ok(Entry::Definition(Self {
            input_type: memory.string(&self.input_type)?,
            output_type: memory.string(&self.output_type)?,
        }))
    }
}
impl Retain for BTreeMap<String, String> {
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError> {
        let mut fields = Vec::new();
        memory.reserve(&mut fields, self.len())?;
        for (property, name) in self {
            fields.push(Field {
                property: memory.string(property)?,
                name: memory.string(name)?,
            });
        }
        Ok(Entry::Fields(fields))
    }
}
impl Retain for Vec<GraphqlEnumValueMap> {
    fn agrees(
        &self,
        other: &Self,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<bool, StorageError> {
        if self.len() != other.len() {
            return Ok(false);
        }
        for (left, right) in self.iter().zip(other) {
            if left.graphql_name != right.graphql_name
                || !left
                    .source_value
                    .eq_with_memory(&right.source_value, memory)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError> {
        let mut values = Self::new();
        memory.reserve(&mut values, self.len())?;
        for entry in self {
            values.push(GraphqlEnumValueMap {
                source_value: entry.source_value.clone_with_memory(memory)?,
                graphql_name: memory.string(&entry.graphql_name)?,
            });
        }
        Ok(Entry::Values(values))
    }
}
impl Retain for Vec<GraphqlUnionMemberMap> {
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Entry, StorageError> {
        let mut values = Self::new();
        memory.reserve(&mut values, self.len())?;
        for entry in self {
            values.push(GraphqlUnionMemberMap {
                branch: entry.branch,
                input_field: memory.string(&entry.input_field)?,
                output_type: memory.string(&entry.output_type)?,
                wrapped: entry.wrapped,
            });
        }
        Ok(Entry::Members(values))
    }
}
fn compare<T: Retain>(
    component: &'static str,
    expected: &BTreeMap<String, T>,
    actual: &BTreeMap<String, T>,
    memory: &mut Memory<'_, Resident>,
) -> Result<Option<MapDifference>, StorageError> {
    let mut left = expected.iter();
    let mut right = actual.iter();
    loop {
        let (key, expected, actual) = match (left.next(), right.next()) {
            (None, None) => return Ok(None),
            (Some((key, value)), None) => (key, Some(value), None),
            (None, Some((key, value))) => (key, None, Some(value)),
            (Some((key, value)), Some((other, found))) => match key.cmp(other) {
                std::cmp::Ordering::Less => (key, Some(value), None),
                std::cmp::Ordering::Greater => (other, None, Some(found)),
                std::cmp::Ordering::Equal if value.agrees(found, memory)? => {
                    continue;
                }
                std::cmp::Ordering::Equal => (key, Some(value), Some(found)),
            },
        };
        return Ok(Some(MapDifference {
            component,
            key: Some(memory.string(key)?),
            expected: expected.map(|value| value.retain(memory)).transpose()?,
            actual: actual.map(|value| value.retain(memory)).transpose()?,
        }));
    }
}

pub(crate) trait PackageMap {
    fn difference(
        &self,
        other: &Self,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Option<MapDifference>, StorageError>;
}
impl PackageMap for BTreeMap<String, String> {
    fn difference(
        &self,
        other: &Self,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Option<MapDifference>, StorageError> {
        compare("names", self, other, memory)
    }
}

impl PackageMap for GraphqlNameMap {
    fn difference(
        &self,
        other: &Self,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Option<MapDifference>, StorageError> {
        for (component, left, right) in [
            ("dialect", &self.dialect, &other.dialect),
            ("schema_name", &self.schema_name, &other.schema_name),
        ] {
            if left != right {
                return Ok(Some(MapDifference {
                    component,
                    key: None,
                    expected: Some(Retain::retain(left, memory)?),
                    actual: Some(Retain::retain(right, memory)?),
                }));
            }
        }
        if let Some(delta) = compare("definitions", &self.definitions, &other.definitions, memory)?
        {
            return Ok(Some(delta));
        }
        if let Some(delta) = compare("fields", &self.fields, &other.fields, memory)? {
            return Ok(Some(delta));
        }
        if let Some(delta) = compare("enum_values", &self.enum_values, &other.enum_values, memory)?
        {
            return Ok(Some(delta));
        }
        compare("unions", &self.unions, &other.unions, memory)
    }
}

impl SchemaEmissionError {
    pub(crate) fn check_map<T: PackageMap>(
        surface: &'static str,
        field: &'static str,
        expected: &T,
        actual: &T,
    ) -> Result<(), Self> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        if let Some(difference) = expected.difference(actual, &mut memory)? {
            return Err(Self::PackageField {
                surface,
                field,
                difference: memory.boxed(difference)?,
            });
        }
        Ok(())
    }
}
