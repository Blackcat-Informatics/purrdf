// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{
    Compound, Encode, Event, ModelError, ModelPath, ReadHint, Shape, ValueReader, ValueWriter,
};

/// How many fields in a record recognize a wire name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldClaim {
    /// No field recognizes this name.
    None,
    /// Exactly one field recognizes this name.
    One,
    /// Several fields recognize this name. The wire value is ambiguous.
    Ambiguous,
}

impl FieldClaim {
    /// Combine claims from separate sets of fields.
    #[must_use]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, claim) | (claim, Self::None) => claim,
            _ => Self::Ambiguous,
        }
    }
}

/// A record's canonical field names and read aliases, including flattened fields.
pub trait RecordNames {
    /// Count the fields that recognize a spelling without reading the field value.
    fn claim(name: &str) -> FieldClaim;

    /// Visit each canonical field name and alias in declaration order.
    ///
    /// # Errors
    /// Propagate a visitor refusal unchanged and stop visiting.
    fn visit_names(
        visitor: &mut dyn FnMut(&'static str) -> Result<(), ModelError>,
    ) -> Result<(), ModelError>;
}

/// A record mapping that can write its fields inside another record.
pub trait EncodeRecord: Encode + RecordNames {
    /// Emit only the field names and values, without opening or closing a record.
    ///
    /// # Errors
    /// Refuse ambiguous record names before emitting any fields. Propagate
    /// value, format, and sink errors at their model paths.
    fn encode_fields(
        &self,
        path: &ModelPath<'_>,
        writer: &mut dyn ValueWriter,
    ) -> Result<(), ModelError>;
}

/// A record mapping that can read its fields in another record's stream.
pub trait DecodeRecord<'de>: RecordNames + Sized {
    /// Intermediate field values; a final value exists only after completion.
    type Fields;

    /// Start with no field values.
    fn start_fields() -> Self::Fields;

    /// Read the value of the field named by a label that is already consumed.
    ///
    /// # Errors
    /// Refuse unclaimed, ambiguous or duplicate fields and propagate reader
    /// and value errors unchanged.
    fn decode_field(
        fields: &mut Self::Fields,
        name: &str,
        path: &ModelPath<'_>,
        reader: &mut dyn ValueReader<'de>,
    ) -> Result<(), ModelError>;

