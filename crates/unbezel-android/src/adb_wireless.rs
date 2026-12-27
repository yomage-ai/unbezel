//! Self-contained AOSP Android 11+ Wireless Debugging pairing & TLS connect client.
//!
//! Implements:
//! - Self-signed RSA-2048 X.509 certificate generation from Android PKCS#8 DER (`rcgen`)
//! - BoringSSL-compatible `SPAKE2` over Ed25519 (`kM`, `kN`, cofactor-clearing `password_scalar`,
//!   length-prefixed SHA-512 transcript)
//! - AOSP `pairing_auth` `HKDF-SHA256` + `AES-128-GCM` counter-nonce framing
//! - AOSP `PairingPacketHeader` + 8192-byte `PeerInfo` (`ADB_RSA_PUB_KEY`) exchange over TLS 1.3
//!   with `SSL_export_keying_material("adb-label\0", 64)`
//! - AOSP `_adb-tls-connect._tcp.` `CNXN` -> `STLS` -> TLS 1.3 -> `OPEN`/`WRTE`/`OKAY`/`CLSE`
//!   one-shot shell bootstrap to spawn `UnbezelShellDaemon` as `shell` (UID 2000).

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    sync::Arc,
    time::Duration,
};

use curve25519_dalek::{
    constants::ED25519_BASEPOINT_POINT,
    edwards::{CompressedEdwardsY, EdwardsPoint},
    scalar::Scalar,
    traits::Identity,
};
use ring::{
    aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    hkdf::{HKDF_SHA256, KeyType, Salt},
    rand::{SecureRandom, SystemRandom},
};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha512};

// --- BoringSSL spake25519.cc exact constants ---

/// `BoringSSL` `kSpakeMSmallPrecomp` base point M (`edwards25519 point generation seed (M)`).
const SPAKE_M_BYTES: [u8; 32] = [
    0x5a, 0xda, 0x7e, 0x4b, 0xf6, 0xdd, 0xd9, 0xad, 0xb6, 0x62, 0x6d, 0x32, 0x13, 0x1c, 0x6b,
    0x5c, 0x51, 0xa1, 0xe3, 0x47, 0xa3, 0x47, 0x8f, 0x53, 0xcf, 0xcf, 0x44, 0x1b, 0x88, 0xee,
    0xd1, 0x2e,
];

/// `BoringSSL` `kSpakeNSmallPrecomp` base point N (`edwards25519 point generation seed (N)`).
const SPAKE_N_BYTES: [u8; 32] = [
    0x10, 0xe3, 0xdf, 0x0a, 0xe3, 0x7d, 0x8e, 0x7a, 0x99, 0xb5, 0xfe, 0x74, 0xb4, 0x46, 0x72,
    0x10, 0x3d, 0xbd, 0xdc, 0xbd, 0x06, 0xaf, 0x68, 0x0d, 0x71, 0x32, 0x9a, 0x11, 0x69, 0x3b,
    0xc7, 0x78,
];

/// Ed25519 prime subgroup order `L` in little-endian `u64` limbs.
const ED25519_ORDER_LE: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

// AOSP `pairing_auth.cpp` passes `sizeof(kClientName)` / `sizeof(kServerName)` including NUL.
const ADB_CLIENT_NAME: &[u8] = b"adb pair client\0";
const ADB_SERVER_NAME: &[u8] = b"adb pair server\0";
// AOSP `tls_connection.cpp` passes `sizeof(kExportedKeyLabel)` including NUL.
const ADB_EXPORT_LABEL: &[u8] = b"adb-label\0";
const ADB_EXPORT_KEY_LEN: usize = 64;
// AOSP `aes_128_gcm.cpp` passes `sizeof(info) - 1` (WITHOUT trailing NUL).
const ADB_GCM_HKDF_INFO: &[u8] = b"adb pairing_auth aes-128-gcm key";

const PAIRING_HEADER_VERSION: u8 = 1;
const PAIRING_TYPE_SPAKE2_MSG: u8 = 0;
const PAIRING_TYPE_PEER_INFO: u8 = 1;
const PEER_INFO_SIZE: usize = 8192;
const PEER_INFO_TYPE_RSA_PUB_KEY: u8 = 0;

