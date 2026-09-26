//! Minimal usbmuxd client: just enough of the protocol to watch for attached
//! devices (`Listen`) and open a tunnel to a TCP port on one (`Connect`).
//!
//! Every message is a 16-byte little-endian header followed by an XML plist:
//!
//! | offset | field                                       |
//! |--------|---------------------------------------------|
//! | 0      | total length, header included               |
//! | 4      | protocol version (1 = plist)                |
//! | 8      | message type (8 = plist)                    |
//! | 12     | tag, echoed back in the matching reply      |

use anyhow::{anyhow, bail, Context, Result};
use plist::{Dictionary, Value};
use std::fmt;
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const HEADER_LEN: usize = 16;
const PLIST_VERSION: u32 = 1;
const PLIST_MESSAGE_TYPE: u32 = 8;
/// usbmuxd messages are small; anything larger means the stream is out of sync.
const MAX_MESSAGE_LEN: usize = 1024 * 1024;
const PROG_NAME: &str = "minimoon-sync-server";

/// Environment variable libimobiledevice uses to override the usbmuxd address,
/// as `UNIX:/path/to/socket` or `host:port`.
pub const USBMUXD_SOCKET_ADDRESS_ENV: &str = "USBMUXD_SOCKET_ADDRESS";

/// Where the usbmuxd service listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbmuxdAddr {
    /// Unix domain socket (`/var/run/usbmuxd` on macOS and Linux).
    #[cfg(unix)]
    Unix(PathBuf),
    /// TCP socket. Apple Mobile Device Service uses `127.0.0.1:27015` on Windows,
    /// which is not supported yet (see `USB_SUPPORTED`).
    Tcp(SocketAddr),
}

impl UsbmuxdAddr {
    pub const UNIX_SOCKET_PATH: &'static str = "/var/run/usbmuxd";
    pub const TCP_PORT: u16 = 27015;

    /// The platform default, honoring `USBMUXD_SOCKET_ADDRESS` when it is set and valid.
    pub fn platform_default() -> Self {
        std::env::var(USBMUXD_SOCKET_ADDRESS_ENV)
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or_else(Self::builtin_default)
    }

    #[cfg(unix)]
    fn builtin_default() -> Self {
        Self::Unix(PathBuf::from(Self::UNIX_SOCKET_PATH))
    }

    #[cfg(not(unix))]
    fn builtin_default() -> Self {
        Self::Tcp(SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            Self::TCP_PORT,
        )))
    }

    fn parse(value: &str) -> Option<Self> {
        if let Some(path) = value.strip_prefix("UNIX:") {
            #[cfg(unix)]
            return Some(Self::Unix(PathBuf::from(path)));
            #[cfg(not(unix))]
            {
                let _ = path;
                return None;
            }
        }
        value.parse().ok().map(Self::Tcp)
    }

    pub(crate) async fn connect(&self) -> io::Result<MuxStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
            Self::Tcp(addr) => {
                let stream = tokio::net::TcpStream::connect(addr).await?;
                stream.set_nodelay(true)?;
                Ok(Box::new(stream))
            }
        }
    }

    /// A message for the user explaining why usbmuxd could not be reached.
    pub(crate) fn unavailable_reason(&self, error: &io::Error) -> String {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => format!(
                "The iPhone USB service (usbmuxd) is not available at {}: {error}",
                path.display()
            ),
            Self::Tcp(addr) => {
                format!("The iPhone USB service (usbmuxd) is not available at {addr}: {error}")
            }
        }
    }
}

impl fmt::Display for UsbmuxdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "UNIX:{}", path.display()),
            Self::Tcp(addr) => write!(f, "{addr}"),
        }
    }
}

pub(crate) trait MuxIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> MuxIo for T {}

/// A connection to usbmuxd. After a successful `Connect` it carries the tunnel bytes.
pub(crate) type MuxStream = Box<dyn MuxIo>;

/// A device reported by usbmuxd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttachedDevice {
    pub device_id: u64,
    pub serial_number: String,
    /// `"USB"` or `"Network"`.
    pub connection_type: String,
}

impl AttachedDevice {
    pub fn is_usb(&self) -> bool {
        self.connection_type == "USB"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListenEvent {
    Attached(AttachedDevice),
    Detached {
        device_id: u64,
    },
    /// Messages this client does not act on, such as `Paired`.
    Other(String),
}

/// Result codes from usbmuxd `Result` replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultCode {
    Ok,
    BadCommand,
    BadDevice,
    /// Nothing is listening on the device port.
    ConnectionRefused,
    BadVersion,
    Unknown(u64),
}

impl From<u64> for ResultCode {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::Ok,
            1 => Self::BadCommand,
            2 => Self::BadDevice,
            3 => Self::ConnectionRefused,
            6 => Self::BadVersion,
            other => Self::Unknown(other),
        }
    }
}

