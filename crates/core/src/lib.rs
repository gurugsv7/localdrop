//! LocalDrop v1: bounded Noise sessions and streamed, atomic transfer batches.
use anyhow::{ensure, Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};

pub const PORT: u16 = 45871;
pub const DISCOVERY_PORT: u16 = 45872;
pub const CHUNK: usize = 48 * 1024;
pub const MAX_ITEMS: usize = 128;
pub const MAX_TEXT: usize = 32 * 1024;
pub const MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
pub struct Pairing {
    pub version: u8,
    pub id: String,
    pub secret: String,
    pub host: String,
    pub port: u16,
}
impl Pairing {
    pub fn new(host: String) -> Self {
        let mut key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key);
        Self {
            version: 1,
            id: hex::encode(&Sha256::digest(key)[..16]),
            secret: hex::encode(key),
            host,
            port: PORT,
        }
    }
    pub fn key(&self) -> Result<[u8; 32]> {
        ensure!(self.version == 1 && self.port != 0, "Unsupported pairing");
        let bytes = hex::decode(&self.secret)?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid pairing key"))?;
        ensure!(
            self.id == hex::encode(&Sha256::digest(key)[..16]),
            "Invalid pairing identity"
        );
        Ok(key)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub text: Option<String>,
    pub items: Vec<Item>,
}
impl Manifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.id.len() == 32 && self.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid transfer ID"
        );
        ensure!(self.items.len() <= MAX_ITEMS, "Too many files");
        ensure!(
            self.text.as_ref().map_or(0, |s| s.len()) <= MAX_TEXT,
            "Text too large"
        );
        ensure!(
            self.text.is_some() || !self.items.is_empty(),
            "Empty transfer"
        );
        let mut total = 0u64;
        for i in &self.items {
            ensure!(
                !i.name.is_empty()
                    && i.name.len() <= 240
                    && !i.name.contains(['/', '\\', ':', '\0'])
                    && i.name != "."
                    && i.name != "..",
                "Unsafe filename"
            );
            ensure!(
                i.mime.len() <= 128 && i.sha256.len() == 64 && hex::decode(&i.sha256).is_ok(),
                "Invalid metadata"
            );
            total = total.checked_add(i.size).context("Size overflow")?;
        }
        ensure!(total <= MAX_BYTES, "Transfer exceeds 8 GiB");
        Ok(())
    }
}
pub fn transfer_id() -> String {
    let mut b = [0; 16];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

pub struct Session {
    socket: TcpStream,
    noise: snow::TransportState,
}
async fn raw_write(socket: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= 65535, "Frame too large");
    tokio::time::timeout(TIMEOUT, async {
        socket.write_u32(bytes.len() as u32).await?;
        socket.write_all(bytes).await
    })
    .await??;
    Ok(())
}
async fn raw_read(socket: &mut TcpStream) -> Result<Vec<u8>> {
    tokio::time::timeout(TIMEOUT, async {
        let len = socket.read_u32().await? as usize;
        ensure!((16..=65535).contains(&len), "Invalid frame length");
        let mut b = vec![0; len];
        socket.read_exact(&mut b).await?;
        Ok(b)
    })
    .await?
}
impl Session {
    pub async fn connect(socket: TcpStream, key: &[u8; 32], initiator: bool) -> Result<Self> {
        let mut socket = socket;
        socket.set_nodelay(true)?;
        let builder =
            snow::Builder::new("Noise_NNpsk0_25519_ChaChaPoly_SHA256".parse()?).psk(0, key)?;
        let mut handshake = if initiator {
            builder.build_initiator()?
        } else {
            builder.build_responder()?
        };
        let mut buf = [0u8; 65535];
        if initiator {
            let n = handshake.write_message(b"localdrop/1", &mut buf)?;
            raw_write(&mut socket, &buf[..n]).await?;
            let incoming = raw_read(&mut socket).await?;
            let n = handshake.read_message(&incoming, &mut buf)?;
            ensure!(&buf[..n] == b"localdrop/1", "Wrong protocol");
        } else {
            let incoming = raw_read(&mut socket).await?;
            let n = handshake.read_message(&incoming, &mut buf)?;
            ensure!(&buf[..n] == b"localdrop/1", "Wrong protocol");
            let n = handshake.write_message(b"localdrop/1", &mut buf)?;
            raw_write(&mut socket, &buf[..n]).await?;
        }
        Ok(Self {
            socket,
            noise: handshake.into_transport_mode()?,
        })
    }
    pub async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= 65519, "Payload too large");
        let mut encrypted = vec![0; bytes.len() + 16];
        let n = self.noise.write_message(bytes, &mut encrypted)?;
        raw_write(&mut self.socket, &encrypted[..n]).await
    }
    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        let encrypted = raw_read(&mut self.socket).await?;
        let mut plain = vec![0; encrypted.len()];
        let n = self.noise.read_message(&encrypted, &mut plain)?;
        plain.truncate(n);
        Ok(plain)
    }
}
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        IpAddr::V6(v) => {
            v.is_loopback()
                || (v.segments()[0] & 0xfe00 == 0xfc00)
                || (v.segments()[0] & 0xffc0 == 0xfe80)
        }
    }
}
/// IPv4 broadcast targets for discovery: the limited broadcast plus the directed
/// broadcast of every up, non-loopback IPv4 interface. Directed broadcasts matter
/// when the default route is not the LAN, e.g. a phone sharing its hotspot while
/// using mobile data, where 255.255.255.255 leaves via the cellular interface.
pub fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST];
    for (ip, mask) in ipv4_interfaces() {
        if ip.is_loopback() || !is_local(IpAddr::V4(ip)) || mask == Ipv4Addr::BROADCAST {
            continue;
        }
        let b = Ipv4Addr::from(u32::from(ip) | !u32::from(mask));
        if !targets.contains(&b) {
            targets.push(b);
        }
    }
    targets
}
#[cfg(unix)]
fn ipv4_interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list that we only read and then free.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            let up = ifa.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
            if !up || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
                continue;
            }
            if (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let addr = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let mask = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
            out.push((
                Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
                Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr)),
            ));
        }
        libc::freeifaddrs(head);
    }
    out
}
#[cfg(not(unix))]
fn ipv4_interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    Vec::new()
}
/// Finds the paired laptop on whichever local network both devices share now:
/// any Wi-Fi, or a hotspot in either direction. Pairing is bound to the key, not
/// to the network or address that was current when the QR code was scanned.
pub async fn discover(pair: &Pairing) -> Result<SocketAddr> {
    pair.key()?;
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    let query = format!("localdrop/1 {}", pair.id);
    let mut buf = [0; 128];
    // Round 1 broadcasts. Round 2 repeats them and also asks every address on each
    // local subnet directly, for routers that drop broadcasts between clients and
    // for power-saving radios that miss them. A laptop whose DHCP address changed
    // since pairing is still found that way.
    for round in 0..2u64 {
        let mut targets = broadcast_targets();
        if round == 1 {
            targets.extend(subnet_hosts());
        }
        for t in &targets {
            // One unreachable interface or host must not stop the others.
            let _ = socket.send_to(query.as_bytes(), (*t, DISCOVERY_PORT)).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600 + 900 * round);
        while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
        {
            // Windows reports bounced datagrams as receive errors; keep listening.
            let Ok((n, from)) = received else { continue };
            if is_local(from.ip()) && &buf[..n] == query.as_bytes() {
                return Ok(SocketAddr::new(from.ip(), pair.port));
            }
        }
    }
    // Last resort: the address recorded at pairing time.
    if let Ok(ip) = pair.host.parse::<IpAddr>() {
        if is_local(ip) {
            return Ok(SocketAddr::new(ip, pair.port));
        }
    }
    anyhow::bail!("Laptop not found. Connect both devices to the same Wi-Fi or hotspot")
}
/// Every host address on each local IPv4 subnet of /22 or smaller, excluding our own.
pub fn subnet_hosts() -> Vec<Ipv4Addr> {
    let mut hosts = Vec::new();
    for (ip, mask) in ipv4_interfaces() {
        let m = u32::from(mask);
        if ip.is_loopback()
            || !is_local(IpAddr::V4(ip))
            || m.count_ones() < 22
            || m.count_ones() > 30
        {
            continue;
        }
        let net = u32::from(ip) & m;
        for h in (net + 1)..(net | !m) {
            let host = Ipv4Addr::from(h);
            if host != ip && !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    hosts
}
pub async fn advertise(id: String) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).await?;
    answer_discovery(socket, id).await
}
/// True when this machine's discovery responder answers a loopback query for `id`.
/// Used as a watchdog so a responder that stopped for any reason gets restarted.
pub async fn discovery_answers(id: &str) -> bool {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
        return false;
    };
    let query = format!("localdrop/1 {id}");
    let mut buf = [0; 128];
    for _ in 0..3 {
        if socket
            .send_to(query.as_bytes(), (Ipv4Addr::LOCALHOST, DISCOVERY_PORT))
            .await
            .is_err()
        {
            continue;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
        while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
        {
            if matches!(received, Ok((n, _)) if &buf[..n] == query.as_bytes()) {
                return true;
            }
        }
    }
    false
}
/// Answers discovery queries on `socket` until it fails repeatedly.
///
/// Errors are per datagram and must not end discovery. On Windows, a reply that
/// bounced because the asker had already closed its socket (it took an earlier
/// answer, or gave up) surfaces as `ConnectionReset` on the *next* receive. Ending
/// the loop there silently stopped the laptop answering until LocalDrop restarted.
pub async fn answer_discovery(socket: UdpSocket, id: String) -> Result<()> {
    let expected = format!("localdrop/1 {id}");
    let mut buf = [0; 128];
    let mut failures = 0u32;
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => {
                failures = 0;
                received
            }
            Err(e) => {
                failures += 1;
                // A socket that keeps failing is broken; let the caller rebind it.
                ensure!(failures < 64, "Discovery socket failed: {e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
        };
        if is_local(from.ip()) && &buf[..n] == expected.as_bytes() {
            let _ = socket.send_to(expected.as_bytes(), from).await;
        }
    }
}
pub async fn describe(path: &Path, name: String, mime: String) -> Result<Item> {
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    ensure!(size <= MAX_BYTES, "File too large");
    let mut hash = Sha256::new();
    let mut buf = vec![0; CHUNK];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(Item {
        name,
        mime,
        size,
        sha256: hex::encode(hash.finalize()),
    })
}
pub async fn send_batch(
    session: &mut Session,
    manifest: &Manifest,
    paths: &[PathBuf],
) -> Result<()> {
    manifest.validate()?;
    ensure!(paths.len() == manifest.items.len(), "File count mismatch");
    session.send(&serde_json::to_vec(manifest)?).await?;
    let ready = session.recv().await?;
    if ready == b"committed" {
        return Ok(());
    }
    ensure!(ready == b"ready", "Receiver refused transfer");
    let mut buf = vec![0; CHUNK];
    for (item, path) in manifest.items.iter().zip(paths) {
        let mut file = tokio::fs::File::open(path).await?;
        let mut left = item.size;
        while left > 0 {
            let cap = CHUNK.min(left as usize);
            let n = file.read(&mut buf[..cap]).await?;
            ensure!(n > 0, "Source truncated");
            session.send(&buf[..n]).await?;
            left -= n as u64;
        }
        ensure!(
            file.read(&mut buf[..1]).await? == 0,
            "Source grew during transfer"
        );
    }
    ensure!(
        session.recv().await? == b"committed",
        "Transfer not committed"
    );
    Ok(())
}
/// Returns a committed batch. Caller publishes clipboard, then calls acknowledge.
pub async fn receive_batch(session: &mut Session, root: &Path) -> Result<(Manifest, Vec<PathBuf>)> {
    receive_batch_limited(session, root, MAX_BYTES).await
}
pub async fn receive_batch_limited(
    session: &mut Session,
    root: &Path,
    available: u64,
) -> Result<(Manifest, Vec<PathBuf>)> {
    let data = session.recv().await?;
    let manifest: Manifest = serde_json::from_slice(&data)?;
    manifest.validate()?;
    tokio::fs::create_dir_all(root).await?;
    let dest = root.join(&manifest.id);
    if dest.join("receipt.json").exists() {
        let prior: Manifest =
            serde_json::from_slice(&tokio::fs::read(dest.join("receipt.json")).await?)?;
        ensure!(serde_json::to_vec(&prior)? == data, "Transfer ID collision");
        let paths = batch_paths(&manifest, &dest);
        return Ok((manifest, paths));
    }
    ensure!(
        manifest
            .items
            .iter()
            .map(|i| i.size)
            .sum::<u64>()
            .saturating_add(data.len() as u64)
            <= available,
        "Cache limit reached; increase limit or clear received files"
    );
    let staging = root.join(format!("{}.partial", manifest.id));
    // Incomplete bytes may only be overwritten by this authenticated transfer.
    tokio::fs::create_dir_all(&staging).await?;
    session.send(b"ready").await?;
    let paths = batch_paths(&manifest, &staging);
    for (item, path) in manifest.items.iter().zip(&paths) {
        let mut file = tokio::fs::File::create(path).await?;
        let mut left = item.size;
        let mut hash = Sha256::new();
        while left > 0 {
            let bytes = session.recv().await?;
            ensure!(
                !bytes.is_empty() && bytes.len() as u64 <= left && bytes.len() <= CHUNK,
                "Invalid file chunk"
            );
            file.write_all(&bytes).await?;
            hash.update(&bytes);
            left -= bytes.len() as u64;
        }
        ensure!(
            hex::encode(hash.finalize()) == item.sha256,
            "File checksum mismatch"
        );
        file.sync_all().await?;
    }
    tokio::fs::write(staging.join("receipt.json"), serde_json::to_vec(&manifest)?).await?;
    tokio::fs::rename(&staging, &dest).await?;
    let paths = batch_paths(&manifest, &dest);
    Ok((manifest, paths))
}
fn batch_paths(manifest: &Manifest, root: &Path) -> Vec<PathBuf> {
    // Numeric prefixes avoid collisions, reserved Windows names, and overwrite attacks.
    manifest
        .items
        .iter()
        .enumerate()
        .map(|(n, i)| root.join(format!("{n:03}_{}", i.name.trim_end_matches(['.', ' ']))))
        .collect()
}
pub async fn acknowledge(session: &mut Session) -> Result<()> {
    session.send(b"committed").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    #[tokio::test]
    async fn discovery_survives_a_bounced_reply() -> Result<()> {
        let responder = UdpSocket::bind("127.0.0.1:0").await?;
        let addr = responder.local_addr()?;
        let task = tokio::spawn(answer_discovery(responder, "abc".into()));
        let query = b"localdrop/1 abc";
        // An asker that leaves before the reply arrives makes that reply bounce.
        let gone = UdpSocket::bind("127.0.0.1:0").await?;
        gone.send_to(query, addr).await?;
        drop(gone);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let asker = UdpSocket::bind("127.0.0.1:0").await?;
        let mut buf = [0; 64];
        for _ in 0..3 {
            asker.send_to(query, addr).await?;
            if let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(500), asker.recv_from(&mut buf)).await
            {
                assert_eq!(&buf[..n], query);
                assert!(!task.is_finished());
                task.abort();
                return Ok(());
            }
        }
        anyhow::bail!("Responder stopped answering after a bounced reply")
    }
    #[test]
    fn validates_untrusted_metadata() {
        let mut m = Manifest {
            id: transfer_id(),
            text: None,
            items: vec![Item {
                name: "../escape".into(),
                mime: "image/png".into(),
                size: 1,
                sha256: "00".repeat(32),
            }],
        };
        assert!(m.validate().is_err());
        m.items[0].name = "photo.png".into();
        assert!(m.validate().is_ok());
        m.items[0].size = MAX_BYTES + 1;
        assert!(m.validate().is_err());
        assert!(!is_local("8.8.8.8".parse().unwrap()));
        assert!(is_local("192.168.1.4".parse().unwrap()));
        assert!(broadcast_targets().contains(&Ipv4Addr::BROADCAST));
    }
    #[tokio::test]
    async fn encrypted_stream_and_retry() -> Result<()> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-data")
            .join(transfer_id());
        tokio::fs::create_dir_all(&root).await?;
        let source = root.join("source");
        let payload = vec![71u8; CHUNK * 3 + 13];
        tokio::fs::write(&source, &payload).await?;
        let m = Manifest {
            id: transfer_id(),
            text: Some("hello clipboard 🦀".into()),
            items: vec![describe(&source, "image.png".into(), "image/png".into()).await?],
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let destination = root.join("received");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = listener.accept().await?;
                let mut s = Session::connect(s, &[9; 32], false).await?;
                let (m, paths) = receive_batch(&mut s, &destination).await?;
                ensure!(
                    m.text.as_deref() == Some("hello clipboard 🦀"),
                    "text mismatch"
                );
                ensure!(
                    tokio::fs::read(&paths[0]).await? == vec![71u8; CHUNK * 3 + 13],
                    "bytes mismatch"
                );
                acknowledge(&mut s).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        for _ in 0..2 {
            let mut s = Session::connect(TcpStream::connect(addr).await?, &[9; 32], true).await?;
            send_batch(&mut s, &m, &[source.clone()]).await?;
        }
        server.await??;
        // Test-owned scratch is retained for explicit cleanup approval.
        Ok(())
    }
    #[tokio::test]
    async fn wrong_key_is_rejected() -> Result<()> {
        let l = TcpListener::bind("127.0.0.1:0").await?;
        let addr = l.local_addr()?;
        let s = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            Session::connect(s, &[1; 32], false).await.is_err()
        });
        let client = Session::connect(TcpStream::connect(addr).await?, &[2; 32], true).await;
        assert!(client.is_err());
        assert!(s.await?);
        Ok(())
    }
    #[tokio::test]
    async fn multiple_originals_and_empty_file() -> Result<()> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-data")
            .join(transfer_id());
        tokio::fs::create_dir_all(&root).await?;
        let a = root.join("a");
        let b = root.join("b");
        tokio::fs::write(&a, b"original-one").await?;
        tokio::fs::write(&b, b"").await?;
        let m = Manifest {
            id: transfer_id(),
            text: None,
            items: vec![
                describe(&a, "same.png".into(), "image/png".into()).await?,
                describe(&b, "same.png".into(), "image/png".into()).await?,
            ],
        };
        let l = TcpListener::bind("127.0.0.1:0").await?;
        let addr = l.local_addr()?;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await?;
            let mut s = Session::connect(s, &[7; 32], false).await?;
            let (_, paths) = receive_batch(&mut s, &root.join("in")).await?;
            ensure!(paths[0] != paths[1], "Filename collision");
            ensure!(
                tokio::fs::read(&paths[0]).await? == b"original-one",
                "Original changed"
            );
            ensure!(
                tokio::fs::metadata(&paths[1]).await?.len() == 0,
                "Empty file changed"
            );
            acknowledge(&mut s).await?;
            Ok::<_, anyhow::Error>(())
        });
        let mut s = Session::connect(TcpStream::connect(addr).await?, &[7; 32], true).await?;
        send_batch(&mut s, &m, &[a, b]).await?;
        server.await??;
        Ok(())
    }
    #[tokio::test]
    async fn interrupted_transfer_never_commits() -> Result<()> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-data")
            .join(transfer_id());
        let id = transfer_id();
        let m = Manifest {
            id: id.clone(),
            text: None,
            items: vec![Item {
                name: "video.mp4".into(),
                mime: "video/mp4".into(),
                size: 100,
                sha256: "00".repeat(32),
            }],
        };
        let l = TcpListener::bind("127.0.0.1:0").await?;
        let addr = l.local_addr()?;
        let check = root.clone();
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await?;
            let mut s = Session::connect(s, &[3; 32], false).await?;
            ensure!(
                receive_batch(&mut s, &root).await.is_err(),
                "Truncated transfer accepted"
            );
            Ok::<_, anyhow::Error>(())
        });
        let mut s = Session::connect(TcpStream::connect(addr).await?, &[3; 32], true).await?;
        s.send(&serde_json::to_vec(&m)?).await?;
        ensure!(s.recv().await? == b"ready", "Not ready");
        s.send(b"short").await?;
        drop(s);
        server.await??;
        ensure!(!check.join(id).exists(), "Partial commit visible");
        Ok(())
    }
    #[tokio::test]
    async fn cache_limit_rejects_before_file_bytes() -> Result<()> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-data")
            .join(transfer_id());
        let m = Manifest {
            id: transfer_id(),
            text: None,
            items: vec![Item {
                name: "huge.bin".into(),
                mime: "application/octet-stream".into(),
                size: 100,
                sha256: "00".repeat(32),
            }],
        };
        let l = TcpListener::bind("127.0.0.1:0").await?;
        let addr = l.local_addr()?;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await?;
            let mut s = Session::connect(s, &[4; 32], false).await?;
            let err = receive_batch_limited(&mut s, &root, 99).await.unwrap_err();
            ensure!(err.to_string().contains("Cache limit"), "Wrong error");
            Ok::<_, anyhow::Error>(())
        });
        let mut s = Session::connect(TcpStream::connect(addr).await?, &[4; 32], true).await?;
        s.send(&serde_json::to_vec(&m)?).await?;
        ensure!(s.recv().await.is_err(), "Oversize accepted");
        server.await??;
        Ok(())
    }
}
