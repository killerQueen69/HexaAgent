//! Encrypted wire protocol, self-signed TLS 1.3 identity, HMAC pairing auth,
//! and ChaCha20-Poly1305 UDP motion datagrams (inspired by `lan-mouse`).
use crate::config::ScreenEdge;
use anyhow::{Context, Result, bail, ensure};
use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rustls::{
    DigitallySignedStruct, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    sync::Arc,
};

pub const WIRE_VERSION: u8 = 1;
pub const MAX_CLIPBOARD_BYTES: usize = 200 * 1024;
const MAX_FRAME_BYTES: usize = MAX_CLIPBOARD_BYTES + 1024;
const CERT_FILE: &str = "identity.pem";
const KEY_FILE: &str = "identity.key";
const AUTH_DOMAIN: &[u8] = b"hexa-kvm-auth-v1";
const UDP_KEY_DOMAIN: &[u8] = b"hexa-kvm-udp-v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseButton {
    Left = 1,
    Right = 2,
    Middle = 3,
    Back = 4,
    Forward = 5,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Left),
            2 => Some(Self::Right),
            3 => Some(Self::Middle),
            4 => Some(Self::Back),
            5 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// Canonical cross-platform input events (Linux `evdev` scancodes, matching `lan-mouse`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    MouseScroll { dx: i16, dy: i16 },
    Key { evdev: u16, pressed: bool },
}

/// Framed messages carried over the authenticated TLS 1.3 TCP control stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireMsg {
    Hello {
        device_name: String,
        os: String,
        fingerprint: String,
        nonce: [u8; 16],
        udp_port: u16,
    },
    Auth {
        mac: [u8; 32],
    },
    AuthResult {
        ok: bool,
        session_id: u32,
        udp_port: u16,
        reason: String,
    },
    /// Host -> Client: cursor crossed into Client on `entry_edge` at normalized position `0..=65535`.
    Enter {
        entry_edge: ScreenEdge,
        pos_norm: u16,
    },
    /// Client -> Host: cursor crossed back out of Client at normalized position `0..=65535`.
    Leave {
        pos_norm: u16,
    },
    Input(InputEvent),
    ReleaseAll,
    ClipboardText {
        text: String,
    },
    Ping(u32),
    Pong(u32),
}

const TAG_HELLO: u8 = 1;
const TAG_AUTH: u8 = 2;
const TAG_AUTH_RESULT: u8 = 3;
const TAG_ENTER: u8 = 4;
const TAG_LEAVE: u8 = 5;
const TAG_MOUSE_MOVE: u8 = 6;
const TAG_MOUSE_BUTTON: u8 = 7;
const TAG_MOUSE_SCROLL: u8 = 8;
const TAG_KEY: u8 = 9;
const TAG_RELEASE_ALL: u8 = 10;
const TAG_CLIPBOARD: u8 = 11;
const TAG_PING: u8 = 12;
const TAG_PONG: u8 = 13;

