use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, IdleTimeout, ServerConfig, TransportConfig};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use zapmouse_protocol::CertFingerprint;

pub const ALPN_ZAPMOUSE: &[u8] = b"zapmouse/1";

#[derive(Debug, Error)]
pub enum TlsError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation error: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("rustls config error: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("quinn rustls config error: {0}")]
    QuinnRustls(#[from] quinn::crypto::rustls::NoInitialCipherSuite),
}

#[derive(Clone)]
pub struct NodeIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der_bytes: Vec<u8>,
    pub fingerprint: CertFingerprint,
}

impl NodeIdentity {
    pub fn load_or_generate(certs_dir: &Path) -> Result<Self, TlsError> {
        fs::create_dir_all(certs_dir)?;
        let cert_path = certs_dir.join("node.cert.der");
        let key_path = certs_dir.join("node.key.der");

        if cert_path.exists() && key_path.exists() {
            let cert_bytes = fs::read(&cert_path)?;
            let key_bytes = fs::read(&key_path)?;
            let fingerprint = CertFingerprint::from_der(&cert_bytes);
            return Ok(Self {
                cert_der: CertificateDer::from(cert_bytes),
                key_der_bytes: key_bytes,
                fingerprint,
            });
        }

        let key_pair = KeyPair::generate_for(&PKCS_ED25519)?;
        let mut params = CertificateParams::new(vec!["zapmouse.local".to_string()])?;
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            rcgen::DnValue::Utf8String("ZapMouse Node".to_string()),
        );
        let cert = params.self_signed(&key_pair)?;
        let cert_bytes = cert.der().to_vec();
        let key_bytes = key_pair.serialize_der();

        fs::write(&cert_path, &cert_bytes)?;
        fs::write(&key_path, &key_bytes)?;

        let fingerprint = CertFingerprint::from_der(&cert_bytes);
        Ok(Self {
            cert_der: CertificateDer::from(cert_bytes),
            key_der_bytes: key_bytes,
            fingerprint,
        })
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der_bytes.clone()))
    }
}

#[derive(Debug, Clone)]
pub struct ActivePairing {
    pub pin: String,
    pub expires_at: Instant,
    pub is_host: bool,
}

#[derive(Debug, Default)]
struct TrustStoreInner {
    trusted: HashSet<CertFingerprint>,
    pairing: Option<ActivePairing>,
}

#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    inner: Arc<RwLock<TrustStoreInner>>,
}

impl TrustStore {
    pub fn new(initial: impl IntoIterator<Item = CertFingerprint>) -> Self {
        let mut set = HashSet::new();
        for fp in initial {
            set.insert(fp);
        }
        Self {
            inner: Arc::new(RwLock::new(TrustStoreInner {
                trusted: set,
                pairing: None,
            })),
        }
    }

    pub fn is_trusted(&self, fp: &CertFingerprint) -> bool {
        self.inner
            .read()
            .map(|g| g.trusted.contains(fp))
            .unwrap_or(false)
    }

    pub fn add_trusted(&self, fp: CertFingerprint) {
        if let Ok(mut g) = self.inner.write() {
            g.trusted.insert(fp);
        }
    }

    pub fn open_pairing(&self, pin: String, ttl: Duration, is_host: bool) {
        if let Ok(mut g) = self.inner.write() {
            g.pairing = Some(ActivePairing {
                pin,
                expires_at: Instant::now() + ttl,
                is_host,
            });
        }
    }

    pub fn close_pairing(&self) {
        if let Ok(mut g) = self.inner.write() {
            g.pairing = None;
        }
    }

    pub fn active_pairing(&self) -> Option<ActivePairing> {
        let mut g = self.inner.write().ok()?;
        if let Some(p) = &g.pairing {
            if Instant::now() <= p.expires_at {
                return Some(p.clone());
            }
            g.pairing = None;
        }
        None
    }

    pub fn is_pairing_open(&self) -> bool {
        self.active_pairing().is_some()
    }

    pub fn is_host_pairing_open(&self) -> bool {
        self.active_pairing().is_some_and(|p| p.is_host)
    }

    fn verify_peer_cert(&self, cert_der: &[u8]) -> Result<(), rustls::Error> {
        let fp = CertFingerprint::from_der(cert_der);
        if self.is_trusted(&fp) || self.is_pairing_open() {
            Ok(())
        } else {
            Err(rustls::Error::General(format!(
                "untrusted peer certificate fingerprint {}",
                fp.short_display()
            )))
        }
    }
}

#[derive(Debug)]
struct ZapServerCertVerifier {
    trust: TrustStore,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for ZapServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.trust.verify_peer_cert(end_entity.as_ref())?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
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
        rustls::crypto::verify_tls13_signature(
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

#[derive(Debug)]
struct ZapClientCertVerifier {
    trust: TrustStore,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ClientCertVerifier for ZapClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.trust.verify_peer_cert(end_entity.as_ref())?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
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
        rustls::crypto::verify_tls13_signature(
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

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

pub fn build_quic_configs(
    identity: &NodeIdentity,
    trust: TrustStore,
) -> Result<(ServerConfig, ClientConfig), TlsError> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let client_verifier = Arc::new(ZapClientCertVerifier {
        trust: trust.clone(),
        provider: Arc::clone(&provider),
    });
    let mut server_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(vec![identity.cert_der.clone()], identity.private_key())?;
    server_tls.alpn_protocols = vec![ALPN_ZAPMOUSE.to_vec()];

    let server_verifier = Arc::new(ZapServerCertVerifier {
        trust,
        provider: Arc::clone(&provider),
    });
    let mut client_tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(server_verifier)
        .with_client_auth_cert(vec![identity.cert_der.clone()], identity.private_key())?;
    client_tls.alpn_protocols = vec![ALPN_ZAPMOUSE.to_vec()];

    let transport = Arc::new(build_low_latency_transport_config());

    let mut quic_server = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_tls)?));
    quic_server.transport_config(Arc::clone(&transport));

    let mut quic_client = ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_tls)?));
    quic_client.transport_config(transport);

    Ok((quic_server, quic_client))
}

fn build_low_latency_transport_config() -> TransportConfig {
    let mut cfg = TransportConfig::default();
    // Tune QUIC specifically for ultra-low-latency 1000Hz+ LAN KVM:
    // - 2 ms initial RTT (vs 333 ms WAN default) prevents pacer burst stalls on high-refresh monitors.
    // - 256 KB initial cwnd prevents early slow-start pacing delays for mouse datagrams.
    // - send_fairness(false) lets priority +100 Control & Datagrams preempt low-priority file transfers.
    cfg.initial_rtt(Duration::from_millis(2));
    let mut cc = quinn::congestion::NewRenoConfig::default();
    cc.initial_window(256 * 1024);
    cfg.congestion_controller_factory(Arc::new(cc));
    cfg.send_fairness(false);
    cfg.datagram_receive_buffer_size(Some(256 * 1024));
    cfg.datagram_send_buffer_size(256 * 1024);
    cfg.keep_alive_interval(Some(Duration::from_secs(2)));
    if let Ok(idle) = IdleTimeout::try_from(Duration::from_secs(10)) {
        cfg.max_idle_timeout(Some(idle));
    }
    cfg.max_concurrent_bidi_streams(16u32.into());
    cfg.max_concurrent_uni_streams(32u32.into());
    cfg
}

pub fn extract_peer_fingerprint(conn: &quinn::Connection) -> Option<CertFingerprint> {
    let identity = conn.peer_identity()?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    let leaf = certs.first()?;
    Some(CertFingerprint::from_der(leaf.as_ref()))
}