// ADB transport protocol commands (little-endian ASCII FourCC).
const A_CNXN: u32 = 0x4e58_4e43;
const A_STLS: u32 = 0x534c_5453;
const A_OPEN: u32 = 0x4e45_504f;
const A_OKAY: u32 = 0x5941_4b4f;
const A_WRTE: u32 = 0x4554_5257;
const A_CLSE: u32 = 0x4553_4c43;
const A_VERSION: u32 = 0x0100_0001;
const A_STLS_VERSION: u32 = 0x0100_0000;
const A_MAX_PAYLOAD: u32 = 1024 * 1024;
const MAX_SHELL_OUTPUT_BYTES: usize = 256 * 1024;

/// Generates a self-signed X.509 certificate (DER) matching an RSA-2048 PKCS#8 private key.
pub(crate) fn generate_self_signed_rsa_cert_der(pkcs8_der: &[u8]) -> Result<Vec<u8>, String> {
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.to_vec()));
    let key_pair = rcgen::KeyPair::from_der_and_sign_algo(&key_der, &rcgen::PKCS_RSA_SHA256)
        .map_err(|e| format!("parse RSA PKCS#8 key failed: {e}"))?;
    let mut params = rcgen::CertificateParams::new(vec!["unbezel.local".to_owned()])
        .map_err(|e| format!("init cert params failed: {e}"))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Unbezel Android");
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| format!("self-sign RSA cert failed: {e}"))?;
    Ok(cert.der().to_vec())
}

/// Pairs Unbezel's RSA key with local Android 11+ `adbd` over `_adb-tls-pairing._tcp.`.
pub(crate) fn wireless_pair(
    host: &str,
    port: u16,
    pairing_code: &str,
    pkcs8_der: &[u8],
    cert_der: &[u8],
    adb_pubkey: &str,
) -> Result<String, String> {
    let code = pairing_code.trim();
    if code.is_empty() {
        return Err("配对码不能为空".to_owned());
    }
    let addr = resolve_loopback_or_host(host, port)?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(6))
        .map_err(|e| format!("连接无线调试配对端口 {addr} 失败: {e}"))?;
    configure_socket(&tcp, Duration::from_secs(10))?;

    let mut tls = wrap_tls_client(tcp, pkcs8_der, cert_der)?;
    let mut exported = [0u8; ADB_EXPORT_KEY_LEN];
    tls.conn
        .export_keying_material(&mut exported, ADB_EXPORT_LABEL, None)
        .map_err(|e| format!("导出 TLS 密钥材料失败: {e}"))?;

    let mut pswd = Vec::with_capacity(code.len() + exported.len());
    pswd.extend_from_slice(code.as_bytes());
    pswd.extend_from_slice(&exported);

    let spake = Spake2Ctx::new_client(&pswd)?;
    let our_msg = spake.our_msg();
    write_pairing_packet(&mut tls, PAIRING_TYPE_SPAKE2_MSG, &our_msg)?;

    let (pkt_type, their_msg) = read_pairing_packet(&mut tls)?;
    if pkt_type != PAIRING_TYPE_SPAKE2_MSG {
        return Err(format!(
            "无线调试配对协议错误：期望 SPAKE2_MSG(0)，实际收到 {pkt_type}"
        ));
    }
    let shared_key = spake.process_peer_msg(&their_msg)?;
    let mut cipher = AdbPairingCipher::new(&shared_key)?;

    // Build AOSP 8192-byte PeerInfo carrying our NUL-terminated ADB RSA public key string.
    let pub_bytes = adb_pubkey.as_bytes();
    if pub_bytes.len() >= PEER_INFO_SIZE - 1 {
        return Err("ADB RSA 公钥超长".to_owned());
    }
    let mut peer_info = vec![0u8; PEER_INFO_SIZE];
    peer_info[0] = PEER_INFO_TYPE_RSA_PUB_KEY;
    peer_info[1..=pub_bytes.len()].copy_from_slice(pub_bytes);

    let enc_peer = cipher.encrypt(&peer_info)?;
    write_pairing_packet(&mut tls, PAIRING_TYPE_PEER_INFO, &enc_peer)?;

    let (peer_pkt_type, their_enc_peer) = read_pairing_packet(&mut tls)?;
    if peer_pkt_type != PAIRING_TYPE_PEER_INFO {
        return Err(format!(
            "无线调试配对协议错误：期望 PEER_INFO(1)，实际收到 {peer_pkt_type}"
        ));
    }
    let their_peer = cipher
        .decrypt(&their_enc_peer)
        .map_err(|_| "配对码校验失败（请核对 6 位配对码后重试）".to_owned())?;
    if their_peer.len() != PEER_INFO_SIZE {
        return Err(format!(
            "对端 PeerInfo 长度异常：{}",
            their_peer.len()
        ));
    }
    let guid_slice = &their_peer[1..];
    let nul_pos = guid_slice
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(guid_slice.len());
    let device_guid = String::from_utf8_lossy(&guid_slice[..nul_pos]).into_owned();
    Ok(device_guid)
}