/// Converts a port to the value usbmuxd expects in `PortNumber`: the port in
/// network byte order, read back as a native integer (what C code gets from `htons`).
pub(crate) fn port_to_network_order(port: u16) -> u16 {
    port.to_be()
}

fn base_request(message_type: &str) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.insert("MessageType".into(), message_type.into());
    dict.insert("ClientVersionString".into(), PROG_NAME.into());
    dict.insert("ProgName".into(), PROG_NAME.into());
    dict
}

pub(crate) fn listen_request() -> Dictionary {
    base_request("Listen")
}

pub(crate) fn connect_request(device_id: u64, port: u16) -> Dictionary {
    let mut dict = base_request("Connect");
    dict.insert("DeviceID".into(), device_id.into());
    dict.insert(
        "PortNumber".into(),
        u64::from(port_to_network_order(port)).into(),
    );
    dict
}

pub(crate) fn encode_message(tag: u32, body: &Dictionary) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    Value::Dictionary(body.clone())
        .to_writer_xml(&mut payload)
        .context("failed to encode usbmuxd plist")?;
    let total = u32::try_from(HEADER_LEN + payload.len()).context("usbmuxd message too large")?;

    let mut message = Vec::with_capacity(HEADER_LEN + payload.len());
    message.extend_from_slice(&total.to_le_bytes());
    message.extend_from_slice(&PLIST_VERSION.to_le_bytes());
    message.extend_from_slice(&PLIST_MESSAGE_TYPE.to_le_bytes());
    message.extend_from_slice(&tag.to_le_bytes());
    message.extend_from_slice(&payload);
    Ok(message)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub length: u32,
    pub version: u32,
    pub message_type: u32,
    pub tag: u32,
}

pub(crate) fn decode_header(bytes: &[u8; HEADER_LEN]) -> Result<Header> {
    let field = |index: usize| {
        u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().expect("4 bytes"))
    };
    let header = Header {
        length: field(0),
        version: field(1),
        message_type: field(2),
        tag: field(3),
    };
    let length = header.length as usize;
    if !(HEADER_LEN..=MAX_MESSAGE_LEN).contains(&length) {
        bail!("invalid usbmuxd message length {length}");
    }
    if header.version != PLIST_VERSION || header.message_type != PLIST_MESSAGE_TYPE {
        bail!(
            "unsupported usbmuxd message (version {}, type {})",
            header.version,
            header.message_type
        );
    }
    Ok(header)
}

pub(crate) fn decode_body(bytes: &[u8]) -> Result<Dictionary> {
    Value::from_reader(io::Cursor::new(bytes))
        .context("failed to decode usbmuxd plist")?
        .into_dictionary()
        .ok_or_else(|| anyhow!("usbmuxd message is not a dictionary"))
}

fn unsigned(dict: &Dictionary, key: &str) -> Option<u64> {
    dict.get(key).and_then(Value::as_unsigned_integer)
}

pub(crate) fn result_code(dict: &Dictionary) -> Result<ResultCode> {
    match dict.get("MessageType").and_then(Value::as_string) {
        Some("Result") => {}
        other => bail!("expected usbmuxd Result, got {other:?}"),
    }
    unsigned(dict, "Number")
        .map(ResultCode::from)
        .ok_or_else(|| anyhow!("usbmuxd Result has no Number"))
}

pub(crate) fn parse_listen_event(dict: &Dictionary) -> Result<ListenEvent> {
    let message_type = dict
        .get("MessageType")
        .and_then(Value::as_string)
        .ok_or_else(|| anyhow!("usbmuxd message has no MessageType"))?;
    match message_type {
        "Attached" => {
            let device_id =
                unsigned(dict, "DeviceID").ok_or_else(|| anyhow!("Attached has no DeviceID"))?;
            let properties = dict
                .get("Properties")
                .and_then(Value::as_dictionary)
                .ok_or_else(|| anyhow!("Attached has no Properties"))?;
            let string = |key: &str| {
                properties
                    .get(key)
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string()
            };
            Ok(ListenEvent::Attached(AttachedDevice {
                device_id,
                serial_number: string("SerialNumber"),
                connection_type: string("ConnectionType"),
            }))
        }
        "Detached" => Ok(ListenEvent::Detached {
            device_id: unsigned(dict, "DeviceID")
                .ok_or_else(|| anyhow!("Detached has no DeviceID"))?,
        }),
        other => Ok(ListenEvent::Other(other.to_string())),
    }
}