pub fn write_frame<W: Write>(w: &mut W, msg: &WireMsg) -> Result<()> {
    let mut payload = Vec::with_capacity(64);
    match msg {
        WireMsg::Hello {
            device_name,
            os,
            fingerprint,
            nonce,
            udp_port,
        } => {
            payload.push(TAG_HELLO);
            payload.push(WIRE_VERSION);
            payload.extend_from_slice(nonce);
            payload.extend_from_slice(&udp_port.to_be_bytes());
            push_str_u16(&mut payload, device_name)?;
            push_str_u16(&mut payload, os)?;
            push_str_u16(&mut payload, fingerprint)?;
        }
        WireMsg::Auth { mac } => {
            payload.push(TAG_AUTH);
            payload.extend_from_slice(mac);
        }
        WireMsg::AuthResult {
            ok,
            session_id,
            udp_port,
            reason,
        } => {
            payload.push(TAG_AUTH_RESULT);
            payload.push(u8::from(*ok));
            payload.extend_from_slice(&session_id.to_be_bytes());
            payload.extend_from_slice(&udp_port.to_be_bytes());
            push_str_u16(&mut payload, reason)?;
        }
        WireMsg::Enter {
            entry_edge,
            pos_norm,
        } => {
            payload.push(TAG_ENTER);
            payload.push(entry_edge.to_wire());
            payload.extend_from_slice(&pos_norm.to_be_bytes());
        }
        WireMsg::Leave { pos_norm } => {
            payload.push(TAG_LEAVE);
            payload.extend_from_slice(&pos_norm.to_be_bytes());
        }
        WireMsg::Input(InputEvent::MouseMove { dx, dy }) => {
            payload.push(TAG_MOUSE_MOVE);
            payload.extend_from_slice(&dx.to_be_bytes());
            payload.extend_from_slice(&dy.to_be_bytes());
        }
        WireMsg::Input(InputEvent::MouseButton { button, pressed }) => {
            payload.push(TAG_MOUSE_BUTTON);
            payload.push(*button as u8);
            payload.push(u8::from(*pressed));
        }
        WireMsg::Input(InputEvent::MouseScroll { dx, dy }) => {
            payload.push(TAG_MOUSE_SCROLL);
            payload.extend_from_slice(&dx.to_be_bytes());
            payload.extend_from_slice(&dy.to_be_bytes());
        }
        WireMsg::Input(InputEvent::Key { evdev, pressed }) => {
            payload.push(TAG_KEY);
            payload.extend_from_slice(&evdev.to_be_bytes());
            payload.push(u8::from(*pressed));
        }
        WireMsg::ReleaseAll => payload.push(TAG_RELEASE_ALL),
        WireMsg::ClipboardText { text } => {
            ensure!(
                text.len() <= MAX_CLIPBOARD_BYTES,
                "Clipboard text exceeds {} KiB limit",
                MAX_CLIPBOARD_BYTES / 1024
            );
            payload.push(TAG_CLIPBOARD);
            payload.extend_from_slice(text.as_bytes());
        }
        WireMsg::Ping(seq) => {
            payload.push(TAG_PING);
            payload.extend_from_slice(&seq.to_be_bytes());
        }
        WireMsg::Pong(seq) => {
            payload.push(TAG_PONG);
            payload.extend_from_slice(&seq.to_be_bytes());
        }
    }
    ensure!(payload.len() <= MAX_FRAME_BYTES, "Wire frame too large");
    let len = payload.len() as u32;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(&payload)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<R: Read>(r: &mut R) -> Result<WireMsg> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    ensure!(
        len > 0 && len <= MAX_FRAME_BYTES,
        "Invalid wire frame length {len}"
    );
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let tag = buf[0];
    let mut cur = &buf[1..];
    match tag {
        TAG_HELLO => {
            let ver = take_u8(&mut cur)?;
            ensure!(ver == WIRE_VERSION, "Unsupported KVM wire version {ver}");
            let nonce: [u8; 16] = take_bytes(&mut cur, 16)?.try_into().unwrap();
            let udp_port = take_u16(&mut cur)?;
            let device_name = take_str_u16(&mut cur)?;
            let os = take_str_u16(&mut cur)?;
            let fingerprint = if cur.is_empty() {
                String::new()
            } else {
                take_str_u16(&mut cur)?
            };
            Ok(WireMsg::Hello {
                device_name,
                os,
                fingerprint,
                nonce,
                udp_port,
            })
        }
        TAG_AUTH => {
            let mac: [u8; 32] = take_bytes(&mut cur, 32)?.try_into().unwrap();
            Ok(WireMsg::Auth { mac })
        }
        TAG_AUTH_RESULT => {
            let ok = take_u8(&mut cur)? != 0;
            let session_id = take_u32(&mut cur)?;
            let udp_port = take_u16(&mut cur)?;
            let reason = take_str_u16(&mut cur)?;
            Ok(WireMsg::AuthResult {
                ok,
                session_id,
                udp_port,
                reason,
            })
        }
        TAG_ENTER => {
            let edge = ScreenEdge::from_wire(take_u8(&mut cur)?)
                .context("Invalid screen edge in Enter")?;
            let pos_norm = take_u16(&mut cur)?;
            Ok(WireMsg::Enter {
                entry_edge: edge,
                pos_norm,
            })
        }
        TAG_LEAVE => {
            let pos_norm = take_u16(&mut cur)?;
            Ok(WireMsg::Leave { pos_norm })
        }
        TAG_MOUSE_MOVE => {
            let dx = take_i32(&mut cur)?;
            let dy = take_i32(&mut cur)?;
            Ok(WireMsg::Input(InputEvent::MouseMove { dx, dy }))
        }
        TAG_MOUSE_BUTTON => {
            let button =
                MouseButton::from_u8(take_u8(&mut cur)?).context("Invalid mouse button")?;
            let pressed = take_u8(&mut cur)? != 0;
            Ok(WireMsg::Input(InputEvent::MouseButton { button, pressed }))
        }
        TAG_MOUSE_SCROLL => {
            let dx = take_i16(&mut cur)?;
            let dy = take_i16(&mut cur)?;
            Ok(WireMsg::Input(InputEvent::MouseScroll { dx, dy }))
        }
        TAG_KEY => {
            let evdev = take_u16(&mut cur)?;
            let pressed = take_u8(&mut cur)? != 0;
            Ok(WireMsg::Input(InputEvent::Key { evdev, pressed }))
        }
        TAG_RELEASE_ALL => Ok(WireMsg::ReleaseAll),
        TAG_CLIPBOARD => {
            ensure!(
                cur.len() <= MAX_CLIPBOARD_BYTES,
                "Clipboard payload too large"
            );
            let text = String::from_utf8(cur.to_vec()).context("Invalid UTF-8 clipboard")?;
            Ok(WireMsg::ClipboardText { text })
        }
        TAG_PING => Ok(WireMsg::Ping(take_u32(&mut cur)?)),
        TAG_PONG => Ok(WireMsg::Pong(take_u32(&mut cur)?)),
        other => bail!("Unknown wire tag {other}"),
    }
}

