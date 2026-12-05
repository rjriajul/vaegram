//! The two session formats as this version writes and reads them: the `VAE_` session string and the session file.
//! Both layouts are compatibility contracts (AGENTS.md). The string goes through the public `session_string`
//! module and the file through `FileStorage`, but the bytes fed to them are built by hand from the module docs of
//! `src/storage/session_string.rs` and `src/storage/file_format.rs`, not with the crate's own field writers.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use vaegram::storage::{FileStorage, SessionData, Storage, session_string};

const PREFIX: &str = "VAE_";
const GENERATION: u8 = 1;

// The tag table and the size bounds of session_string.rs.
const DC_ID: u8 = 0x01;
const AUTH_KEY: u8 = 0x02;
const USER_ID: u8 = 0x03;
const FLAGS: u8 = 0x04;
const API_ID: u8 = 0x05;
const ADDRESS: u8 = 0x06;
const CRITICAL: u8 = 0x80;

const MAX_DECODED: usize = 4096;
const MAX_ENCODED: usize = PREFIX.len() + MAX_DECODED / 3 * 4 + 8;

// The messages a user sees, verbatim from session_string.rs.
const OLDER: &str = "this session string is from an older vaegram; log in again";
const NEWER: &str = "this session string needs a newer vaegram";
const DAMAGED: &str = "session string is damaged (CRC mismatch); export it again";
const MALFORMED: &str = "session string has a malformed field";
const NOT_BASE64: &str = "session string has characters outside base64url";
const UNKNOWN: &str = "not a session string this version can read";

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding, as `export` writes it.
fn b64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn unb64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        acc = (acc << 6) | ALPHABET.iter().position(|&a| a == c).expect("base64url character") as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// CRC-32/ISO-HDLC, the checksum `crc32fast::hash` gives.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xEDB8_8320 } else { 0 };
        }
    }
    !crc
}

fn field(out: &mut Vec<u8>, tag: u8, value: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
}

/// A `VAE_` string holding `body` with a correct CRC, as `export` seals it.
fn seal(mut body: Vec<u8>) -> String {
    body.extend_from_slice(&crc32(&body).to_le_bytes());
    format!("{PREFIX}{}", b64(&body))
}

/// The decoded string including its trailer CRC.
fn raw_of(s: &SessionData) -> Vec<u8> {
    let exported = session_string::export(s);
    unb64(exported.strip_prefix(PREFIX).expect("export always starts with VAE_"))
}

/// The generation byte and fields, as a session record in a file keeps them.
fn unseal(s: &SessionData) -> Vec<u8> {
    let mut raw = raw_of(s);
    raw.truncate(raw.len() - 4);
    raw
}

fn data() -> SessionData {
    let mut s = SessionData::new(4, std::array::from_fn(|i| i as u8));
    (s.api_id, s.user_id, s.is_bot, s.test_mode) = (12345, 777000, true, false);
    s.addr = Some("149.154.167.40:443".parse().unwrap());
    s
}

fn fields(s: &SessionData) -> (i32, bool, Option<SocketAddr>, i32, [u8; 256], i64, bool) {
    (s.dc_id, s.test_mode, s.addr, s.api_id, s.auth_key, s.user_id, s.is_bot)
}

/// The four tags a reader requires (`decode_fields`), each with a valid value.
fn required() -> Vec<u8> {
    let mut b = vec![GENERATION];
    field(&mut b, DC_ID, &4u16.to_le_bytes());
    field(&mut b, AUTH_KEY, &[7; 256]);
    field(&mut b, USER_ID, &777000i64.to_le_bytes());
    field(&mut b, FLAGS, &[0]);
    b
}

fn tags(body: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut rest = &body[1..];
    while let [tag, l0, l1, tail @ ..] = rest {
        let len = u16::from_le_bytes([*l0, *l1]) as usize;
        out.push((*tag, tail[..len].to_vec()));
        rest = &tail[len..];
    }
    out
}

#[test]
fn unknown_tags_are_skipped_below_the_critical_bit_and_refused_from_it() {
    // The module docs: unknown tags below 0x80 are skipped, from 0x80 up the string needs a newer vaegram.
    let mut body = vec![GENERATION];
    field(&mut body, 0x10, &[]);
    field(&mut body, 0x7e, b"a field a later vaegram may add");
    field(&mut body, 0x7f, &[0xaa; 300]);
    field(&mut body, DC_ID, &4u16.to_le_bytes());
    field(&mut body, AUTH_KEY, &[7; 256]);
    field(&mut body, USER_ID, &777000i64.to_le_bytes());
    field(&mut body, FLAGS, &[0]);
    assert_eq!(fields(&session_string::parse(&seal(body)).unwrap()), (4, false, None, 0, [7; 256], 777000, false));

    // The critical bit makes a tag unknown even when the low bits name a field this version knows.
    for tag in [CRITICAL, DC_ID | CRITICAL, USER_ID | CRITICAL, 0xff] {
        let mut body = required();
        field(&mut body, tag, &[1]);
        assert_eq!(session_string::parse(&seal(body)).err(), Some(NEWER), "tag {tag:#04x}");
    }
}

