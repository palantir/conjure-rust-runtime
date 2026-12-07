// Copyright 2026 Palantir Technologies, Inc.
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

//! The client's TLS configuration.
//!
//! The cipher suites and key exchange groups are pinned here rather than inherited from the crypto
//! backend's defaults. The backend's defaults change between versions and depend on Cargo features
//! enabled elsewhere in the dependency graph (e.g. rustls's `prefer-post-quantum`).
//!
//! The key exchange groups depend on the configured [`TlsKeyExchangeMode`]. In every mode, hybrid
//! post-quantum groups are preferred over pure post-quantum groups (MLKEM1024, required by CNSA
//! 2.0, and then MLKEM768), X25519 is preferred over SECP256R1, and classical SECP384R1 is last.
//!
//! * `PreferPq`: hybrid post-quantum groups, then pure post-quantum groups, then classical groups.
//! * `StrictPq`: hybrid and pure post-quantum groups only.
//! * `Classical`: classical groups, then hybrid post-quantum groups, then pure post-quantum groups.
//!
//! rustls sends a key share for the first group in the ClientHello. If that group is a hybrid and
//! its classical component is also supported, it additionally sends a key share for the classical
//! component at no extra cost. With `PreferPq`, servers which only support classical groups can
//! therefore select X25519 without a HelloRetryRequest. Servers which only support another group
//! can request it with a HelloRetryRequest, after which rustls sends the matching key share up
//! front on later connections to that server.
//!
//! Note that the ~1.2KB X25519MLKEM768 key share pushes the ClientHello past what fits in a single
//! packet, which some broken middleboxes mishandle (see https://tldr.fail).

use crate::config::TlsKeyExchangeMode;
use rustls::crypto::aws_lc_rs::cipher_suite::{
    TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
    TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
    TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
};
use rustls::crypto::aws_lc_rs::kx_group::{
    MLKEM1024, MLKEM768, SECP256R1, SECP256R1MLKEM768, SECP384R1, X25519, X25519MLKEM768,
};
use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use rustls::version::TLS13;
use rustls::{SupportedCipherSuite, SupportedProtocolVersion, DEFAULT_VERSIONS};

static CIPHER_SUITES: &[SupportedCipherSuite] = &[
    TLS13_AES_256_GCM_SHA384,
    TLS13_AES_128_GCM_SHA256,
    TLS13_CHACHA20_POLY1305_SHA256,
    TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
    TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
    TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
    TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
    TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
];

static TLS13_ONLY: &[&SupportedProtocolVersion] = &[&TLS13];

static PREFER_PQ_KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    X25519MLKEM768,
    SECP256R1MLKEM768,
    MLKEM1024,
    MLKEM768,
    X25519,
    SECP256R1,
    SECP384R1,
];

static STRICT_PQ_KX_GROUPS: &[&dyn SupportedKxGroup] =
    &[X25519MLKEM768, SECP256R1MLKEM768, MLKEM1024, MLKEM768];

static CLASSICAL_KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    X25519,
    SECP256R1,
    SECP384R1,
    X25519MLKEM768,
    SECP256R1MLKEM768,
    MLKEM1024,
    MLKEM768,
];

pub fn provider(mode: TlsKeyExchangeMode) -> CryptoProvider {
    let default = aws_lc_rs::default_provider();
    // If rustls's `fips` feature is enabled, the backend's defaults are restricted to FIPS-approved
    // algorithms. Apply the same restriction to our lists.
    let fips = default.fips();
    CryptoProvider {
        cipher_suites: CIPHER_SUITES
            .iter()
            .filter(|s| !fips || s.fips())
            .copied()
            .collect(),
        kx_groups: kx_groups(mode)
            .iter()
            .filter(|g| !fips || g.fips())
            .copied()
            .collect(),
        ..default
    }
}

fn kx_groups(mode: TlsKeyExchangeMode) -> &'static [&'static dyn SupportedKxGroup] {
    match mode {
        TlsKeyExchangeMode::StrictPq => STRICT_PQ_KX_GROUPS,
        TlsKeyExchangeMode::Classical => CLASSICAL_KX_GROUPS,
        _ => PREFER_PQ_KX_GROUPS,
    }
}

/// Returns the protocol versions to enable.
///
/// Post-quantum key exchange requires TLS 1.3.
pub fn protocol_versions(mode: TlsKeyExchangeMode) -> &'static [&'static SupportedProtocolVersion] {
    match mode {
        TlsKeyExchangeMode::StrictPq => TLS13_ONLY,
        _ => DEFAULT_VERSIONS,
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn fips_matches_backend() {
        for mode in [
            TlsKeyExchangeMode::PreferPq,
            TlsKeyExchangeMode::StrictPq,
            TlsKeyExchangeMode::Classical,
        ] {
            let provider = provider(mode);
            assert_eq!(provider.fips(), aws_lc_rs::default_provider().fips());
            assert!(!provider.cipher_suites.is_empty());
            assert!(!provider.kx_groups.is_empty());
        }
    }
}