fn push_str_u16(out: &mut Vec<u8>, s: &str) -> Result<()> {
    ensure!(s.len() <= 1024, "Wire string too long");
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn take_bytes<'a>(cur: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(cur.len() >= n, "Truncated wire frame");
    let (head, tail) = cur.split_at(n);
    *cur = tail;
    Ok(head)
}

fn take_u8(cur: &mut &[u8]) -> Result<u8> {
    Ok(take_bytes(cur, 1)?[0])
}

fn take_u16(cur: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_be_bytes(take_bytes(cur, 2)?.try_into().unwrap()))
}

fn take_i16(cur: &mut &[u8]) -> Result<i16> {
    Ok(i16::from_be_bytes(take_bytes(cur, 2)?.try_into().unwrap()))
}

fn take_u32(cur: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(take_bytes(cur, 4)?.try_into().unwrap()))
}

fn take_i32(cur: &mut &[u8]) -> Result<i32> {
    Ok(i32::from_be_bytes(take_bytes(cur, 4)?.try_into().unwrap()))
}

fn take_str_u16(cur: &mut &[u8]) -> Result<String> {
    let len = take_u16(cur)? as usize;
    ensure!(len <= 1024, "Wire string too long");
    let raw = take_bytes(cur, len)?;
    String::from_utf8(raw.to_vec()).context("Invalid UTF-8 in wire string")
}

pub fn random_nonce() -> [u8; 16] {
    let mut out = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut out);
    out
}

pub fn random_session_id() -> u32 {
    let mut out = [0u8; 4];
    let _ = SystemRandom::new().fill(&mut out);
    u32::from_be_bytes(out).max(1)
}

/// Mutual HMAC-SHA256 pairing proof bound to both nonces and role direction.
pub fn compute_auth_mac(
    secret: &str,
    host_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    role_tag: u8,
) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(AUTH_DOMAIN);
    ctx.update(&[role_tag]);
    ctx.update(host_nonce);
    ctx.update(client_nonce);
    ctx.sign().as_ref().try_into().unwrap()
}

pub fn verify_auth_mac(
    secret: &str,
    host_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    role_tag: u8,
    provided: &[u8; 32],
) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let mut data = Vec::with_capacity(AUTH_DOMAIN.len() + 1 + 32);
    data.extend_from_slice(AUTH_DOMAIN);
    data.push(role_tag);
    data.extend_from_slice(host_nonce);
    data.extend_from_slice(client_nonce);
    hmac::verify(&key, &data, provided).is_ok()
}

