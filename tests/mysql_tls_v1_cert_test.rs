//! Regression test for the OCI MySQL HeatWave TLS outage:
//! `error communicating with database: invalid peer certificate: Other(OtherError(UnsupportedCertVersion))`.
//!
//! OCI HeatWave endpoints present an **X.509 v1** server certificate (`CN=MySQL_Endpoint_Server`
//! issued by a v1 `CN=MySQL_Endpoint_CA`, RSA-2048 / SHA-256, no extensions). `rustls-webpki` only
//! parses v3 certificates, and sqlx's rustls backend still parses the leaf for the handshake
//! signature check even under `MySqlSslMode::Required`, so every TLS connection failed.
//! sqlx is therefore built with `tls-native-tls` (vendored OpenSSL), which accepts v1 certs.
//!
//! To avoid committing any static PEM private keys into git, this test generates an ephemeral
//! RSA-2048 X.509 v1 CA + server certificate pair at runtime using `openssl` + DER `[0]` version
//! stripping, runs a real local TLS MySQL-wire listener speaking up to `SSLRequest`, upgrades to
//! TLS, reads the client's `HandshakeResponse41` over TLS, and rejects auth with a recognizable
//! `ERR 1045`. Getting that database error back (instead of `sqlx::Error::Tls`) proves the
//! encrypted channel was established end to end.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine as _;
use native_tls::{Identity, TlsAcceptor};
use open_estate::db::parse_mysql_connect_options;
use open_estate::shared::EnvConfig;
use sqlx::mysql::MySqlConnection;
use sqlx::Connection;
use uuid::Uuid;

const AUTH_REJECT_MARKER: &str = "ephemeral-tls-mysql: TLS ok, access denied";

struct EphemeralV1Pki {
    ca_pem: String,
    server_pem: String,
    server_key_pem: String,
}

fn der_len(n: usize) -> Vec<u8> {
    if n < 0x80 {
        vec![n as u8]
    } else {
        let be = n.to_be_bytes();
        let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len() - 1);
        let len_bytes = &be[first_nz..];
        let mut out = Vec::with_capacity(1 + len_bytes.len());
        out.push(0x80 | (len_bytes.len() as u8));
        out.extend_from_slice(len_bytes);
        out
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&der_len(body.len()));
    out.extend_from_slice(body);
    out
}

fn der_split(buf: &[u8]) -> (u8, &[u8], &[u8]) {
    let tag = buf[0];
    let first = buf[1] as usize;
    let (n, off) = if first < 0x80 {
        (first, 2)
    } else {
        let k = first & 0x7f;
        let mut len = 0usize;
        for &b in &buf[2..2 + k] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + k)
    };
    (tag, &buf[off..off + n], &buf[off + n..])
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).expect("ascii base64"));
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

