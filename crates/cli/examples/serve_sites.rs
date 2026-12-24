// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native and browser checks of the pinned two-release application example.

#[cfg(unix)]
#[path = "serve_sites/export.rs"]
mod export;

#[cfg(unix)]
#[path = "serve_sites/pages.rs"]
mod pages;

#[cfg(not(unix))]
fn main() -> Result<(), &'static str> {
    Err("the private listener requires Unix domain sockets")
}

#[cfg(unix)]
fn main() {
    unix::qualify();
}

#[cfg(unix)]
mod unix {

    use purrdf::gts::v2::{HeldKey, ValueName};
    use purrdf_hash::{hex, sha2::Sha256};
    use purrdf_lex::json::{self, Value};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::{fs::PermissionsExt as _, net::UnixStream};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    fn pin(id: &str, media: &str, bytes: &[u8]) -> Value {
        let name = ValueName::of(bytes);
        Value::object([
            ("iri", Value::from(format!("urn:sites:{id}"))),
            ("digest", hex::encode(&name.digest).into()),
            ("length", name.length.into()),
            ("media", media.into()),
        ])
    }

    fn config(dir: &Path, case: &Value, key: HeldKey<'_>, updated: bool) -> Value {
        let mut mounts = Vec::new();
        let mut channels = Vec::new();
        for (name, leaf, media, data, role, client, client_bytes) in [
            (
                "a",
                "index.html",
                "text/html",
                b"<title>A</title>".as_slice(),
                "public",
                "T",
                b"static".as_slice(),
            ),
            (
                "b",
                "index.html",
                "text/html",
                b"<title>B</title>",
                "public",
                "T",
                b"static",
            ),
            (
                "edit",
                "edit.wasm",
                "application/wasm",
                if updated {
                    b"\0asm\x01\0\0\0\0\x02\x01f"
                } else {
                    b"\0asm\x01\0\0\0\0\x02\x01e"
                },
                "editor",
                "U",
                b"browser-edit",
            ),
            (
                "admin",
                "admin.wasm",
                "application/wasm",
                b"\0asm\x01\0\0\0\0\x02\x01m",
                "administrator",
                "V",
                b"browser-admin",
            ),
            (
                "off",
                "off.txt",
                "text/plain",
                b"disabled",
                "disabled",
                "T",
                b"static",
            ),
        ] {
            let asset = |leaf: &str, media: &str, data: &[u8]| {
                Value::object([
                    ("leaf", leaf.into()),
                    ("pin", pin(&format!("{name}/{leaf}"), media, data)),
                ])
            };
            let mut files = vec![asset(leaf, media, data)];
            if role == "public" {
                files.push(asset("style.css", "text/css", b"body{}"));
            } else if role != "disabled" {
                channels.push(Value::object([
                    ("grant", Value::from(role)),
                    ("socket", dir.join(role).to_str().unwrap().into()),
                ]));
            }
            mounts.push(Value::object([
                ("iri", format!("urn:sites:mount/{name}").into()),
                ("origin", name.into()),
                ("request", role.into()),
                (
                    "authority",
                    if role == "disabled" {
                        Value::Null
                    } else {
                        format!("{name}.example").into()
                    },
                ),
                ("root", format!("urn:sites:root-{name}").into()),
                ("entry", format!("urn:sites:{name}/{leaf}").into()),
                ("default_document", false.into()),
                ("static_only", matches!(role, "public" | "disabled").into()),
                (
                    "client",
                    pin(client, "application/octet-stream", client_bytes),
                ),
                ("files", Value::Array(files)),
            ]));
        }
        let vocabulary = Value::object(
            [
                "mount",
                "origin",
                "request",
                "root",
                "entry",
                "client",
                "file",
                "media",
                "algorithm",
                "length",
                "digest",
            ]
            .map(|k| (k, format!("urn:sites:{k}"))),
        );
        let policy = Value::object([
            ("sha256", case["sha256"].clone()),
            ("publisher", hex::encode(&key.key_id).into()),
            ("commit", case["commit"].clone()),
            ("release", case["release_iri"].clone()),
            ("max_archive", 1_048_576.into()),
            ("max_staged", 128.into()),
            ("vocabulary", vocabulary),
            ("mounts", Value::Array(mounts)),
        ]);
        Value::object([
            ("policy", policy),
            ("public_key", hex::encode(key.public_key).into()),
            ("segment_id", case["segment_key"][0].clone()),
            ("max_body", 1_048_576.into()),
            ("channels", Value::Array(channels)),
            (
                "shapes",
                r"@prefix sh: <http://www.w3.org/ns/shacl#> .
        <urn:sites:Shape> a sh:NodeShape; sh:targetSubjectsOf <urn:sites:mount>;
        sh:property [ sh:path <urn:sites:mount>; sh:minCount 5; sh:maxCount 5 ]."
                    .into(),
            ),
        ])
    }

