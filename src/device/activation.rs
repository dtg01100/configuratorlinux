//! Factory-fresh device activation.
//!
//! iOS exposes `com.apple.mobile.MCInstall` only after activation. The
//! enrollment orchestrator therefore calls [`ensure_activated`] before it
//! opens MCInstall. The protocol mirrors pymobiledevice3's modern
//! session-based activation flow.

use async_trait::async_trait;
use plist::{Dictionary, Value};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, CONTENT_TYPE, EXPECT, USER_AGENT};
use thiserror::Error;

const ACTIVATION_USER_AGENT: &str =
    "iOS Device Activator (MobileActivation-20 built on Jan 15 2012 at 19:07:28)";
pub(crate) const SERVICE_NAME: &str = "com.apple.mobileactivationd";
const DRM_HANDSHAKE_URL: &str = "https://albert.apple.com/deviceservices/drmHandshake";
const ACTIVATION_URL: &str = "https://albert.apple.com/deviceservices/deviceActivation";

#[derive(Debug, Error)]
pub enum ActivationError {
    #[error("device is iCloud locked; unlock it before enrollment")]
    ICloudLocked,
    #[error("this device does not support session-based activation: {0}")]
    SessionUnsupported(String),
    #[error("activation server returned HTTP {0}: {1}")]
    HttpStatus(u16, String),
    #[error("activation request failed: {0}")]
    Transport(String),
    #[error("unexpected activation response content type: {0}")]
    UnexpectedContentType(String),
    #[error("invalid activation response: {0}")]
    Protocol(String),
    #[error("activation did not complete within 30 seconds")]
    Timeout,
}

#[async_trait]
pub trait ActivationTransport: Send + Sync {
    async fn get_value(&self, key: &str) -> Result<Value, ActivationError>;
    async fn set_value(&self, key: &str, value: Value) -> Result<(), ActivationError>;
    async fn command(&self, request: Dictionary) -> Result<Dictionary, ActivationError>;
}

#[derive(Debug)]
pub struct ActivationResponse {
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[async_trait]
pub trait ActivationServer: Send + Sync {
    async fn drm_handshake(&self, request: &[u8]) -> Result<ActivationResponse, ActivationError>;
    async fn activate(
        &self,
        fields: &[(&str, Vec<u8>)],
    ) -> Result<ActivationResponse, ActivationError>;
}

#[derive(Debug)]
pub struct AppleActivationServer {
    client: reqwest::Client,
    drm_url: String,
    activation_url: String,
}

impl AppleActivationServer {
    pub fn try_new() -> Result<Self, ActivationError> {
        crate::install_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| {
                ActivationError::Transport(format!("failed to build activation HTTP client: {e}"))
            })?;
        Ok(Self::with_client(
            client,
            DRM_HANDSHAKE_URL.into(),
            ACTIVATION_URL.into(),
        ))
    }

    fn with_client(client: reqwest::Client, drm_url: String, activation_url: String) -> Self {
        Self {
            client,
            drm_url,
            activation_url,
        }
    }

    async fn post(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<ActivationResponse, ActivationError> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/xml"));
        headers.insert(USER_AGENT, HeaderValue::from_static(ACTIVATION_USER_AGENT));
        headers.insert(EXPECT, HeaderValue::from_static("100-continue"));
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .map_err(|e| ActivationError::Protocol(format!("invalid content type: {e}")))?,
        );
        let response = self
            .client
            .post(url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| ActivationError::Transport(e.to_string()))?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|e| ActivationError::Transport(e.to_string()))?
            .to_vec();
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&body);
            let detail = detail.trim();
            // Truncate by chars, not bytes: the body is arbitrary remote
            // text and byte 300 can land inside a multi-byte UTF-8
            // sequence (`&detail[..300]` panics there).
            let detail = if detail.chars().count() > 300 {
                format!("{}…", detail.chars().take(300).collect::<String>())
            } else {
                detail.to_string()
            };
            return Err(ActivationError::HttpStatus(status.as_u16(), detail));
        }
        Ok(ActivationResponse { headers, body })
    }
}

#[async_trait]
impl ActivationServer for AppleActivationServer {
    async fn drm_handshake(&self, request: &[u8]) -> Result<ActivationResponse, ActivationError> {
        self.post(&self.drm_url, "application/x-apple-plist", request.to_vec())
            .await
    }