#[test]
fn the_crc_covers_every_byte_before_it() {
    // The module docs: a CRC32 of everything before it, checked by `split_crc`.
    let v4: SocketAddr = "149.154.167.40:443".parse().unwrap();
    for addr in [None, Some(v4)] {
        let mut s = data();
        s.addr = addr;
        let raw = raw_of(&s);
        let split = raw.len() - 4;
        assert_eq!(crc32(&raw[..split]), u32::from_le_bytes(raw[split..].try_into().unwrap()));

        // The last field, present (an address) or absent (api_id is last), is inside the CRC.
        let mut early = raw.clone();
        early[split..].copy_from_slice(&crc32(&raw[..split - 1]).to_le_bytes());
        assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&early))).err(), Some(DAMAGED), "{addr:?}");

        // A flipped payload byte and a changed length both leave the stored CRC stale.
        let mut flipped = raw.clone();
        flipped[4] ^= 0x40;
        assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&flipped))).err(), Some(DAMAGED));
        assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&raw[..split]))).err(), Some(DAMAGED));
        let mut extra = raw.clone();
        extra.push(0);
        assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&extra))).err(), Some(DAMAGED));
    }
    // Fewer than four decoded bytes cannot carry a trailer at all.
    assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&[GENERATION, 0, 0]))).err(), Some(DAMAGED));
}

#[test]
fn size_bounds_are_checked_before_decoding() {
    // MAX_DECODED is 4096 bytes, MAX_ENCODED 4 + 4096 / 3 * 4 + 8 = 5472 characters.
    // One character over the encoded bound is refused before the base64 decoder sees it, though it is no base64.
    let over = format!("{PREFIX}{}", "!".repeat(MAX_ENCODED - PREFIX.len() + 1));
    assert_eq!(session_string::parse(&over).err(), Some(UNKNOWN));
    // At the bound exactly the decoder runs, so the limit is `>` and not `>=`.
    let at = format!("{PREFIX}{}", "!".repeat(MAX_ENCODED - PREFIX.len()));
    assert_eq!(session_string::parse(&at).err(), Some(NOT_BASE64));

    // A sealed body of exactly MAX_DECODED bytes is parsed; one more byte is refused before the CRC is checked
    // (`parse_generation`). Garbage fields after the generation byte make the parse fail as malformed.
    let mut body = vec![GENERATION];
    body.resize(MAX_DECODED - 4, 0x10);
    assert_eq!(session_string::parse(&seal(body.clone())).err(), Some(MALFORMED));
    body.push(0x10);
    assert_eq!(session_string::parse(&seal(body)).err(), Some(UNKNOWN));
}