    pub(super) fn get(
        io: impl Read + Write,
        host: &str,
        path: &str,
        headers: &str,
        expect: u16,
    ) -> Vec<u8> {
        response(io, host, path, headers, expect).1
    }

    pub(super) fn response(
        mut io: impl Read + Write,
        host: &str,
        path: &str,
        headers: &str,
        expect: u16,
    ) -> (String, Vec<u8>) {
        write!(
            io,
            "GET {path} HTTP/1.1\r\nHost: {host}.example\r\n{headers}\r\n"
        )
        .unwrap();
        let mut bytes = Vec::new();
        io.read_to_end(&mut bytes).unwrap();
        let split = bytes.windows(4).position(|b| b == b"\r\n\r\n").unwrap();
        let head = str::from_utf8(&bytes[..split]).unwrap();
        assert!(head.starts_with(&format!("HTTP/1.1 {expect} ")), "{head}");
        assert!(!head.to_ascii_lowercase().contains("set-cookie:"));
        if expect == 404 {
            assert!(!head.contains("ETag:"));
        }
        if expect == 200 && matches!(path, "/edit.wasm" | "/admin.wasm") {
            assert!(head.contains("Content-Type: application/wasm"));
        }
        let head = head.to_owned();
        let body = bytes.split_off(split + 4);
        eprintln!(
            "host={host} path={path} status={expect} bytes={}",
            body.len()
        );
        (head, body)
    }

    struct Host(Child);
    impl Drop for Host {
        fn drop(&mut self) {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }

    fn chromium(dir: &Path, url: &str) -> std::io::Result<std::process::Output> {
        Command::new("chromium")
            .args([
                "--headless",
                "--disable-gpu",
                "--no-first-run",
                "--no-proxy-server",
                "--disable-background-networking",
                "--disable-sync",
                "--host-resolver-rules=MAP *.example 127.0.0.1",
                "--timeout=15000",
                "--dump-dom",
            ])
            .arg(format!("--user-data-dir={}", dir.join("browser").display()))
            .arg(url)
            .output()
    }

    fn verify_page(page: &std::process::Output, url: &str, title: &str) {
        assert!(
            page.status.success()
                && String::from_utf8_lossy(&page.stdout)
                    .contains(&format!("<title>{title}</title>")),
            "{page:?}"
        );
        eprintln!("Chromium {url} title={title}");
    }