    async fn activate(
        &self,
        fields: &[(&str, Vec<u8>)],
    ) -> Result<ActivationResponse, ActivationError> {
        let fields: Vec<(&str, &[u8])> = fields
            .iter()
            .map(|(name, value)| (*name, value.as_slice()))
            .collect();
        self.post(
            &self.activation_url,
            "application/x-www-form-urlencoded",
            encode_form(&fields).into_bytes(),
        )
        .await
    }
}

/// The states `GetActivationState` can report that this flow understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivationState {
    Activated,
    Unactivated,
}

impl ActivationState {
    /// Type-check the raw `ActivationState` value.
    ///
    /// An unrecognised string is a protocol error, not "assume unactivated":
    /// sending activation requests to a device in some other state is how the
    /// old code turned a clear device answer into a confusing timeout.
    fn from_value(value: &Value) -> Result<Self, ActivationError> {
        match value {
            Value::String(state) if state == "Activated" => Ok(Self::Activated),
            Value::String(state) if state == "Unactivated" => Ok(Self::Unactivated),
            Value::String(state) => Err(ActivationError::Protocol(format!(
                "unsupported activation state: {state}"
            ))),
            _ => Err(ActivationError::Protocol(
                "ActivationState is not a string".into(),
            )),
        }
    }
}

pub async fn ensure_activated(
    device: &dyn ActivationTransport,
    server: &dyn ActivationServer,
) -> Result<bool, ActivationError> {
    let state = ActivationState::from_value(&device.get_value("ActivationState").await?)?;
    if state == ActivationState::Activated {
        return Ok(false);
    }

    // Modern iOS uses the tunnel/session activation flow. A device that
    // cannot create session info needs the older lockdown ActivationInfo
    // path; say that plainly rather than sending a request it cannot read.
    let session_response = device
        .command(activation_command("CreateTunnel1SessionInfoRequest"))
        .await
        .map_err(|e| ActivationError::SessionUnsupported(e.to_string()))?;
    let session_info = response_value(session_response)
        .map_err(|e| ActivationError::SessionUnsupported(e.to_string()))?;
    let session_info = session_info.as_dictionary().ok_or_else(|| {
        ActivationError::Protocol("session info response was not a dictionary".into())
    })?;
    let mut session_request = Vec::new();
    Value::Dictionary(session_info.clone())
        .to_writer_xml(&mut session_request)
        .map_err(|e| ActivationError::Protocol(format!("encode session info: {e}")))?;
    let handshake = server.drm_handshake(&session_request).await?;

    let info_response = device
        .command(activation_command_with_value(
            "CreateTunnel1ActivationInfoRequest",
            Value::Data(handshake.body),
        ))
        .await?;
    let activation_info = match response_value(info_response)? {
        Value::Data(data) => data,
        other => {
            let mut encoded = Vec::new();
            other
                .to_writer_xml(&mut encoded)
                .map_err(|e| ActivationError::Protocol(format!("encode activation-info: {e}")))?;
            encoded
        }
    };

    let response = server
        .activate(&[("activation-info", activation_info.clone())])
        .await?;
    let content_type = response
        .headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if content_type.eq_ignore_ascii_case("application/x-buddyml") {
        return Err(ActivationError::ICloudLocked);
    }
    if !content_type.eq_ignore_ascii_case("text/xml")
        && !content_type.eq_ignore_ascii_case("application/xml")
    {
        return Err(ActivationError::UnexpectedContentType(
            content_type.to_string(),
        ));
    }

    let mut handle = activation_command_with_value(
        "HandleActivationInfoWithSessionRequest",
        Value::Data(response.body),
    );
    handle.insert(
        "ActivationResponseHeaders".into(),
        Value::Dictionary(headers_to_dictionary(&response.headers)),
    );
    ensure_acknowledged(&device.command(handle).await?)?;
    device
        .set_value("ActivationStateAcknowledged", Value::Boolean(true))
        .await?;

    // The daemon acknowledges before ActivationState always flips. Poll
    // briefly so enrollment never opens MCInstall on a still-fresh device.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let state = ActivationState::from_value(&device.get_value("ActivationState").await?)?;
            if state == ActivationState::Activated {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
    .await
    .map_err(|_| ActivationError::Timeout)??;
    Ok(true)
}

fn activation_command(name: &str) -> Dictionary {
    Dictionary::from_iter([(String::from("Command"), Value::String(name.into()))])
}

fn activation_command_with_value(name: &str, value: Value) -> Dictionary {
    let mut request = activation_command(name);
    request.insert(String::from("Value"), value);
    request
}

fn response_value(response: Dictionary) -> Result<Value, ActivationError> {
    ensure_acknowledged(&response)?;
    response
        .get("Value")
        .cloned()
        .ok_or_else(|| ActivationError::Protocol("response missing Value".into()))
}

fn ensure_acknowledged(response: &Dictionary) -> Result<(), ActivationError> {
    if let Some(error) = response.get("Error") {
        return Err(ActivationError::Protocol(format!(
            "mobileactivationd returned an error: {error:?}"
        )));
    }
    Ok(())
}

fn headers_to_dictionary(headers: &HeaderMap) -> Dictionary {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), Value::String(value.to_string())))
        })
        .collect()
}