#[test]
fn required_fields_are_each_needed_once() {
    // dc_id, auth_key, user_id and flags are required (`decode_fields`); api_id and the address are not.
    let parts: [(u8, Vec<u8>); 4] =
        [(DC_ID, vec![4, 0]), (AUTH_KEY, vec![7; 256]), (USER_ID, vec![0; 8]), (FLAGS, vec![0])];
    for missing in [DC_ID, AUTH_KEY, USER_ID, FLAGS] {
        let mut b = vec![GENERATION];
        for (tag, value) in &parts {
            if *tag != missing {
                field(&mut b, *tag, value);
            }
        }
        assert_eq!(session_string::parse(&seal(b)).err(), Some(MALFORMED), "without {missing:#04x}");
    }

    // A tag may appear once only, the optional ones included.
    let mut base = required();
    field(&mut base, API_ID, &12345i32.to_le_bytes());
    field(&mut base, ADDRESS, &[0xbb, 0x01, 127, 0, 0, 1]);
    for duplicate in [DC_ID, AUTH_KEY, USER_ID, FLAGS, API_ID, ADDRESS] {
        let mut b = base.clone();
        let value: Vec<u8> = match duplicate {
            DC_ID => vec![4, 0],
            AUTH_KEY => vec![7; 256],
            USER_ID => vec![0; 8],
            FLAGS => vec![0],
            API_ID => vec![1, 0, 0, 0],
            _ => vec![0, 0, 127, 0, 0, 1],
        };
        field(&mut b, duplicate, &value);
        assert_eq!(session_string::parse(&seal(b)).err(), Some(MALFORMED), "twice {duplicate:#04x}");
    }

    // The order of the fields does not matter.
    let mut b = vec![GENERATION];
    field(&mut b, FLAGS, &[0b10]);
    field(&mut b, USER_ID, &42i64.to_le_bytes());
    field(&mut b, AUTH_KEY, &[7; 256]);
    field(&mut b, DC_ID, &[3, 0]);
    let s = session_string::parse(&seal(b)).unwrap();
    assert_eq!((s.dc_id, s.user_id, s.is_bot, s.test_mode, s.api_id, s.addr), (3, 42, true, false, 0, None));

    // The address value is a port and 4 or 16 IP bytes; other lengths are malformed.
    for len in [0usize, 1, 2, 3, 5, 8, 17, 19] {
        let mut b = required();
        field(&mut b, ADDRESS, &vec![0; len]);
        assert_eq!(session_string::parse(&seal(b)).err(), Some(MALFORMED), "address of {len} bytes");
    }
    for len in [6usize, 18] {
        let mut b = required();
        field(&mut b, ADDRESS, &vec![0; len]);
        assert!(session_string::parse(&seal(b)).is_ok(), "address of {len} bytes");
    }
}

/// The 290-byte version 2 import layout: version, dc, api id (BE), test mode, key, user id, bot, port (BE), then a
/// 16-byte address field holding an IPv4 address as text (the module docs, read by `parse_import`).
fn import_v2(version: u8) -> Vec<u8> {
    let mut b = vec![version, 2];
    b.extend_from_slice(&12345i32.to_be_bytes());
    b.push(0);
    b.extend_from_slice(&[9; 256]);
    b.extend_from_slice(&777000i64.to_be_bytes());
    b.push(1);
    b.extend_from_slice(&443u16.to_be_bytes());
    b.extend_from_slice(b"149.154.167.91\0\0");
    b
}

/// The 322-byte version 3 layout, whose address field is 48 bytes and holds an IPv6 address as text.
fn import_v3(version: u8) -> Vec<u8> {
    let mut b = vec![version, 2];
    b.extend_from_slice(&12345i32.to_be_bytes());
    b.push(0);
    b.extend_from_slice(&[9; 256]);
    b.extend_from_slice(&777000i64.to_be_bytes());
    b.push(1);
    b.extend_from_slice(&443u16.to_be_bytes());
    // The text is a bare address: the reader parses an `IpAddr`, and the port comes from its own field.
    let mut addr = b"2001:67c:4e8:f002::a".to_vec();
    addr.resize(48, 0);
    b.extend_from_slice(&addr);
    b
}

#[test]
fn imports_check_their_crc_length_and_version() {
    // The module docs list the accepted import layouts; `parse_import` reads them.
    let seals = |b: &[u8]| {
        let mut raw = b.to_vec();
        raw.extend_from_slice(&crc32(b).to_le_bytes());
        raw
    };
    let (v3, v2) = (import_v3(3), import_v2(2));
    assert_eq!((v3.len(), v2.len()), (322, 290));

    // A 322-byte version 3 body is read with or without the prefix.
    for s in [format!("WZ_{}", b64(&seals(&v3))), b64(&seals(&v3))] {
        let p = session_string::parse(&s).unwrap();
        assert_eq!(
            fields(&p),
            (2, false, Some("[2001:67c:4e8:f002::a]:443".parse().unwrap()), 12345, [9; 256], 777000, true)
        );
    }
    // A 290-byte version 2 body is read with or without a CRC, and with or without the prefix.
    for s in [format!("WZ_{}", b64(&seals(&v2))), b64(&v2)] {
        let p = session_string::parse(&s).unwrap();
        assert_eq!(fields(&p), (2, false, Some("149.154.167.91:443".parse().unwrap()), 12345, [9; 256], 777000, true));
    }

    // The CRC covers the version byte, since a changed version must not pass as another layout.
    let mut flipped = seals(&v3);
    flipped[0] = 2;
    assert_eq!(session_string::parse(&b64(&flipped)).err(), Some(DAMAGED));
    let mut corrupt = seals(&v3);
    corrupt[5] ^= 1;
    assert_eq!(session_string::parse(&b64(&corrupt)).err(), Some(DAMAGED));

    // A 322-byte body is only version 3, and needs its CRC; the old version 4 existed only in the 290-byte layout.
    assert_eq!(session_string::parse(&b64(&v3)).err(), Some(UNKNOWN));
    assert_eq!(session_string::parse(&b64(&seals(&import_v3(2)))).err(), Some(UNKNOWN));
    assert_eq!(session_string::parse(&b64(&seals(&import_v3(4)))).err(), Some(UNKNOWN));
    assert_eq!(session_string::parse(&b64(&seals(&import_v2(4)))).err(), Some(OLDER));
    assert_eq!(session_string::parse(&b64(&import_v2(4))).err(), Some(UNKNOWN));

    // Lengths the table does not list are refused, whether a byte is missing from the body or from the trailer.
    for len in [321usize, 325] {
        assert_eq!(session_string::parse(&b64(&seals(&v3)[..len])).err(), Some(UNKNOWN), "v3 cut to {len}");
    }
    for len in [289usize, 293] {
        assert_eq!(session_string::parse(&b64(&seals(&v2)[..len])).err(), Some(UNKNOWN), "v2 cut to {len}");
    }
}