    // Fixture-only proxy for the two inert modules. Each listener owns
    // exactly one Unix grant and one module path. No request selects a role.
    fn browser_apps(dir: &Path, editor: &str) {
        for (app, grant, section) in [("edit", "editor", editor), ("admin", "administrator", "m")] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            // Loopback origins permit secure browser APIs without a TLS proxy.
            let authority = format!("{app}.localhost:{}", address.port());
            let url = format!("http://{authority}/");
            std::thread::scope(|scope| {
                let mut refused_worker = false;
                let mut loading: Option<TcpStream> = None;
                let browser = scope.spawn(|| {
                    let result = chromium(dir, &url);
                    TcpStream::connect(address)
                        .unwrap()
                        .write_all(b"done\r\n")
                        .unwrap();
                    result.unwrap()
                });
                for socket in listener.incoming() {
                    let mut socket = socket.unwrap();
                    socket
                        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                        .unwrap();
                    let mut lines = BufReader::new(&socket).lines();
                    let Some(request) = lines.next() else {
                        continue;
                    };
                    let request = request.unwrap();
                    if request == "done" {
                        break;
                    }
                    let mut hosts = 0;
                    let mut script = false;
                    for field in lines {
                        let field = field.unwrap();
                        if field.is_empty() {
                            break;
                        }
                        let (name, value) = field.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("host") {
                            hosts += 1;
                            assert_eq!(value.trim_ascii(), authority);
                        } else if name.eq_ignore_ascii_case("cookie") {
                            assert_eq!(value.trim_ascii(), format!("site={app}"));
                        } else if name.eq_ignore_ascii_case("service-worker") {
                            assert_eq!(value.trim_ascii(), "script");
                            script = true;
                        }
                    }
                    assert_eq!(hosts, 1);
                    if request == "GET / HTTP/1.1" {
                        let html = format!(
                            r#"<!doctype html><title>pending</title><script>
(async () => {{
if (!isSecureContext || !navigator.serviceWorker) throw Error("secure context required");
if (document.cookie && document.cookie !== "site={app}") throw Error("foreign cookie");
document.cookie = "site={app}; Path=/; Secure; SameSite=Strict; Max-Age=3600";
if (document.cookie !== "site={app}") throw Error("missing host cookie");
const registered = await navigator.serviceWorker.register("/{app}.wasm").then(() => true, () => false);
if (registered || await navigator.serviceWorker.getRegistration("/")) throw Error("worker controls app");
const {{ module }} = await WebAssembly.instantiateStreaming(fetch("/{app}.wasm"));
for (const key of ["e", "f", "m"]) {{
    if (WebAssembly.Module.customSections(module, key).length === 1) document.title = key;
}}
}})().catch(e => document.title = e.message).finally(() => fetch("/ready"));
</script>"#
                        );
                        // Chromium dumps the DOM at load. Keep the last byte of
                        // the page pending until the browser finishes both
                        // the registration attempt and the module fetch.
                        write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{html}", html.len() + 1).unwrap();
                        assert!(loading.replace(socket).is_none());
                    } else if request == "GET /ready HTTP/1.1" {
                        socket
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                        loading.take().unwrap().write_all(b"\n").unwrap();
                    } else if request == format!("GET /{app}.wasm HTTP/1.1") {
                        let mut host = UnixStream::connect(dir.join(grant)).unwrap();
                        let header = if script {
                            "Service-Worker: script\r\n"
                        } else {
                            ""
                        };
                        write!(host, "{request}\r\nHost: {app}.example\r\n{header}\r\n").unwrap();
                        let mut reply = Vec::new();
                        host.read_to_end(&mut reply).unwrap();
                        if script {
                            assert!(reply.starts_with(b"HTTP/1.1 404 "));
                            refused_worker = true;
                        } else {
                            assert!(reply.starts_with(b"HTTP/1.1 200 "));
                        }
                        socket.write_all(&reply).unwrap();
                    } else {
                        socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    }
                }
                verify_page(&browser.join().unwrap(), &url, section);
                assert!(loading.is_none());
                assert!(refused_worker, "no service worker refusal at {url}");
                eprintln!("isolated host cookie and refused service worker at {url}");
            });
        }
    }

