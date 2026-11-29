use crate::{
    accept_handshake, begin_client_handshake, crypt_frame, decrypt_frame, random_nonce_prefix,
    unique_destination, Header, PayloadKind, ProtocolError, CHUNK_BYTES, DISCOVERY_PORT,
    DISCOVERY_QUERY, DISCOVERY_RESPONSE_PREFIX, GCM_TAG_BYTES, MAGIC, MAX_NAME_BYTES,
    MAX_TEXT_BYTES,
};
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};

pub type NetworkResult<T> = Result<T, NetworkError>;
const MAX_RECEIVED_TRANSFER_NONCES: usize = 4_096;
const MAX_RECEIVED_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Default)]
struct ReplayCache {
    recent: HashSet<[u8; 8]>,
    order: VecDeque<[u8; 8]>,
}

impl ReplayCache {
    fn insert_if_new(&mut self, nonce: [u8; 8]) -> bool {
        if !self.recent.insert(nonce) {
            return false;
        }
        self.order.push_back(nonce);
        if self.order.len() > MAX_RECEIVED_TRANSFER_NONCES {
            if let Some(expired) = self.order.pop_front() {
                self.recent.remove(&expired);
            }
        }
        true
    }
}

fn transfer_replay_cache() -> &'static Mutex<ReplayCache> {
    static CACHE: OnceLock<Mutex<ReplayCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ReplayCache::default()))
}

#[derive(Debug)]
pub enum NetworkError {
    Io(io::Error),
    Protocol(ProtocolError),
    InvalidUtf8(std::string::FromUtf8Error),
    InvalidInput(String),
    Unauthorized,
    Rejected,
}

impl fmt::Display for NetworkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Protocol(error) => write!(formatter, "protocol error: {error}"),
            Self::InvalidUtf8(_) => write!(formatter, "received text is not valid UTF-8"),
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::Unauthorized => formatter.write_str("this device has not been paired"),
            Self::Rejected => formatter.write_str("receiver rejected the transfer"),
        }
    }
}

impl std::error::Error for NetworkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Protocol(error) => Some(error),
            Self::InvalidUtf8(error) => Some(error),
            Self::InvalidInput(_) | Self::Rejected | Self::Unauthorized => None,
        }
    }
}