#[test]
fn export_round_trips_flags_addresses_and_optional_tags() {
    // The module docs: flags bit 0 is test mode and bit 1 is bot; api_id and the address are left out when
    // unknown. `export` writes them in tag order, base64url without padding.
    let v4: SocketAddr = "149.154.167.40:443".parse().unwrap();
    let v6: SocketAddr = "[2001:67c:4e8:f002::a]:443".parse().unwrap();
    for test_mode in [false, true] {
        for is_bot in [false, true] {
            for addr in [None, Some(v4), Some(v6)] {
                for api_id in [0, 12345] {
                    let mut s = SessionData::new(2, std::array::from_fn(|i| (i * 3) as u8));
                    (s.test_mode, s.is_bot, s.addr, s.api_id, s.user_id) = (test_mode, is_bot, addr, api_id, 0);
                    let exported = session_string::export(&s);
                    assert!(exported.starts_with("VAE_A"), "{exported}");
                    assert!(!exported.contains('='), "no padding in {exported}");
                    assert_eq!(session_string::export(&session_string::parse(&exported).unwrap()), exported);

                    let body = unseal(&s);
                    assert_eq!(body[0], GENERATION);
                    let mut expected = vec![DC_ID, AUTH_KEY, USER_ID, FLAGS];
                    if api_id != 0 {
                        expected.push(API_ID);
                    }
                    if addr.is_some() {
                        expected.push(ADDRESS);
                    }
                    let tags = tags(&body);
                    assert_eq!(tags.iter().map(|(tag, _)| *tag).collect::<Vec<_>>(), expected);

                    if let Some(addr) = addr {
                        let (_, value) = tags.iter().find(|(tag, _)| *tag == ADDRESS).unwrap();
                        assert_eq!(u16::from_le_bytes([value[0], value[1]]), addr.port());
                        match addr.ip() {
                            IpAddr::V4(ip) => assert_eq!(&value[2..], ip.octets().as_slice()),
                            IpAddr::V6(ip) => assert_eq!(&value[2..], ip.octets().as_slice()),
                        }
                    }
                    let back = session_string::parse(&exported).unwrap();
                    assert_eq!(fields(&back), fields(&s));
                }
            }
        }
    }
}

#[test]
fn the_generation_byte_decides_old_new_and_unknown() {
    // Generations 2 to 4 were the version bytes of the old fixed layouts, so 5 is the next one
    // (`parse`).
    let mut body = unseal(&data());
    for (generation, message) in [(2u8, OLDER), (3, OLDER), (4, OLDER), (5, NEWER), (0xff, NEWER), (0, UNKNOWN)] {
        body[0] = generation;
        assert_eq!(session_string::parse(&seal(body.clone())).err(), Some(message), "generation {generation}");
    }

    // The CRC is checked first, so the same old string with a byte missing reports damage, not its age
    // (`parse_generation`).
    let mut raw = unseal(&data());
    raw[0] = 3;
    raw.extend_from_slice(&crc32(&raw).to_le_bytes());
    assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&raw))).err(), Some(OLDER));
    assert_eq!(session_string::parse(&format!("{PREFIX}{}", b64(&raw[..raw.len() - 1]))).err(), Some(DAMAGED));
}

// ---- The session file, read through the public engine (file_format.rs is a private module) ----

const MAGIC: &[u8; 16] = b"vaegram-session\0";

