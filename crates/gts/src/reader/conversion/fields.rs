// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source fields whose meaning survives stripping the original wire structure.

use purrdf_lex::cbor::{StructuralItem, Value, head};

use super::{
    metadata::carried,
    terms::{Failure, Finding, keep, number},
};

const HEADER_FIELDS: &[&str] = &["gts", "v", "cat", "dct", "id", "prof", "layout", "meta"];
const CODEC_STRUCTURE: &[&str] = &["name", "cls", "dct", "p"];
const FRAME_FIELDS: &[&str] = &["t", "d", "id", "prev", "x", "sig", "pub", "to"];
const SNAPSHOT_FIELDS: &[&str] = &["terms", "quads", "reifies", "annot", "blobs", "meta"];
const INDEX_FIELDS: &[&str] = &["count", "head", "off", "ti", "dict", "mmr"];

pub(super) struct Header {
    pub(super) profile: String,
    pub(super) layout: Option<String>,
    pub(super) meta: Option<Value>,
    pub(super) extension: Option<Value>,
    pub(super) catalog_extension: Option<Value>,
}

impl Header {
    pub(super) fn read(item: StructuralItem<'_>) -> Result<Self, Failure> {
        let mut finding = None;
        let mut optional = |value| keep(&mut finding, value).map(Option::flatten);
        let meta = optional(item.get("meta")?.map(carried).transpose())?;
        let extension = optional(extensions(item, HEADER_FIELDS))?;
        let catalog_extension = optional(catalog_extension(item.get("cat")?))?;
        let profile = keep(&mut finding, item.get("prof")?.map(text).transpose())?.flatten();
        let layout = keep(&mut finding, item.get("layout")?.map(text).transpose())?.flatten();
        if let Some(finding) = finding {
            return Err(finding.into());
        }
        Ok(Self {
            profile: profile.unwrap_or_else(|| String::from("generic")),
            layout,
            meta,
            extension,
            catalog_extension,
        })
    }
}

pub(super) fn text(item: StructuralItem<'_>) -> Result<String, Failure> {
    if item.major() != head::TEXT {
        return Err(Finding::FrameShape.into());
    }
    carried(item)?
        .into_text()
        .map_err(|_| Finding::FrameShape.into())
}

pub(super) fn extensions(
    item: StructuralItem<'_>,
    defined: &[&str],
) -> Result<Option<Value>, Failure> {
    let mut carried_entries = Vec::new();
    let mut finding = None;
    let entries = item.map().ok_or(Finding::FrameShape)?;
    for entry in entries {
        let (key, value) = entry?;
        let Some(key) = keep(&mut finding, text(key))? else {
            continue;
        };
        if defined.contains(&key.as_str()) {
            continue;
        }
        if let Some(value) = keep(&mut finding, carried(value))? {
            carried_entries.try_reserve(1)?;
            carried_entries.push((Value::Text(key), value));
        }
    }
    if let Some(finding) = finding {
        return Err(finding.into());
    }
    Ok((!carried_entries.is_empty()).then_some(Value::Map(carried_entries)))
}

