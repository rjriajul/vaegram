//! TL and session micro-benchmarks in plain std: `cargo bench --bench tl`.

#[path = "support/timing.rs"]
mod timing;

use std::hint::black_box;

use timing::bench;
use vaegram::raw::core::{gzip_packed, msg_container};
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, functions, types};
use vaegram::storage::{SessionData, session_string};

const VECTOR: u32 = 0x1cb5c415;
const TEXT: &str = "Hello there, this is a fairly ordinary chat message.";
const WORDS: [&str; 24] = [
    "hello",
    "tomorrow",
    "the",
    "photo",
    "meeting",
    "is",
    "at",
    "seven",
    "please",
    "send",
    "a",
    "link",
    "to",
    "group",
    "привет",
    "спасибо",
    "thanks",
    "see",
    "https://example.com/",
    "nobody",
    "answered",
    "price",
    "new",
    "🙂",
];

/// Different words each time, so a page of messages compresses like chat and not like one repeated line.
fn chatter(seed: &mut u64, words: usize) -> String {
    let word = |_| {
        *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        WORDS[(*seed >> 33) as usize % WORDS.len()]
    };
    (0..words).map(word).collect::<Vec<_>>().join(" ")
}

fn message_bytes(id: i32, text: &str, out: &mut Vec<u8>) {
    types::Message::CONSTRUCTOR_ID.serialize(out);
    0u32.serialize(out);
    0u32.serialize(out);
    id.serialize(out);
    types::PeerUser::CONSTRUCTOR_ID.serialize(out);
    777000i64.serialize(out);
    1_700_000_000i32.serialize(out);
    text.to_owned().serialize(out);
}

/// `messages.messages` with `n` different messages, as a page of history arrives.
fn page_bytes(n: usize) -> Vec<u8> {
    let (mut b, mut seed) = (Vec::new(), 1);
    types::messages::Messages::CONSTRUCTOR_ID.serialize(&mut b);
    VECTOR.serialize(&mut b);
    (n as u32).serialize(&mut b);
    for i in 1..=n as i32 {
        message_bytes(i, &chatter(&mut seed, 3 + i as usize % 20), &mut b);
    }
    for _ in 0..3 {
        VECTOR.serialize(&mut b);
        0u32.serialize(&mut b);
    }
    b
}

fn gzipped(plain: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, plain).unwrap();
    let mut b = gzip_packed::ID.to_bytes();
    gz.finish().unwrap().serialize(&mut b);
    b
}

fn container_bytes(messages: usize, body: &[u8]) -> Vec<u8> {
    let mut b = msg_container::ID.to_bytes();
    (messages as u32).serialize(&mut b);
    for i in 0..messages {
        (i as i64 * 4 + 1).serialize(&mut b);
        (i as i32 * 2 + 1).serialize(&mut b);
        (body.len() as u32).serialize(&mut b);
        b.extend_from_slice(body);
    }
    b
}

fn updates_bytes(n: usize) -> Vec<u8> {
    let mut b = Vec::new();
    types::Updates::CONSTRUCTOR_ID.serialize(&mut b);
    VECTOR.serialize(&mut b);
    (n as u32).serialize(&mut b);
    for i in 1..=n as i32 {
        types::UpdateNewMessage::CONSTRUCTOR_ID.serialize(&mut b);
        message_bytes(i, TEXT, &mut b);
        i.serialize(&mut b);
        1i32.serialize(&mut b);
    }
    for _ in 0..2 {
        VECTOR.serialize(&mut b);
        0u32.serialize(&mut b);
    }
    1_700_000_000i32.serialize(&mut b);
    0i32.serialize(&mut b);
    b
}

fn peer_user(b: &mut Vec<u8>, user_id: i64) {
    types::PeerUser::CONSTRUCTOR_ID.serialize(b);
    user_id.serialize(b);
}

