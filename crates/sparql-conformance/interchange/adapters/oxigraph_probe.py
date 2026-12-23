# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: inspect the published pyoxigraph Python wheel interface.
from pathlib import Path
import json
import sys
import pyoxigraph as p
output = Path(sys.argv[1])
output.mkdir()
formats = {".nt":p.RdfFormat.N_TRIPLES, ".nq":p.RdfFormat.N_QUADS, ".ttl":p.RdfFormat.TURTLE, ".trig":p.RdfFormat.TRIG}
print("pyoxigraph", p.__version__)
for f in sorted(Path("inputs").iterdir()):
    if f.suffix not in formats:
        continue
    store = p.Store()
    fmt = formats[f.suffix]
    raw = f.read_bytes()
    try:
        store.load(raw, format=fmt)
    except SyntaxError as exc:
        if f.name not in ("version.nt", "version.nq") or not raw.startswith(b'VERSION "1.2"\n'):
            raise
        # A malformed body is a failed control, even on a draft mismatch.
        store.load(raw.split(b"\n", 1)[1], format=fmt)
        print(f.name, "syntax", exc)
        continue
    kw = {"from_graph": p.DefaultGraph()} if f.suffix in (".ttl", ".nt") else {}
    data = store.dump(format=fmt, **kw)
    (output/f.name).write_bytes(data)
    print(f.name, len(store), sorted(str(g) for g in store.named_graphs()), len(data))
    if f.name.startswith(("scope","simple")):
        for q in sorted(Path("inputs").glob("*.rq")):
            answer = store.query(q.read_text())
            fmt_out = p.RdfFormat.N_TRIPLES if q.stem == "shared" else p.QueryResultsFormat.JSON
            result = answer.serialize(format=fmt_out)
            (output/(f.name+"."+q.stem)).write_bytes(result)
            if q.stem == "bag":
                print(q.name,len(json.loads(result)["results"]["bindings"]))
            else:
                print(q.name, result[:160])
