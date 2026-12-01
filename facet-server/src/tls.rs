/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! TLS with a self-signed certificate. Clients pin its SHA-256 (it is part of
//! the `facet://` link), so no certificate authority is involved.

use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

pub struct Identity {
    pub config: Arc<rustls::ServerConfig>,
    /// Lower-case hex SHA-256 of the certificate.
    pub fingerprint: String,
}

/// Loads `dir/cert.der` + `dir/key.der`, creating them on first use.
pub fn load_or_create(dir: &Path) -> std::io::Result<Identity> {
    std::fs::create_dir_all(dir)?;
    let (cert_path, key_path) = (dir.join("cert.der"), dir.join("key.der"));
    if !cert_path.exists() || !key_path.exists() {
        let ck = rcgen::generate_simple_self_signed(vec!["facet-server".to_string()])
            .map_err(|e| std::io::Error::other(format!("generate certificate: {e}")))?;
        crate::write_private(&key_path, &ck.key_pair.serialize_der())?;
        std::fs::write(&cert_path, ck.cert.der())?;
        eprintln!("facet-server: created a TLS certificate in {}", dir.display());
    }
    let cert = std::fs::read(&cert_path)?;
    let key = std::fs::read(&key_path)?;
    let fingerprint = Sha256::digest(&cert).iter().map(|b| format!("{b:02x}")).collect();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|b| {
            b.with_no_client_auth().with_single_cert(
                vec![CertificateDer::from(cert)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
        })
        .map_err(|e| std::io::Error::other(format!("TLS setup: {e}")))?;
    Ok(Identity { config: Arc::new(config), fingerprint })
}
