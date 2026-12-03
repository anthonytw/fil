//! fil's X25519MLKEM768 (`auth::kx`) against OpenSSL's, both ways, over loopback TCP.
//!
//! The groups are restricted to the hybrid alone on both sides, so a handshake that completes
//! proves the shares and the secret are laid out as OpenSSL lays them out: a wrong order or
//! length fails at the key share or at Finished.
//!
//! Ignored by default: it needs an `openssl` of 3.5 or later on `PATH` (the CI images ship 3.0).
//! Run it with `cargo test -p fil-transport --test kx_interop -- --ignored`; it fails, rather
//! than passing vacuously, when the `openssl` it finds has no ML-KEM.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fil_transport::auth::kx;
use fil_transport::auth::{Fingerprint, PinnedServerVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

fn hybrid_only() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = kx::crypto_provider();
    provider.kx_groups = vec![kx::X25519MLKEM768];
    Arc::new(provider)
}

fn require_mlkem_openssl() {
    let out = Command::new("openssl")
        .args(["list", "-kem-algorithms"])
        .output()
        .expect("no openssl on PATH");
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(
        list.contains("ML-KEM-768"),
        "this openssl has no ML-KEM-768 (needs 3.5 or later):\n{list}"
    );
}

/// A self-signed P-256 certificate and its key, in memory and as DER files in a fresh directory.
struct Cert {
    der: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    dir: PathBuf,
}

impl Cert {
    fn new(tag: &str) -> Self {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["fil.invalid".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("fil-kx-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cert.der"), cert.der()).unwrap();
        std::fs::write(dir.join("key.der"), key.serialize_der()).unwrap();
        Cert {
            der: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            dir,
        }
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
#[ignore = "needs openssl 3.5 or later on PATH"]
fn fil_client_to_openssl_server() {
    require_mlkem_openssl();
    let cert = Cert::new("server");
    let port = free_port();
    let _server = Killed(
        Command::new("openssl")
            .args([
                "s_server",
                "-quiet",
                "-tls1_3",
                "-groups",
                "X25519MLKEM768",
                "-certform",
                "DER",
                "-keyform",
                "DER",
            ])
            .arg("-accept")
            .arg(port.to_string())
            .arg("-cert")
            .arg(cert.dir.join("cert.der"))
            .arg("-key")
            .arg(cert.dir.join("key.der"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tcp = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(tcp) => break tcp,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("openssl s_server never listened: {e}"),
        }
    };

    let verifier = PinnedServerVerifier::new(Fingerprint::of_certificate(&cert.der));
    let cfg = rustls::ClientConfig::builder_with_provider(hybrid_only())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let name = ServerName::try_from("fil.invalid").unwrap();
    let mut conn = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)
            .expect("handshake with openssl failed");
    }
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    // Application data both ways would need s_server's echo; the handshake's Finished messages
    // already prove both sides derived the same keys.
}

#[test]
#[ignore = "needs openssl 3.5 or later on PATH"]
fn openssl_client_to_fil_server() {
    require_mlkem_openssl();
    let cert = Cert::new("client");
    let cfg = rustls::ServerConfig::builder_with_provider(hybrid_only())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der.clone()], cert.key.clone_key())
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut conn = rustls::ServerConnection::new(Arc::new(cfg)).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp)
                .expect("handshake with openssl failed");
        }
        let group = conn.negotiated_key_exchange_group().unwrap().name();
        // Data from openssl proves its traffic keys match ours.
        let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
        let mut got = [0u8; 5];
        tls.read_exact(&mut got).unwrap();
        tls.write_all(b"pong\n").unwrap();
        tls.flush().unwrap();
        (group, got)
    });

    let mut client = Command::new("openssl")
        .args(["s_client", "-quiet", "-tls1_3", "-groups", "X25519MLKEM768"])
        .arg("-connect")
        .arg(format!("127.0.0.1:{port}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    client.stdin.as_mut().unwrap().write_all(b"ping\n").unwrap();
    let mut reply = [0u8; 5];
    client
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut reply)
        .unwrap();
    let _client = Killed(client);

    let (group, got) = server.join().unwrap();
    assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
    assert_eq!(&got, b"ping\n");
    assert_eq!(&reply, b"pong\n");
}