    /// Finish the record after all field labels and values have been read.
    ///
    /// # Errors
    /// Refuse missing required fields and propagate errors from child records.
    fn finish_fields(fields: Self::Fields, path: &ModelPath<'_>) -> Result<Self, ModelError>;
}

/// Reject record names shared by more than one field or reserved by the adapter.
///
/// # Errors
/// Return an error at the conflicting spelling or propagate a naming error.
pub fn check_record_names<T: RecordNames>(
    path: &ModelPath<'_>,
    reserved: Option<&str>,
) -> Result<(), ModelError> {
    T::visit_names(&mut |name| check_record_name(path, name, reserved, T::claim(name)))
}

/// Reject one ambiguous or reserved record name.
///
/// # Errors
/// Return an error at the conflicting spelling.
pub fn check_record_name(
    path: &ModelPath<'_>,
    name: &str,
    reserved: Option<&str>,
    claim: FieldClaim,
) -> Result<(), ModelError> {
    if claim == FieldClaim::Ambiguous || reserved == Some(name) {
        Err(ModelError::mismatch(
            &path.key(name),
            "unique, unreserved record field name",
        ))
    } else {
        Ok(())
    }
}

/// Decode the field sequence and its closing boundary.
///
/// # Errors
/// Propagate reader and field callback errors. Reject missing labels or
/// an incomplete record.
pub fn read_record_fields<'de>(
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    members: Option<usize>,
    mut read: impl FnMut(&str, &mut dyn ValueReader<'de>) -> Result<(), ModelError>,
) -> Result<(), ModelError> {
    let mut seen = 0_usize;
    loop {
        match reader.read(path, ReadHint::Field)? {
            Some(Event::Field(name)) if members != Some(seen) => {
                read(&name, reader)?;
                seen = seen.checked_add(1).ok_or_else(|| {
                    ModelError::mismatch(path, "representable record member count")
                })?;
            }
            Some(Event::End) => {
                return ModelError::check_count(
                    path,
                    "declared record member count",
                    members,
                    seen,
                );
            }
            Some(Event::Field(_)) => {
                return Err(ModelError::detailed(
                    path,
                    "declared record member count",
                    crate::Detail::Excess { declared: seen },
                ));
            }
            _ => return Err(ModelError::mismatch(path, "record field or end of record")),
        }
    }
}

/// Open and decode a record through its separate field mapping.
///
/// # Errors
/// Refuse non-record values, incomplete bodies, and conflicting or missing
/// fields at their model paths.
pub fn decode_record<'de, T: DecodeRecord<'de>>(
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    shape: Shape,
    flattened: bool,
) -> Result<T, ModelError> {
    if flattened {
        check_record_names::<T>(path, None)?;
    }
    let Some(Event::Begin {
        kind: Compound::Record,
        members,
    }) = reader.read(path, ReadHint::Value(shape))?
    else {
        return Err(ModelError::mismatch(path, "record"));
    };
    let mut fields = T::start_fields();
    read_record_fields(path, reader, members, |name, reader| {
        T::decode_field(&mut fields, name, path, reader)
    })?;
    T::finish_fields(fields, path)
}

/// Refuse a second occurrence and otherwise read a field into its typed slot.
///
/// # Errors
/// Reject repeated fields, including alias/canonical pairs, or propagate a
/// reader or value error.
pub fn read_field<'de, T>(
    slot: &mut Option<T>,
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    decode: impl FnOnce(&ModelPath<'_>, &mut dyn ValueReader<'de>) -> Result<T, ModelError>,
) -> Result<(), ModelError> {
    if slot.is_some() {
        return Err(ModelError::mismatch(path, "a field supplied only once"));
    }
    *slot = Some(decode(path, reader)?);
    Ok(())
}

/// Consume the closing boundary of a positional model value.
///
/// # Errors
/// Refuse additional values or an incomplete compound.
pub fn read_model_end(
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'_>,
) -> Result<(), ModelError> {
    match reader.read(path, ReadHint::End)? {
        Some(Event::End) => Ok(()),
        _ => Err(ModelError::mismatch(path, "end of model value")),
    }
}

/// Read the next positional field or report that the compound ended.
///
/// A compound end is consumed once. Later calls with the same true
/// `ended` flag report absence without consuming siblings.
///
/// # Errors
/// Refuse a truncated or unread positional field and propagate reader or
/// value errors.
pub fn read_position<'de, T>(
    ended: &mut bool,
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    shape: Shape,
    decode: impl FnOnce(&ModelPath<'_>, &mut dyn ValueReader<'de>) -> Result<T, ModelError>,
) -> Result<Option<T>, ModelError> {
    if *ended {
        return Ok(None);
    }
    match reader.read(path, ReadHint::Value(shape))? {
        Some(Event::End) => {
            *ended = true;
            Ok(None)
        }
        Some(event) => {
            decode_from_event(event, path, reader, "consumed positional field", decode).map(Some)
        }
        None => Err(ModelError::mismatch(
            path,
            "positional field or compound end",
        )),
    }
}

pub(crate) fn decode_from_event<'de, T>(
    event: Event<'de>,
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    expected: &'static str,
    decode: impl FnOnce(&ModelPath<'_>, &mut dyn ValueReader<'de>) -> Result<T, ModelError>,
) -> Result<T, ModelError> {
    let mut replay = FirstEvent {
        event: Some(event),
        reader,
    };
    let decoded = decode(path, &mut replay)?;
    if replay.event.is_some() {
        return Err(ModelError::mismatch(path, expected));
    }
    Ok(decoded)
}

struct FirstEvent<'a, 'de> {
    event: Option<Event<'de>>,
    reader: &'a mut dyn ValueReader<'de>,
}

impl<'de> ValueReader<'de> for FirstEvent<'_, 'de> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        match self.event.take() {
            Some(event) => Ok(Some(event)),
            None => self.reader.read(path, hint),
        }
    }
}
