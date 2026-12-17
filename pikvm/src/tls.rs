//! TLS helpers for PiKVM: PiKVM devices on a LAN ship with self-signed
//! certificates, so both HTTPS REST (`ureq`) and WSS (`tungstenite`) accept
//! them using `rustls` (ring provider, zero OpenSSL dependency).

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError, SignatureScheme, StreamOwned};
use tungstenite::handshake::client::Request;
use tungstenite::WebSocket;

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

pub fn client_config() -> Arc<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_no_client_auth();
    Arc::new(cfg)
}

pub fn http_agent(timeout: Duration) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .disable_verification(true)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// Split `host` (optional `:port`, defaults to 443) into `(hostname, port)`.
pub fn host_port(host: &str) -> (&str, u16) {
    let h = host
        .trim()
        .strip_prefix("pikvm://")
        .or_else(|| host.trim().strip_prefix("https://"))
        .or_else(|| host.trim().strip_prefix("http://"))
        .unwrap_or(host.trim())
        .trim_end_matches('/');
    if let Some((name, port)) = h.rsplit_once(':') {
        if let Ok(p) = port.parse::<u16>() {
            return (name, p);
        }
    }
    (h, 443)
}

pub fn connect_wss(
    host: &str,
    path: &str,
    auth_header: Option<&str>,
    subprotocol: Option<&str>,
    timeout: Duration,
) -> Result<WebSocket<TlsStream>, String> {
    let (name, port) = host_port(host);
    let addr = (name, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {name}:{port}: {e}"))?
        .find(|a| a.is_ipv4())
        .or_else(|| (name, port).to_socket_addrs().ok().and_then(|mut it| it.next()))
        .ok_or_else(|| format!("resolve {name}:{port}: no addresses"))?;

    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));

    let server_name = ServerName::try_from(name.to_string())
        .unwrap_or_else(|_| ServerName::try_from("localhost".to_string()).unwrap());
    let conn = ClientConnection::new(client_config(), server_name).map_err(|e| format!("tls: {e}"))?;
    let tls = StreamOwned::new(conn, tcp);

    let uri = format!("wss://{name}:{port}{path}");
    let mut builder = Request::builder()
        .uri(&uri)
        .header("Host", if port == 443 { name.to_string() } else { format!("{name}:{port}") })
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", tungstenite::handshake::client::generate_key());
    if let Some(auth) = auth_header {
        builder = builder.header("Authorization", auth);
    }
    if let Some(proto) = subprotocol {
        builder = builder.header("Sec-WebSocket-Protocol", proto);
    }
    let req = builder.body(()).map_err(|e| format!("ws request: {e}"))?;
    let (ws, _) = tungstenite::client(req, tls).map_err(|e| format!("ws {path}: {e}"))?;
    Ok(ws)
}
