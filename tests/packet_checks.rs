//! The checks a session runs on the encrypted bytes the server sends it, from outside the crate. A fake data
//! center on loopback holds the session's own key, so it can send packets that are sealed correctly but must still
//! be refused, and only then the honest answer to a Ping: one that gets through would answer with the wrong ping_id.
//!
//! A packet that fails decryption or the MTProto checks also closes the connection, as nothing on it can be trusted,
//! so its honest answer comes on the connection the session dials next. One that opens but whose msg_id fails the
//! msg_id checks (even, or seen before) is only dropped.

#![cfg(feature = "unstable-raw")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use vaegram::connection::{Options, Transport};
use vaegram::raw::core::msg_container;
use vaegram::raw::{Identifiable, Serializable, base, functions, types};
use vaegram::session::{Dc, Events, Salt, Session};

/// The fake data center's key, the one the session is handed.
const AUTH_KEY: [u8; 256] = [7; 256];
/// A key the session never uses: its auth_key_id differs from the session's.
const OTHER_KEY: [u8; 256] = [9; 256];
/// The ping_id the test asks with; a forged packet answers with this plus a marker, so the answer tells which
/// packet the session took for the request.
const PING_ID: i64 = 7;

const PING: u32 = <functions::Ping as Identifiable>::CONSTRUCTOR_ID;

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// The 64 lower-order bits of SHA1(auth_key): https://core.telegram.org/mtproto/description#key-identifier-auth-key-id
fn auth_key_id(key: &[u8; 256]) -> [u8; 8] {
    let mut hash = Sha1::new();
    hash.update(&key[..]);
    let digest: [u8; 20] = hash.finalize().into();
    digest[12..].try_into().unwrap()
}

/// MTProto 2.0 from the server's side, as https://core.telegram.org/mtproto/description sends it: the msg_key is
/// the middle 128 bits of SHA-256 over `auth_key[96..128]` and the plaintext, padding included. `padding` overrides
/// the 12..27 bytes the length needs, to send bytes outside the 12..=1024 the guidelines allow.
fn seal(key: &[u8; 256], session_id: &[u8; 8], msg_id: i64, body: &[u8], padding: Option<usize>) -> Vec<u8> {
    let padding = padding.unwrap_or(12 + (16 - (32 + body.len() + 12) % 16) % 16);
    let mut packet = Vec::with_capacity(56 + body.len() + padding);
    packet.extend_from_slice(&auth_key_id(key));
    packet.extend_from_slice(&[0; 16]);
    packet.extend_from_slice(&0i64.to_le_bytes());
    packet.extend_from_slice(session_id);
    packet.extend_from_slice(&msg_id.to_le_bytes());
    packet.extend_from_slice(&0i32.to_le_bytes());
    packet.extend_from_slice(&(body.len() as u32).to_le_bytes());
    packet.extend_from_slice(body);
    packet.resize(packet.len() + padding, 0);
    let digest = Sha256::new().chain_update(&key[96..128]).chain_update(&packet[24..]).finalize();
    let msg_key: [u8; 16] = digest[8..24].try_into().unwrap();
    packet[8..24].copy_from_slice(&msg_key);
    let (aes_key, iv) = warpcrypto::kdf(key, &msg_key, false);
    warpcrypto::ige256_encrypt(&mut packet[24..], &aes_key, &iv).unwrap();
    packet
}

struct Opened {
    session_id: [u8; 8],
    msg_id: i64,
    body: Vec<u8>,
}

/// A client packet opened the way the server does: its msg_key hashes `auth_key[88..120]`.
fn open(key: &[u8; 256], packet: &[u8]) -> Option<Opened> {
    let id = auth_key_id(key);
    if packet.len() < 56 || (packet.len() - 24) % 16 != 0 || packet[..8] != id {
        return None;
    }
    let msg_key: [u8; 16] = packet[8..24].try_into().ok()?;
    let (aes_key, iv) = warpcrypto::kdf(key, &msg_key, true);
    let mut plain = packet[24..].to_vec();
    warpcrypto::ige256_decrypt(&mut plain, &aes_key, &iv).ok()?;
    let digest = Sha256::new().chain_update(&key[88..120]).chain_update(&plain).finalize();
    if digest[8..24] != msg_key {
        return None;
    }
    let length = u32::from_le_bytes(plain[28..32].try_into().unwrap()) as usize;
    Some(Opened {
        session_id: plain[8..16].try_into().unwrap(),
        msg_id: i64::from_le_bytes(plain[16..24].try_into().unwrap()),
        body: plain.get(32..32 + length)?.to_vec(),
    })
}