/// Connects to local Android 11+ `adbd` over `_adb-tls-connect._tcp.` (`CNXN` -> `STLS` -> TLS 1.3)
/// and executes a one-shot shell command (used to spawn `UnbezelShellDaemon` as `shell` UID 2000).
pub(crate) fn wireless_exec(
    host: &str,
    port: u16,
    pkcs8_der: &[u8],
    cert_der: &[u8],
    command: &str,
) -> Result<String, String> {
    let addr = resolve_loopback_or_host(host, port)?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(6))
        .map_err(|e| format!("连接无线调试端口 {addr} 失败: {e}"))?;
    configure_socket(&tcp, Duration::from_secs(12))?;

    // 1. Plaintext CNXN -> expect STLS upgrade from Android 11+ wireless adbd.
    write_adb_packet(&mut tcp, A_CNXN, A_VERSION, A_MAX_PAYLOAD, b"host::\0")?;
    let first = read_adb_packet(&mut tcp)?;
    if first.command == A_STLS {
        write_adb_packet(&mut tcp, A_STLS, A_STLS_VERSION, 0, &[])?;
        let mut tls = wrap_tls_client(tcp, pkcs8_der, cert_der)?;
        let cnxn = read_adb_packet(&mut tls).map_err(|e| {
            format!("无线调试 TLS 鉴权失败（本机可能尚未配对或已撤销授权）: {e}")
        })?;
        if cnxn.command != A_CNXN {
            return Err(format!(
                "期望 TLS 握手后收到 CNXN，实际收到 0x{:08x}",
                cnxn.command
            ));
        }
        run_adb_shell_over(&mut tls, command)
    } else if first.command == A_CNXN {
        run_adb_shell_over(&mut tcp, command)
    } else {
        Err(format!(
            "无线调试端口拒绝连接（收到指令 0x{:08x}，请确认已配对）",
            first.command
        ))
    }
}

fn run_adb_shell_over<S: Read + Write>(stream: &mut S, command: &str) -> Result<String, String> {
    let local_id: u32 = 1;
    let mut service = Vec::with_capacity(command.len() + 8);
    service.extend_from_slice(b"shell:");
    service.extend_from_slice(command.as_bytes());
    service.push(0);
    write_adb_packet(stream, A_OPEN, local_id, 0, &service)?;

    let mut remote_id: u32 = 0;
    let mut output = Vec::new();
    loop {
        let pkt = match read_adb_packet(stream) {
            Ok(p) => p,
            Err(_) if !output.is_empty() || remote_id != 0 => break,
            Err(e) => return Err(e),
        };
        match pkt.command {
            A_OKAY => {
                if pkt.arg1 == local_id {
                    remote_id = pkt.arg0;
                }
            }
            A_WRTE => {
                if pkt.arg1 == local_id {
                    remote_id = pkt.arg0;
                    let remaining = MAX_SHELL_OUTPUT_BYTES.saturating_sub(output.len());
                    if remaining > 0 {
                        let take = remaining.min(pkt.data.len());
                        output.extend_from_slice(&pkt.data[..take]);
                    }
                    write_adb_packet(stream, A_OKAY, local_id, remote_id, &[])?;
                }
            }
            A_CLSE if pkt.arg1 == local_id => {
                let _ = write_adb_packet(stream, A_CLSE, local_id, pkt.arg0, &[]);
                break;
            }
            _ => {}
        }
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

// --- TLS 1.3 helper ---

fn resolve_loopback_or_host(host: &str, port: u16) -> Result<SocketAddr, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let ip: IpAddr = trimmed
        .parse()
        .map_err(|e| format!("无效 IP 地址 `{trimmed}`: {e}"))?;
    Ok(SocketAddr::new(ip, port))
}

fn configure_socket(tcp: &TcpStream, timeout: Duration) -> Result<(), String> {
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| format!("set_write_timeout: {e}"))?;
    Ok(())
}

