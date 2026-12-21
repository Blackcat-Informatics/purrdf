// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Derive complete QS-16 records from the selected P3 projection.

use super::{PageFamily, PageKey, PageRecord, SnapshotError, SourceIndex, push};
use crate::v2::snapshot::native::{NativeLiteralForm, NativeTermKey};
use crate::v2::summary::{self, Typed};
use purrdf_core::graph::{GraphError, scc_component_index_with_memory};
use purrdf_iri::vocab::rdfs;
use purrdf_lex::{
    allocation::{Memory, Resident},
    unicode,
};
use purrdf_xsd::rfc3339;

impl<'a> SourceIndex<'a> {
    pub(super) fn key(&self, rank: u64) -> Result<NativeTermKey<'a>, SnapshotError> {
        let index = usize::try_from(rank.checked_sub(1).ok_or(SnapshotError::Structure)?)
            .map_err(|_| SnapshotError::Structure)?;
        Ok(self.terms.get(index).ok_or(SnapshotError::Structure)?.0)
    }
}

fn lower(input: &str) -> Result<String, SnapshotError> {
    unicode::lowercase_with_memory(input, &mut Memory::new(&mut Resident))
        .map_err(SnapshotError::Storage)
}

pub(super) fn text(
    rows: &mut Vec<PageRecord>,
    subject: u64,
    lexical: &str,
    labels: bool,
) -> Result<(), SnapshotError> {
    if labels {
        let mut collapsed = String::new();
        collapsed.try_reserve_exact(lexical.len())?;
        for part in lexical
            .split(purrdf_lex::terminals::is_unicode_white_space)
            .filter(|s| !s.is_empty())
        {
            if !collapsed.is_empty() {
                collapsed.push(' ');
            }
            collapsed.push_str(part);
        }
        let normalize = |text: &str| {
            unicode::nfc_with_memory(text, &mut Memory::new(&mut Resident))
                .map_err(SnapshotError::Storage)
        };
        let mut label = normalize(&collapsed)?;
        label.truncate(label.floor_char_boundary(512));
        let key = normalize(&lower(&label)?)?;
        push(
            rows,
            PageRecord {
                key: PageKey::Text(key, subject),
                label: Some(label),
            },
        )?;
    } else {
        for token in lexical.split(|c| !unicode::is_alphanumeric(c)) {
            if token.chars().nth(1).is_some() {
                push(rows, PageKey::Text(lower(token)?, subject).into())?;
            }
        }
    }
    Ok(())
}

// The projection has discarded physical VALUES declarations. A typed
// key is valid only if its unique P3 generator gives the same spelling.
fn generated(lexical: &str, kind: u64) -> Option<Typed> {
    match kind {
        1 => Some(Typed::Boolean(match lexical {
            "true" => true,
            "false" => false,
            _ => return None,
        })),
        2 | 3 => {
            let n = lexical.parse::<i128>().ok()?;
            if lexical.starts_with('+')
                || lexical.starts_with("-0")
                || (lexical.starts_with('0') && lexical.len() > 1)
            {
                return None;
            }
            if kind == 2 {
                return Some(Typed::Unsigned(u64::try_from(n).ok()?));
            }
            let bound = 1_i128 << 64;
            (-bound..bound).contains(&n).then_some(Typed::Integer(n))
        }
        4 => {
            let (s, n) = rfc3339::parse(
                lexical,
                rfc3339::Separator::Rfc3339Abnf,
                rfc3339::LeapSecond::MonthEnd,
            )
            .ok()?;
            (s >= -62_135_596_800 && rfc3339::format(s, n).ok()? == lexical)
                .then_some(Typed::Time(i128::from(s), u64::from(n)))
        }
        _ => None,
    }
}

fn value_key(term: NativeTermKey<'_>, kind: u64) -> [u8; 17] {
    if let NativeTermKey::Literal(lexical, NativeLiteralForm::Typed, datatype) = term
        && Some(datatype) == summary::datatype(kind)
        && let Some(value) = generated(lexical, kind).and_then(summary::ordered_key)
    {
        return value;
    }
    [0; 17]
}