fn catalog_extension(catalog: Option<StructuralItem<'_>>) -> Result<Option<Value>, Failure> {
    let Some(entries) = catalog.and_then(StructuralItem::map) else {
        return Ok(None);
    };
    let mut carried_entries = Vec::new();
    for entry in entries {
        let (id, codec) = entry?;
        if codec.major() == head::MAP
            && let Some(extension) = extensions(codec, CODEC_STRUCTURE)?
        {
            let id = carried(id)?;
            carried_entries.try_reserve(1)?;
            carried_entries.push((id, extension));
        }
    }
    Ok((!carried_entries.is_empty()).then_some(Value::Map(carried_entries)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameKind {
    Terms,
    Quads,
    Reifies,
    Annot,
    Snapshot,
    Meta,
    Blob,
    Suppress,
    Index,
}

impl FrameKind {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "terms" => Some(Self::Terms),
            "quads" => Some(Self::Quads),
            "reifies" => Some(Self::Reifies),
            "annot" => Some(Self::Annot),
            "snapshot" => Some(Self::Snapshot),
            "meta" => Some(Self::Meta),
            "blob" => Some(Self::Blob),
            "suppress" => Some(Self::Suppress),
            "index" => Some(Self::Index),
            _ => None,
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Terms => "terms",
            Self::Quads => "quads",
            Self::Reifies => "reifies",
            Self::Annot => "annot",
            Self::Snapshot => "snapshot",
            Self::Meta => "meta",
            Self::Blob => "blob",
            Self::Suppress => "suppress",
            Self::Index => "index",
        }
    }
}

pub(super) struct TermNote {
    pub(super) position: usize,
    pub(super) term: usize,
    pub(super) keys: Value,
}

pub(super) struct Frame {
    pub(super) kind: FrameKind,
    pub(super) ordinal: u64,
    pub(super) public: Option<Value>,
    pub(super) recipients: Option<Value>,
    pub(super) extension: Option<Value>,
    pub(super) payload_extension: Option<Value>,
    pub(super) terms: Vec<TermNote>,
}

impl Frame {
    pub(super) fn read(
        fields: StructuralItem<'_>,
        decoded: Option<StructuralItem<'_>>,
        kind: FrameKind,
        ordinal: u64,
        first_term: usize,
    ) -> Result<Self, Failure> {
        let public = if kind == FrameKind::Blob {
            Ok(None)
        } else {
            fields.get("pub")?.map(carried).transpose()
        };
        let mut finding = None;
        let public = keep(&mut finding, public)?.flatten();
        let recipients = keep(&mut finding, fields.get("to")?.map(carried).transpose())?.flatten();
        let extension = keep(&mut finding, extensions(fields, FRAME_FIELDS))?.flatten();
        let payload_extension = match (kind, decoded) {
            (FrameKind::Snapshot, Some(item)) => extensions(item, SNAPSHOT_FIELDS),
            (FrameKind::Index, Some(item)) => extensions(item, INDEX_FIELDS),
            _ => Ok(None),
        };
        let payload_extension = keep(&mut finding, payload_extension)?.flatten();
        let term_list = match (kind, decoded) {
            (FrameKind::Terms, item) => item,
            (FrameKind::Snapshot, Some(item)) => item.get("terms")?,
            _ => None,
        };
        let terms = keep(&mut finding, term_notes(term_list, first_term))?;
        if let Some(finding) = finding {
            return Err(finding.into());
        }
        Ok(Self {
            kind,
            ordinal,
            public,
            recipients,
            extension,
            payload_extension,
            terms: terms.unwrap_or_default(),
        })
    }

    pub(super) fn has_image(&self) -> bool {
        self.public.is_some()
            || self.recipients.is_some()
            || self.extension.is_some()
            || self.payload_extension.is_some()
            || !self.terms.is_empty()
    }
}

fn term_notes(list: Option<StructuralItem<'_>>, first: usize) -> Result<Vec<TermNote>, Failure> {
    let mut notes = Vec::new();
    let Some(terms) = list.and_then(StructuralItem::array) else {
        return Ok(notes);
    };
    for (position, term) in terms.enumerate() {
        let term = term?;
        let Some(kind) = term.get("k")?.map(number).transpose()?.flatten() else {
            continue;
        };
        let used: &[&str] = match kind {
            0 | 2 => &["k", "v"],
            1 => &["k", "v", "l", "dt", "dir"],
            3 => &["k", "tt"],
            _ => continue,
        };
        if let Some(keys) = extensions(term, used)? {
            let term = first.checked_add(position).ok_or(Finding::Reference)?;
            notes.try_reserve(1)?;
            notes.push(TermNote {
                position,
                term,
                keys,
            });
        }
    }
    Ok(notes)
}
