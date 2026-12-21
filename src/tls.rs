//! HTTPS for `omar up --url https://HOST`. TLS (rustls) ends in the daemon:
//! each connection is decrypted and relayed to a loopback listener of the
//! daemon's own (`Serve::serve_https`). The certificate comes from
//!
//! - Let's Encrypt, for a domain: ACME with the TLS-ALPN-01 challenge,
//!   answered on the listening socket itself, so the domain must point at
//!   this machine and reach it on port 443. Kept in `~/.omar/tls/HOST/`
//!   (0600) and renewed when 30 days old. `OMAR_ACME_DIRECTORY` names
//!   another ACME directory, e.g. Let's Encrypt's staging one for a trial.
//! - Itself, for an IP or localhost, which Let's Encrypt cannot certify: a
//!   self-signed certificate, made once and kept in the same place, so a
//!   browser told to trust it is not asked again after a restart.
//!
//! The private key is on disk unsealed: the vault cannot hold it, since the
//! login screen that unlocks the vault is itself served over this TLS.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

/// The ALPN protocol of RFC 8737's TLS-ALPN-01 challenge.
const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";
/// A Let's Encrypt certificate lasts 90 days (45 days from 2028); one this
/// old is renewed, which leaves at least two weeks for retries.
const RENEW_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Where the certificate comes from.
#[derive(Clone, Debug)]
pub enum Source {
    Acme {
        domain: String,
    },
    /// Made for `host` and kept in `dir`.
    SelfSigned {
        host: String,
        dir: PathBuf,
    },
}

/// The certificate in use, and the one TLS-ALPN-01 asks for while an order
/// is being validated.
#[derive(Debug, Default)]
struct Certificates {
    serving: RwLock<Option<Arc<CertifiedKey>>>,
    challenge: RwLock<Option<Arc<CertifiedKey>>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let acme = hello
            .alpn()
            .is_some_and(|mut protocols| protocols.any(|p| p == ACME_TLS_ALPN));
        if acme {
            self.challenge.read().unwrap().clone()
        } else {
            self.serving.read().unwrap().clone()
        }
    }
}

/// rustls's aws-lc-rs provider, whose key exchange prefers hybrid
/// post-quantum X25519MLKEM768 and falls back to classical X25519. Installed
/// as the process default on first use: reqwest and the Slack WebSocket
/// client take their TLS from it.
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    if let Some(provider) = rustls::crypto::CryptoProvider::get_default() {
        return provider.clone();
    }
    // Losing a race to another thread installing the same provider is fine.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    rustls::crypto::CryptoProvider::get_default()
        .expect("a provider was just installed")
        .clone()
}

fn certified(chain: &[u8], key: &[u8]) -> Result<CertifiedKey> {
    let chain = CertificateDer::pem_slice_iter(chain)
        .collect::<Result<Vec<_>, _>>()
        .context("cannot read the certificate (PEM)")?;
    ensure!(!chain.is_empty(), "no certificate in the PEM");
    let key = PrivateKeyDer::from_pem_slice(key).context("cannot read the private key (PEM)")?;
    CertifiedKey::from_der(chain, key, &provider())
        .context("the private key does not match the certificate")
}

/// Why `listen` cannot be bound, in words: a busy port is the common case,
/// and only a privileged one needs CAP_NET_BIND_SERVICE.
pub fn bind_error(listen: SocketAddr, error: std::io::Error) -> anyhow::Error {
    let port = listen.port();
    let reason = match error.kind() {
        std::io::ErrorKind::AddrInUse => format!(": port {port} is already in use"),
        std::io::ErrorKind::PermissionDenied if port < 1024 => {
            format!(": port {port} is under 1024, which needs root or CAP_NET_BIND_SERVICE")
        }
        _ => String::new(),
    };
    anyhow::Error::new(error).context(format!("cannot listen on {listen}{reason}"))
}