#[derive(Debug)]
struct LocalAdbServerVerifier;

impl ServerCertVerifier for LocalAdbServerVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
        ]
    }
}

fn wrap_tls_client(
    mut tcp: TcpStream,
    pkcs8_der: &[u8],
    cert_der: &[u8],
) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("init TLS 1.3 config failed: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LocalAdbServerVerifier))
        .with_client_auth_cert(
            vec![CertificateDer::from(cert_der.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.to_vec())),
        )
        .map_err(|e| format!("load client RSA cert/key failed: {e}"))?;

    let server_name = ServerName::try_from("localhost")
        .map_err(|e| format!("server_name: {e}"))?
        .to_owned();
    let mut conn =
        ClientConnection::new(Arc::new(config), server_name).map_err(|e| format!("TLS new: {e}"))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)
            .map_err(|e| format!("TLS 1.3 握手失败: {e}"))?;
    }
    Ok(StreamOwned::new(conn, tcp))
}

// --- Pairing framing ---

fn write_pairing_packet<W: Write>(w: &mut W, pkt_type: u8, payload: &[u8]) -> Result<(), String> {
    let mut header = [0u8; 6];
    header[0] = PAIRING_HEADER_VERSION;
    header[1] = pkt_type;
    header[2..6].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&header)
        .map_err(|e| format!("写入配对包头失败: {e}"))?;
    w.write_all(payload)
        .map_err(|e| format!("写入配对载荷失败: {e}"))?;
    w.flush().map_err(|e| format!("刷新配对通道失败: {e}"))
}

fn read_pairing_packet<R: Read>(r: &mut R) -> Result<(u8, Vec<u8>), String> {
    let mut header = [0u8; 6];
    r.read_exact(&mut header)
        .map_err(|e| format!("读取配对包头失败: {e}"))?;
    let version = header[0];
    if version != PAIRING_HEADER_VERSION {
        return Err(format!("不支持的配对协议版本: {version}"));
    }
    let pkt_type = header[1];
    let payload_len = u32::from_be_bytes([header[2], header[3], header[4], header[5]]) as usize;
    if payload_len == 0 || payload_len > PEER_INFO_SIZE * 2 {
        return Err(format!("配对载荷长度异常: {payload_len}"));
    }
    let mut payload = vec![0u8; payload_len];
    r.read_exact(&mut payload)
        .map_err(|e| format!("读取配对载荷失败: {e}"))?;
    Ok((pkt_type, payload))
}

// --- ADB wire packet framing ---

struct AdbPacket {
    command: u32,
    arg0: u32,
    arg1: u32,
    data: Vec<u8>,
}

fn write_adb_packet<W: Write>(
    w: &mut W,
    command: u32,
    arg0: u32,
    arg1: u32,
    data: &[u8],
) -> Result<(), String> {
    let checksum: u32 = data.iter().fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)));
    let magic = command ^ 0xFFFF_FFFF;
    let mut hdr = [0u8; 24];
    hdr[0..4].copy_from_slice(&command.to_le_bytes());
    hdr[4..8].copy_from_slice(&arg0.to_le_bytes());
    hdr[8..12].copy_from_slice(&arg1.to_le_bytes());
    hdr[12..16].copy_from_slice(&(data.len() as u32).to_le_bytes());
    hdr[16..20].copy_from_slice(&checksum.to_le_bytes());
    hdr[20..24].copy_from_slice(&magic.to_le_bytes());
    w.write_all(&hdr)
        .map_err(|e| format!("写入 ADB 包头失败: {e}"))?;
    if !data.is_empty() {
        w.write_all(data)
            .map_err(|e| format!("写入 ADB 数据失败: {e}"))?;
    }
    w.flush().map_err(|e| format!("刷新 ADB 连接失败: {e}"))
}