    pub(super) fn qualify() {
        let inputs = std::path::PathBuf::from(std::env::var_os("PURRDF_SITE_EXAMPLES").unwrap());
        let cases = fs::read(inputs.join("sites.json")).unwrap();
        assert_eq!(
            hex::encode(&Sha256::digest(&cases)),
            "890c98ec9ade42775dce08aeff59d82dc89cdaeadd9ba70f2f83b53b2aa76763"
        );
        let cases = json::record::read_document(&cases).unwrap();
        let releases = &cases["cases"];
        let public = fs::read(inputs.join("validator.bin")).unwrap();
        assert_eq!(
            hex::encode(&Sha256::digest(&public)),
            "e28622e3f884db172ee02676b27a177d671f73ce265271c40b7528db9c414619"
        );
        let publisher = HeldKey::composite(public.as_slice().try_into().unwrap());
        let work = purrdf_testkit::TempDir::with_prefix_in("site-", &inputs).unwrap();
        let dir = work.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let archive = dir.join("sites.gts");
        let policy = dir.join("policy.json");
        let stage = |case: &Value, signer: HeldKey<'_>, updated| {
            fs::copy(inputs.join(case["input_file"].as_str().unwrap()), &archive).unwrap();
            fs::write(
                &policy,
                json::write_compact(&config(dir, case, signer, updated)),
            )
            .unwrap();
        };
        stage(&releases[0], publisher, false);
        // Global ceilings must still bind when the policy allows a larger archive.
        let size = fs::metadata(&archive).unwrap().len();
        let start = |limit: u64| {
            Host(
                Command::new(
                    std::env::var_os("PURRDF_BIN").expect("path to the built purrdf command"),
                )
                .arg("--gts-read-limit")
                .arg(format!("encoded-input-bytes={limit}"))
                .arg("serve")
                .arg(&archive)
                .arg("--policy")
                .arg(&policy)
                .args(["--port", "0"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
            )
        };
        let key =
            hex::decode_32_canonical(releases[0]["segment_key"][1].as_str().unwrap()).unwrap();
        let mut short = start(size - 1);
        short.0.stdin.take().unwrap().write_all(&key).unwrap();
        let reason = BufReader::new(short.0.stderr.take().unwrap())
            .lines()
            .next()
            .unwrap()
            .unwrap();
        eprintln!("{reason}");
        assert!(reason.contains(&format!("raw input exceeds {} bytes", size - 1)));
        assert!(!short.0.wait().unwrap().success());
        let mut child = start(size);
        let mut control = child.0.stdin.take().unwrap();
        control.write_all(&key).unwrap();
        let mut events = BufReader::new(child.0.stderr.take().unwrap()).lines();
        let ready = events.next().unwrap().unwrap();
        let addr = ready
            .strip_prefix("site listener ")
            .unwrap_or_else(|| panic!("{ready}"));
        let port = addr.rsplit_once(':').unwrap().1;
        let public = |site, path, headers, code| {
            get(TcpStream::connect(addr).unwrap(), site, path, headers, code)
        };
        let edit = || {
            get(
                UnixStream::connect(dir.join("editor")).unwrap(),
                "edit",
                "/edit.wasm",
                "",
                200,
            )
        };
        // Complete a second request on each listener before the first
        // finishes its headers. A serial handler would time out the first.
        let mut slow_public = TcpStream::connect(addr).unwrap();
        let mut slow_private = UnixStream::connect(dir.join("editor")).unwrap();
        slow_public
            .write_all(b"GET /index.html HTTP/1.1\r\nHost: a.example\r\n")
            .unwrap();
        slow_private
            .write_all(b"GET /edit.wasm HTTP/1.1\r\nHost: edit.example\r\n")
            .unwrap();
        assert_eq!(public("b", "/index.html", "", 200), b"<title>B</title>");
        assert_eq!(edit(), b"\0asm\x01\0\0\0\0\x02\x01e");
        let finish = |socket: &mut dyn Read| {
            let mut reply = Vec::new();
            socket.read_to_end(&mut reply).unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 200 "));
            reply
        };
        slow_public.write_all(b"\r\n").unwrap();
        slow_private.write_all(b"\r\n").unwrap();
        assert!(finish(&mut slow_public).ends_with(b"<title>A</title>"));
        assert!(finish(&mut slow_private).ends_with(b"\0asm\x01\0\0\0\0\x02\x01e"));
        eprintln!("parallel public and private requests completed");
        for (site, title) in [("a", "A"), ("b", "B")] {
            assert_eq!(
                public(site, "/index.html", "", 200),
                format!("<title>{title}</title>").as_bytes()
            );
            assert_eq!(public(site, "/style.css", "", 200), b"body{}");
            let url = format!("http://{site}.example:{port}/index.html");
            verify_page(&chromium(dir, &url).unwrap(), &url, title);
        }
        browser_apps(dir, "e");
        for (site, path) in [
            ("a", "/"),
            ("a", "/private/draft"),
            ("a", "/%69ndex.html"),
            ("a", "//index.html"),
            ("a", "/../index.html"),
            ("off", "/off.txt"),
            ("edit", "/edit.wasm"),
            ("admin", "/admin.wasm"),
            ("a", "/sites.gts"),
            ("a", "/guest.wasm"),
        ] {
            assert_eq!(
                public(
                    site,
                    path,
                    "X-Audience: administrator\r\nRange: bytes=0-3\r\n",
                    404
                ),
                [] as [u8; 0]
            );
        }
        assert_eq!(
            public("a", "/index.html", "Range: bytes=7-7\r\n", 206),
            b"A"
        );
        assert_eq!(edit(), b"\0asm\x01\0\0\0\0\x02\x01e");
        fs::copy(inputs.join("sites-r2.gts"), &archive).unwrap();
        control.write_all(b"r").unwrap();
        control
            .write_all(
                &hex::decode_32_canonical(releases[0]["segment_key"][1].as_str().unwrap()).unwrap(),
            )
            .unwrap();
        assert!(
            events
                .next()
                .unwrap()
                .unwrap()
                .starts_with("site release rejected")
        );
        assert_eq!(edit(), b"\0asm\x01\0\0\0\0\x02\x01e");
        let conflict = &cases["refusals"][0];
        let key = hex::decode_canonical(conflict["public_key"].as_str().unwrap()).unwrap();
        stage(
            conflict,
            HeldKey::composite(key.as_slice().try_into().unwrap()),
            true,
        );
        control.write_all(b"r").unwrap();
        control
            .write_all(
                &hex::decode_32_canonical(conflict["segment_key"][1].as_str().unwrap()).unwrap(),
            )
            .unwrap();
        let refusal = events.next().unwrap().unwrap();
        eprintln!("{refusal}");
        assert!(refusal.starts_with("site release rejected: conflicting mount "));
        for mount in conflict["expect"]["mounts"].as_array().unwrap() {
            assert!(refusal.contains(mount.as_str().unwrap()));
        }
        assert_eq!(edit(), b"\0asm\x01\0\0\0\0\x02\x01e");
        browser_apps(dir, "e");
        stage(&releases[1], publisher, true);
        control.write_all(b"r").unwrap();
        control
            .write_all(
                &hex::decode_32_canonical(releases[1]["segment_key"][1].as_str().unwrap()).unwrap(),
            )
            .unwrap();
        assert_eq!(events.next().unwrap().unwrap(), "site release active");
        browser_apps(dir, "f");
        assert_eq!(edit(), b"\0asm\x01\0\0\0\0\x02\x01f");
        assert_eq!(
            get(
                UnixStream::connect(dir.join("administrator")).unwrap(),
                "admin",
                "/admin.wasm",
                "",
                200
            ),
            b"\0asm\x01\0\0\0\0\x02\x01m"
        );
        assert_eq!(public("b", "/index.html", "", 200), b"<title>B</title>");
        super::export::verify(dir, addr, |exports| {
            let mut candidate = config(dir, &releases[1], publisher, true);
            candidate
                .as_object_mut()
                .unwrap()
                .insert("exports", Value::Array(exports));
            fs::write(&policy, json::write_compact(&candidate)).unwrap();
            control.write_all(b"r").unwrap();
            control
                .write_all(
                    &hex::decode_32_canonical(releases[1]["segment_key"][1].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
            events.next().unwrap().unwrap()
        });
    }
}
