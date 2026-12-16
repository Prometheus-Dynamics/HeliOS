//! Self-signed ECDSA P-256 TLS support for `helios-api` dual HTTP+HTTPS on port 5800.
//!
//! Modern browsers often auto-upgrade bare `IP:5800` navigation to `https://IP:5800`. Peeking the
//! first byte on `:5800` (`0x16` = TLS Handshake) lets the single board port serve both plain
//! `http://` (zero overhead for dashboards, scripts, and curl) and `https://` seamlessly.
//!
//! Uses only pure-Rust `rustls`, `rustls-rustcrypto`, `p256`, and `rustls-pki-types` (no C
//! compiler required for static `aarch64-unknown-linux-musl` board builds) to build a
//! standards-compliant RFC 5280 X.509 v3 ECDSA P-256 certificate persisted under
//! `/data/helios/tls/` (or `HELIOS_TLS_DIR`) and automatically refreshed if the board's IP or
//! hostname changes.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const DEFAULT_TLS_DIR: &str = "/data/helios/tls";
const KEY_FILE: &str = "key.der";
const CERT_FILE: &str = "cert.der";
const SANS_FILE: &str = "sans.txt";

struct ActiveCert {
    dns_names: BTreeSet<String>,
    ips: BTreeSet<IpAddr>,
    cert_der: Vec<u8>,
    config: Arc<ServerConfig>,
}

/// Shared TLS configuration holder that keeps a persistent ECDSA P-256 key and dynamically
/// ensures the served certificate's SubjectAltName includes the local IP a client connected on.
pub struct TlsState {
    dir: Option<PathBuf>,
    key_pkcs8: Vec<u8>,
    active: RwLock<ActiveCert>,
}

impl TlsState {
    /// Initialise TLS state from `dir` (defaulting to `/data/helios/tls`), generating and
    /// persisting a self-signed ECDSA P-256 key + certificate if absent or if SANs changed.
    pub fn init(dir: Option<PathBuf>) -> io::Result<Arc<Self>> {
        let dir = dir.or_else(|| Some(PathBuf::from(DEFAULT_TLS_DIR)));
        let (key_pkcs8, persisted_dir) = load_or_create_key(dir.as_deref())?;

        let mut dns_names = default_dns_names();
        let mut ips = default_ips();
        let want_fp = sans_fingerprint(&dns_names, &ips);

        let cert_der = persisted_dir
            .as_deref()
            .and_then(|d| load_matching_cert(d, &want_fp))
            .unwrap_or_else(|| {
                let der = sign_self_signed_cert(&key_pkcs8, &dns_names, &ips)
                    .expect("valid PKCS#8 P-256 key signs self-signed cert");
                if let Some(d) = persisted_dir.as_deref() {
                    let _ = persist_cert(d, &der, &want_fp);
                }
                der
            });

        // If a loaded cert came from disk, its SANs match `dns_names` + `ips`.
        let config = build_server_config(&cert_der, &key_pkcs8)?;
        dns_names.insert("localhost".to_owned());
        ips.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));

        Ok(Arc::new(Self {
            dir: persisted_dir,
            key_pkcs8,
            active: RwLock::new(ActiveCert {
                dns_names,
                ips,
                cert_der,
                config,
            }),
        }))
    }

    /// Return a `ServerConfig` whose certificate SAN includes `local_ip` (if provided).
    /// When a board acquires a new USB/Ethernet IP after boot, this transparently re-signs the
    /// certificate once with the same persisted private key and caches it.
    pub fn server_config_for(&self, local_ip: Option<IpAddr>) -> io::Result<Arc<ServerConfig>> {
        let need_ip = local_ip.filter(|ip| !ip.is_unspecified());
        {
            let guard = self.active.read().expect("tls lock poisoned");
            if need_ip.is_none_or(|ip| guard.ips.contains(&ip)) {
                return Ok(Arc::clone(&guard.config));
            }
        }

        let mut guard = self.active.write().expect("tls lock poisoned");
        if let Some(ip) = need_ip
            && !guard.ips.contains(&ip)
        {
            guard.ips.insert(ip);
            let cert_der = sign_self_signed_cert(&self.key_pkcs8, &guard.dns_names, &guard.ips)?;
            let config = build_server_config(&cert_der, &self.key_pkcs8)?;
            if let Some(d) = self.dir.as_deref() {
                let fp = sans_fingerprint(&guard.dns_names, &guard.ips);
                let _ = persist_cert(d, &cert_der, &fp);
            }
            guard.cert_der = cert_der;
            guard.config = config;
        }
        Ok(Arc::clone(&guard.config))
    }

    /// Return the currently active public certificate in PEM format (safe to download).
    pub fn cert_pem(&self) -> String {
        let guard = self.active.read().expect("tls lock poisoned");
        der_to_pem(&guard.cert_der, "CERTIFICATE")
    }
}

fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    getrandom::fill(buf).map_err(|e| io::Error::other(format!("os rng failure: {e}")))
}

fn generate_p256_pkcs8() -> io::Result<Vec<u8>> {
    loop {
        let mut scalar = [0u8; 32];
        fill_random(&mut scalar)?;
        if let Ok(key) = SigningKey::from_bytes((&scalar).into()) {
            let doc = key
                .to_pkcs8_der()
                .map_err(|e| io::Error::other(format!("pkcs8 encode failed: {e}")))?;
            return Ok(doc.as_bytes().to_vec());
        }
    }
}

fn load_or_create_key(dir: Option<&Path>) -> io::Result<(Vec<u8>, Option<PathBuf>)> {
    if let Some(dir) = dir {
        let key_path = dir.join(KEY_FILE);
        if let Ok(bytes) = fs::read(&key_path)
            && SigningKey::from_pkcs8_der(&bytes).is_ok()
        {
            return Ok((bytes, Some(dir.to_path_buf())));
        }
    }

    let bytes = generate_p256_pkcs8()?;

    let usable_dir = dir.and_then(|d| {
        if fs::create_dir_all(d).is_err() {
            return None;
        }
        let key_path = d.join(KEY_FILE);
        if write_private_file(&key_path, &bytes).is_ok() {
            Some(d.to_path_buf())
        } else {
            None
        }
    });

    Ok((bytes, usable_dir))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension("tmp");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

fn load_matching_cert(dir: &Path, want_fp: &str) -> Option<Vec<u8>> {
    let saved_fp = fs::read_to_string(dir.join(SANS_FILE)).ok()?;
    if saved_fp.trim() != want_fp {
        return None;
    }
    let cert = fs::read(dir.join(CERT_FILE)).ok()?;
    (!cert.is_empty()).then_some(cert)
}

fn persist_cert(dir: &Path, cert_der: &[u8], fp: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let cert_tmp = dir.join("cert.tmp");
    fs::write(&cert_tmp, cert_der)?;
    fs::rename(&cert_tmp, dir.join(CERT_FILE))?;
    let sans_tmp = dir.join("sans.tmp");
    fs::write(&sans_tmp, fp.as_bytes())?;
    fs::rename(&sans_tmp, dir.join(SANS_FILE))?;
    Ok(())
}

fn sans_fingerprint(dns_names: &BTreeSet<String>, ips: &BTreeSet<IpAddr>) -> String {
    let mut out = String::new();
    for d in dns_names {
        out.push_str("dns:");
        out.push_str(d);
        out.push('\n');
    }
    for ip in ips {
        out.push_str("ip:");
        out.push_str(&ip.to_string());
        out.push('\n');
    }
    out
}

fn default_dns_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert("localhost".to_owned());
    if let Some(host) = read_hostname() {
        let clean = host.trim().trim_end_matches('.');
        if !clean.is_empty() {
            names.insert(clean.to_owned());
            if !clean.contains('.') {
                names.insert(format!("{clean}.local"));
            }
        }
    }
    names
}

fn read_hostname() -> Option<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(text) = fs::read_to_string(path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn default_ips() -> BTreeSet<IpAddr> {
    let mut ips = BTreeSet::new();
    ips.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));
    ips.insert(IpAddr::V6(Ipv6Addr::LOCALHOST));
    #[cfg(target_os = "linux")]
    collect_linux_ipv4s(&mut ips);
    ips
}

/// Read configured non-unspecified IPv4 interface addresses from `/proc/net/fib_trie`
/// (zero syscalls beyond reading `/proc`, works on minimal Linux boards without `ip` or `libc`).
#[cfg(target_os = "linux")]
fn collect_linux_ipv4s(ips: &mut BTreeSet<IpAddr>) {
    let Ok(text) = fs::read_to_string("/proc/net/fib_trie") else {
        return;
    };
    let mut prev_ip: Option<Ipv4Addr> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("|-- ") {
            prev_ip = rest.parse::<Ipv4Addr>().ok();
        } else if trimmed.starts_with("/32 host LOCAL")
            && let Some(ip) = prev_ip.take()
            && !ip.is_unspecified()
        {
            ips.insert(IpAddr::V4(ip));
        }
    }
}

/// Pure-Rust RustCrypto provider for `rustls` (zero C compiler needed for musl board cross builds).
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls_rustcrypto::provider())
}