impl From<io::Error> for NetworkError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProtocolError> for NetworkError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl From<std::string::FromUtf8Error> for NetworkError {
    fn from(error: std::string::FromUtf8Error) -> Self {
        Self::InvalidUtf8(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub name: String,
    pub address: IpAddr,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceivedPayload {
    Text {
        text: String,
        peer: IpAddr,
    },
    File {
        path: PathBuf,
        size: u64,
        peer: IpAddr,
    },
}

pub fn send_text<F>(
    host: &str,
    port: u16,
    pairing_token: &str,
    text: &str,
    progress: F,
) -> NetworkResult<()>
where
    F: FnMut(u64, u64),
{
    if text.len() as u64 > MAX_TEXT_BYTES {
        return Err(NetworkError::InvalidInput(format!(
            "text is larger than the {MAX_TEXT_BYTES} byte limit"
        )));
    }

    let header = Header {
        kind: PayloadKind::Text,
        name: "message.txt".to_owned(),
        payload_len: text.len() as u64,
        pairing_token: pairing_token.to_owned(),
    };
    send_payload(host, port, &header, &mut text.as_bytes(), progress)
}

pub fn send_file<F>(
    host: &str,
    port: u16,
    pairing_token: &str,
    path: &Path,
    progress: F,
) -> NetworkResult<u64>
where
    F: FnMut(u64, u64),
{
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(NetworkError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_RECEIVED_FILE_BYTES {
        return Err(NetworkError::InvalidInput(format!(
            "file is larger than the {MAX_RECEIVED_FILE_BYTES} byte limit"
        )));
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| NetworkError::InvalidInput("file name must be valid UTF-8".to_owned()))?
        .to_owned();
    let header = Header {
        kind: PayloadKind::File,
        name,
        payload_len: metadata.len(),
        pairing_token: pairing_token.to_owned(),
    };
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    send_payload(host, port, &header, &mut reader, progress)?;
    Ok(metadata.len())
}

pub fn send_payload<R, F>(
    host: &str,
    port: u16,
    header: &Header,
    reader: &mut R,
    progress: F,
) -> NetworkResult<()>
where
    R: Read,
    F: FnMut(u64, u64),
{
    let mut stream = connect(host, port)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let handshake = begin_client_handshake();
    stream.write_all(MAGIC)?;
    stream.write_all(handshake.public_key())?;
    stream.flush()?;
    let mut server_public = [0_u8; 32];
    let mut server_mac = [0_u8; 32];
    stream.read_exact(&mut server_public)?;
    stream.read_exact(&mut server_mac)?;
    let key = handshake.finish(&header.pairing_token, server_public, &server_mac)?;
    let prefix = random_nonce_prefix();
    let metadata = encode_metadata(header)?;
    let encrypted_metadata = crypt_frame(&key, &prefix, 0, &metadata)?;
    stream.write_all(&prefix)?;
    write_frame(&mut stream, &encrypted_metadata)?;
    copy_encrypted_with_progress(
        reader,
        &mut stream,
        &key,
        &prefix,
        header.payload_len,
        progress,
    )?;
    stream.flush()?;
    stream.shutdown(Shutdown::Write)?;

    let ack_counter = chunk_count(header.payload_len)? + 1;
    let acknowledgment = read_frame(&mut stream, GCM_TAG_BYTES + 2)?;
    let acknowledgment = decrypt_frame(&key, &prefix, ack_counter, &acknowledgment)?;
    if acknowledgment.as_slice() != b"OK" {
        return Err(NetworkError::Rejected);
    }
    Ok(())
}

pub fn receive_one<S, P>(
    mut stream: TcpStream,
    output: &Path,
    expected_pairing_token: &str,
    mut started: S,
    progress: P,
) -> NetworkResult<ReceivedPayload>
where
    S: FnMut(&Header),
    P: FnMut(u64, u64),
{
    // A peer must authenticate promptly; the longer timeout starts only afterwards.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let peer = stream.peer_addr()?.ip();
    let mut magic = [0_u8; 8];
    stream.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(ProtocolError::InvalidMagic.into());
    }
    let mut client_public = [0_u8; 32];
    stream.read_exact(&mut client_public)?;
    let (server_public, server_mac, key) = accept_handshake(expected_pairing_token, client_public)
        .map_err(|_| NetworkError::Unauthorized)?;
    stream.write_all(&server_public)?;
    stream.write_all(&server_mac)?;
    stream.flush()?;
    let mut prefix = [0_u8; 8];
    stream.read_exact(&mut prefix)?;
    let metadata = read_frame(&mut stream, MAX_NAME_BYTES + 11 + GCM_TAG_BYTES)?;
    let metadata =
        decrypt_frame(&key, &prefix, 0, &metadata).map_err(|_| NetworkError::Unauthorized)?;
    let header = decode_metadata(&metadata)?;
    if !transfer_replay_cache()
        .lock()
        .is_ok_and(|mut cache| cache.insert_if_new(prefix))
    {
        return Err(NetworkError::Rejected);
    }
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    started(&header);

    let result = match header.kind {
        PayloadKind::Text => receive_text(&mut stream, peer, &header, &key, &prefix, progress),
        PayloadKind::File => {
            receive_file(&mut stream, output, peer, &header, &key, &prefix, progress)
        }
    };

    match result {
        Ok(payload) => {
            let ack = crypt_frame(&key, &prefix, chunk_count(header.payload_len)? + 1, b"OK")?;
            write_frame(&mut stream, &ack)?;
            stream.flush()?;
            Ok(payload)
        }
        Err(error) => Err(error),
    }
}

fn receive_text<F>(
    stream: &mut TcpStream,
    peer: IpAddr,
    header: &Header,
    key: &[u8; 32],
    prefix: &[u8; 8],
    progress: F,
) -> NetworkResult<ReceivedPayload>
where
    F: FnMut(u64, u64),
{
    if header.payload_len > MAX_TEXT_BYTES {
        return Err(NetworkError::InvalidInput(format!(
            "text payload is too large: {} bytes",
            header.payload_len
        )));
    }
    let mut bytes = Vec::with_capacity(header.payload_len as usize);
    copy_decrypted_with_progress(
        stream,
        &mut bytes,
        key,
        prefix,
        header.payload_len,
        progress,
    )?;
    Ok(ReceivedPayload::Text {
        text: String::from_utf8(bytes)?,
        peer,
    })
}

fn receive_file<F>(
    stream: &mut TcpStream,
    output: &Path,
    peer: IpAddr,
    header: &Header,
    key: &[u8; 32],
    prefix: &[u8; 8],
    progress: F,
) -> NetworkResult<ReceivedPayload>
where
    F: FnMut(u64, u64),
{
    if header.payload_len > MAX_RECEIVED_FILE_BYTES {
        return Err(NetworkError::InvalidInput(format!(
            "file payload exceeds the {MAX_RECEIVED_FILE_BYTES} byte limit"
        )));
    }
    fs::create_dir_all(output)?;
    let (file, temporary) = create_partial_file(output)?;
    let receive_result = (|| -> NetworkResult<PathBuf> {
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        copy_decrypted_with_progress(
            stream,
            &mut writer,
            key,
            prefix,
            header.payload_len,
            progress,
        )?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);

        loop {
            let destination = unique_destination(output, &header.name)?;
            match fs::hard_link(&temporary, &destination) {
                Ok(()) => return Ok(destination),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
    })();

    let _ = fs::remove_file(&temporary);
    let destination = receive_result?;
    Ok(ReceivedPayload::File {
        path: destination,
        size: header.payload_len,
        peer,
    })
}

fn create_partial_file(output: &Path) -> io::Result<(File, PathBuf)> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = output.join(format!(".lankuu-{}-{id}.part", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

pub fn discover_devices(timeout: Duration) -> NetworkResult<Vec<DiscoveredDevice>> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.send_to(DISCOVERY_QUERY, ("255.255.255.255", DISCOVERY_PORT))?;

    let deadline = Instant::now() + timeout;
    let mut seen = HashSet::new();
    let mut devices = Vec::new();
    let mut buffer = [0_u8; 512];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buffer) {
            Ok((length, source)) => {
                let response = String::from_utf8_lossy(&buffer[..length]);
                if let Some((name, port)) = parse_discovery_response(&response) {
                    let key = (source.ip(), port);
                    if seen.insert(key) {
                        devices.push(DiscoveredDevice {
                            name: name.to_owned(),
                            address: source.ip(),
                            port,
                        });
                    }
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    devices.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
    Ok(devices)
}

pub fn spawn_discovery_responder(
    device_name: String,
    transfer_port: u16,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let socket = match UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("LanKuu discovery is unavailable: {error}");
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_millis(300)));
        let safe_name = device_name.replace('|', "_");
        let response = format!("{DISCOVERY_RESPONSE_PREFIX}|{safe_name}|{transfer_port}");
        let mut buffer = [0_u8; 128];

        while !stop.load(Ordering::Relaxed) {
            match socket.recv_from(&mut buffer) {
                Ok((length, source)) if &buffer[..length] == DISCOVERY_QUERY => {
                    let _ = socket.send_to(response.as_bytes(), source);
                }
                Ok(_) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::TimedOut => {}
                Err(error) => {
                    eprintln!("LanKuu discovery responder stopped: {error}");
                    break;
                }
            }
        }
    })
}

pub fn parse_discovery_response(response: &str) -> Option<(&str, u16)> {
    let mut fields = response.split('|');
    if fields.next()? != DISCOVERY_RESPONSE_PREFIX {
        return None;
    }
    let name = fields.next()?;
    let port = fields.next()?.parse().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((name, port))
}

fn connect(host: &str, port: u16) -> NetworkResult<TcpStream> {
    let addresses = (host, port).to_socket_addrs()?;
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(8)) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(NetworkError::Io(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "host did not resolve")
    })))
}