fn run_openssl(args: &[&str]) -> Vec<u8> {
    let out = Command::new("openssl")
        .args(args)
        .output()
        .expect("invoke openssl CLI for ephemeral X.509 v1 test PKI");
    assert!(
        out.status.success(),
        "openssl {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn strip_v3_to_v1_cert(v3_der: &[u8], signer_key_path: &Path, tmp_dir: &Path, tag_name: &str) -> String {
    let (cert_tag, cert_body, _) = der_split(v3_der);
    assert_eq!(cert_tag, 0x30, "expected Certificate SEQUENCE");
    let (tbs_tag, tbs_body, after_tbs) = der_split(cert_body);
    assert_eq!(tbs_tag, 0x30, "expected TBSCertificate SEQUENCE");
    let (sig_alg_tag, sig_alg_body, _) = der_split(after_tbs);
    assert_eq!(sig_alg_tag, 0x30, "expected signatureAlgorithm SEQUENCE");

    // Strip explicit `[0] version` (v3) if present, and strip trailing `[3] extensions` if present.
    let (first_tag, _, rest_after_ver) = der_split(tbs_body);
    let mut cursor = if first_tag == 0xa0 {
        rest_after_ver
    } else {
        tbs_body
    };
    let mut fields = Vec::new();
    while !cursor.is_empty() {
        let (ftag, fbody, rem) = der_split(cursor);
        if ftag == 0xa3 {
            // Drop X.509 v3 extensions container; X.509 v1 forbids extensions.
            cursor = rem;
            continue;
        }
        fields.extend_from_slice(&der_tlv(ftag, fbody));
        cursor = rem;
    }
    let tbs_v1 = der_tlv(0x30, &fields);

    let tbs_path = tmp_dir.join(format!("{tag_name}.tbs.der"));
    std::fs::write(&tbs_path, &tbs_v1).expect("write tbs_v1");
    let sig = run_openssl(&[
        "dgst",
        "-sha256",
        "-sign",
        signer_key_path.to_str().unwrap(),
        tbs_path.to_str().unwrap(),
    ]);

    let mut bit_str = Vec::with_capacity(1 + sig.len());
    bit_str.push(0x00);
    bit_str.extend_from_slice(&sig);

    let mut cert_inner = Vec::new();
    cert_inner.extend_from_slice(&tbs_v1);
    cert_inner.extend_from_slice(&der_tlv(sig_alg_tag, sig_alg_body));
    cert_inner.extend_from_slice(&der_tlv(0x03, &bit_str));
    let v1_der = der_tlv(0x30, &cert_inner);

    // Verify OpenSSL itself confirms `Version: 1 (0x0)`
    let v1_pem = encode_pem("CERTIFICATE", &v1_der);
    let cert_path = tmp_dir.join(format!("{tag_name}.v1.pem"));
    std::fs::write(&cert_path, &v1_pem).expect("write v1 cert");
    let text = String::from_utf8_lossy(&run_openssl(&[
        "x509",
        "-in",
        cert_path.to_str().unwrap(),
        "-noout",
        "-text",
    ]))
    .into_owned();
    assert!(
        text.contains("Version: 1 (0x0)"),
        "expected X.509 v1 cert for {tag_name}, got:\n{text}"
    );
    v1_pem
}

fn ephemeral_v1_pki() -> &'static EphemeralV1Pki {
    static PKI: OnceLock<EphemeralV1Pki> = OnceLock::new();
    PKI.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("openestate-mysql-v1-pki-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create ephemeral PKI dir");
        let ca_key = dir.join("ca.key");
        let srv_key = dir.join("server.key");
        let ca_v3 = dir.join("ca.v3.der");
        let srv_csr = dir.join("server.csr");
        let srv_v3 = dir.join("server.v3.der");

        run_openssl(&[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
            ca_key.to_str().unwrap(),
        ]);
        run_openssl(&[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
            srv_key.to_str().unwrap(),
        ]);

        run_openssl(&[
            "req",
            "-x509",
            "-new",
            "-key",
            ca_key.to_str().unwrap(),
            "-subj",
            "/CN=MySQL_Endpoint_CA",
            "-days",
            "365",
            "-sha256",
            "-outform",
            "DER",
            "-out",
            ca_v3.to_str().unwrap(),
        ]);
        let ca_v3_der = std::fs::read(&ca_v3).expect("read ca v3 der");
        let ca_pem = strip_v3_to_v1_cert(&ca_v3_der, &ca_key, &dir, "ca");
        let ca_v1_pem_path = dir.join("ca.v1.pem");

        run_openssl(&[
            "req",
            "-new",
            "-key",
            srv_key.to_str().unwrap(),
            "-subj",
            "/CN=MySQL_Endpoint_Server",
            "-out",
            srv_csr.to_str().unwrap(),
        ]);
        run_openssl(&[
            "x509",
            "-req",
            "-in",
            srv_csr.to_str().unwrap(),
            "-CA",
            ca_v1_pem_path.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-days",
            "365",
            "-sha256",
            "-outform",
            "DER",
            "-out",
            srv_v3.to_str().unwrap(),
        ]);
        let srv_v3_der = std::fs::read(&srv_v3).expect("read server v3 der");
        let server_pem = strip_v3_to_v1_cert(&srv_v3_der, &ca_key, &dir, "server");
        let server_key_pem = std::fs::read_to_string(&srv_key).expect("read server key");

        let _ = std::fs::remove_dir_all(&dir);
        EphemeralV1Pki {
            ca_pem,
            server_pem,
            server_key_pem,
        }
    })
}

