// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//
// Why not Rust: Apache Jena is a Java library; only a JVM process can call it.
//
// Executes one request with the acquired Jena distribution and prints raw, ungraded
// evidence. The request is one JSON object on stdin and carries execution inputs only.
// The Rust runner owns comparison, capability decisions and EARL. SERVICE requests
// reach the declared loopback endpoint through the default proxy selector.

import java.net.InetSocketAddress;
import java.net.ProxySelector;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.Set;
import java.util.stream.Collectors;
import org.apache.jena.atlas.json.JSON;
import org.apache.jena.atlas.json.JsonArray;
import org.apache.jena.atlas.json.JsonObject;
import org.apache.jena.graph.Graph;
import org.apache.jena.graph.GraphMemFactory;
import org.apache.jena.graph.Node;
import org.apache.jena.graph.NodeFactory;
import org.apache.jena.query.Dataset;
import org.apache.jena.query.DatasetFactory;
import org.apache.jena.query.Query;
import org.apache.jena.query.QueryExecution;
import org.apache.jena.query.QueryFactory;
import org.apache.jena.query.QueryParseException;
import org.apache.jena.riot.Lang;
import org.apache.jena.riot.RDFParser;
import org.apache.jena.riot.ResultSetMgr;
import org.apache.jena.riot.out.NodeFmtLib;
import org.apache.jena.riot.resultset.ResultSetLang;
import org.apache.jena.shacl.ShaclValidator;
import org.apache.jena.shacl.Shapes;
import org.apache.jena.shacl.ValidationReport;
import org.apache.jena.sys.JenaSystem;

public final class JenaAdapter {
    private JenaAdapter() {
    }

    private static JsonObject object(String kind) {
        JsonObject result = new JsonObject();
        result.put("kind", kind);
        return result;
    }

    /** One N-Triples line per triple, using Jena's own printer for blank labels. */
    private static String carrier(Graph graph) {
        return graph.stream().map(triple -> NodeFmtLib.strNT(triple) + "\n").sorted()
                .collect(Collectors.joining());
    }

    private static void collectBlanks(Node node, Set<Node> found) {
        if (node.isBlank()) {
            found.add(node);
        } else if (node.isTripleTerm()) {
            var triple = node.getTriple();
            collectBlanks(triple.getSubject(), found);
            collectBlanks(triple.getPredicate(), found);
            collectBlanks(triple.getObject(), found);
        }
    }

    private static Set<Node> blanks(Graph graph) {
        Set<Node> found = new HashSet<>();
        graph.stream().forEach(triple -> {
            collectBlanks(triple.getSubject(), found);
            collectBlanks(triple.getPredicate(), found);
            collectBlanks(triple.getObject(), found);
        });
        return found;
    }

    private static String label(Node blank) {
        return NodeFmtLib.strNT(blank).substring(2);
    }

    private static JsonObject payload(Graph report, Graph data, Graph shapes) {
        JsonObject result = new JsonObject();
        result.put("report", carrier(report));
        result.put("data", carrier(data));
        result.put("shapes", carrier(shapes));
        JsonArray links = new JsonArray();
        Set<Node> reported = blanks(report);
        String[] roles = {"data", "shapes"};
        Graph[] graphs = {data, shapes};
        for (int index = 0; index < roles.length; index++) {
            final String role = roles[index];
            Set<Node> common = blanks(graphs[index]);
            common.retainAll(reported);
            common.stream().sorted((left, right) -> label(left).compareTo(label(right))).forEach(blank -> {
                JsonObject link = new JsonObject();
                link.put("report_label", label(blank));
                link.put("source_role", role);
                link.put("source_label", label(blank));
                links.add(link);
            });
        }
        result.put("correspondence", links);
        return result;
    }

    private static Graph readGraph(JsonObject source) {
        return RDFParser.source(Path.of(source.getString("path"))).lang(Lang.TURTLE)
                .base(source.getString("base")).toGraph();
    }

    private static JsonObject query(JsonObject request) throws Exception {
        String text = Files.readString(Path.of(request.getString("query")), StandardCharsets.UTF_8);
        Query query;
        try {
            query = QueryFactory.create(text, request.hasKey("base") ? request.getString("base") : null);
        } catch (QueryParseException error) {
            JsonObject result = object("syntax-rejection");
            result.put("exception", error.getClass().getName());
            result.put("message", error.getMessage());
            return result;
        }
        Dataset dataset = DatasetFactory.createTxnMem();
        request.getArray("data").forEach(value -> {
            JsonObject source = value.getAsObject();
            Graph target = source.hasKey("graph")
                    ? dataset.asDatasetGraph().getGraph(NodeFactory.createURI(source.getString("graph")))
                    : dataset.asDatasetGraph().getDefaultGraph();
            readGraph(source).stream().forEach(target::add);
        });
        try (QueryExecution execution = QueryExecution.create(query, dataset)) {
            JsonObject result = object("query-result");
            result.put("result", ResultSetMgr.asString(execution.execSelect(), ResultSetLang.RS_JSON));
            return result;
        } finally {
            dataset.close();
        }
    }

    private static JsonObject shapes(JsonObject request) {
        if (request.getString("kind").equals("rules")) {
            JsonObject result = object("unsupported");
            result.put("message", "Jena SHACL exposes Core and SPARQL validation; it has no SHACL-AF rules operation");
            return result;
        }
        Graph data = GraphMemFactory.createDefaultGraph();
        request.getArray("data").forEach(value -> readGraph(value.getAsObject()).stream().forEach(data::add));
        Graph shapes = RDFParser.source(Path.of(request.getString("shapes"))).lang(Lang.TURTLE)
                .base(request.getString("shapes_base")).toGraph();
        Graph originalData = GraphMemFactory.createDefaultGraph();
        data.stream().forEach(originalData::add);
        Shapes parsed = ShaclValidator.get().parse(shapes);
        ValidationReport report = ShaclValidator.get().validate(parsed, data);
        JsonObject result = object("report");
        result.put("conforms", report.conforms());
        result.put("payload", payload(report.getGraph(), originalData, shapes));
        return result;
    }

    public static void main(String[] arguments) {
        JsonObject result;
        int exit = 0;
        try {
            JsonObject request = JSON.parse(System.in);
            JenaSystem.init();
            if (request.hasKey("proxy")) {
                String[] address = request.getString("proxy").split(":");
                ProxySelector.setDefault(ProxySelector.of(
                        new InetSocketAddress(address[0], Integer.parseInt(address[1]))));
            }
            String kind = request.getString("kind");
            if (kind.equals("query-evaluation")) {
                result = query(request);
            } else if (kind.equals("validation") || kind.equals("rules")) {
                result = shapes(request);
            } else {
                throw new IllegalArgumentException("unknown execution kind: " + kind);
            }
        } catch (Exception error) {
            error.printStackTrace(System.err);
            result = object("crash");
            result.put("exception", error.getClass().getName());
            result.put("message", String.valueOf(error.getMessage()));
            exit = 1;
        }
        JSON.write(System.out, result);
        System.out.println();
        System.out.flush();
        System.exit(exit);
    }
}
