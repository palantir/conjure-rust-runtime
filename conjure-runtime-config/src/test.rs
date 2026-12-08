// Copyright 2020 Palantir Technologies, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
use super::*;

#[test]
fn empty() {
    let config = "{}";
    let config = serde_json::from_str::<ServicesConfig>(config).unwrap();
    let expected = ServicesConfig::default();
    assert_eq!(config, expected);
}

#[test]
fn minimal() {
    let config = r#"
        {
            "services": {
                "foo": {
                    "uris": [
                        "http://foo1.com"
                    ]
                }
            }
        }
    "#;
    let config = serde_json::from_str::<ServicesConfig>(config).unwrap();
    let expected = ServiceConfig::builder()
        .uris(vec!["http://foo1.com".parse().unwrap()])
        .build();
    assert_eq!(config.merged_service("foo"), Some(expected));
}

#[test]
fn root_defaults() {
    let config = r#"
        {
            "services": {
                "foo": {
                    "uris": [
                        "http://foo1.com"
                    ]
                }
            },
            "security": {
                "ca-file": "/foo/bar"
            },
            "proxy": {
                "type": "http",
                "host-and-port": "localhost:1234",
                "credentials": {
                    "username": "admin",
                    "password": "palantir"
                }
            },
            "connect-timeout": "11 seconds",
            "read-timeout": "3 minutes",
            "tls-key-exchange-mode": "STRICT_PQ"
        }
    "#;
    let config = serde_json::from_str::<ServicesConfig>(config).unwrap();
    let expected = ServiceConfig::builder()
        .uris(vec!["http://foo1.com".parse().unwrap()])
        .security(
            SecurityConfig::builder()
                .ca_file(Some("/foo/bar".into()))
                .build(),
        )
        .proxy(ProxyConfig::Http(
            HttpProxyConfig::builder()
                .host_and_port(HostAndPort::new("localhost", 1234))
                .credentials(Some(BasicCredentials::new("admin", "palantir")))
                .build(),
        ))
        .connect_timeout(Duration::from_secs(11))
        .read_timeout(Duration::from_secs(3 * 60))
        .tls_key_exchange_mode(TlsKeyExchangeMode::StrictPq)
        .build();
    assert_eq!(config.merged_service("foo"), Some(expected));
}

#[test]
fn pinned_certs() {
    let config = r#"
        {
            "services": {
                "foo": {
                    "uris": [
                        "https://foo1.com"
                    ],
                    "security": {
                        "pinned-certs": [
                            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
                            "-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n"
                        ]
                    }
                }
            }
        }
    "#;
    let config = serde_json::from_str::<ServicesConfig>(config).unwrap();
    let expected = ServiceConfig::builder()
        .uris(vec!["https://foo1.com".parse().unwrap()])
        .security(
            SecurityConfig::builder()
                .push_pinned_certs("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n")
                .push_pinned_certs("-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n")
                .build(),
        )
        .build();
    assert_eq!(config.merged_service("foo"), Some(expected));
}

#[test]
fn service_overrides() {
    let config = r#"
        {
            "services": {
                "foo": {
                    "uris": [
                        "http://foo1.com"
                    ],
                    "security": {
                        "ca-file": "/fizz/buzz"
                    },
                    "proxy": {
                        "type": "direct"
                    },
                    "connect-timeout": "13 seconds",
                    "read-timeout": "2 minutes",
                    "tls-key-exchange-mode": "CLASSICAL"
                }
            },
            "security": {
                "ca-file": "/foo/bar"
            },
            "proxy": {
                "type": "http",
                "host-and-port": "localhost:1234",
                "credentials": {
                    "username": "admin",
                    "password": "palantir"
                }
            },
            "connect-timeout": "11 seconds",
            "read-timeout": "3 minutes",
            "tls-key-exchange-mode": "STRICT_PQ"
        }
    "#;
    let config = serde_json::from_str::<ServicesConfig>(config).unwrap();
    let expected = ServiceConfig::builder()
        .uris(vec!["http://foo1.com".parse().unwrap()])
        .security(
            SecurityConfig::builder()
                .ca_file(Some("/fizz/buzz".into()))
                .build(),
        )
        .proxy(ProxyConfig::Direct)
        .connect_timeout(Duration::from_secs(13))
        .read_timeout(Duration::from_secs(2 * 60))
        .tls_key_exchange_mode(TlsKeyExchangeMode::Classical)
        .build();
    assert_eq!(config.merged_service("foo"), Some(expected));
}

#[test]
fn tls_key_exchange_mode() {
    for (value, expected) in [
        ("PREFER_PQ", TlsKeyExchangeMode::PreferPq),
        ("STRICT_PQ", TlsKeyExchangeMode::StrictPq),
        ("CLASSICAL", TlsKeyExchangeMode::Classical),
    ] {
        let config = format!(
            r#"
                {{
                    "services": {{
                        "foo": {{
                            "uris": ["http://foo1.com"],
                            "tls-key-exchange-mode": "{value}"
                        }}
                    }}
                }}
            "#
        );
        let config = serde_json::from_str::<ServicesConfig>(&config).unwrap();
        let expected = ServiceConfig::builder()
            .uris(vec!["http://foo1.com".parse().unwrap()])
            .tls_key_exchange_mode(expected)
            .build();
        assert_eq!(config.merged_service("foo"), Some(expected));
    }
}