const CLIENT_LONG_PASSWORD: u32 = 0x0000_0001;
const CLIENT_FOUND_ROWS: u32 = 0x0000_0002;
const CLIENT_LONG_FLAG: u32 = 0x0000_0004;
const CLIENT_CONNECT_WITH_DB: u32 = 0x0000_0008;
const CLIENT_PROTOCOL_41: u32 = 0x0000_0200;
const CLIENT_SSL: u32 = 0x0000_0800;
const CLIENT_TRANSACTIONS: u32 = 0x0000_2000;
const CLIENT_SECURE_CONNECTION: u32 = 0x0000_8000;
const CLIENT_MULTI_STATEMENTS: u32 = 0x0001_0000;
const CLIENT_MULTI_RESULTS: u32 = 0x0002_0000;
const CLIENT_PLUGIN_AUTH: u32 = 0x0008_0000;
const CLIENT_PLUGIN_AUTH_LENENC_DATA: u32 = 0x0020_0000;
const CLIENT_DEPRECATE_EOF: u32 = 0x0100_0000;

fn write_packet<W: Write>(w: &mut W, seq: u8, payload: &[u8]) -> std::io::Result<()> {
    let len = payload.len() as u32;
    w.write_all(&[len as u8, (len >> 8) as u8, (len >> 16) as u8, seq])?;
    w.write_all(payload)?;
    w.flush()
}

fn read_packet<R: Read>(r: &mut R) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header)?;
    let len = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((header[3], payload))
}

/// MySQL 8 `Protocol::HandshakeV10` advertising `CLIENT_SSL`, like an OCI HeatWave endpoint.
fn handshake_v10() -> Vec<u8> {
    let caps = CLIENT_LONG_PASSWORD
        | CLIENT_FOUND_ROWS
        | CLIENT_LONG_FLAG
        | CLIENT_CONNECT_WITH_DB
        | CLIENT_PROTOCOL_41
        | CLIENT_SSL
        | CLIENT_TRANSACTIONS
        | CLIENT_SECURE_CONNECTION
        | CLIENT_MULTI_STATEMENTS
        | CLIENT_MULTI_RESULTS
        | CLIENT_PLUGIN_AUTH
        | CLIENT_PLUGIN_AUTH_LENENC_DATA
        | CLIENT_DEPRECATE_EOF;
    let mut p = vec![0x0a];
    p.extend_from_slice(b"8.4.6-cloud\0");
    p.extend_from_slice(&7u32.to_le_bytes());
    p.extend_from_slice(b"abcdefgh");
    p.push(0);
    p.extend_from_slice(&(caps as u16).to_le_bytes());
    p.push(255); // utf8mb4_0900_ai_ci
    p.extend_from_slice(&2u16.to_le_bytes()); // SERVER_STATUS_AUTOCOMMIT
    p.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    p.push(21);
    p.extend_from_slice(&[0u8; 10]);
    p.extend_from_slice(b"ijklmnopqrst\0");
    p.extend_from_slice(b"mysql_native_password\0");
    p
}

