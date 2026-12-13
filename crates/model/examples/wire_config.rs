// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Read a borrowed configuration and write it to either JSON or CBOR.

use purrdf_model::{InputLimits, Model, ModelError, cbor::Cbor, decode, encode, json::Json};

#[derive(Debug, PartialEq, Eq, Model)]
struct Server<'a> {
    #[model(rename = "host", alias = "server")]
    address: &'a str,
    #[model(default = default_port)]
    port: u16,
}

const fn default_port() -> u16 {
    443
}

fn main() -> Result<(), ModelError> {
    let input = br#"{"server":"example.org"}"#;
    let json = Json::default();
    let server: Server<'_> = decode(
        &json,
        input,
        InputLimits {
            max_bytes: input.len(),
        },
    )?;
    assert_eq!(server.address, "example.org");
    assert_eq!(server.port, 443);
    assert!(std::ptr::eq(
        server.address.as_ptr(),
        input[br#"{"server":""#.len()..].as_ptr()
    ));

    let mut written = Vec::new();
    encode(&json, &server, &mut written)?;
    assert_eq!(written, br#"{"host":"example.org","port":443}"#);

    let cbor = Cbor::default();
    written.clear();
    encode(&cbor, &server, &mut written)?;
    let restored: Server<'_> = decode(
        &cbor,
        &written,
        InputLimits {
            max_bytes: written.len(),
        },
    )?;
    assert_eq!(restored, server);
    Ok(())
}

#[test]
fn absent_port_defaults_and_old_spelling_is_read_with_borrowed_text() -> Result<(), ModelError> {
    main()
}