/// Authenticated + encrypted ChaCha20-Poly1305 UDP codec for low-latency relative mouse moves.
/// Packet layout (36 bytes): `[session_id:4][seq:8][ciphertext(dx:4, dy:4):8][tag:16]`.
pub struct UdpMotionCipher {
    session_id: u32,
    key: LessSafeKey,
    next_tx_seq: u64,
    last_rx_seq: u64,
}

pub const UDP_MOTION_PACKET_LEN: usize = 4 + 8 + 8 + 16;

impl UdpMotionCipher {
    pub fn derive(
        secret: &str,
        host_nonce: &[u8; 16],
        client_nonce: &[u8; 16],
        session_id: u32,
    ) -> Result<Self> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let mut ctx = hmac::Context::with_key(&key);
        ctx.update(UDP_KEY_DOMAIN);
        ctx.update(host_nonce);
        ctx.update(client_nonce);
        ctx.update(&session_id.to_be_bytes());
        let derived = ctx.sign();
        let unbound = UnboundKey::new(&aead::CHACHA20_POLY1305, derived.as_ref())
            .map_err(|_| anyhow::anyhow!("Failed to initialize UDP AEAD key"))?;
        Ok(Self {
            session_id,
            key: LessSafeKey::new(unbound),
            next_tx_seq: 1,
            last_rx_seq: 0,
        })
    }

    pub fn seal_move(&mut self, dx: i32, dy: i32) -> Result<[u8; UDP_MOTION_PACKET_LEN]> {
        let seq = self.next_tx_seq;
        self.next_tx_seq = self.next_tx_seq.wrapping_add(1).max(1);
        let mut header = [0u8; 12];
        header[..4].copy_from_slice(&self.session_id.to_be_bytes());
        header[4..12].copy_from_slice(&seq.to_be_bytes());

        let mut in_out = [0u8; 8];
        in_out[..4].copy_from_slice(&dx.to_be_bytes());
        in_out[4..8].copy_from_slice(&dy.to_be_bytes());

        let nonce = Nonce::assume_unique_for_key(header);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::from(&header), &mut in_out)
            .map_err(|_| anyhow::anyhow!("UDP seal failed"))?;

        let mut pkt = [0u8; UDP_MOTION_PACKET_LEN];
        pkt[..12].copy_from_slice(&header);
        pkt[12..20].copy_from_slice(&in_out);
        pkt[20..36].copy_from_slice(tag.as_ref());
        Ok(pkt)
    }

    pub fn open_move(&mut self, pkt: &[u8]) -> Option<(i32, i32)> {
        if pkt.len() != UDP_MOTION_PACKET_LEN {
            return None;
        }
        let sid = u32::from_be_bytes(pkt[..4].try_into().ok()?);
        if sid != self.session_id {
            return None;
        }
        let seq = u64::from_be_bytes(pkt[4..12].try_into().ok()?);
        if seq <= self.last_rx_seq {
            return None;
        }
        let header: [u8; 12] = pkt[..12].try_into().ok()?;
        let mut buf = [0u8; 24];
        buf.copy_from_slice(&pkt[12..36]);
        let nonce = Nonce::assume_unique_for_key(header);
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(&header), &mut buf)
            .ok()?;
        if plain.len() != 8 {
            return None;
        }
        self.last_rx_seq = seq;
        let dx = i32::from_be_bytes(plain[..4].try_into().ok()?);
        let dy = i32::from_be_bytes(plain[4..8].try_into().ok()?);
        Some((dx, dy))
    }
}

/// Persistent ECDSA P-256 self-signed TLS identity (matches `hexa-localsend`).
#[derive(Clone)]
pub struct TlsIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: Arc<PrivateKeyDer<'static>>,
    pub fingerprint: String,
}