/// Serves exactly one TLS connection; returns the username the client sent over TLS.
fn spawn_tls_mysql_listener() -> (u16, JoinHandle<Result<String, String>>) {
    let pki = ephemeral_v1_pki();
    let identity = Identity::from_pkcs8(pki.server_pem.as_bytes(), pki.server_key_pem.as_bytes())
        .expect("load ephemeral v1 identity");
    let acceptor = TlsAcceptor::new(identity).expect("build TLS acceptor");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local TLS MySQL listener");
    let port = listener.local_addr().unwrap().port();

    let handle = std::thread::spawn(move || -> Result<String, String> {
        let (mut tcp, _): (TcpStream, _) = listener.accept().map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(Duration::from_secs(15))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(15))).ok();

        write_packet(&mut tcp, 0, &handshake_v10()).map_err(|e| e.to_string())?;
        let (seq, ssl_request) = read_packet(&mut tcp).map_err(|e| e.to_string())?;
        if ssl_request.len() != 32 {
            return Err(format!(
                "expected 32-byte SSLRequest, got {} bytes",
                ssl_request.len()
            ));
        }
        let client_caps = u32::from_le_bytes(ssl_request[0..4].try_into().unwrap());
        if client_caps & CLIENT_SSL == 0 {
            return Err("client did not request TLS".into());
        }

        let mut tls = acceptor
            .accept(tcp)
            .map_err(|e| format!("TLS accept failed: {e}"))?;
        let (_, response) = read_packet(&mut tls).map_err(|e| e.to_string())?;
        // HandshakeResponse41: caps(4) max_packet(4) charset(1) filler(23) username\0 ...
        let user_bytes = response.get(32..).ok_or("short HandshakeResponse41")?;
        let end = user_bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or("unterminated username")?;
        let user = String::from_utf8_lossy(&user_bytes[..end]).into_owned();

        let mut err = vec![0xff];
        err.extend_from_slice(&1045u16.to_le_bytes());
        err.extend_from_slice(b"#28000");
        err.extend_from_slice(AUTH_REJECT_MARKER.as_bytes());
        write_packet(&mut tls, seq.wrapping_add(2), &err).map_err(|e| e.to_string())?;
        let _ = tls.shutdown();
        Ok(user)
    });
    (port, handle)
}

async fn connect(port: u16, env: &[(&str, &str)]) -> sqlx::Error {
    let env = EnvConfig::from_map(
        env.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<HashMap<_, _>>(),
    );
    let url = format!("mysql://openestate:password@127.0.0.1:{port}/openestate");
    let opts = parse_mysql_connect_options(&url, "heatwave", Some(&env)).expect("parse options");
    match tokio::time::timeout(Duration::from_secs(20), MySqlConnection::connect_with(&opts)).await
    {
        Ok(Ok(_)) => panic!("test TLS listener never accepts auth; connect must not succeed"),
        Ok(Err(e)) => e,
        Err(_) => panic!("MySQL connect timed out"),
    }
}

fn assert_tls_then_auth_reject(err: sqlx::Error, server: JoinHandle<Result<String, String>>) {
    match &err {
        sqlx::Error::Database(db) => assert!(
            db.message().contains(AUTH_REJECT_MARKER),
            "unexpected database error: {db}"
        ),
        other => panic!("TLS handshake with X.509 v1 HeatWave cert failed: {other}"),
    }
    let user = server
        .join()
        .expect("TLS listener panicked")
        .expect("TLS listener error");
    assert_eq!(
        user, "openestate",
        "HandshakeResponse41 must arrive over the TLS channel"
    );
}

#[tokio::test]
async fn required_ssl_mode_accepts_oci_heatwave_x509_v1_cert() {
    let (port, server) = spawn_tls_mysql_listener();
    let err = connect(port, &[("MYSQL_SSL_MODE", "required")]).await;
    assert_tls_then_auth_reject(err, server);
}

#[tokio::test]
async fn heatwave_provider_default_requires_tls_and_accepts_v1_cert() {
    let (port, server) = spawn_tls_mysql_listener();
    let err = connect(port, &[]).await;
    assert_tls_then_auth_reject(err, server);
}

#[tokio::test]
async fn verify_ca_accepts_v1_chain_with_pinned_heatwave_ca() {
    let pki = ephemeral_v1_pki();
    let (port, server) = spawn_tls_mysql_listener();
    let err = connect(
        port,
        &[
            ("MYSQL_SSL_MODE", "verify_ca"),
            ("MYSQL_SSL_CA", pki.ca_pem.as_str()),
        ],
    )
    .await;
    assert_tls_then_auth_reject(err, server);
}

#[tokio::test]
async fn verify_ca_still_rejects_untrusted_v1_cert() {
    let (port, server) = spawn_tls_mysql_listener();
    let err = connect(port, &[("MYSQL_SSL_MODE", "verify_ca")]).await;
    assert!(
        matches!(err, sqlx::Error::Tls(_)),
        "verify_ca without the HeatWave CA must fail certificate verification, got: {err}"
    );
    let server_result = server.join().expect("TLS listener panicked");
    assert!(
        server_result.is_err(),
        "server must not complete auth exchange: {server_result:?}"
    );
}
