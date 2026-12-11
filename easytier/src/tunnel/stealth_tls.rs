use std::{path::Path, sync::Arc};

use anyhow::Context as _;
use blake2::{Blake2b, digest::consts::U32};
use chrono::{Datelike as _, Duration as ChronoDuration, Utc};
use rand::RngCore as _;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, SerialNumber,
    date_time_ymd,
};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject as _,
};
use sha2::Digest as _;

type Blake2b256 = Blake2b<U32>;

/// Deterministically derives a neutral RFC 1035 multi-label DNS hostname from
/// `network_name` using `BLAKE2b-256("easytier-auto-sni-v1:" || len || network_name)`.
///
/// Independent of `network_secret` so ClientHello SNI never leaks secret entropy.
pub fn derive_auto_sni(network_name: &str, _peer_hint: Option<&str>) -> String {
    let mut hasher = Blake2b256::new();
    hasher.update(b"easytier-auto-sni-v1:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();

    format!(
        "edge-{:02x}{:02x}{:02x}{:02x}.net-{:02x}{:02x}{:02x}{:02x}.com",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
    )
}

pub fn is_usable_sni_domain(domain: &str) -> bool {
    let trimmed = domain.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("localhost") || trimmed.to_ascii_lowercase().ends_with(".local")
    {
        return false;
    }
    ServerName::try_from(trimmed.to_owned()).is_ok()
}

pub fn is_domain_host(domain: &str) -> bool {
    is_usable_sni_domain(domain)
}

pub fn resolve_client_sni(url: &url::Url, flags_stealth_sni: &str, network_name: &str) -> String {
    if let Some(sni) = url
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("sni"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        return sni;
    }

    let trimmed_flag = flags_stealth_sni.trim();
    if !trimmed_flag.is_empty() {
        return trimmed_flag.to_owned();
    }

    if let Some(url::Host::Domain(domain)) = url.host() {
        let trimmed = domain.trim();
        if is_usable_sni_domain(trimmed) {
            return trimmed.to_owned();
        }
    }

    derive_auto_sni(network_name, url.host_str())
}

pub fn resolve_server_sni(flags_stealth_sni: &str, network_name: &str) -> String {
    let trimmed = flags_stealth_sni.trim();
    if !trimmed.is_empty() {
        trimmed.to_owned()
    } else {
        derive_auto_sni(network_name, None)
    }
}

#[derive(Debug)]
pub struct ExporterBoundCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ExporterBoundCertVerifier {
    pub fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
        Arc::new(Self { provider })
    }
}

impl rustls::client::danger::ServerCertVerifier for ExporterBoundCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // Ephemeral or operator-supplied server X.509 cert is accepted at the TLS record layer;
        // mutual peer identity is cryptographically bound to this exact TLS 1.3 session via
        // RFC 5705/8446 Exporter Keying Material HMAC before any EasyTier frame is sent or accepted.
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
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
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn generate_ephemeral_p256_cert(
    stealth_sni: &str,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let trimmed = stealth_sni.trim();
    let fallback;
    let effective_sni = if trimmed.is_empty() {
        fallback = derive_auto_sni("", None);
        fallback.as_str()
    } else {
        trimmed
    };

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate ECDSA P-256 keypair")?;
    let sans = vec![effective_sni.to_owned()];
    let mut params =
        CertificateParams::new(sans).context("failed to construct certificate params")?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, effective_sni);
    params.distinguished_name = dn;

    let mut serial = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    params.serial_number = Some(SerialNumber::from_slice(&serial));

    let now = Utc::now();
    let start = now - ChronoDuration::days(7);
    let end = now + ChronoDuration::days(83);
    params.not_before = date_time_ymd(start.year(), start.month() as u8, start.day() as u8);
    params.not_after = date_time_ymd(end.year(), end.month() as u8, end.day() as u8);

    let cert = params
        .self_signed(&key_pair)
        .context("failed to self-sign ECDSA P-256 certificate")?;
    let cert_der = cert.der().clone();
    let priv_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
    Ok((vec![cert_der], priv_der.into()))
}

pub fn load_pem_cert_and_key(
    cert_path: &Path,
    key_path: &Path,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert_iter = CertificateDer::pem_file_iter(cert_path).with_context(|| {
        format!(
            "failed to open stealth cert PEM file '{}'",
            cert_path.display()
        )
    })?;
    let mut certs = Vec::new();
    for item in cert_iter {
        let cert = item.with_context(|| {
            format!(
                "failed to parse certificate in stealth cert PEM file '{}'",
                cert_path.display()
            )
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        anyhow::bail!(
            "stealth cert PEM file '{}' contains no certificates",
            cert_path.display()
        );
    }

    let key = PrivateKeyDer::from_pem_file(key_path).with_context(|| {
        format!(
            "failed to load stealth private key PEM file '{}'",
            key_path.display()
        )
    })?;
    Ok((certs, key))
}

pub fn load_server_cert_and_key(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    match (cert_path, key_path) {
        (Some(cert), Some(key)) => load_pem_cert_and_key(cert, key),
        (None, None) => generate_ephemeral_p256_cert(stealth_sni),
        _ => {
            anyhow::bail!("stealth_cert_path and stealth_key_path must both be configured together")
        }
    }
}

pub fn build_tls13_server_config(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
    alpn_protocols: Vec<Vec<u8>>,
) -> anyhow::Result<rustls::ServerConfig> {
    let (certs, key) = load_server_cert_and_key(stealth_sni, cert_path, key_path)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to build rustls ServerConfig")?;
    tls_config.alpn_protocols = alpn_protocols;
    tls_config.max_early_data_size = 0;
    Ok(tls_config)
}

pub fn build_tls13_client_config(
    alpn_protocols: Vec<Vec<u8>>,
) -> anyhow::Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .dangerous()
        .with_custom_certificate_verifier(ExporterBoundCertVerifier::new(provider))
        .with_no_client_auth();
    tls_config.alpn_protocols = alpn_protocols;
    tls_config.enable_sni = true;
    tls_config.enable_early_data = false;
    Ok(tls_config)
}