fn new_message_updates() -> Vec<u8> {
    let mut b = Vec::new();
    types::Updates::CONSTRUCTOR_ID.serialize(&mut b);

    VECTOR.serialize(&mut b);
    1i32.serialize(&mut b);
    types::UpdateNewMessage::CONSTRUCTOR_ID.serialize(&mut b);
    types::Message::CONSTRUCTOR_ID.serialize(&mut b);
    ((1u32 << 8) | (1 << 7)).serialize(&mut b); // from_id, entities
    0u32.serialize(&mut b);
    42i32.serialize(&mut b);
    peer_user(&mut b, 777000);
    peer_user(&mut b, 777000);
    1_700_000_000i32.serialize(&mut b);
    "hello there, see https://example.com".to_owned().serialize(&mut b);
    VECTOR.serialize(&mut b);
    2i32.serialize(&mut b);
    types::MessageEntityBold::CONSTRUCTOR_ID.serialize(&mut b);
    0i32.serialize(&mut b);
    5i32.serialize(&mut b);
    types::MessageEntityTextUrl::CONSTRUCTOR_ID.serialize(&mut b);
    17i32.serialize(&mut b);
    19i32.serialize(&mut b);
    "https://example.com".to_owned().serialize(&mut b);
    1000i32.serialize(&mut b);
    1i32.serialize(&mut b);

    VECTOR.serialize(&mut b);
    1i32.serialize(&mut b);
    types::User::CONSTRUCTOR_ID.serialize(&mut b);
    (1u32 | (1 << 1) | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 22)).serialize(&mut b);
    (1u32 << 8).serialize(&mut b); // color
    777000i64.serialize(&mut b);
    0x1234_5678_9abc_def0i64.serialize(&mut b);
    "Alice".to_owned().serialize(&mut b);
    "alice".to_owned().serialize(&mut b);
    types::UserProfilePhoto::CONSTRUCTOR_ID.serialize(&mut b);
    (1u32 << 1).serialize(&mut b);
    5_000_000_000i64.serialize(&mut b);
    vec![1u8; 33].serialize(&mut b);
    2i32.serialize(&mut b);
    types::UserStatusOnline::CONSTRUCTOR_ID.serialize(&mut b);
    1_700_000_300i32.serialize(&mut b);
    "en".to_owned().serialize(&mut b);
    types::PeerColor::CONSTRUCTOR_ID.serialize(&mut b);
    1u32.serialize(&mut b);
    3i32.serialize(&mut b);

    VECTOR.serialize(&mut b);
    0i32.serialize(&mut b);
    1_700_000_000i32.serialize(&mut b);
    0i32.serialize(&mut b);
    b
}