fn read_adb_packet<R: Read>(r: &mut R) -> Result<AdbPacket, String> {
    let mut hdr = [0u8; 24];
    r.read_exact(&mut hdr)
        .map_err(|e| format!("读取 ADB 包头失败: {e}"))?;
    let command = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let arg0 = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let arg1 = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let data_len = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    let magic = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    if magic != (command ^ 0xFFFF_FFFF) {
        return Err(format!(
            "ADB 包头校验失败 (cmd=0x{command:08x}, magic=0x{magic:08x})"
        ));
    }
    if data_len > A_MAX_PAYLOAD as usize {
        return Err(format!("ADB 数据包超长: {data_len}"));
    }
    let mut data = vec![0u8; data_len];
    if data_len > 0 {
        r.read_exact(&mut data)
            .map_err(|e| format!("读取 ADB 数据失败: {e}"))?;
    }
    Ok(AdbPacket {
        command,
        arg0,
        arg1,
        data,
    })
}

// --- BoringSSL-exact SPAKE2 over Ed25519 ---

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpakeRole {
    Alice,
    #[cfg(test)]
    Bob,
}

struct Spake2Ctx {
    role: SpakeRole,
    my_name: &'static [u8],
    their_name: &'static [u8],
    private_key: [u8; 32],
    password_hash: [u8; 64],
    password_scalar: [u8; 32],
    my_msg: [u8; 32],
}

impl Spake2Ctx {
    fn new_client(password: &[u8]) -> Result<Self, String> {
        Self::new_with_role(SpakeRole::Alice, ADB_CLIENT_NAME, ADB_SERVER_NAME, password)
    }

    #[cfg(test)]
    fn new_server(password: &[u8]) -> Result<Self, String> {
        Self::new_with_role(SpakeRole::Bob, ADB_SERVER_NAME, ADB_CLIENT_NAME, password)
    }

    fn new_with_role(
        role: SpakeRole,
        my_name: &'static [u8],
        their_name: &'static [u8],
        password: &[u8],
    ) -> Result<Self, String> {
        let mut private_tmp = [0u8; 64];
        SystemRandom::new()
            .fill(&mut private_tmp)
            .map_err(|_| "生成 SPAKE2 随机数失败".to_owned())?;
        let reduced_priv = Scalar::from_bytes_mod_order_wide(&private_tmp).to_bytes();
        let private_key = left_shift_3(&reduced_priv);

        let p_point = mul_raw_u256(&ED25519_BASEPOINT_POINT, &private_key);

        let password_hash: [u8; 64] = Sha512::digest(password).into();
        let reduced_pw = Scalar::from_bytes_mod_order_wide(&password_hash).to_bytes();
        let password_scalar = boringssl_password_scalar_hack(&reduced_pw);

        let mask_base = match role {
            SpakeRole::Alice => decompress_point(&SPAKE_M_BYTES)?,
            #[cfg(test)]
            SpakeRole::Bob => decompress_point(&SPAKE_N_BYTES)?,
        };
        let mask = mul_raw_u256(&mask_base, &password_scalar);
        let my_msg = (p_point + mask).compress().to_bytes();

        Ok(Self {
            role,
            my_name,
            their_name,
            private_key,
            password_hash,
            password_scalar,
            my_msg,
        })
    }

    const fn our_msg(&self) -> [u8; 32] {
        self.my_msg
    }