/// Listen on `listen` and relay each TLS connection, decrypted, to `backend`
/// until `running` turns false. Binds before returning, so a busy or
/// privileged port is an error here, not later.
pub fn serve(
    listen: SocketAddr,
    backend: SocketAddr,
    source: Source,
    running: Arc<AtomicBool>,
) -> Result<SocketAddr> {
    let certificates = Arc::new(Certificates::default());
    if let Source::SelfSigned { host, dir } = &source {
        *certificates.serving.write().unwrap() = Some(Arc::new(kept_self_signed(host, dir)?));
    }
    let listener = std::net::TcpListener::bind(listen).map_err(|e| bind_error(listen, e))?;
    let address = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(certificates.clone());
    // HTTP/1.1 only, as the daemon speaks; acme-tls/1 for the validator.
    config.alpn_protocols = vec![b"http/1.1".to_vec(), ACME_TLS_ALPN.to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a Tokio runtime for HTTPS");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("a listening socket");
            if let Source::Acme { domain } = source {
                tokio::spawn(keep_certificate(domain, certificates, running.clone()));
            }
            while running.load(Ordering::Relaxed) {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
                let Ok(Ok((stream, _))) = accepted else {
                    continue;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = relay(acceptor, stream, backend).await;
                });
            }
        });
    });
    Ok(address)
}

async fn relay(
    acceptor: tokio_rustls::TlsAcceptor,
    stream: tokio::net::TcpStream,
    backend: SocketAddr,
) -> Result<()> {
    let mut tls = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await??;
    if tls.get_ref().1.alpn_protocol() == Some(ACME_TLS_ALPN) {
        // The validator needs only the handshake.
        return Ok(());
    }
    let mut upstream = tokio::net::TcpStream::connect(backend).await?;
    tokio::io::copy_bidirectional(&mut tls, &mut upstream).await?;
    Ok(())
}

// ---------------------------------------------------------------- ACME

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `~/.omar/tls/<host>`: the certificate and its key; for ACME also the
/// account and when the certificate was issued.
pub fn state_dir(host: &str) -> PathBuf {
    crate::sessions::home_root().join("tls").join(host)
}