fn build_server_config(cert_der: &[u8], key_pkcs8: &[u8]) -> io::Result<Arc<ServerConfig>> {
    let provider = crypto_provider();
    let cert = CertificateDer::from(cert_der.to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pkcs8.to_vec()));
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("rustls protocol versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| io::Error::other(format!("rustls server cert: {e}")))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Build and sign an RFC 5280 X.509 v3 self-signed certificate using ECDSA P-256 + SHA-256.
fn sign_self_signed_cert(
    key_pkcs8: &[u8],
    dns_names: &BTreeSet<String>,
    ips: &BTreeSet<IpAddr>,
) -> io::Result<Vec<u8>> {
    let signing_key = SigningKey::from_pkcs8_der(key_pkcs8)
        .map_err(|e| io::Error::other(format!("invalid ECDSA P-256 PKCS#8 key: {e}")))?;
    let pub_point = signing_key.verifying_key().to_sec1_point(false);
    let pub_key_bytes = pub_point.as_bytes();

    // Positive 16-byte random serial number (high byte in 0x01..=0x7f).
    let mut serial = [0u8; 16];
    fill_random(&mut serial)?;
    serial[0] = (serial[0] & 0x7f) | 0x01;

    // SignatureAlgorithm: ecdsa-with-SHA256 (1.2.840.10045.4.3.2) — no parameters per RFC 5758.
    let sig_alg = der_seq(&der_oid(&[1, 2, 840, 10045, 4, 3, 2]));

    // Name: O=Prometheus Dynamics, CN=<hostname or HeliOS Board>
    let cn = dns_names
        .iter()
        .find(|n| *n != "localhost" && !n.ends_with(".local"))
        .map(String::as_str)
        .unwrap_or("HeliOS Board");
    let name = der_name("Prometheus Dynamics", cn);

    // Validity: 2025-01-01 .. 2036-01-01 UTCTime (valid even before NTP sync at boot).
    let validity = der_seq(&concat(&[
        der_utctime("250101000000Z"),
        der_utctime("360101000000Z"),
    ]));

    // SubjectPublicKeyInfo: id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
    let spki = der_seq(&concat(&[
        der_seq(&concat(&[
            der_oid(&[1, 2, 840, 10045, 2, 1]),
            der_oid(&[1, 2, 840, 10045, 3, 1, 7]),
        ])),
        der_bit_string(pub_key_bytes, 0),
    ]));

    // Extensions [3] EXPLICIT SEQUENCE OF Extension
    let extensions = der_ctx_explicit(
        3,
        &der_seq(&concat(&[
            // BasicConstraints (2.5.29.19), critical, CA=FALSE (empty SEQUENCE)
            der_extension(&[2, 5, 29, 19], true, &der_seq(&[])),
            // KeyUsage (2.5.29.15), critical, digitalSignature (bit 0 = 0x80, 7 unused bits)
            der_extension(&[2, 5, 29, 15], true, &der_bit_string(&[0x80], 7)),
            // ExtendedKeyUsage (2.5.29.37), id-kp-serverAuth (1.3.6.1.5.5.7.3.1)
            der_extension(
                &[2, 5, 29, 37],
                false,
                &der_seq(&der_oid(&[1, 3, 6, 1, 5, 5, 7, 3, 1])),
            ),
            // SubjectAltName (2.5.29.17)
            der_extension(&[2, 5, 29, 17], false, &der_san(dns_names, ips)),
        ])),
    );

    // TBSCertificate
    let tbs = der_seq(&concat(&[
        // version [0] EXPLICIT INTEGER v3 (2)
        der_ctx_explicit(0, &der_uint(&[2])),
        der_uint(&serial),
        sig_alg.clone(),
        name.clone(),
        validity,
        name,
        spki,
        extensions,
    ]));

    let sig: DerSignature = signing_key.sign(&tbs);

    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    Ok(der_seq(&concat(&[
        tbs,
        sig_alg,
        der_bit_string(sig.as_bytes(), 0),
    ])))
}

fn der_name(org: &str, cn: &str) -> Vec<u8> {
    let rdn = |oid: &[u32], val: &str| der_set(&der_seq(&concat(&[der_oid(oid), der_utf8(val)])));
    der_seq(&concat(&[
        rdn(&[2, 5, 4, 10], org), // organizationName
        rdn(&[2, 5, 4, 3], cn),   // commonName
    ]))
}

fn der_san(dns_names: &BTreeSet<String>, ips: &BTreeSet<IpAddr>) -> Vec<u8> {
    let mut entries = Vec::new();
    for dns in dns_names {
        // dNSName [2] IMPLICIT IA5String
        entries.extend_from_slice(&der_tlv(0x82, dns.as_bytes()));
    }
    for ip in ips {
        // iPAddress [7] IMPLICIT OCTET STRING
        match ip {
            IpAddr::V4(v4) => entries.extend_from_slice(&der_tlv(0x87, &v4.octets())),
            IpAddr::V6(v6) => entries.extend_from_slice(&der_tlv(0x87, &v6.octets())),
        }
    }
    der_seq(&entries)
}

fn der_extension(oid: &[u32], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut body = der_oid(oid);
    if critical {
        body.extend_from_slice(&[0x01, 0x01, 0xff]); // BOOLEAN TRUE
    }
    body.extend_from_slice(&der_tlv(0x04, value)); // OCTET STRING
    der_seq(&body)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 5);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(content);
    out
}