/// The messages a client packet carries: the container's own, or the packet itself.
fn messages(msg_id: i64, body: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let container = msg_container::ID.to_le_bytes();
    if body.get(..4) == Some(&container[..]) {
        msg_container::parse(body).unwrap_or_default().into_iter().map(|m| (m.msg_id, m.body.to_vec())).collect()
    } else {
        vec![(msg_id, body.to_vec())]
    }
}

/// Whether `body` is the test's own Ping, not one of the session's keepalives.
fn is_test_ping(body: &[u8]) -> bool {
    let id = body.get(..4).and_then(|id| id.try_into().ok()).map(u32::from_le_bytes);
    let ping_id = body.get(4..12).and_then(|id| id.try_into().ok()).map(i64::from_le_bytes);
    id == Some(PING) && ping_id == Some(PING_ID)
}

async fn write_frame(stream: &mut TcpStream, packet: &[u8]) -> std::io::Result<()> {
    stream.write_all(&(packet.len() as u32).to_le_bytes()).await?;
    stream.write_all(packet).await
}

fn pong(request: i64, ping_id: i64) -> Vec<u8> {
    base::Pong::Pong(Box::new(types::Pong { msg_id: request, ping_id })).to_bytes()
}

/// Serves the session's connections in turn, counting them in `connections`. On the one the test's Ping comes on,
/// it answers with `forge`'s packets and then the honest Pong. When a forged packet closed that connection, the
/// session dials again, and the first packet on each later connection gets the honest Pong for the Ping the first
/// one took, as a server sends again an answer whose connection went away.
async fn serve(listener: TcpListener, connections: Arc<AtomicU32>, forge: fn(&[u8; 8], i64) -> Vec<Vec<u8>>) {
    let mut next_id = (unix_now() << 32) | 1;
    // The test's Ping as the server took it, and the connection it came on.
    let mut asked: Option<(i64, u32)> = None;
    while let Ok((mut stream, _)) = listener.accept().await {
        let connection = connections.fetch_add(1, Ordering::AcqRel) + 1;
        let mut tag = [0u8; 4];
        if stream.read_exact(&mut tag).await.is_err() {
            continue;
        }
        assert_eq!(tag, [0xee; 4], "the session didn't open with the intermediate transport");
        let mut answered = false;
        while let Ok(len) = stream.read_u32_le().await {
            let mut frame = vec![0u8; len as usize];
            if stream.read_exact(&mut frame).await.is_err() {
                break;
            }
            let Some(opened) = open(&AUTH_KEY, &frame) else { continue };
            let mut out = Vec::new();
            match asked {
                Some((request, on)) if on != connection && !answered => {
                    answered = true;
                    out.push(seal(&AUTH_KEY, &opened.session_id, next_id, &pong(request, PING_ID), None));
                    next_id += 4;
                }
                Some(_) => {}
                None => {
                    let Some((request, _)) =
                        messages(opened.msg_id, &opened.body).into_iter().find(|m| is_test_ping(&m.1))
                    else {
                        continue;
                    };
                    asked = Some((request, connection));
                    out = forge(&opened.session_id, request);
                    out.push(seal(&AUTH_KEY, &opened.session_id, next_id, &pong(request, PING_ID), None));
                    next_id += 4;
                }
            }
            for packet in out {
                // The session may already have closed the connection on a forged packet.
                if write_frame(&mut stream, &packet).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Connects a session to a fake data center that answers its Ping through `forge`, and returns the ping_id of the
/// answer the session took and how many connections it made to get it.
async fn ping_through(forge: fn(&[u8; 8], i64) -> Vec<Vec<u8>>) -> (i64, u32) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicU32::new(0));
    let server = tokio::spawn(serve(listener, Arc::clone(&connections), forge));
    let options = Options::new().transport(Transport::Intermediate).request_timeout(Duration::from_secs(5));
    let events = Arc::new(Events::default());
    let (session, _updates) =
        Session::connect(Dc::new(2, addr), Some((AUTH_KEY, Salt::default())), &options, events, None).await.unwrap();
    let answered = session.invoke(&functions::Ping { ping_id: PING_ID }).await;
    server.abort();
    if let Some(error) = server.await.err().filter(|e| e.is_panic()) {
        std::panic::resume_unwind(error.into_panic());
    }
    let base::Pong::Pong(pong) = answered.expect("the honest answer never arrived");
    (pong.ping_id, connections.load(Ordering::Acquire))
}

/// Bytes under the session's auth_key_id that don't decrypt to anything its msg_key covers.
fn forged_junk(_: &[u8; 8], _: i64) -> Vec<Vec<u8>> {
    let mut junk = auth_key_id(&AUTH_KEY).to_vec();
    junk.extend((0..48).map(|i| (i * 7 + 3) as u8));
    vec![junk]
}

/// A packet sealed under the session's key but naming another key's auth_key_id: only the id check stops it.
fn forged_key_id(session_id: &[u8; 8], request: i64) -> Vec<Vec<u8>> {
    let msg_id = (unix_now() << 32) | 0x7fff_0001;
    let mut packet = seal(&AUTH_KEY, session_id, msg_id, &pong(request, PING_ID + 1000), None);
    packet[..8].copy_from_slice(&auth_key_id(&OTHER_KEY));
    vec![packet]
}

/// A valid packet with an even msg_id: only the parity check stops it, per
/// https://core.telegram.org/mtproto/security_guidelines#checking-msg-id.
fn forged_parity(session_id: &[u8; 8], request: i64) -> Vec<Vec<u8>> {
    let msg_id = (unix_now() << 32) | 0x7fff_0000;
    vec![seal(&AUTH_KEY, session_id, msg_id, &pong(request, PING_ID + 2000), None)]
}

/// A packet sealed with the session's key whose padding is 1036 bytes, past the 1024 the guidelines allow.
fn forged_padding(session_id: &[u8; 8], request: i64) -> Vec<Vec<u8>> {
    let msg_id = (unix_now() << 32) | 0x7fff_0001;
    vec![seal(&AUTH_KEY, session_id, msg_id, &pong(request, PING_ID + 3000), Some(1036))]
}

/// A packet sealed with the session's key under another session_id: only the session_id check stops it.
fn forged_session_id(session_id: &[u8; 8], request: i64) -> Vec<Vec<u8>> {
    let msg_id = (unix_now() << 32) | 0x7fff_0001;
    let other = session_id.map(|b| !b);
    vec![seal(&AUTH_KEY, &other, msg_id, &pong(request, PING_ID + 4000), None)]
}

/// A valid packet, then another under the same odd msg_id: only the check for a msg_id seen before stops the second.
/// The first carries an empty ack, which answers nothing.
fn forged_replay(session_id: &[u8; 8], request: i64) -> Vec<Vec<u8>> {
    let msg_id = (unix_now() << 32) | 0x7fff_0001;
    let ack = types::MsgsAck { msg_ids: Vec::new() }.to_bytes();
    vec![
        seal(&AUTH_KEY, session_id, msg_id, &ack, None),
        seal(&AUTH_KEY, session_id, msg_id, &pong(request, PING_ID + 5000), None),
    ]
}

#[tokio::test]
async fn a_packet_that_fails_decryption_answers_nothing_and_closes_the_link() {
    let (ping_id, connections) = ping_through(forged_junk).await;
    assert_eq!(ping_id, PING_ID, "a packet that failed decryption answered the request");
    assert_eq!(connections, 2, "the session kept the connection a packet failed decryption on");
}

#[tokio::test]
async fn another_keys_auth_key_id_answers_nothing_and_closes_the_link() {
    let (ping_id, connections) = ping_through(forged_key_id).await;
    assert_eq!(ping_id, PING_ID, "a packet naming another auth_key_id answered the request");
    assert_eq!(connections, 2, "the session kept the connection a foreign auth_key_id came on");
}

#[tokio::test]
async fn an_even_msg_id_is_dropped_and_the_link_kept() {
    let (ping_id, connections) = ping_through(forged_parity).await;
    assert_eq!(ping_id, PING_ID, "a packet with an even msg_id answered the request");
    assert_eq!(connections, 1, "a packet with an even msg_id closed the connection");
}

#[tokio::test]
async fn too_much_padding_answers_nothing_and_closes_the_link() {
    let (ping_id, connections) = ping_through(forged_padding).await;
    assert_eq!(ping_id, PING_ID, "a packet with more padding than the guidelines allow answered the request");
    assert_eq!(connections, 2, "the session kept the connection a packet with too much padding came on");
}

#[tokio::test]
async fn another_session_id_answers_nothing_and_closes_the_link() {
    let (ping_id, connections) = ping_through(forged_session_id).await;
    assert_eq!(ping_id, PING_ID, "a packet for another session answered the request");
    assert_eq!(connections, 2, "the session kept the connection a packet for another session came on");
}

#[tokio::test]
async fn a_msg_id_seen_before_is_dropped_and_the_link_kept() {
    let (ping_id, connections) = ping_through(forged_replay).await;
    assert_eq!(ping_id, PING_ID, "a packet under a msg_id seen before answered the request");
    assert_eq!(connections, 1, "a packet under a msg_id seen before closed the connection");
}