pub(crate) async fn write_message<S: AsyncWrite + Unpin>(
    stream: &mut S,
    tag: u32,
    body: &Dictionary,
) -> Result<()> {
    let message = encode_message(tag, body)?;
    stream.write_all(&message).await?;
    stream.flush().await?;
    Ok(())
}

/// Reads exactly one message. It never reads past the message, so after a
/// successful `Connect` the stream is positioned at the first tunnel byte.
pub(crate) async fn read_message<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Dictionary> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).await?;
    let header = decode_header(&header)?;
    let mut body = vec![0u8; header.length as usize - HEADER_LEN];
    stream.read_exact(&mut body).await?;
    decode_body(&body)
}

/// Errors from [`connect_to_device`] that the pool treats differently.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// usbmuxd itself could not be reached.
    Usbmuxd(io::Error),
    /// usbmuxd answered but the device refused, typically because the app is not listening.
    Refused(ResultCode),
    Protocol(anyhow::Error),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usbmuxd(error) => write!(f, "cannot reach usbmuxd: {error}"),
            Self::Refused(code) => write!(f, "usbmuxd refused connection: {code:?}"),
            Self::Protocol(error) => write!(f, "usbmuxd protocol error: {error:#}"),
        }
    }
}

/// How long usbmuxd gets to accept a connection and answer a request. It
/// normally answers in milliseconds; a wedged usbmuxd would otherwise pin the
/// caller forever.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// Opens a new usbmuxd connection and turns it into a tunnel to `port` on the device.
pub(crate) async fn connect_to_device(
    addr: &UsbmuxdAddr,
    device_id: u64,
    port: u16,
) -> Result<MuxStream, ConnectError> {
    handshake(addr, &connect_request(device_id, port)).await
}

/// Opens a usbmuxd connection in listen mode. usbmuxd first replays an
/// `Attached` event for every device that is already connected.
pub(crate) async fn listen(addr: &UsbmuxdAddr) -> Result<MuxStream, ConnectError> {
    handshake(addr, &listen_request()).await
}