fn main() {
    timing::header();

    let ping = functions::Ping { ping_id: 0x1234_5678 };
    let mut buf = Vec::with_capacity(1 << 20);
    bench("ping serialize (reused buf)", || {
        buf.clear();
        black_box(&ping).serialize(&mut buf);
        black_box(&buf);
    });
    bench("ping to_bytes", || {
        black_box(black_box(&ping).to_bytes());
    });
    let pong = types::Pong { msg_id: 1, ping_id: 0x1234_5678 }.to_bytes();
    bench("pong deserialize", || {
        black_box(base::Pong::from_bytes(black_box(&pong)).unwrap());
    });

    let mut msg = Vec::new();
    message_bytes(42, TEXT, &mut msg);
    bench("message deserialize", || {
        black_box(base::Message::from_bytes(black_box(&msg)).unwrap());
    });
    let parsed = base::Message::from_bytes(&msg).unwrap();
    assert_eq!(parsed.to_bytes(), msg);
    bench("message serialize", || {
        buf.clear();
        black_box(&parsed).serialize(&mut buf);
        black_box(&buf);
    });

    let typical = new_message_updates();
    let parsed = base::Updates::from_bytes(&typical).unwrap();
    assert_eq!(parsed.to_bytes(), typical);
    bench("typical new-message updates deserialize", || {
        black_box(base::Updates::from_bytes(black_box(&typical)).unwrap());
    });
    bench("typical new-message updates serialize", || {
        buf.clear();
        black_box(&parsed).serialize(&mut buf);
        black_box(&buf);
    });

    for n in [1, 10, 100] {
        let raw = updates_bytes(n);
        bench(&format!("updates x{n} deserialize"), || {
            black_box(base::Updates::from_bytes(black_box(&raw)).unwrap());
        });
        let parsed = base::Updates::from_bytes(&raw).unwrap();
        assert_eq!(parsed.to_bytes(), raw);
        bench(&format!("updates x{n} serialize"), || {
            buf.clear();
            black_box(&parsed).serialize(&mut buf);
            black_box(&buf);
        });
    }

    for n in [10, 100] {
        let page = page_bytes(n);
        assert_eq!(base::messages::Messages::from_bytes(&page).unwrap().to_bytes(), page);
        bench(&format!("page x{n} deserialize"), || {
            black_box(base::messages::Messages::from_bytes(black_box(&page)).unwrap());
        });
        let packed = gzipped(&page);
        assert_eq!(gzip_packed::unpack(&packed).unwrap(), page);
        bench(&format!("page x{n} gzip unpack"), || {
            black_box(gzip_packed::unpack(black_box(&packed)).unwrap());
        });
    }
    let container = container_bytes(20, &msg);
    bench("container x20 parse", || {
        black_box(msg_container::parse(black_box(&container)).unwrap());
    });
    let ids: Vec<i64> = (0..100).collect();
    let id_bytes = ids.to_bytes();
    bench("100 longs deserialize", || {
        black_box(Vec::<i64>::from_bytes(black_box(&id_bytes)).unwrap());
    });
    for (name, text) in [("ascii", "plain words "), ("cyrillic", "просто слова ")] {
        let bytes = text.repeat(4096 / text.len()).to_bytes();
        bench(&format!("4K {name} text deserialize"), || {
            black_box(String::from_bytes(black_box(&bytes)).unwrap());
        });
    }

    let peer = types::InputPeerUser { user_id: 777000, access_hash: 0x1234_5678_9abc_def0 };
    let peer = base::InputPeer::InputPeerUser(Box::new(peer));
    let mut send = functions::messages::SendMessage::new(peer, TEXT.repeat(4), 1);
    let bold = types::MessageEntityBold { offset: 0, length: 5 };
    send.entities = Some(vec![base::MessageEntity::MessageEntityBold(bold); 3]);
    bench("send_message to_bytes", || {
        black_box(black_box(&send).to_bytes());
    });

    let part = functions::upload::SaveFilePart { file_id: 1, file_part: 0, bytes: vec![0xab; 512 * 1024] };
    bench("save_file_part 512K ser", || {
        buf.clear();
        black_box(&part).serialize(&mut buf);
        black_box(&buf);
    });
    let part_bytes = part.to_bytes();
    bench("bytes 512K deserialize", || {
        black_box(Vec::<u8>::from_bytes(black_box(&part_bytes[16..])).unwrap());
    });

    // The connection is `unstable-raw` plumbing; the other benchmarks run without the feature.
    #[cfg(feature = "unstable-raw")]
    for size in [256, 64 << 10] {
        recv_loopback(size);
    }

    let mut session = SessionData::new(2, [7u8; 256]);
    (session.api_id, session.user_id, session.is_bot) = (12345, 777000, true);
    bench("session string export", || {
        black_box(session_string::export(black_box(&session)));
    });
    let exported = session_string::export(&session);
    bench("session string parse", || {
        black_box(session_string::parse(black_box(&exported)).unwrap());
    });
}

// A loopback server streams `size`-byte frames; each op reads one through the real Connection,
// so syscalls and buffering are part of the number.
#[cfg(feature = "unstable-raw")]
fn recv_loopback(size: usize) {
    use std::io::{Read, Write};
    use vaegram::connection::{Connection, Options};
    use vaegram::session::Dc;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut frames = Vec::new();
    while frames.len() < 1 << 20 {
        frames.extend_from_slice(&(size as u32).to_le_bytes());
        frames.resize(frames.len() + size, 0x5a);
    }
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.read_exact(&mut [0; 4]).unwrap();
        while s.write_all(&frames).is_ok() {}
    });
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let dc = Dc::new(2, addr);
    let mut conn = rt.block_on(Connection::connect(&dc, &Options::default())).unwrap();
    bench(&format!("recv loopback {size} B"), || {
        black_box(rt.block_on(conn.recv()).unwrap());
    });
}
