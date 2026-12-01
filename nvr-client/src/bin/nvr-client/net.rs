/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! TLS connections to nvr-server. The server's certificate is self-signed;
//! it is trusted only if its SHA-256 is the one in the link (pinning), so
//! no certificate authority is involved and a man in the middle fails.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nvr_proto::{Link, PROTOCOL};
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

fn tls_config(link: &Link) -> Arc<rustls::ClientConfig> {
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

/// Opens a connection in `role` ("view" or "input") and sends the hello.
pub fn connect(link: &Link, role: &str, read_timeout: Option<Duration>, fonts: &[String]) -> io::Result<Tls> {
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
    tcp.set_read_timeout(read_timeout)?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let conn = ClientConnection::new(tls_config(link), ServerName::try_from("nvr-server").unwrap())
        .map_err(io::Error::other)?;
    let mut tls = StreamOwned::new(conn, tcp);
    let mut hello = serde_json::json!({
        "v": PROTOCOL,
        "token": link.token,
        "role": role,
        "client": format!("nvr-client {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS),
    });
    if !fonts.is_empty() {
        hello["fonts"] = fonts.into();
    }
    tls.write_all(format!("{hello}\n").as_bytes())?;
    tls.flush()?;
    Ok(tls)
}

/// The input connection, shared by everything that sends to the browser.
/// Writes after the connection broke are dropped.
#[derive(Default)]
pub struct Outbox(Mutex<Option<Tls>>);

impl Outbox {
    pub fn set(&self, tls: Option<Tls>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = tls;
    }

    pub fn connected(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Sends one message; false if there is no connection.
    pub fn send(&self, v: &serde_json::Value) -> bool {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tls) = g.as_mut() else { return false };
        let line = format!("{v}\n");
        if tls.write_all(line.as_bytes()).and_then(|_| tls.flush()).is_err() {
            if let Some(mut t) = g.take() {
                t.conn.send_close_notify();
                let _ = t.sock.shutdown(std::net::Shutdown::Both);
            }
            return false;
        }
        true
    }
}