/// The certificate kept in `dir`, or a new self-signed one for `host`.
fn kept_self_signed(host: &str, dir: &Path) -> Result<CertifiedKey> {
    let saved = std::fs::read(dir.join("cert.pem"))
        .ok()
        .zip(std::fs::read(dir.join("key.pem")).ok())
        .and_then(|(chain, key)| certified(&chain, &key).ok());
    if let Some(saved) = saved {
        return Ok(saved);
    }
    let key = rcgen::KeyPair::generate()?;
    let cert = rcgen::CertificateParams::new(vec![host.to_string()])?.self_signed(&key)?;
    std::fs::create_dir_all(dir)?;
    write_private(&dir.join("key.pem"), key.serialize_pem().as_bytes())?;
    write_private(&dir.join("cert.pem"), cert.pem().as_bytes())?;
    certified(cert.pem().as_bytes(), key.serialize_pem().as_bytes())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut file = crate::paths::create_private_file(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Serve the saved certificate if there is one, and get a new one whenever
/// there is none or it is due for renewal, until the daemon stops.
async fn keep_certificate(
    domain: String,
    certificates: Arc<Certificates>,
    running: Arc<AtomicBool>,
) {
    let dir = state_dir(&domain);
    let saved = std::fs::read(dir.join("cert.pem"))
        .ok()
        .zip(std::fs::read(dir.join("key.pem")).ok())
        .and_then(|(chain, key)| certified(&chain, &key).ok());
    if let Some(saved) = saved {
        *certificates.serving.write().unwrap() = Some(Arc::new(saved));
    }
    let mut failures = 0u32;
    while running.load(Ordering::Relaxed) {
        let issued = std::fs::read_to_string(dir.join("issued"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        let due = certificates.serving.read().unwrap().is_none()
            || issued.is_none_or(|at| now().saturating_sub(at) >= RENEW_AFTER.as_secs());
        let wait = if !due {
            CHECK_EVERY
        } else {
            match order(&domain, &dir, &certificates).await {
                Ok(()) => {
                    failures = 0;
                    eprintln!("HTTPS: certificate for {domain} from Let's Encrypt");
                    CHECK_EVERY
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("HTTPS: cannot get a certificate for {domain}: {error:#}");
                    // A minute, then longer: Let's Encrypt limits failed
                    // validations to 5 an hour per domain.
                    Duration::from_secs(60 << failures.min(6))
                }
            }
        };
        let deadline = tokio::time::Instant::now() + wait;
        while running.load(Ordering::Relaxed) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// One ACME order for `domain`, validated over TLS-ALPN-01; the new
/// certificate is saved and served.
async fn order(domain: &str, dir: &Path, certificates: &Certificates) -> Result<()> {
    use instant_acme::{
        Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt,
        NewAccount, NewOrder, OrderStatus, RetryPolicy,
    };
    std::fs::create_dir_all(dir)?;
    let directory = std::env::var("OMAR_ACME_DIRECTORY")
        .unwrap_or_else(|_| LetsEncrypt::Production.url().to_string());
    let account_file = dir.join("account.json");
    let saved: Option<AccountCredentials> = std::fs::read(&account_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let account = match saved {
        Some(credentials) => Account::builder()?.from_credentials(credentials).await?,
        None => {
            let (account, credentials) = Account::builder()?
                .create(
                    &NewAccount {
                        contact: &[],
                        terms_of_service_agreed: true,
                        only_return_existing: false,
                    },
                    directory,
                    None,
                )
                .await?;
            write_private(&account_file, &serde_json::to_vec(&credentials)?)?;
            account
        }
    };
    let identifiers = [Identifier::Dns(domain.to_string())];
    let mut order = account.new_order(&NewOrder::new(&identifiers)).await?;
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization?;
        match authorization.status {
            AuthorizationStatus::Valid => continue,
            AuthorizationStatus::Pending => {}
            status => bail!("authorization is {status:?}"),
        }
        let mut challenge = authorization
            .challenge(ChallengeType::TlsAlpn01)
            .context("the ACME server offers no TLS-ALPN-01 challenge")?;
        let digest = challenge.key_authorization().digest();
        *certificates.challenge.write().unwrap() =
            Some(Arc::new(challenge_certificate(domain, digest.as_ref())?));
        challenge.set_ready().await?;
    }
    let status = order.poll_ready(&RetryPolicy::default()).await;
    *certificates.challenge.write().unwrap() = None;
    let status = status?;
    ensure!(
        status == OrderStatus::Ready,
        "the order is {status:?}; is {domain} this machine, with port 443 open?"
    );
    let key = order.finalize().await?;
    let chain = order.poll_certificate(&RetryPolicy::default()).await?;
    let certified = certified(chain.as_bytes(), key.as_bytes())?;
    write_private(&dir.join("key.pem"), key.as_bytes())?;
    write_private(&dir.join("cert.pem"), chain.as_bytes())?;
    write_private(&dir.join("issued"), now().to_string().as_bytes())?;
    *certificates.serving.write().unwrap() = Some(Arc::new(certified));
    Ok(())
}

/// RFC 8737's self-signed certificate: the domain, and the SHA-256 of the
/// key authorization in the acmeIdentifier extension.
fn challenge_certificate(domain: &str, digest: &[u8]) -> Result<CertifiedKey> {
    let mut params = rcgen::CertificateParams::new(vec![domain.to_string()])?;
    params.custom_extensions = vec![rcgen::CustomExtension::new_acme_identifier(digest)];
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    // Not `certified`: its key check parses the certificate, and refuses the
    // acmeIdentifier extension, which RFC 8737 marks critical.
    let key = PrivateKeyDer::Pkcs8(key.serialize_der().into());
    Ok(CertifiedKey::new(
        vec![cert.der().clone()],
        provider().key_provider.load_private_key(key)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_busy_port_is_named_as_busy_not_privileged() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = taken.local_addr().unwrap();
        let backend = "127.0.0.1:9".parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = Source::SelfSigned {
            host: "127.0.0.1".into(),
            dir: dir.path().into(),
        };
        let running = Arc::new(AtomicBool::new(true));
        let error = format!("{:#}", serve(listen, backend, source, running).unwrap_err());
        let busy = format!(
            "cannot listen on {listen}: port {} is already in use",
            listen.port()
        );
        assert!(error.starts_with(&busy), "{error}");
        assert!(!error.contains("CAP_NET_BIND_SERVICE"), "{error}");
    }

    #[test]
    fn only_a_denied_low_port_mentions_the_capability() {
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let low = bind_error("0.0.0.0:443".parse().unwrap(), denied()).to_string();
        assert!(low.contains("CAP_NET_BIND_SERVICE"), "{low}");
        let high = bind_error("0.0.0.0:8443".parse().unwrap(), denied()).to_string();
        assert_eq!(high, "cannot listen on 0.0.0.0:8443");
    }

    /// A self-signed certificate for `name`, as PEM chain and key.
    fn self_signed(name: &str) -> (String, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec![name.to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (cert.pem(), key.serialize_pem())
    }

    /// A TLS client trusting only `chain`, offering `alpn`.
    fn client(chain: &str, alpn: &[u8]) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(chain.as_bytes()) {
            roots.add(cert.unwrap()).unwrap();
        }
        let mut config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![alpn.to_vec()];
        Arc::new(config)
    }

    #[test]
    fn a_saved_certificate_is_served_and_each_connection_reaches_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        let (chain, key) = self_signed("omar.test");
        std::fs::write(dir.path().join("cert.pem"), &chain).unwrap();
        std::fs::write(dir.path().join("key.pem"), &key).unwrap();
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_address = backend.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = backend.accept().unwrap();
            let mut request = [0u8; 4];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"ping");
            stream.write_all(b"pong").unwrap();
        });
        let running = Arc::new(AtomicBool::new(true));
        let address = serve(
            "127.0.0.1:0".parse().unwrap(),
            backend_address,
            Source::SelfSigned {
                host: "omar.test".into(),
                dir: dir.path().into(),
            },
            running.clone(),
        )
        .unwrap();
        let connection = rustls::ClientConnection::new(
            client(&chain, b"http/1.1"),
            "omar.test".try_into().unwrap(),
        )
        .unwrap();
        let mut tls =
            rustls::StreamOwned::new(connection, std::net::TcpStream::connect(address).unwrap());
        tls.write_all(b"ping").unwrap();
        let mut answer = [0u8; 4];
        tls.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"pong");
        running.store(false, Ordering::Relaxed);
    }

    #[test]
    fn key_exchange_is_post_quantum_hybrid_with_a_classical_fallback() {
        use rustls::NamedGroup::{X25519, X25519MLKEM768};
        let dir = tempfile::tempdir().unwrap();
        let (chain, key) = self_signed("omar.test");
        std::fs::write(dir.path().join("cert.pem"), &chain).unwrap();
        std::fs::write(dir.path().join("key.pem"), &key).unwrap();
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_address = backend.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in backend.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0u8; 4];
                stream.read_exact(&mut request).unwrap();
                stream.write_all(&request).unwrap();
            }
        });
        let running = Arc::new(AtomicBool::new(true));
        let address = serve(
            "127.0.0.1:0".parse().unwrap(),
            backend_address,
            Source::SelfSigned {
                host: "omar.test".into(),
                dir: dir.path().into(),
            },
            running.clone(),
        )
        .unwrap();
        // Which group a client offering only `groups` ends up with.
        let negotiate = |groups: &[rustls::NamedGroup]| {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider.kx_groups.retain(|kx| groups.contains(&kx.name()));
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(
                    CertificateDer::pem_slice_iter(chain.as_bytes())
                        .next()
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let connection =
                rustls::ClientConnection::new(Arc::new(config), "omar.test".try_into().unwrap())
                    .unwrap();
            let mut tls = rustls::StreamOwned::new(
                connection,
                std::net::TcpStream::connect(address).unwrap(),
            );
            tls.write_all(b"ping").unwrap();
            let mut answer = [0u8; 4];
            tls.read_exact(&mut answer).unwrap();
            assert_eq!(&answer, b"ping");
            tls.conn.negotiated_key_exchange_group().unwrap().name()
        };
        assert_eq!(negotiate(&[X25519MLKEM768]), X25519MLKEM768);
        assert_eq!(negotiate(&[X25519]), X25519);
        // A client offering both gets the hybrid.
        assert_eq!(negotiate(&[X25519MLKEM768, X25519]), X25519MLKEM768);
        running.store(false, Ordering::Relaxed);
    }

    #[test]
    fn a_self_signed_certificate_is_valid_for_its_ip_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_address = backend.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = backend.accept().unwrap();
            let mut request = [0u8; 4];
            stream.read_exact(&mut request).unwrap();
            stream.write_all(b"pong").unwrap();
        });
        let running = Arc::new(AtomicBool::new(true));
        let address = serve(
            "127.0.0.1:0".parse().unwrap(),
            backend_address,
            Source::SelfSigned {
                host: "127.0.0.1".into(),
                dir: dir.path().into(),
            },
            running.clone(),
        )
        .unwrap();
        let chain = std::fs::read_to_string(dir.path().join("cert.pem")).unwrap();
        // rustls checks the certificate names this IP.
        let connection = rustls::ClientConnection::new(
            client(&chain, b"http/1.1"),
            "127.0.0.1".try_into().unwrap(),
        )
        .unwrap();
        let mut tls =
            rustls::StreamOwned::new(connection, std::net::TcpStream::connect(address).unwrap());
        tls.write_all(b"ping").unwrap();
        let mut answer = [0u8; 4];
        tls.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"pong");
        running.store(false, Ordering::Relaxed);
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(dir.path().join("key.pem"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o077, 0, "the key is private");
        // A restart serves the same certificate, so a browser told to trust
        // it is not asked again.
        let again = kept_self_signed("127.0.0.1", dir.path()).unwrap();
        assert_eq!(
            again.cert[0].as_ref(),
            CertificateDer::pem_slice_iter(chain.as_bytes())
                .next()
                .unwrap()
                .unwrap()
                .as_ref()
        );
    }

    #[test]
    fn a_key_that_is_not_the_certificates_is_refused() {
        let (chain, _) = self_signed("omar.test");
        let (_, other) = self_signed("omar.test");
        let error = certified(chain.as_bytes(), other.as_bytes()).unwrap_err();
        assert!(format!("{error:#}").contains("does not match"), "{error:#}");
        assert!(certified(b"not pem", other.as_bytes()).is_err());
    }

    #[test]
    fn the_acme_validator_gets_the_challenge_certificate_and_browsers_the_real_one() {
        let certificates = Arc::new(Certificates::default());
        let (chain, key) = self_signed("omar.test");
        *certificates.serving.write().unwrap() = Some(Arc::new(
            certified(chain.as_bytes(), key.as_bytes()).unwrap(),
        ));
        let challenge = challenge_certificate("omar.test", &[7; 32]).unwrap();
        let challenge_der = challenge.cert[0].clone();
        *certificates.challenge.write().unwrap() = Some(Arc::new(challenge));
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(certificates);
        config.alpn_protocols = vec![b"http/1.1".to_vec(), ACME_TLS_ALPN.to_vec()];
        let config = Arc::new(config);
        // Which certificate a client offering `alpn` is shown.
        let shown = |alpn: &[u8]| {
            #[derive(Debug)]
            struct Any;
            impl rustls::client::danger::ServerCertVerifier for Any {
                fn verify_server_cert(
                    &self,
                    _: &CertificateDer<'_>,
                    _: &[CertificateDer<'_>],
                    _: &rustls::pki_types::ServerName<'_>,
                    _: &[u8],
                    _: rustls::pki_types::UnixTime,
                ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error>
                {
                    Ok(rustls::client::danger::ServerCertVerified::assertion())
                }
                fn verify_tls12_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer<'_>,
                    _: &rustls::DigitallySignedStruct,
                ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
                {
                    Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
                }
                fn verify_tls13_signature(
                    &self,
                    _: &[u8],
                    _: &CertificateDer<'_>,
                    _: &rustls::DigitallySignedStruct,
                ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
                {
                    Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
                }
                fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
                    provider()
                        .signature_verification_algorithms
                        .supported_schemes()
                }
            }
            let mut client = rustls::ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Any))
                .with_no_client_auth();
            client.alpn_protocols = vec![alpn.to_vec()];
            let mut client =
                rustls::ClientConnection::new(Arc::new(client), "omar.test".try_into().unwrap())
                    .unwrap();
            let mut server = rustls::ServerConnection::new(config.clone()).unwrap();
            while client.is_handshaking() || server.is_handshaking() {
                let mut buffer = Vec::new();
                client.write_tls(&mut buffer).unwrap();
                server.read_tls(&mut buffer.as_slice()).unwrap();
                server.process_new_packets().unwrap();
                let mut buffer = Vec::new();
                server.write_tls(&mut buffer).unwrap();
                client.read_tls(&mut buffer.as_slice()).unwrap();
                client.process_new_packets().unwrap();
            }
            client.peer_certificates().unwrap()[0].clone().into_owned()
        };
        assert_eq!(shown(ACME_TLS_ALPN), challenge_der);
        assert_ne!(shown(b"http/1.1"), challenge_der);
    }
}