    fn process_peer_msg(&self, their_msg: &[u8]) -> Result<[u8; 64], String> {
        let their_arr: [u8; 32] = their_msg
            .try_into()
            .map_err(|_| format!("对端 SPAKE2 消息长度错误: {}", their_msg.len()))?;
        let q_star = decompress_point(&their_arr)?;

        let peers_mask_base = match self.role {
            SpakeRole::Alice => decompress_point(&SPAKE_N_BYTES)?,
            #[cfg(test)]
            SpakeRole::Bob => decompress_point(&SPAKE_M_BYTES)?,
        };
        let peers_mask = mul_raw_u256(&peers_mask_base, &self.password_scalar);
        let q_point = q_star - peers_mask;
        let dh_shared = mul_raw_u256(&q_point, &self.private_key)
            .compress()
            .to_bytes();

        let mut sha = Sha512::new();
        match self.role {
            SpakeRole::Alice => {
                update_with_len_prefix(&mut sha, self.my_name);
                update_with_len_prefix(&mut sha, self.their_name);
                update_with_len_prefix(&mut sha, &self.my_msg);
                update_with_len_prefix(&mut sha, &their_arr);
            }
            #[cfg(test)]
            SpakeRole::Bob => {
                update_with_len_prefix(&mut sha, self.their_name);
                update_with_len_prefix(&mut sha, self.my_name);
                update_with_len_prefix(&mut sha, &their_arr);
                update_with_len_prefix(&mut sha, &self.my_msg);
            }
        }
        update_with_len_prefix(&mut sha, &dh_shared);
        update_with_len_prefix(&mut sha, &self.password_hash);
        Ok(sha.finalize().into())
    }
}

fn decompress_point(bytes: &[u8; 32]) -> Result<EdwardsPoint, String> {
    CompressedEdwardsY(*bytes)
        .decompress()
        .ok_or_else(|| "无效的 Ed25519 曲线点".to_owned())
}

/// Exact 256-bit scalar multiplication on `EdwardsPoint` WITHOUT reducing modulo `L`,
/// matching `BoringSSL`'s cofactor-clearing `private_key` and `password_scalar` arithmetic.
fn mul_raw_u256(point: &EdwardsPoint, scalar_le: &[u8; 32]) -> EdwardsPoint {
    let mut acc = EdwardsPoint::identity();
    for byte in scalar_le.iter().rev() {
        for bit in (0..8).rev() {
            acc = acc + acc;
            if (byte >> bit) & 1 == 1 {
                acc += point;
            }
        }
    }
    acc
}

fn left_shift_3(val_le: &[u8; 32]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut carry = 0u8;
    for i in 0..32 {
        out[i] = (val_le[i] << 3) | carry;
        carry = val_le[i] >> 5;
    }
    out
}

/// Replicates `BoringSSL` `spake25519.cc`'s multiple-of-8 `password_scalar` adjustment:
/// adds `L`, `2*L`, `4*L` conditionally so the low 3 bits are zero while keeping value `≡ s (mod L)`.
fn boringssl_password_scalar_hack(reduced_le: &[u8; 32]) -> [u8; 32] {
    let mut limbs = [
        u64::from_le_bytes(reduced_le[0..8].try_into().unwrap()),
        u64::from_le_bytes(reduced_le[8..16].try_into().unwrap()),
        u64::from_le_bytes(reduced_le[16..24].try_into().unwrap()),
        u64::from_le_bytes(reduced_le[24..32].try_into().unwrap()),
    ];
    let mut order = ED25519_ORDER_LE;
    for bit in 0..3 {
        if (limbs[0] & (1u64 << bit)) != 0 {
            limbs = add_u256(limbs, order);
        }
        order = add_u256(order, order);
    }
    debug_assert_eq!(limbs[0] & 7, 0);
    let mut out = [0u8; 32];
    for (idx, limb) in limbs.iter().enumerate() {
        out[idx * 8..(idx + 1) * 8].copy_from_slice(&limb.to_le_bytes());
    }
    out
}

fn add_u256(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(a[i]) + u128::from(b[i]) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
    }
    out
}

fn update_with_len_prefix(sha: &mut Sha512, data: &[u8]) {
    sha.update((data.len() as u64).to_le_bytes());
    sha.update(data);
}

// --- AOSP `aes_128_gcm.cpp` cipher ---

struct Aes128KeyLen;

impl KeyType for Aes128KeyLen {
    fn len(&self) -> usize {
        16
    }
}

struct AdbPairingCipher {
    key: LessSafeKey,
    enc_seq: u64,
    dec_seq: u64,
}