fn encode_metadata(header: &Header) -> NetworkResult<Vec<u8>> {
    let name = header.name.as_bytes();
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(NetworkError::Protocol(ProtocolError::InvalidNameLength(
            name.len(),
        )));
    }
    let mut result = Vec::with_capacity(11 + name.len());
    result.push(header.kind as u8);
    result.extend_from_slice(&(name.len() as u16).to_be_bytes());
    result.extend_from_slice(&header.payload_len.to_be_bytes());
    result.extend_from_slice(name);
    Ok(result)
}

fn decode_metadata(bytes: &[u8]) -> NetworkResult<Header> {
    if bytes.len() < 11 {
        return Err(NetworkError::InvalidInput(
            "invalid encrypted metadata".to_owned(),
        ));
    }
    let kind = PayloadKind::try_from(bytes[0])?;
    let name_len = u16::from_be_bytes([bytes[1], bytes[2]]) as usize;
    if name_len == 0 || name_len > MAX_NAME_BYTES || bytes.len() != 11 + name_len {
        return Err(NetworkError::Protocol(ProtocolError::InvalidNameLength(
            name_len,
        )));
    }
    let payload_len = u64::from_be_bytes(bytes[3..11].try_into().unwrap());
    let name = String::from_utf8(bytes[11..].to_vec()).map_err(|_| ProtocolError::InvalidUtf8)?;
    Ok(Header {
        kind,
        name,
        payload_len,
        pairing_token: String::new(),
    })
}

fn write_frame(stream: &mut TcpStream, frame: &[u8]) -> io::Result<()> {
    let length = u32::try_from(frame.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "encrypted frame too large"))?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(frame)
}

fn read_frame(stream: &mut TcpStream, maximum: usize) -> NetworkResult<Vec<u8>> {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length < GCM_TAG_BYTES || length > maximum {
        return Err(NetworkError::Protocol(ProtocolError::InvalidFrameLength(
            length,
        )));
    }
    let mut frame = vec![0_u8; length];
    stream.read_exact(&mut frame)?;
    Ok(frame)
}

fn chunk_count(size: u64) -> NetworkResult<u32> {
    let count = size.div_ceil(CHUNK_BYTES as u64);
    u32::try_from(count).map_err(|_| NetworkError::InvalidInput("payload is too large".to_owned()))
}