fn der_seq(content: &[u8]) -> Vec<u8> {
    der_tlv(0x30, content)
}

fn der_set(content: &[u8]) -> Vec<u8> {
    der_tlv(0x31, content)
}

fn der_ctx_explicit(tag_num: u8, content: &[u8]) -> Vec<u8> {
    der_tlv(0xa0 | tag_num, content)
}

fn der_uint(bytes: &[u8]) -> Vec<u8> {
    let trimmed = match bytes.iter().position(|&b| b != 0) {
        Some(idx) => &bytes[idx..],
        None => &[0],
    };
    if trimmed[0] & 0x80 != 0 {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0x00);
        padded.extend_from_slice(trimmed);
        der_tlv(0x02, &padded)
    } else {
        der_tlv(0x02, trimmed)
    }
}

fn der_bit_string(bytes: &[u8], unused_bits: u8) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

fn der_utf8(s: &str) -> Vec<u8> {
    der_tlv(0x0c, s.as_bytes())
}

fn der_utctime(s: &str) -> Vec<u8> {
    der_tlv(0x17, s.as_bytes())
}

fn der_oid(arcs: &[u32]) -> Vec<u8> {
    assert!(arcs.len() >= 2);
    let mut encoded = Vec::with_capacity(arcs.len() * 2);
    encoded.push((arcs[0] * 40 + arcs[1]) as u8);
    for &arc in &arcs[2..] {
        if arc < 0x80 {
            encoded.push(arc as u8);
        } else {
            let mut buf = [0u8; 5];
            let mut n = 0;
            let mut v = arc;
            buf[n] = (v & 0x7f) as u8;
            n += 1;
            v >>= 7;
            while v > 0 {
                buf[n] = ((v & 0x7f) as u8) | 0x80;
                n += 1;
                v >>= 7;
            }
            for i in (0..n).rev() {
                encoded.push(buf[i]);
            }
        }
    }
    der_tlv(0x06, &encoded)
}

fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = parts.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn der_to_pem(der: &[u8], label: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        b64.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        b64.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or(""));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::RootCertStore;
    use rustls_pki_types::ServerName;

    #[test]
    fn self_signed_p256_cert_verifies_with_webpki_for_ip_and_hostname() {
        let tmp = std::env::temp_dir().join(format!("helios-tls-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let state = TlsState::init(Some(tmp.clone())).expect("init tls");
        let target_ip = IpAddr::V4(Ipv4Addr::new(172, 31, 12, 81));
        let server_cfg = state
            .server_config_for(Some(target_ip))
            .expect("server config for ip");

        // Build a real rustls client trusting ONLY this self-signed certificate and verify
        // a full TLS handshake completes for `172.31.12.81` (IP SAN) and `localhost` (DNS SAN).
        let cert_der = state.active.read().unwrap().cert_der.clone();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(cert_der))
            .expect("add self-signed cert to root store");
        let client_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        for server_name in [
            ServerName::from(target_ip),
            ServerName::try_from("localhost").unwrap(),
        ] {
            let mut client =
                rustls::ClientConnection::new(Arc::clone(&client_cfg), server_name).unwrap();
            let mut server = rustls::ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
            let mut c2s = Vec::new();
            let mut s2c = Vec::new();
            for _ in 0..16 {
                c2s.clear();
                client.write_tls(&mut c2s).unwrap();
                if !c2s.is_empty() {
                    let mut slice = c2s.as_slice();
                    server.read_tls(&mut slice).unwrap();
                    server.process_new_packets().unwrap();
                }
                s2c.clear();
                server.write_tls(&mut s2c).unwrap();
                if !s2c.is_empty() {
                    let mut slice = s2c.as_slice();
                    client.read_tls(&mut slice).unwrap();
                    client.process_new_packets().unwrap();
                }
                if !client.is_handshaking() && !server.is_handshaking() {
                    break;
                }
            }
            assert!(!client.is_handshaking(), "client handshake did not finish");
            assert!(!server.is_handshaking(), "server handshake did not finish");
        }

        // Verify persistence: re-init reuses the exact same private key.
        let state2 = TlsState::init(Some(tmp.clone())).expect("re-init tls");
        assert_eq!(state.key_pkcs8, state2.key_pkcs8);
        assert!(
            state2
                .cert_pem()
                .starts_with("-----BEGIN CERTIFICATE-----\n")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
