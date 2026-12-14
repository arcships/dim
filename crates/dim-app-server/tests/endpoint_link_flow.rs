use dim_app_server::endpoint::config::{EndpointConfigError, EndpointRecord, EndpointsConfig};

use serde_json::{Value, json};

#[test]
fn direct_deserialization_validates_endpoints_end_to_end() {
    let valid = json!({
        "endpoint-a": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["fsHost", "hostPlatform"],
        },
        "endpoint-b": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9998", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "b-plrn-hmdkwj-vqrxn" } } },
            "exports": ["*"],
        }
    });
    let config: EndpointsConfig = serde_json::from_str(&valid.to_string())
        .expect("a valid enrollment must deserialize directly");
    let round_tripped = serde_json::to_value(&config).unwrap();
    assert_eq!(
        round_tripped, valid,
        "direct serde round-trip did not preserve endpoint names: {round_tripped}"
    );

    let invalid_exports = json!({
        "endpoint-x": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["everything"],
        }
    });
    let outcome: Result<EndpointsConfig, _> = serde_json::from_str(&invalid_exports.to_string());
    let error =
        outcome.expect_err("an unknown capacity bypassed the validation of direct deserialization");
    let report = error.to_string();
    assert!(
        !report.contains("invalid JSON"),
        "a config validation failure was misreported as a JSON syntax error: {report}"
    );
    assert!(
        report.contains("endpoint-x") && report.contains("everything"),
        "direct serde rejection did not carry the validation reason: {report}"
    );
}

#[test]
fn parse_classifies_validation_errors_apart_from_json_syntax_errors() {
    let syntax_error = EndpointsConfig::parse("{");
    let error = match syntax_error {
        Ok(_) => panic!("a truncated enrollment parsed"),
        Err(error) => error,
    };
    assert!(
        matches!(error, EndpointConfigError::Invalid(_)),
        "a JSON syntax error must be an Invalid error, got {error:?}"
    );
    assert!(
        error.to_string().contains("invalid JSON: "),
        "a JSON syntax error lost its invalid JSON marker: {error}"
    );

    let validation_error = json!({
        "endpoint-x": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["everything"],
        }
    });
    let error = match EndpointsConfig::parse(&validation_error.to_string()) {
        Ok(_) => panic!("an unknown capacity enrolled"),
        Err(error) => error,
    };
    assert!(
        matches!(error, EndpointConfigError::Invalid(_)),
        "a config validation failure must be an Invalid error, got {error:?}"
    );
    assert!(
        !error.to_string().contains("invalid JSON"),
        "a config validation failure was misreported as a JSON syntax error: {error}"
    );
}

#[test]
fn production_entries_refuse_plaintext_and_missing_credentials() {
    let plaintext_listener = json!({
        "endpoint-x": {
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "credentials": { "bearerToken": "a-long-enough-token" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&plaintext_listener.to_string())
        .expect_err("a listener without tls enrolled through the production entry");
    assert!(
        error.to_string().contains("encrypted"),
        "the plaintext refusal must name encryption: {error}"
    );

    let missing_credentials = json!({
        "endpoint-x": {
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&missing_credentials.to_string())
        .expect_err("a listener without credentials enrolled through the production entry");
    assert!(
        error.to_string().contains("credential"),
        "the missing-credentials refusal must name credential: {error}"
    );

    let plaintext_dial = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-long-enough-token" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&plaintext_dial.to_string())
        .expect_err("a ws:// dial enrolled through the production entry");
    assert!(
        error.to_string().contains("wss"),
        "the ws refusal must name wss: {error}"
    );

    let dial_without_credentials = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&dial_without_credentials.to_string())
        .expect_err("a kernelConnects enrollment without credentials passed the production entry");
    assert!(
        error.to_string().contains("credentials"),
        "the missing-credentials refusal must name credentials: {error}"
    );

    let deser: Result<EndpointsConfig, _> = serde_json::from_str(&plaintext_listener.to_string());
    assert!(
        deser.is_err(),
        "direct deserialization bypassed the production transport rules: {deser:?}"
    );

    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        "endpoint-x".to_owned(),
        serde_json::from_value::<EndpointRecord>(plaintext_listener["endpoint-x"].clone()).unwrap(),
    );
    let testing = EndpointsConfig::new_for_testing(endpoints);
    assert!(
        testing.is_ok(),
        "the testing constructor keeps accepting plaintext links: {testing:?}"
    );
}

#[tokio::test]
async fn kernel_connects_configurations_validate_their_tls_roles() {
    let testing_config = |document: &Value| {
        let mut endpoints = std::collections::BTreeMap::new();
        for (id, record) in document.as_object().unwrap() {
            endpoints.insert(
                id.clone(),
                serde_json::from_value::<EndpointRecord>(record.clone()).unwrap(),
            );
        }
        EndpointsConfig::new_for_testing(endpoints)
    };
    let fingerprint = "a".repeat(64);

    let no_ca = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "certificateFingerprint": fingerprint },
                "clientCertificate": "client.pem",
                "clientKey": "client-key.pem"
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&no_ca);
    assert!(
        parsed.is_err(),
        "fingerprint admission without tls.ca enrolled: {parsed:?}"
    );

    let wss_without_listener_identity = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-mkql-wssroles-abc" },
                "tls": { "ca": "ca.pem" }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&wss_without_listener_identity);
    assert!(
        parsed.is_err(),
        "a wss dial without the listener's certificate enrolled: {parsed:?}"
    );

    let consistent = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "credentials": { "certificateFingerprint": fingerprint },
                "clientCertificate": "client.pem",
                "clientKey": "client-key.pem",
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&consistent);
    assert!(
        parsed.is_ok(),
        "a consistent kernelConnects enrollment was rejected: {parsed:?}"
    );

    let ws_with_tls = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-mkql-namespace-abc" },
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&ws_with_tls);
    assert!(
        parsed.is_err(),
        "a ws:// enrollment carrying TLS configuration was accepted: {parsed:?}"
    );
}