impl AdbPairingCipher {
    fn new(key_material: &[u8]) -> Result<Self, String> {
        let prk = Salt::new(HKDF_SHA256, &[]).extract(key_material);
        let okm = prk
            .expand(&[ADB_GCM_HKDF_INFO], Aes128KeyLen)
            .map_err(|_| "HKDF expand failed".to_owned())?;
        let mut raw_key = [0u8; 16];
        okm.fill(&mut raw_key)
            .map_err(|_| "HKDF key fill failed".to_owned())?;
        let unbound = UnboundKey::new(&AES_128_GCM, &raw_key)
            .map_err(|_| "init AES-128-GCM key failed".to_owned())?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            enc_seq: 0,
            dec_seq: 0,
        })
    }

    fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0..8].copy_from_slice(&self.enc_seq.to_le_bytes());
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut buf = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
            .map_err(|_| "AES-128-GCM encrypt failed".to_owned())?;
        self.enc_seq = self.enc_seq.wrapping_add(1);
        Ok(buf)
    }

    fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0..8].copy_from_slice(&self.dec_seq.to_le_bytes());
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut buf = ciphertext.to_vec();
        let plain_len = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut buf)
            .map_err(|_| "AES-128-GCM decrypt failed".to_owned())?
            .len();
        buf.truncate(plain_len);
        self.dec_seq = self.dec_seq.wrapping_add(1);
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boringssl_m_and_n_points_decompress_cleanly() {
        assert!(decompress_point(&SPAKE_M_BYTES).is_ok());
        assert!(decompress_point(&SPAKE_N_BYTES).is_ok());
    }

    #[test]
    fn spake2_and_aes128gcm_match_between_client_and_server() {
        let pswd = b"123456_exported_tls_key_material_64_bytes_padding_0123456789abcd";
        let alice = Spake2Ctx::new_client(pswd).unwrap();
        let bob = Spake2Ctx::new_server(pswd).unwrap();

        let k_alice = alice.process_peer_msg(&bob.our_msg()).unwrap();
        let k_bob = bob.process_peer_msg(&alice.our_msg()).unwrap();
        assert_eq!(k_alice, k_bob, "Alice and Bob must derive identical SPAKE2 key");

        let mut c_alice = AdbPairingCipher::new(&k_alice).unwrap();
        let mut c_bob = AdbPairingCipher::new(&k_bob).unwrap();

        let mut peer_info = vec![0u8; PEER_INFO_SIZE];
        peer_info[0] = PEER_INFO_TYPE_RSA_PUB_KEY;
        peer_info[1..16].copy_from_slice(b"AAAA unbezel@id");

        let ct = c_alice.encrypt(&peer_info).unwrap();
        assert_eq!(ct.len(), PEER_INFO_SIZE + 16);
        let pt = c_bob.decrypt(&ct).unwrap();
        assert_eq!(pt, peer_info);
    }

    #[test]
    fn spake2_rejects_mismatched_pairing_code_on_gcm_auth() {
        let alice = Spake2Ctx::new_client(b"111111_material").unwrap();
        let bob = Spake2Ctx::new_server(b"222222_material").unwrap();

        let k_alice = alice.process_peer_msg(&bob.our_msg()).unwrap();
        let k_bob = bob.process_peer_msg(&alice.our_msg()).unwrap();
        assert_ne!(k_alice, k_bob);

        let mut c_alice = AdbPairingCipher::new(&k_alice).unwrap();
        let mut c_bob = AdbPairingCipher::new(&k_bob).unwrap();
        let ct = c_alice.encrypt(b"peer_info_payload").unwrap();
        assert!(c_bob.decrypt(&ct).is_err());
    }

    #[test]
    fn adb_packet_framing_roundtrips() {
        let mut wire = Vec::new();
        write_adb_packet(&mut wire, A_CNXN, A_VERSION, A_MAX_PAYLOAD, b"host::\0").unwrap();
        let mut cursor = std::io::Cursor::new(wire);
        let pkt = read_adb_packet(&mut cursor).unwrap();
        assert_eq!(pkt.command, A_CNXN);
        assert_eq!(pkt.arg0, A_VERSION);
        assert_eq!(pkt.arg1, A_MAX_PAYLOAD);
        assert_eq!(pkt.data, b"host::\0");
    }
}