/// Connects to usbmuxd, sends `request`, and returns the stream if the reply is `Ok`.
async fn handshake(addr: &UsbmuxdAddr, request: &Dictionary) -> Result<MuxStream, ConnectError> {
    const TAG: u32 = 1;
    let exchange = async {
        let mut stream = addr.connect().await.map_err(ConnectError::Usbmuxd)?;
        write_message(&mut stream, TAG, request)
            .await
            .map_err(ConnectError::Protocol)?;
        let reply = read_message(&mut stream)
            .await
            .map_err(ConnectError::Protocol)?;
        match result_code(&reply).map_err(ConnectError::Protocol)? {
            ResultCode::Ok => Ok(stream),
            code => Err(ConnectError::Refused(code)),
        }
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| {
            Err(ConnectError::Protocol(anyhow!(
                "usbmuxd did not answer within {HANDSHAKE_TIMEOUT:?}"
            )))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn sample_dict(message_type: &str) -> Dictionary {
        let mut dict = Dictionary::new();
        dict.insert("MessageType".into(), message_type.into());
        dict
    }

    #[test]
    fn port_is_sent_in_network_byte_order() {
        // 41325 = 0xA16D; usbmuxd expects the bytes swapped on little-endian hosts.
        assert_eq!(port_to_network_order(41325).to_ne_bytes(), [0xA1, 0x6D]);
        if cfg!(target_endian = "little") {
            assert_eq!(port_to_network_order(41325), 0x6DA1);
        }
    }

    #[test]
    fn connect_request_contains_device_and_swapped_port() {
        let request = connect_request(42, 41325);
        assert_eq!(
            request.get("MessageType").and_then(Value::as_string),
            Some("Connect")
        );
        assert_eq!(unsigned(&request, "DeviceID"), Some(42));
        assert_eq!(
            unsigned(&request, "PortNumber"),
            Some(u64::from(41325u16.to_be()))
        );
        assert_eq!(
            request.get("ProgName").and_then(Value::as_string),
            Some(PROG_NAME)
        );
    }

    #[test]
    fn encodes_header_little_endian() {
        let message = encode_message(7, &listen_request()).unwrap();
        let header = decode_header(message[..HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!(header.length as usize, message.len());
        assert_eq!(&message[0..4], &(message.len() as u32).to_le_bytes());
        assert_eq!(&message[4..8], &[1, 0, 0, 0]);
        assert_eq!(&message[8..12], &[8, 0, 0, 0]);
        assert_eq!(&message[12..16], &[7, 0, 0, 0]);
        let body = std::str::from_utf8(&message[HEADER_LEN..]).unwrap();
        assert!(body.starts_with("<?xml"));
        assert!(body.contains("<string>Listen</string>"));
    }

    #[test]
    fn round_trips_messages() {
        let request = connect_request(3, 41325);
        let message = encode_message(9, &request).unwrap();
        let header = decode_header(message[..HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!(header.tag, 9);
        assert_eq!(decode_body(&message[HEADER_LEN..]).unwrap(), request);
    }

    #[test]
    fn rejects_bad_headers() {
        let mut short = [0u8; HEADER_LEN];
        short[0..4].copy_from_slice(&8u32.to_le_bytes());
        short[4..8].copy_from_slice(&1u32.to_le_bytes());
        short[8..12].copy_from_slice(&8u32.to_le_bytes());
        assert!(decode_header(&short).is_err(), "length below header size");

        let mut huge = short;
        huge[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_header(&huge).is_err(), "length above limit");

        let mut binary = short;
        binary[0..4].copy_from_slice(&32u32.to_le_bytes());
        binary[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert!(decode_header(&binary).is_err(), "legacy binary protocol");
    }

    #[test]
    fn decodes_result_codes() {
        let mut reply = sample_dict("Result");
        reply.insert("Number".into(), 0u64.into());
        assert_eq!(result_code(&reply).unwrap(), ResultCode::Ok);
        reply.insert("Number".into(), 3u64.into());
        assert_eq!(result_code(&reply).unwrap(), ResultCode::ConnectionRefused);
        reply.insert("Number".into(), 99u64.into());
        assert_eq!(result_code(&reply).unwrap(), ResultCode::Unknown(99));
        assert!(result_code(&sample_dict("Attached")).is_err());
    }

    #[test]
    fn decodes_attached_and_detached_events() {
        // Shape of a real usbmuxd Attached message, in the XML usbmuxd sends.
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>DeviceID</key>
	<integer>5</integer>
	<key>MessageType</key>
	<string>Attached</string>
	<key>Properties</key>
	<dict>
		<key>ConnectionSpeed</key>
		<integer>480000000</integer>
		<key>ConnectionType</key>
		<string>USB</string>
		<key>DeviceID</key>
		<integer>5</integer>
		<key>LocationID</key>
		<integer>0</integer>
		<key>ProductID</key>
		<integer>4776</integer>
		<key>SerialNumber</key>
		<string>00008110-000A1B2C3D4E5F60</string>
	</dict>
</dict>
</plist>"#;
        let event = parse_listen_event(&decode_body(xml).unwrap()).unwrap();
        assert_eq!(
            event,
            ListenEvent::Attached(AttachedDevice {
                device_id: 5,
                serial_number: "00008110-000A1B2C3D4E5F60".into(),
                connection_type: "USB".into(),
            })
        );

        let mut detached = sample_dict("Detached");
        detached.insert("DeviceID".into(), 5u64.into());
        assert_eq!(
            parse_listen_event(&detached).unwrap(),
            ListenEvent::Detached { device_id: 5 }
        );

        assert_eq!(
            parse_listen_event(&sample_dict("Paired")).unwrap(),
            ListenEvent::Other("Paired".into())
        );
        assert!(parse_listen_event(&sample_dict("Attached")).is_err());
    }

    #[tokio::test]
    async fn read_message_stops_at_message_boundary() {
        let mut reply = sample_dict("Result");
        reply.insert("Number".into(), 0u64.into());
        let mut bytes = encode_message(1, &reply).unwrap();
        bytes.extend_from_slice(b"GET /files HTTP/1.1\r\n");

        let mut reader = io::Cursor::new(bytes);
        let decoded = read_message(&mut reader).await.unwrap();
        assert_eq!(result_code(&decoded).unwrap(), ResultCode::Ok);
        let mut rest = String::new();
        reader.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "GET /files HTTP/1.1\r\n");
    }

    #[test]
    fn parses_address_overrides() {
        assert_eq!(
            UsbmuxdAddr::parse("127.0.0.1:27015"),
            Some(UsbmuxdAddr::Tcp(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                27015
            ))))
        );
        #[cfg(unix)]
        assert_eq!(
            UsbmuxdAddr::parse("UNIX:/tmp/usbmuxd"),
            Some(UsbmuxdAddr::Unix(PathBuf::from("/tmp/usbmuxd")))
        );
        assert_eq!(UsbmuxdAddr::parse("nonsense"), None);
    }
}
