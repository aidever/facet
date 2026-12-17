/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! TLS connections to facet-server. The server's certificate is self-signed;
//! it is trusted only if its SHA-256 is the one in the link (pinning), so
//! no certificate authority is involved and a man in the middle fails.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use facet_proto::{Link, PROTOCOL};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use sha2::{Digest, Sha256};

pub type Tls = StreamOwned<ClientConnection, TcpStream>;

/// Marker in the error of a connection whose certificate is not the pinned
/// one; retrying is pointless.
pub const CERT_MISMATCH: &str = "the server's certificate does not match the link";

#[derive(Debug)]
struct Pinned {
    sha256: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let hash: String = Sha256::digest(end_entity.as_ref()).iter().map(|b| format!("{b:02x}")).collect();
        if hash == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(CERT_MISMATCH.into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// TLS for `link`: the server certificate pinned by its SHA-256.
pub fn tls_config(link: &Link) -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(Pinned { sha256: link.cert.clone(), provider: provider.clone() });
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth(),
    )
}

/// Opens a connection in `role` ("view", "input" or "control") and sends
/// the hello: `{"v", "token", "role", "client"}`, the link's `profile` and
/// `workspace`, plus the fields of `extra`.
pub fn connect(link: &Link, role: &str, client: &str, read_timeout: Option<Duration>, extra: serde_json::Value) -> io::Result<Tls> {
    let addrs: Vec<_> = link
        .server
        .to_socket_addrs()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot resolve {}: {e}", link.server)))?
        .collect();
    let mut last = io::Error::other(format!("{} has no address", link.server));
    let mut tcp = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = io::Error::new(e.kind(), format!("cannot connect to {}: {e}", link.server)),
        }
    }
    let tcp = tcp.ok_or(last)?;
    tcp.set_nodelay(true)?;
    // The handshake (during the hello) gets time; then the caller's timeout.
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let conn = ClientConnection::new(tls_config(link), ServerName::try_from("facet-server").unwrap()).map_err(io::Error::other)?;
    let mut tls = StreamOwned::new(conn, tcp);
    let mut hello = serde_json::json!({
        "v": PROTOCOL,
        "token": link.token,
        "role": role,
        "client": format!("{client} {}", std::env::consts::OS),
    });
    if let Some(p) = &link.profile {
        hello["profile"] = p.as_str().into();
    }
    if let Some(w) = &link.workspace {
        hello["workspace"] = w.as_str().into();
    }
    if let serde_json::Value::Object(m) = extra {
        for (k, v) in m {
            hello[k] = v;
        }
    }
    tls.write_all(format!("{hello}\n").as_bytes())?;
    tls.flush()?;
    tls.sock.set_read_timeout(read_timeout)?;
    Ok(tls)
}