/// One mobileactivationd request/response on a fresh service socket.
/// The daemon uses the same 4-byte big-endian length + binary-plist framing
/// as lockdownd, but unlike `idevice`'s private helper we must retain error
/// dictionaries so the caller can distinguish "session unsupported" from
/// a transport failure.
pub(crate) async fn exchange_plist(
    mut stream: Box<dyn crate::device::mobile_config::AsyncReadWrite>,
    request: Dictionary,
) -> Result<Dictionary, ActivationError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut body = Vec::new();
    Value::Dictionary(request)
        .to_writer_binary(&mut body)
        .map_err(|e| ActivationError::Protocol(format!("encode activation request: {e}")))?;
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .await
        .map_err(|e| ActivationError::Transport(e.to_string()))?;
    stream
        .write_all(&body)
        .await
        .map_err(|e| ActivationError::Transport(e.to_string()))?;
    stream
        .flush()
        .await
        .map_err(|e| ActivationError::Transport(e.to_string()))?;

    let mut len = [0u8; 4];
    stream
        .read_exact(&mut len)
        .await
        .map_err(|e| ActivationError::Transport(e.to_string()))?;
    let len = u32::from_be_bytes(len) as usize;
    if len > 16 * 1024 * 1024 {
        return Err(ActivationError::Protocol(format!(
            "activation response length {len} exceeds the 16 MiB cap"
        )));
    }
    let mut response = vec![0u8; len];
    stream
        .read_exact(&mut response)
        .await
        .map_err(|e| ActivationError::Transport(e.to_string()))?;
    plist::from_bytes::<Value>(&response)
        .map_err(|e| ActivationError::Protocol(format!("decode activation response: {e}")))?
        .into_dictionary()
        .ok_or_else(|| ActivationError::Protocol("activation response was not a dictionary".into()))
}

