//! TLS setup with the semantics of `extractConnectionSslParams` + Node drivers.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore,
    SignatureScheme, SupportedProtocolVersion,
};

#[derive(Debug, Clone, Default)]
pub struct TlsOptions {
    /// Contents of a PEM file. Without it, Mozilla roots are used, like in Node.
    pub ca_pem: Option<Vec<u8>>,
    pub reject_unauthorized: bool,
    /// mysql2 checks only the issuer of the certificate, not the host name
    pub verify_identity: bool,
    pub disable_tls13: bool,
}

/// Verifies less than rustls does by default, because the connection was configured in this way.
#[derive(Debug)]
struct RelaxedVerifier {
    provider: Arc<CryptoProvider>,
    /// None when any certificate is accepted (`rejectUnauthorized: false`), otherwise only the host name is ignored.
    chain_verifier: Option<Arc<WebPkiServerVerifier>>,
}

impl ServerCertVerifier for RelaxedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(verifier) = &self.chain_verifier else {
            return Ok(ServerCertVerified::assertion());
        };
        match verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            // the name is checked after the chain
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Certificates from the variable used also by Node, a file which cannot be read is ignored there too.
fn add_extra_roots(roots: &mut RootCertStore) {
    let Some(file) = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|x| !x.is_empty()) else {
        return;
    };
    let certificates = std::fs::read(file).unwrap_or_default();
    for certificate in CertificateDer::pem_slice_iter(&certificates).map_while(Result::ok) {
        let _ = roots.add(certificate);
    }
}

pub fn create_tls_connection(host: &str, options: &TlsOptions) -> Result<ClientConnection, String> {
    // deprecated only for missing post-quantum algorithms, aws-lc-rs is harder to cross-compile
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    const TLS12_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS12];
    let versions = match options.disable_tls13 {
        true => TLS12_ONLY,
        false => rustls::DEFAULT_VERSIONS,
    };
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|e| e.to_string())?;

    let mut chain_verifier = None;
    if options.reject_unauthorized {
        let mut roots = RootCertStore::empty();
        match &options.ca_pem {
            Some(pem) => {
                for cert in CertificateDer::pem_slice_iter(pem) {
                    let cert = cert.map_err(|e| format!("Invalid CA certificate: {e:?}"))?;
                    roots.add(cert).map_err(|e| e.to_string())?;
                }
            }
            None => {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                add_extra_roots(&mut roots);
            }
        }
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .map_err(|e| e.to_string())?;
        chain_verifier = Some(verifier);
    }
    let config = match chain_verifier {
        Some(verifier) if options.verify_identity => builder.with_webpki_verifier(verifier),
        chain_verifier => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(RelaxedVerifier {
                provider,
                chain_verifier,
            })),
    }
    .with_no_client_auth();

    let server_name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    ClientConnection::new(Arc::new(config), server_name).map_err(|e| e.to_string())
}
