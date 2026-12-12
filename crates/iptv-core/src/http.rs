//! Shared HTTP agent configuration with native OS trust roots.
//!
//! ureq 3.5.2 does not accept an arbitrary rustls `ClientConfig`.
//! Its supported merge point is `TlsConfig` with
//! `RootCerts::Specific`, from which ureq builds a rustls
//! `RootCertStore` with `add_parsable_certificates`. This module
//! therefore merges the Mozilla roots, in certificate form, with
//! the platform native roots and passes the merged set that way.
//! Verification stays fully on: no disabled verification and no
//! custom verifier.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

fn is_parsable_root(der: &[u8]) -> bool {
    let mut store = RootCertStore::empty();
    store.add(CertificateDer::from_slice(der)).is_ok()
}

fn root_store_from_ders<'a>(ders: impl Iterator<Item = &'a [u8]>) -> RootCertStore {
    let mut store = RootCertStore::empty();
    let owned: Vec<CertificateDer<'static>> = ders
        .map(|der| CertificateDer::from_slice(der).into_owned())
        .collect();
    store.add_parsable_certificates(
        owned
            .iter()
            .map(|cert| CertificateDer::from_slice(cert.as_ref())),
    );
    store
}

fn webpki_ders() -> Vec<Vec<u8>> {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| cert.as_ref().to_vec())
        .collect()
}

fn load_merged_certs() -> Arc<Vec<Certificate<'static>>> {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut certs: Vec<Certificate<'static>> = Vec::new();
    let mut push = |der: &[u8], certs: &mut Vec<Certificate<'static>>| {
        if seen.contains(der) || !is_parsable_root(der) {
            return;
        }
        seen.insert(der.to_vec());
        certs.push(Certificate::from_der(der).to_owned());
    };

    for der in webpki_ders() {
        push(&der, &mut certs);
    }

    // Never fail the whole load because one native source or
    // one certificate is bad. Errors are skipped one by one.
    let native = rustls_native_certs::load_native_certs();
    for cert in &native.certs {
        push(cert.as_ref(), &mut certs);
    }

    Arc::new(certs)
}

fn merged_certs() -> Arc<Vec<Certificate<'static>>> {
    static MERGED: OnceLock<Arc<Vec<Certificate<'static>>>> = OnceLock::new();
    MERGED.get_or_init(load_merged_certs).clone()
}

/// The merged rustls root store: Mozilla roots plus native OS roots.
#[must_use]
pub fn merged_root_store() -> RootCertStore {
    let certs = merged_certs();
    let ders: Vec<&[u8]> = certs.iter().map(Certificate::der).collect();
    root_store_from_ders(ders.into_iter())
}

/// Number of roots in the merged store, after unparsable entries are skipped.
#[must_use]
pub fn merged_root_count() -> usize {
    merged_root_store().roots.len()
}

/// The Mozilla-only root store, for comparison in tests.
#[must_use]
pub fn webpki_root_store() -> RootCertStore {
    let ders = webpki_ders();
    let refs: Vec<&[u8]> = ders.iter().map(Vec::as_slice).collect();
    root_store_from_ders(refs.into_iter())
}

/// Shared ureq builder with native OS roots merged into the webpki roots.
///
/// Callers add their existing timeouts and other options on top.
#[must_use]
pub fn http_agent_builder() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    let tls_config = TlsConfig::builder()
        .root_certs(RootCerts::Specific(merged_certs()))
        .build();
    ureq::Agent::config_builder().tls_config(tls_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_builder_builds_an_agent() {
        let agent: ureq::Agent = http_agent_builder().build().into();
        // Building the config must not disable verification.
        let config = http_agent_builder().build();
        assert!(!config.tls_config().disable_verification());
        let _ = agent;
    }

    #[test]
    fn merged_root_store_is_non_empty() {
        assert!(merged_root_count() > 0);
        assert!(!merged_root_store().roots.is_empty());
    }

    #[test]
    fn merged_roots_still_contain_webpki_roots() {
        let merged = merged_root_store().roots.len();
        let webpki_only = webpki_root_store().roots.len();
        assert!(webpki_only > 0);
        assert!(
            merged >= webpki_only,
            "merged {merged} must contain webpki-only {webpki_only}"
        );
    }
}