fn copy_encrypted_with_progress<R, F>(
    reader: &mut R,
    stream: &mut TcpStream,
    key: &[u8; 32],
    prefix: &[u8; 8],
    expected: u64,
    mut progress: F,
) -> NetworkResult<u64>
where
    R: Read,
    F: FnMut(u64, u64),
{
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    let mut copied = 0_u64;
    progress(0, expected);
    for counter in 1..=chunk_count(expected)? {
        let wanted = (expected - copied).min(CHUNK_BYTES as u64) as usize;
        reader.read_exact(&mut buffer[..wanted])?;
        let encrypted = crypt_frame(key, prefix, counter, &buffer[..wanted])?;
        write_frame(stream, &encrypted)?;
        copied += wanted as u64;
        progress(copied, expected);
    }
    Ok(copied)
}

fn copy_decrypted_with_progress<W, F>(
    stream: &mut TcpStream,
    writer: &mut W,
    key: &[u8; 32],
    prefix: &[u8; 8],
    expected: u64,
    mut progress: F,
) -> NetworkResult<u64>
where
    W: Write,
    F: FnMut(u64, u64),
{
    let mut copied = 0_u64;
    progress(0, expected);
    for counter in 1..=chunk_count(expected)? {
        let wanted = (expected - copied).min(CHUNK_BYTES as u64) as usize;
        let encrypted = read_frame(stream, wanted + GCM_TAG_BYTES)?;
        if encrypted.len() != wanted + GCM_TAG_BYTES {
            return Err(NetworkError::Protocol(ProtocolError::InvalidFrameLength(
                encrypted.len(),
            )));
        }
        let plaintext = decrypt_frame(key, prefix, counter, &encrypted)?;
        if plaintext.len() != wanted {
            return Err(NetworkError::Protocol(ProtocolError::InvalidFrameLength(
                plaintext.len(),
            )));
        }
        writer.write_all(&plaintext)?;
        copied += wanted as u64;
        progress(copied, expected);
    }
    Ok(copied)
}

#[cfg(test)]
fn copy_exact_with_progress<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    expected: u64,
    mut progress: F,
) -> io::Result<u64>
where
    R: Read,
    W: Write,
    F: FnMut(u64, u64),
{
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut copied = 0_u64;
    progress(0, expected);
    while copied < expected {
        let remaining = expected - copied;
        let request = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let read = reader.read(&mut buffer[..request])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("expected {expected} bytes but received {copied}"),
            ));
        }
        writer.write_all(&buffer[..read])?;
        copied += read as u64;
        progress(copied, expected);
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn discovery_response_parses_valid_input() {
        assert_eq!(
            parse_discovery_response("LANKUU_HERE_V1|Ubuntu Laptop|45454"),
            Some(("Ubuntu Laptop", 45_454))
        );
        assert_eq!(parse_discovery_response("wrong|device|45454"), None);
    }

    #[test]
    fn progress_copy_reports_start_and_completion() {
        let mut source = Cursor::new(b"hello");
        let mut output = Vec::new();
        let mut events = Vec::new();
        copy_exact_with_progress(&mut source, &mut output, 5, |sent, total| {
            events.push((sent, total));
        })
        .unwrap();
        assert_eq!(output, b"hello");
        assert_eq!(events.first(), Some(&(0, 5)));
        assert_eq!(events.last(), Some(&(5, 5)));
    }

    #[test]
    fn receiver_accepts_an_ordered_multi_file_batch() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("lankuu-batch-{}-{unique}", std::process::id()));
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&output).unwrap();
        let first = source.join("first.txt");
        let second = source.join("second.bin");
        fs::write(&first, b"first payload").unwrap();
        fs::write(&second, [1_u8, 2, 3, 4, 5]).unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let receiver_output = output.clone();
        let receiver = thread::spawn(move || {
            let mut received = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                received.push(
                    receive_one(
                        stream,
                        &receiver_output,
                        "test-pairing-token",
                        |_| {},
                        |_, _| {},
                    )
                    .unwrap(),
                );
            }
            received
        });

        send_file(
            &address.ip().to_string(),
            address.port(),
            "test-pairing-token",
            &first,
            |_, _| {},
        )
        .unwrap();
        send_file(
            &address.ip().to_string(),
            address.port(),
            "test-pairing-token",
            &second,
            |_, _| {},
        )
        .unwrap();
        let received = receiver.join().unwrap();

        assert_eq!(received.len(), 2);
        assert_eq!(
            fs::read(output.join("first.txt")).unwrap(),
            b"first payload"
        );
        assert_eq!(
            fs::read(output.join("second.bin")).unwrap(),
            [1_u8, 2, 3, 4, 5]
        );
        fs::remove_dir_all(root).unwrap();
    }
}
