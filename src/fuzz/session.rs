//! The stored-session readers: a session file replayed after damage, session string fields and the recording
//! parser. A panic here loses a login, so every input must end in a value or an error.

use std::net::SocketAddr;

use crate::session::Salt;
use crate::storage::{PeerRecord, SessionData, StoredState, file_format, recording, session_string};

use super::fuzz_loop;

/// A session file with every record kind, so small edits reach each body decoder.
fn session_file() -> Vec<u8> {
    let mut session = SessionData::new(2, [7; 256]);
    (session.api_id, session.user_id) = (12345, 777000);
    session.addr = Some(SocketAddr::from(([149, 154, 167, 51], 443)));
    let state = StoredState::new(42, Salt::new(-7, 3), None);
    let mut alice = PeerRecord::new(100, -5);
    (alice.usernames, alice.phone_number, alice.updated) = (vec!["alice".into()], Some("123".into()), 10);

    let mut file = file_format::header().to_vec();
    file_format::session(&mut file, &session);
    file_format::state(&mut file, &state);
    file_format::peer(&mut file, &alice);
    file_format::peer(&mut file, &PeerRecord::new(-1_000_000_000_009, 77));
    file_format::clear_peers(&mut file);
    file_format::peer(&mut file, &PeerRecord::new(200, 1));
    file
}

#[test]
fn stored_session_readers_survive_garbage() {
    let file = session_file();
    fuzz_loop("session/file", 0x0f5e_c0de_1234_5678, 50_000, |rng, execs| {
        let input = match execs % 4 {
            2 => {
                let len = rng.below(512);
                rng.bytes(len)
            }
            3 => file[..rng.below(file.len() + 1)].to_vec(),
            _ => rng.mutate(&file),
        };
        if let Ok(replayed) = file_format::replay(&input) {
            assert!(replayed.good_len <= input.len(), "{} > {}", replayed.good_len, input.len());
        }
        let len = rng.below(256);
        let raw = rng.bytes(len);
        let _ = session_string::parse(&String::from_utf8_lossy(&raw));
        let _ = session_string::decode_fields(&raw);
        let _ = recording::parse(&raw);
    });
}