/// `application/x-www-form-urlencoded` encoding for binary form values.
/// Python's `requests` encodes bytes with `quote_plus`, so space is `+`
/// and every non-unreserved byte is `%XX`; serializing a `Vec<u8>` as a
/// JSON/plist array would change the activation-info payload.
fn encode_form(fields: &[(&str, &[u8])]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for (index, (name, value)) in fields.iter().enumerate() {
        if index != 0 {
            out.push('&');
        }
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                out.push(byte as char);
            } else {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
        out.push('=');
        for &byte in *value {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                out.push(byte as char);
            } else if byte == b' ' {
                out.push('+');
            } else {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Read one whole HTTP request off `socket` — headers plus the body its
    /// `Content-Length` promises — so a test server can answer without racing
    /// the client's write with a reset.
    fn read_http_request(socket: &mut std::net::TcpStream) -> Vec<u8> {
        use std::io::Read;

        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let read = socket.read(&mut buf).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buf[..read]);
            if let Some(head_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..head_end]);
                let content_length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= head_end + 4 + content_length {
                    break;
                }
            }
        }
        request
    }

    struct FakeDevice {
        values: Mutex<HashMap<String, Value>>,
        commands: Mutex<Vec<Dictionary>>,
        responses: Mutex<std::collections::VecDeque<Dictionary>>,
        writes: Mutex<Vec<(String, Value)>>,
    }

    impl FakeDevice {
        fn new(state: &str) -> Self {
            Self {
                values: Mutex::new(HashMap::from([
                    ("ActivationState".into(), Value::String(state.into())),
                    ("SerialNumber".into(), Value::String("SERIAL".into())),
                ])),
                commands: Mutex::new(Vec::new()),
                responses: Mutex::new(std::collections::VecDeque::new()),
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ActivationTransport for FakeDevice {
        async fn get_value(&self, key: &str) -> Result<Value, ActivationError> {
            self.values
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .ok_or_else(|| ActivationError::Protocol(format!("missing {key}")))
        }

        async fn set_value(&self, key: &str, value: Value) -> Result<(), ActivationError> {
            self.writes
                .lock()
                .unwrap()
                .push((key.into(), value.clone()));
            self.values.lock().unwrap().insert(key.into(), value);
            if key == "ActivationStateAcknowledged" {
                self.values
                    .lock()
                    .unwrap()
                    .insert("ActivationState".into(), Value::String("Activated".into()));
            }
            Ok(())
        }

        async fn command(&self, request: Dictionary) -> Result<Dictionary, ActivationError> {
            self.commands.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ActivationError::Protocol("unexpected command".into()))
        }
    }

    type FormFields = Vec<(String, Vec<u8>)>;

    struct FakeServer {
        calls: AtomicUsize,
        drm_requests: Mutex<Vec<Vec<u8>>>,
        activation_fields: Mutex<Vec<FormFields>>,
        activation_content_type: &'static str,
        activation_body: &'static [u8],
    }

    impl FakeServer {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                drm_requests: Mutex::new(Vec::new()),
                activation_fields: Mutex::new(Vec::new()),
                activation_content_type: "text/xml",
                activation_body: b"<activation/>",
            }
        }

        fn with_activation_response(content_type: &'static str, body: &'static [u8]) -> Self {
            Self {
                activation_content_type: content_type,
                activation_body: body,
                ..Self::new()
            }
        }
    }

    #[async_trait]
    impl ActivationServer for FakeServer {
        async fn drm_handshake(
            &self,
            request: &[u8],
        ) -> Result<ActivationResponse, ActivationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.drm_requests.lock().unwrap().push(request.to_vec());
            Ok(ActivationResponse {
                headers: HeaderMap::new(),
                body: b"drm-response".to_vec(),
            })
        }

        async fn activate(
            &self,
            fields: &[(&str, Vec<u8>)],
        ) -> Result<ActivationResponse, ActivationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.activation_fields.lock().unwrap().push(
                fields
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), value.clone()))
                    .collect(),
            );
            let mut headers = HeaderMap::new();
            headers.insert(
                "content-type",
                self.activation_content_type.parse().unwrap(),
            );
            headers.insert("x-activation-token", "token".parse().unwrap());
            Ok(ActivationResponse {
                headers,
                body: self.activation_body.to_vec(),
            })
        }
    }

    #[tokio::test]
    async fn an_activated_device_is_a_no_op() {
        let device = FakeDevice::new("Activated");
        let server = FakeServer::new();

        assert!(!ensure_activated(&device, &server).await.unwrap());
        assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_device_without_activation_sessions_fails_before_contacting_apple() {
        let device = FakeDevice::new("Unactivated");
        let server = FakeServer::new();

        let error = ensure_activated(&device, &server).await.unwrap_err();
        assert!(matches!(error, ActivationError::SessionUnsupported(_)));
        assert_eq!(server.calls.load(Ordering::SeqCst), 0);
        assert_eq!(device.commands.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_session_error_dictionary_is_reported_as_unsupported() {
        let device = FakeDevice::new("Unactivated");
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Error"),
                Value::String("InvalidService".into()),
            )]));
        let server = FakeServer::new();

        let error = ensure_activated(&device, &server).await.unwrap_err();
        assert!(matches!(error, ActivationError::SessionUnsupported(_)));
        assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_icloud_locked_device_is_not_acknowledged_as_activated() {
        let device = FakeDevice::new("Unactivated");
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Dictionary(Dictionary::from_iter([(
                    String::from("HandshakeRequestMessage"),
                    Value::Data(b"handshake".to_vec()),
                )])),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Data(b"activation-info".to_vec()),
            )]));
        let server = FakeServer::with_activation_response("application/x-buddyml", b"<page/>");

        let error = ensure_activated(&device, &server).await.unwrap_err();
        assert!(matches!(error, ActivationError::ICloudLocked));
        assert!(device.writes.lock().unwrap().is_empty());
        assert_eq!(device.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn activation_form_encoding_matches_requests_byte_encoding() {
        assert_eq!(
            encode_form(&[
                ("activation-info", &[0x00, 0x01, 0x20, 0x2b, 0x25, 0xff]),
                ("AppleSerialNumber", b"SERIAL"),
            ]),
            "activation-info=%00%01+%2B%25%FF&AppleSerialNumber=SERIAL"
        );
    }

    #[tokio::test]
    async fn activation_service_exchanges_length_prefixed_binary_plists() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut device) = tokio::io::duplex(4096);
        let request = activation_command("GetActivationStateRequest");
        let expected = request.clone();
        let server = tokio::spawn(async move {
            let mut len = [0u8; 4];
            device.read_exact(&mut len).await.unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
            device.read_exact(&mut body).await.unwrap();
            let received: Value = plist::from_bytes(&body).unwrap();
            assert_eq!(received.as_dictionary(), Some(&expected));

            let mut response = Vec::new();
            Value::Dictionary(Dictionary::from_iter([(
                String::from("Value"),
                Value::String("Activated".into()),
            )]))
            .to_writer_binary(&mut response)
            .unwrap();
            device
                .write_all(&(response.len() as u32).to_be_bytes())
                .await
                .unwrap();
            device.write_all(&response).await.unwrap();
        });

        let response = exchange_plist(Box::new(client), request).await.unwrap();
        assert_eq!(
            response.get("Value").and_then(Value::as_string),
            Some("Activated")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn apple_activation_server_posts_the_real_form_bytes_and_headers() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/deviceActivation", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            tx.send(read_http_request(&mut socket)).unwrap();
            let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nX-Test: yes\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<activation/>";
            socket.write_all(response).unwrap();
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(false)
            .build()
            .unwrap();
        let server = AppleActivationServer::with_client(client, url.clone(), url);
        let response = server
            .activate(&[("activation-info", vec![0x00, 0xff, b' '])])
            .await
            .unwrap();
        assert_eq!(response.body, b"<activation/>");
        assert_eq!(
            response.headers.get("x-test").and_then(|v| v.to_str().ok()),
            Some("yes")
        );

        let request = String::from_utf8(rx.recv().unwrap()).unwrap();
        assert!(request.starts_with("POST /deviceActivation HTTP/1.1"));
        assert!(request
            .to_ascii_lowercase()
            .contains("content-type: application/x-www-form-urlencoded"));
        assert!(request
            .to_ascii_lowercase()
            .contains("accept: application/xml"));
        assert!(request.contains("iOS Device Activator"));
        assert!(request.ends_with("activation-info=%00%FF+"));
    }

    /// The error body is untrusted remote text. Truncating it by bytes
    /// panicked whenever byte 300 landed inside a multi-byte UTF-8
    /// sequence, turning an activation HTTP error into a process abort.
    #[tokio::test]
    async fn a_multibyte_http_error_body_is_truncated_without_panicking() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/deviceActivation", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            // Consume the whole request (headers + Content-Length body) so
            // the response is not raced by a reset while the client is
            // still writing.
            read_http_request(&mut socket);
            // One ASCII byte then multi-byte chars: byte 300 is inside an
            // "é" (the old `&detail[..300]` panicked here), and there are
            // more than 300 chars so the truncation branch runs.
            let body = format!("x{}", "é".repeat(400));
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        });

        crate::install_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(false)
            .build()
            .unwrap();
        let server = AppleActivationServer::with_client(client, url.clone(), url);
        let error = server
            .activate(&[("activation-info", b"x".to_vec())])
            .await
            .unwrap_err();
        match error {
            ActivationError::HttpStatus(status, detail) => {
                assert_eq!(status, 500);
                assert_eq!(detail.chars().count(), 301, "300 chars plus the ellipsis");
                assert!(detail.ends_with('…'));
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_application_xml_activation_response_is_accepted() {
        let device = FakeDevice::new("Unactivated");
        let session_info = Dictionary::from_iter([(
            String::from("HandshakeRequestMessage"),
            Value::Data(b"handshake".to_vec()),
        )]);
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Dictionary(session_info),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Data(b"activation-info".to_vec()),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::new());
        let server =
            FakeServer::with_activation_response("application/xml", b"<activation/>");

        assert!(ensure_activated(&device, &server).await.unwrap());
        assert_eq!(
            device.writes.lock().unwrap().as_slice(),
            &[("ActivationStateAcknowledged".into(), Value::Boolean(true),)]
        );
    }

    #[tokio::test]
    async fn a_fresh_device_completes_the_session_activation_exchange() {
        let device = FakeDevice::new("Unactivated");
        let session_info = Dictionary::from_iter([(
            String::from("HandshakeRequestMessage"),
            Value::Data(b"handshake".to_vec()),
        )]);
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Dictionary(session_info.clone()),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Data(b"activation-info".to_vec()),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::new());
        let server = FakeServer::new();

        assert!(ensure_activated(&device, &server).await.unwrap());

        let commands = device.commands.lock().unwrap();
        let names: Vec<&str> = commands
            .iter()
            .map(|d| d.get("Command").and_then(Value::as_string).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "CreateTunnel1SessionInfoRequest",
                "CreateTunnel1ActivationInfoRequest",
                "HandleActivationInfoWithSessionRequest",
            ]
        );
        assert_eq!(
            commands[1].get("Value").and_then(Value::as_data),
            Some(b"drm-response".as_slice())
        );
        assert_eq!(
            commands[2].get("Value").and_then(Value::as_data),
            Some(b"<activation/>".as_slice())
        );
        let forwarded = commands[2]
            .get("ActivationResponseHeaders")
            .and_then(Value::as_dictionary)
            .unwrap();
        assert_eq!(
            forwarded.get("content-type").and_then(Value::as_string),
            Some("text/xml")
        );
        assert_eq!(
            forwarded
                .get("x-activation-token")
                .and_then(Value::as_string),
            Some("token")
        );

        let drm: Value = plist::from_bytes(server.drm_requests.lock().unwrap()[0].as_slice())
            .expect("DRM request is a plist");
        assert_eq!(drm.as_dictionary(), Some(&session_info));
        assert!(
            server.drm_requests.lock().unwrap()[0].starts_with(b"<?xml"),
            "drmHandshake must receive an XML plist; binary plist bytes return HTTP 400"
        );

        let fields = server.activation_fields.lock().unwrap();
        let field = |name: &str| {
            fields[0]
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .unwrap()
        };
        assert_eq!(field("activation-info"), b"activation-info");
        assert_eq!(
            fields[0].len(),
            1,
            "session activation sends activation-info only; InStoreActivation/AppleSerialNumber \
             belong to the legacy lockdown flow"
        );
        assert_eq!(
            device.writes.lock().unwrap().as_slice(),
            &[("ActivationStateAcknowledged".into(), Value::Boolean(true),)]
        );
    }

    #[tokio::test]
    async fn a_dictionary_activation_info_is_encoded_as_xml() {
        let device = FakeDevice::new("Unactivated");
        let session_info = Dictionary::from_iter([(
            String::from("HandshakeRequestMessage"),
            Value::Data(b"handshake".to_vec()),
        )]);
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Dictionary(session_info),
            )]));
        // The real daemon returned a dictionary here, not Data.
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::from_iter([(
                String::from("Value"),
                Value::Dictionary(Dictionary::from_iter([(
                    String::from("DeviceCertificate"),
                    Value::Data(b"cert".to_vec()),
                )])),
            )]));
        device
            .responses
            .lock()
            .unwrap()
            .push_back(Dictionary::new());
        let server = FakeServer::new();

        assert!(ensure_activated(&device, &server).await.unwrap());

        let fields = server.activation_fields.lock().unwrap();
        let info = fields[0]
            .iter()
            .find(|(key, _)| key == "activation-info")
            .map(|(_, value)| value.clone())
            .expect("activation-info sent");
        assert!(
            info.starts_with(b"<?xml"),
            "a dictionary activation-info must be serialized as an XML plist"
        );
    }
}