impl TlsIdentity {
    pub fn load_or_generate(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let cert_path = data_dir.join(CERT_FILE);
        let key_path = data_dir.join(KEY_FILE);
        if cert_path.is_file()
            && key_path.is_file()
            && let Ok(id) = Self::load(&cert_path, &key_path)
        {
            return Ok(id);
        }
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = rcgen::CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "hexa-kvm");
        let cert = params.self_signed(&key_pair)?;
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
            .context("Failed to parse generated key")?;
        fs::write(&cert_path, cert_pem.as_bytes())?;
        write_private(&key_path, key_pem.as_bytes())?;
        let fingerprint = fingerprint_from_der(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der: Arc::new(key_der),
            fingerprint,
        })
    }

    fn load(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_der = CertificateDer::from_pem_slice(&fs::read(cert_path)?)
            .context("No cert in identity.pem")?;
        let key_der = PrivateKeyDer::from_pem_slice(&fs::read(key_path)?)
            .context("No key in identity.key")?;
        let fingerprint = fingerprint_from_der(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der: Arc::new(key_der),
            fingerprint,
        })
    }

    #[allow(deprecated)]
    fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>> {
        let provider = Self::ring_provider();
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], self.key_der.clone_key())?;
        Ok(Arc::new(cfg))
    }

    pub fn client_config(&self) -> Result<Arc<rustls::ClientConfig>> {
        let provider = Self::ring_provider();
        let verifier = Arc::new(SelfSignedCertVerifier {
            algs: provider.signature_verification_algorithms,
        });
        // ponytail: peer authentication is enforced immediately after TLS via mutual HMAC-SHA256
        // pairing secret; add TOFU cert pinning if passwordless mode is ever requested.
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(Arc::new(cfg))
    }
}

fn fingerprint_from_der(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .take(8)
        .map(|b| format!("{b:02X}"))
        .collect()
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[derive(Debug)]
struct SelfSignedCertVerifier {
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for SelfSignedCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn wire_frame_roundtrip() {
        let msgs = [
            WireMsg::Hello {
                device_name: "Desk".into(),
                os: "macos".into(),
                fingerprint: "AABBCCDD".into(),
                nonce: [7u8; 16],
                udp_port: 4242,
            },
            WireMsg::Enter {
                entry_edge: ScreenEdge::Left,
                pos_norm: 32768,
            },
            WireMsg::Leave { pos_norm: 12345 },
            WireMsg::Input(InputEvent::MouseMove { dx: -15, dy: 42 }),
            WireMsg::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            }),
            WireMsg::Input(InputEvent::MouseScroll { dx: -1, dy: 3 }),
            WireMsg::Input(InputEvent::Key {
                evdev: 30,
                pressed: true,
            }),
            WireMsg::ClipboardText {
                text: "hello kvm".into(),
            },
            WireMsg::ReleaseAll,
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_frame(&mut buf, m).unwrap();
        }
        let mut cur = Cursor::new(buf);
        for expected in &msgs {
            let decoded = read_frame(&mut cur).unwrap();
            assert_eq!(&decoded, expected);
        }
    }

    #[test]
    fn udp_motion_encrypts_and_rejects_replay_and_tamper() {
        let h = [1u8; 16];
        let c = [2u8; 16];
        let mut tx = UdpMotionCipher::derive("123456", &h, &c, 99).unwrap();
        let mut rx = UdpMotionCipher::derive("123456", &h, &c, 99).unwrap();

        let p1 = tx.seal_move(-12, 34).unwrap();
        assert_eq!(rx.open_move(&p1), Some((-12, 34)));
        // Replay rejected
        assert_eq!(rx.open_move(&p1), None);

        // Tampered packet rejected
        let mut p2 = tx.seal_move(5, -7).unwrap();
        p2[15] ^= 0xFF;
        assert_eq!(rx.open_move(&p2), None);

        // Valid next packet accepted
        let p3 = tx.seal_move(8, 9).unwrap();
        assert_eq!(rx.open_move(&p3), Some((8, 9)));
    }

    #[test]
    fn hmac_auth_verifies_and_rejects_wrong_secret() {
        let h = [3u8; 16];
        let c = [4u8; 16];
        let mac = compute_auth_mac("654321", &h, &c, 1);
        assert!(verify_auth_mac("654321", &h, &c, 1, &mac));
        assert!(!verify_auth_mac("000000", &h, &c, 1, &mac));
        assert!(!verify_auth_mac("654321", &h, &c, 2, &mac));
    }
}