fn header(format: u16) -> Vec<u8> {
    // The module docs of file_format.rs: magic, format u16 LE = 1, flags u16 LE.
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// One record: `len: u32 | crc32: u32 | kind: u8 | body`, with `len` and the CRC covering kind and body
/// (the module docs of file_format.rs).
fn record(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut content = vec![kind];
    content.extend_from_slice(body);
    let mut out = Vec::new();
    out.extend_from_slice(&(content.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(&content).to_le_bytes());
    out.extend_from_slice(&content);
    out
}

fn file(records: &[Vec<u8>]) -> Vec<u8> {
    let mut out = header(1);
    for r in records {
        out.extend_from_slice(r);
    }
    out
}

/// A fresh directory under the system temp dir, removed when the guard drops, a failing test's included.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn join(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Declare the guard before the storage that uses it, so the storage closes its file before the directory goes.
fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("vaegram-session-formats-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// Writes `bytes` as `<dir>/bot.session`, opens it through `FileStorage`, and expects a refusal that leaves the
/// file as it was (`FileStorage::open` names the error; `file_format::replay` refuses).
async fn refused(name: &str, bytes: &[u8]) -> std::io::Error {
    let dir = temp_dir(name);
    let storage = FileStorage::new(dir.join("bot"));
    std::fs::write(storage.path(), bytes).unwrap();
    let error = storage.open().await.expect_err("the file is refused");
    assert_eq!(std::fs::read(storage.path()).unwrap().as_slice(), bytes, "the file is left as it is");
    error
}

#[tokio::test]
async fn the_header_decides_newer_foreign_and_sqlite() {
    // `file_format::replay`: a format this version doesn't know needs a newer vaegram, anything else that isn't
    // our header is foreign, and a SQLite file points at the engine that reads it.
    let newer = refused("format-2", &header(2)).await;
    assert_eq!(newer.kind(), std::io::ErrorKind::InvalidData);
    assert!(newer.to_string().contains("needs a newer vaegram"), "{newer}");

    let format_0 = refused("format-0", &header(0)).await;
    assert!(format_0.to_string().contains("not a vaegram session file"), "{format_0}");

    let text = refused("old-text", b"VAE_AQIAAA").await;
    assert!(text.to_string().contains("not a vaegram session file"), "{text}");

    let mut sqlite = b"SQLite format 3\0".to_vec();
    sqlite.extend_from_slice(&[0; 84]);
    let sqlite = refused("sqlite", &sqlite).await;
    assert!(sqlite.to_string().contains("SQLite session from another library"), "{sqlite}");
}

#[tokio::test]
async fn unknown_record_kinds_are_skipped_and_critical_ones_refuse_the_file() {
    // The module docs of file_format.rs: kinds below 0x80 are skipped, from 0x80 up the file needs a newer vaegram.
    let s = data();
    let bytes = file(&[record(0x05, b"a later record kind"), record(0x01, &unseal(&s)), record(0x7f, &[0; 300])]);
    let dir = temp_dir("skipped-kind");
    let storage = FileStorage::new(dir.join("bot"));
    std::fs::write(storage.path(), &bytes).unwrap();
    storage.open().await.unwrap();
    assert_eq!(fields(&storage.load_session().await.unwrap().unwrap()), fields(&s));
    drop(storage);
    drop(dir);

    for kind in [CRITICAL, 0x81, 0xff] {
        let name = format!("critical-kind-{kind:02x}");
        let error = refused(&name, &file(&[record(0x01, &unseal(&s)), record(kind, &[])])).await;
        assert!(error.to_string().contains("needs a newer vaegram"), "kind {kind:#04x}: {error}");
    }
}

#[tokio::test]
async fn a_damaged_record_ends_the_replay_without_an_error() {
    // The module docs of file_format.rs: a record whose CRC fails ends the replay and everything after it is a torn
    // write. `FileStorage::open` drops that tail and reports it once.
    let mut first = data();
    first.user_id = 111;
    let mut later = data();
    later.user_id = 222;
    let mut broken = record(0x01, &unseal(&later));
    broken[4] ^= 1;
    let bytes = file(&[record(0x01, &unseal(&first)), broken]);

    let dir = temp_dir("torn");
    let storage = FileStorage::new(dir.join("bot"));
    std::fs::write(storage.path(), &bytes).unwrap();
    let reports: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = reports.clone();
    storage.set_reporter(Arc::new(move |error| sink.lock().unwrap().push(error.to_string())));
    storage.open().await.expect("a torn tail is not an error");
    assert_eq!(storage.load_session().await.unwrap().map(|s| s.user_id), Some(111));
    let seen = reports.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].contains("dropping a half-written record at byte"), "{seen:?}");
}
