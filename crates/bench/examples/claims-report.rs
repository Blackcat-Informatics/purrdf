// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Report-only Linux worker for bounded RDF 1.2 claim measurements.

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("claims-report requires Linux process limits and accounting");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("claims-report failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use purrdf::entail::{Materialization, materialize};
    use purrdf_bench::{CLAIM_ROWS, CorpusSpec, write_claim_row};
    use purrdf_core::{
        CANON_CORPUS_POLICY, CanonicalizationControl, FallibleDatasetView, PackBuilder, PackView,
        ResourceDimension, SegmentedBuildLimits, SegmentedImage, SegmentedReadLimits,
    };
    use purrdf_hash::{hex, sha2::Sha256};
    use purrdf_iri::vocab::{rdf, rdfs};
    use purrdf_sparql_eval::{
        NativeSparqlEngine, QueryGovernors, QueryOptions, RetainedSparqlResult,
    };
    use purrdf_testkit::bench::counter::{CounterCommand, CounterControl, collect_instructions};
    use std::ffi::OsString;
    use std::fmt::Debug;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::Command;
    use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    struct Input {
        spec: CorpusSpec,
        next: u64,
        line: String,
        offset: usize,
        digest: Sha256,
        bytes: u64,
    }

    impl Read for Input {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let mut used = 0;
            while used < buffer.len() {
                if self.offset == self.line.len() {
                    if self.next == self.spec.quads() {
                        break;
                    }
                    self.line.clear();
                    write_claim_row(&mut self.line, &self.spec, self.next);
                    self.next += 1;
                    if self.next.is_multiple_of(1_000_000) {
                        eprintln!(
                            "generated_lines={} bytes_delivered={}",
                            self.next, self.bytes
                        );
                    }
                    self.offset = 0;
                }
                let n = (self.line.len() - self.offset).min(buffer.len() - used);
                buffer[used..used + n]
                    .copy_from_slice(&self.line.as_bytes()[self.offset..self.offset + n]);
                self.offset += n;
                used += n;
            }
            self.digest.update(&buffer[..used]);
            self.bytes += used as u64;
            Ok(used)
        }
    }

    fn rss() -> Result<(u64, u64)> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        let read = |key: &str| -> Result<u64> {
            Ok(status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next())
                .ok_or_else(|| format!("missing {key}"))?
                .parse()?)
        };
        Ok((read("VmRSS:")?, read("VmHWM:")?))
    }

    struct Report {
        selected: String,
        counted: bool,
        cap: u64,
    }

    impl Report {
        fn phase<T>(&mut self, name: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
            println!("begin={name}");
            std::io::stdout().flush()?;
            let mut control = if self.selected == name {
                self.counted = true;
                Some(CounterControl::required()?)
            } else {
                None
            };
            // Reset the process high-water mark to the current RSS for this phase.
            std::fs::write("/proc/self/clear_refs", "5\n")?;
            if let Some(c) = &mut control {
                c.command(CounterCommand::Enable)?;
            }
            let window = WholeProcessWindow::open();
            let result = work();
            let m = window.close();
            if let Some(c) = &mut control {
                c.command(CounterCommand::Disable)?;
            }
            let (resident, peak) = rss()?;
            println!(
                "phase={name} success={} allocations={} requested_bytes={} retained_bytes={} peak_working_bytes={} rss_kib={resident} peak_rss_kib={peak}",
                result.is_ok(),
                m.allocations,
                m.requested_bytes,
                m.retained_bytes,
                m.peak_working_bytes
            );
            result.map_err(|e| format!("{name}: {e}").into())
        }
    }

    fn query<D: FallibleDatasetView + Sync>(
        view: &D,
        source: &str,
        governors: &QueryGovernors,
    ) -> Result<(RetainedSparqlResult, u64)>
    where
        D::Error: Debug,
        D::Evidence: Debug,
    {
        let engine = NativeSparqlEngine::new();
        let prepared = engine.prepare_query(source, None)?;
        let result = engine
            .query_prepared_governed_fallible_view(
                view,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                governors,
            )
            .map_err(|e| format!("query failure: {e:?}"))?
            .into_complete()
            .map_err(|e| format!("incomplete query: {:?}", e.evidence().governors))?;
        Ok((
            result.result,
            result
                .evidence
                .governors
                .consumed_in(ResourceDimension::Fuel),
        ))
    }

    const PREFIX: &str = "PREFIX ex: <https://example.org/> ";
    const VALID: &str = "?r ex:validFrom ?lo ; ex:validUntil ?hi ; ex:standpoint ?s ; ex:producer ?p . FILTER(?lo <= 500000 && 500000 < ?hi)";

    fn queries() -> [(&'static str, String); 3] {
        [
            (
                "subject",
                format!(
                    "{PREFIX} SELECT ?p WHERE {{ <https://example.org/claim/0> ex:producer ?p }}"
                ),
            ),
            (
                "field",
                format!(
                    "{PREFIX} SELECT ?r WHERE {{ ?r <{}> <<( ?m ex:from ?x )>> }} ORDER BY ?r",
                    rdf::REIFIES
                ),
            ),
            (
                "current",
                format!("{PREFIX} SELECT ?r WHERE {{ {VALID} }} ORDER BY ?r"),
            ),
        ]
    }

    fn fingerprint(result: &RetainedSparqlResult) -> Result<(usize, String)> {
        let (_, rows) = result.solutions().ok_or("expected SELECT")?;
        let mut hash = Sha256::new();
        for row in rows {
            for term in row {
                let iri = term
                    .as_ref()
                    .and_then(purrdf_core::TermValue::as_iri)
                    .ok_or("expected bound IRI")?;
                hash.update(&(iri.len() as u64).to_le_bytes());
                hash.update(iri.as_bytes());
            }
        }
        Ok((rows.len(), hex::encode(&hash.finalize())))
    }

    const BLOCK_BYTES: u32 = 16_384;

    #[derive(Default)]
    struct Reads {
        requests: usize,
        bytes: u64,
        blocks: usize,
        pages: u64,
    }

    fn measure_queries<D: FallibleDatasetView + Sync>(
        report: &mut Report,
        label: &str,
        view: &D,
        io: impl Fn() -> Reads,
    ) -> Result<Vec<(usize, String)>>
    where
        D::Error: Debug,
        D::Evidence: Debug,
    {
        let mut answers = Vec::new();
        let cap = report.cap;
        for (name, source) in queries() {
            let phase = format!("{label}.{name}");
            let before = io();
            let answer = report.phase(&phase, || {
                query(
                    view,
                    &source,
                    &QueryGovernors::METERED.with_max_live_bytes(cap / 4),
                )
            });
            let after = io();
            println!(
                "io={phase} provider_requests={} provider_bytes={} blocks={} logical_page_touches={}",
                after.requests - before.requests,
                after.bytes - before.bytes,
                after.blocks - before.blocks,
                after.pages - before.pages
            );
            let (result, fuel) = answer?;
            let (count, digest) = fingerprint(&result)?;
            println!("query={phase} rows={count} digest={digest} fuel={fuel}");
            if count == 0 {
                return Err(format!("{phase} returned zero rows").into());
            }
            answers.push((count, digest));
        }
        Ok(answers)
    }

    fn reason(
        report: &mut Report,
        data: &purrdf_core::RdfDataset,
        expected: &(usize, String),
    ) -> Result<()> {
        let cap = report.cap;
        let construct = format!(
            "{PREFIX} CONSTRUCT {{ ?r a ex:Current ; ex:by ?p . ?p a ex:Producer . ex:by <{}> ex:source }} WHERE {{ {VALID} }}",
            rdfs::SUB_PROPERTY_OF
        );
        let (projection, fuel) = report.phase("project", || {
            query(data, &construct, &QueryGovernors::METERED)
        })?;
        let current = projection.graph().ok_or("expected current graph")?;
        println!("current_triples={} fuel={fuel}", current.quad_count());
        let (closed, proof) = report.phase("owl_rl", || {
            Ok(materialize(current, Materialization::OwlRl)?)
        })?;
        if proof.inconsistency().is_some() {
            return Err("inconsistent current view".into());
        }
        println!(
            "closure_triples={} rules={:?}",
            closed.quad_count(),
            proof.rules_fired()
        );
        let join = format!(
            "{PREFIX} SELECT ?r WHERE {{ ?r a ex:Current ; ex:source ?p . ?p a ex:Producer }} ORDER BY ?r"
        );
        let (result, fuel) = report.phase("class_join", || {
            query(
                closed.as_ref(),
                &join,
                &QueryGovernors::METERED.with_max_live_bytes(cap / 4),
            )
        })?;
        let answer = fingerprint(&result)?;
        println!(
            "query=class_join rows={} digest={} fuel={fuel}",
            answer.0, answer.1
        );
        if &answer != expected {
            return Err("inferred join differs from current claims".into());
        }
        Ok(())
    }

    fn worker(spec: CorpusSpec, report: &mut Report) -> Result<()> {
        let cap = report.cap;
        let limits = std::fs::read_to_string("/proc/self/limits")?;
        let mut pair = limits
            .lines()
            .find_map(|l| l.strip_prefix("Max address space"))
            .ok_or("no RLIMIT_AS")?
            .split_whitespace();
        for which in ["soft", "hard"] {
            if pair
                .next()
                .ok_or("missing address-space limit")?
                .parse::<u64>()
                .map_err(|_| format!("a finite {which} RLIMIT_AS is required"))?
                != cap
            {
                return Err(format!("wrong {which} address-space limit").into());
            }
        }
        purrdf_par::Pool::builder().threads(1).build_default()?;
        let rows = spec.quads();
        println!(
            "profile=reified-claims-v1 lines={rows} seed={} iris={} address_space_bytes={cap} pool_workers=1 count_phase={}",
            spec.seed(),
            spec.iris(),
            report.selected
        );
        let mut input = Input {
            spec,
            next: 0,
            line: String::new(),
            offset: 0,
            digest: Sha256::new(),
            bytes: 0,
        };
        let loaded = report.phase("load", || {
            Ok(purrdf_rdf::parse_dataset_from_reader(
                &mut input,
                "application/n-quads",
                None,
            )?)
        });
        println!(
            "input_bytes={} generated_lines={} sha256={}",
            input.bytes,
            input.next,
            hex::encode(&input.digest.finalize())
        );
        let data = loaded?;
        let reifiers = data.reifiers().count() as u64;
        let annotations = data.annotations().count() as u64;
        println!(
            "reifiers={reifiers} annotations={annotations} quads={}",
            data.quad_count()
        );
        if input.next != rows
            || input.offset != input.line.len()
            || reifiers != rows / CLAIM_ROWS
            || annotations != rows - reifiers
            || data.quad_count() != 0
        {
            return Err("claim input did not survive ingestion".into());
        }
        let answers = measure_queries(report, "resident", data.as_ref(), Reads::default)?;
        reason(report, &data, &answers[2])?;
        let packed = report.phase("pack_seal", || {
            Ok(PackBuilder::build_bytes(
                &data,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            )?)
        })?;
        println!("pack_bytes={}", packed.len());
        drop(data);
        {
            let view = report.phase("pack_open", || Ok(PackView::from_bytes(&packed)?))?;
            if measure_queries(report, "pack", &view, Reads::default)? != answers {
                return Err("pack answer mismatch".into());
            }
        }
        let build = SegmentedBuildLimits::new(
            u32::MAX - 1,
            u32::MAX,
            u32::try_from(rows)?,
            BLOCK_BYTES,
            128,
        )?;
        let image = report.phase("segment_from_pack", || {
            Ok(SegmentedImage::from_pack_v1(&packed, build)?)
        })?;
        drop(packed);
        println!(
            "segmented_bytes={} blocks={}",
            image.bytes().len(),
            image.receipt().block_count()
        );
        let read = SegmentedReadLimits::new(cap / 3, 1024, 1_000_000, cap.saturating_mul(16), 1024);
        let session = report.phase("segment_open", || Ok(image.open_session(read)?))?;
        let io = || {
            let e = session.evidence();
            e.with_requests(|requests| Reads {
                requests: requests.len(),
                bytes: e.io_bytes(),
                blocks: requests.iter().filter(|r| r.bytes() == BLOCK_BYTES).count(),
                pages: requests
                    .iter()
                    .map(|r| (r.position() % 4096 + u64::from(r.bytes())).div_ceil(4096))
                    .sum(),
            })
        };
        let open = io();
        println!(
            "open_requests={} open_bytes={} blocks={} logical_page_touches={}",
            open.requests, open.bytes, open.blocks, open.pages
        );
        if measure_queries(report, "segment", &session, io)? != answers {
            return Err("segmented answer mismatch".into());
        }
        if !report.selected.is_empty() && !report.counted {
            return Err("unknown instruction phase".into());
        }
        println!("verified_lines={rows}");
        Ok(())
    }

    pub(super) fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        let (child, args) = match args.split_first() {
            Some((first, rest)) if first == "--worker" => (true, rest),
            _ => (false, args.as_slice()),
        };
        let [lines, iris, seed, limit, extra @ ..] = args else {
            return Err(
                "usage: claims-report LINES IRIS SEED CAP_BYTES [PHASE NEW_DIRECTORY]".into(),
            );
        };
        let spec = CorpusSpec::new(seed.parse()?, lines.parse()?, iris.parse()?, 0, 1)
            .map_err(|error| error.to_string())?;
        if !spec.quads().is_multiple_of(CLAIM_ROWS) || spec.quads() > u64::from(u32::MAX) {
            return Err("line count must be divisible by eight and fit u32".into());
        }
        let cap: u64 = limit.parse()?;
        if cap == 0 || cap == u64::MAX {
            return Err("supply a finite positive address-space cap".into());
        }
        if child {
            let [selected] = extra else {
                return Err("missing worker phase".into());
            };
            return worker(
                spec,
                &mut Report {
                    cap,
                    selected: selected.clone(),
                    counted: false,
                },
            );
        }
        let mut launch: Vec<OsString> = vec![
            format!("--as={cap}:{cap}").into(),
            "--core=0:0".into(),
            "--".into(),
            std::env::current_exe()?.into_os_string(),
            "--worker".into(),
        ];
        launch.extend(args[..4].iter().map(OsString::from));
        match extra {
            [] => {
                let status = Command::new("prlimit").args(launch).arg("").status()?;
                if !status.success() {
                    return Err(format!("worker {status} at {cap} bytes for {lines} lines").into());
                }
            }
            [phase, path] if !phase.is_empty() => {
                launch.push(phase.into());
                let sample = collect_instructions(Path::new("prlimit"), &launch, Path::new(path))?;
                println!(
                    "phase={phase} instructions={} enabled={} running={}",
                    sample.instructions, sample.enabled, sample.running
                );
            }
            _ => return Err("supply both phase and fresh counter directory".into()),
        }
        Ok(())
    }
}