impl PageFamily {
    pub(super) fn derive(self, source: &SourceIndex<'_>) -> Result<Vec<PageRecord>, SnapshotError> {
        self.validate(source)?;
        let mut rows = Vec::new();
        match self {
            Self::Statistics(g, p, k) => statistics(source, g, p, k, &mut rows)?,
            Self::Paths(g, p) => paths(source, g, p, &mut rows)?,
            Self::Domains(g, p) | Self::Values(g, p, _) => {
                for &[s, predicate, o, graph] in &source.quads {
                    if graph != g || predicate != p {
                        continue;
                    }
                    if let Self::Values(_, _, kind) = self {
                        let key = value_key(source.key(o)?, kind);
                        push(&mut rows, PageKey::Value(key, s, o).into())?;
                    } else {
                        push(&mut rows, PageKey::Domain(1, s).into())?;
                        push(&mut rows, PageKey::Domain(2, o).into())?;
                    }
                }
            }
            Self::Tokens | Self::Labels => {
                let labels = self == Self::Labels;
                for &[s, p, o, _] in &source.quads {
                    if let NativeTermKey::Literal(lexical, _, _) = source.key(o)?
                        && (!labels || source.key(p)? == NativeTermKey::Iri(rdfs::LABEL))
                    {
                        text(&mut rows, s, lexical, labels)?;
                    }
                }
            }
        }
        canonicalize(&mut rows);
        Ok(rows)
    }
}

// The least label precedes its aliases in unsigned byte order.
// Other families have no data outside the sort key.
pub(super) fn canonicalize(rows: &mut Vec<PageRecord>) {
    rows.sort_unstable();
    rows.dedup_by(|a, b| a.key == b.key);
}

fn statistics(
    source: &SourceIndex<'_>,
    g: u64,
    p: u64,
    k: u64,
    rows: &mut Vec<PageRecord>,
) -> Result<(), SnapshotError> {
    let mut statements = Vec::new();
    let mut objects = Vec::new();
    for &[s, pred, o, graph] in &source.quads {
        if graph == g {
            push(&mut statements, (s, pred))?;
            if p == pred {
                push(&mut objects, o)?;
            }
        }
    }
    statements.sort_unstable();
    statements.dedup();
    let mut sets = Vec::new();
    for group in statements.chunk_by(|a, b| a.0 == b.0) {
        if group.binary_search_by_key(&p, |row| row.1).is_ok() {
            let mut list = Vec::new();
            list.try_reserve_exact(group.len())?;
            list.extend(group.iter().map(|x| x.1));
            push(&mut sets, list)?;
        }
    }
    objects.sort_unstable();
    let mut frequencies = Vec::new();
    for run in objects.chunk_by(|a, b| a == b) {
        push(
            &mut frequencies,
            (core::cmp::Reverse(run.len() as u64), run[0]),
        )?;
    }
    push(
        rows,
        PageKey::Totals(
            objects.len() as u64,
            sets.len() as u64,
            frequencies.len() as u64,
        )
        .into(),
    )?;
    frequencies.sort_unstable();
    for (core::cmp::Reverse(n), o) in frequencies.into_iter().take(k as usize) {
        push(rows, PageKey::Frequency(o, n).into())?;
    }
    sets.sort_unstable();
    for group in sets.chunk_by_mut(|a, b| a == b) {
        let predicates = core::mem::take(&mut group[0]);
        push(
            rows,
            PageKey::Predicates(predicates, group.len() as u64).into(),
        )?;
    }
    Ok(())
}

fn paths(
    source: &SourceIndex<'_>,
    g: u64,
    p: u64,
    rows: &mut Vec<PageRecord>,
) -> Result<(), SnapshotError> {
    let edges = source
        .quads
        .iter()
        .filter_map(|&[s, pred, o, graph]| (g == graph && p == pred).then_some((s, o)));
    let mut nodes = Vec::new();
    for (s, o) in edges.clone() {
        push(&mut nodes, s)?;
        push(&mut nodes, o)?;
    }
    nodes.sort_unstable();
    nodes.dedup();
    let mut graph = Vec::new();
    graph.try_reserve_exact(nodes.len())?;
    graph.resize_with(nodes.len(), Vec::new);
    let dense = |id| {
        nodes
            .binary_search(&id)
            .map_err(|_| SnapshotError::Structure)
    };
    for (s, o) in edges {
        push(&mut graph[dense(s)?], dense(o)?)?;
    }
    let components = scc_component_index_with_memory(&graph, &mut Memory::new(&mut Resident))
        .map_err(|err| match err {
            GraphError::Storage(e) => SnapshotError::Storage(e),
            GraphError::InvalidEdge { .. } => SnapshotError::Structure,
        })?;
    let mut least = Vec::new();
    least.try_reserve_exact(nodes.len())?;
    least.resize(nodes.len(), u64::MAX);
    for (&rank, &id) in nodes.iter().zip(&components) {
        least[id] = least[id].min(rank);
    }
    for (i, &node) in nodes.iter().enumerate() {
        let from = least[components[i]];
        push(rows, PageKey::Component(node, from).into())?;
        for &target in &graph[i] {
            let to = least[components[target]];
            // An internal edge is a self-loop or belongs to a nontrivial cycle.
            let key = if from == to {
                PageKey::Cycle(from)
            } else {
                PageKey::Edge(from, to)
            };
            push(rows, key.into())?;
        }
    }
    Ok(())
}
