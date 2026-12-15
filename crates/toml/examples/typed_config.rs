// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Take one derived configuration with an enum field and a map field through
//! TOML, JSON and CBOR, and check that each format returns the same value.

use std::collections::BTreeMap;

use purrdf_model::{Codec, InputLimits, Model, ModelError, cbor::Cbor, decode, encode, json::Json};
use purrdf_toml::typed::Toml;

#[derive(Debug, PartialEq, Eq, Model)]
enum Retry {
    Never,
    Fixed(u32),
    Backoff { initial: u32, limit: u32 },
}

#[derive(Debug, PartialEq, Eq, Model)]
struct Service {
    name: String,
    retry: Retry,
    ports: BTreeMap<String, u16>,
    fallbacks: BTreeMap<String, Retry>,
}

const TOML: &str = r#"name = "ingest"

[fallbacks]
batch = "Never"

[fallbacks.stream]
Fixed = 250

[ports]
admin = 9090
http = 8080

[retry.Backoff]
initial = 100
limit = 5000
"#;

fn round_trip(codec: &impl Codec, value: &Service) -> Result<Vec<u8>, ModelError> {
    let mut written = Vec::new();
    encode(codec, value, &mut written)?;
    let limits = InputLimits {
        max_bytes: written.len(),
    };
    assert_eq!(&decode::<Service>(codec, &written, limits)?, value);
    Ok(written)
}

fn main() -> Result<(), ModelError> {
    let toml = Toml::default();
    let limits = InputLimits {
        max_bytes: TOML.len(),
    };
    let service: Service = decode(&toml, TOML.as_bytes(), limits)?;
    assert_eq!(
        service.retry,
        Retry::Backoff {
            initial: 100,
            limit: 5000
        }
    );
    assert_eq!(service.ports["http"], 8080);
    assert_eq!(service.fallbacks["stream"], Retry::Fixed(250));

    let toml_out = round_trip(&toml, &service)?;
    assert_eq!(
        std::str::from_utf8(&toml_out).ok(),
        Some(concat!(
            "\"fallbacks\".\"batch\" = \"Never\"\n",
            "\"fallbacks\".\"stream\".\"Fixed\" = 250\n",
            "\"name\" = \"ingest\"\n",
            "\"ports\".\"admin\" = 9090\n",
            "\"ports\".\"http\" = 8080\n",
            "\"retry\".\"Backoff\".\"initial\" = 100\n",
            "\"retry\".\"Backoff\".\"limit\" = 5000\n",
        ))
    );

    let json_out = round_trip(&Json::default(), &service)?;
    assert_eq!(
        json_out,
        br#"{"name":"ingest","retry":{"Backoff":{"initial":100,"limit":5000}},"ports":{"admin":9090,"http":8080},"fallbacks":{"batch":"Never","stream":{"Fixed":250}}}"#
    );

    round_trip(&Cbor::default(), &service)?;
    Ok(())
}

#[test]
fn one_configuration_round_trips_through_toml_json_and_cbor() -> Result<(), ModelError> {
    main()
}
