//! The Bot API update JSON: a small edit to a real update, or junk, must not panic the parser or the bridge that
//! turns the update into TL.

use serde_json::{Map, Value};

use super::{Rng, fuzz_loop};
use crate::bot_api::convert::{self, Peers};
use crate::bot_api::raw::types as bot;

const SEEDS: [&str; 6] = [
    include_str!("../../tests/data/botapi_fixtures/update-callback-query.json"),
    include_str!("../../tests/data/botapi_fixtures/update-ephemeral-message.json"),
    include_str!("../../tests/data/botapi_fixtures/update-long-name-rtl.json"),
    include_str!("../../tests/data/botapi_fixtures/update-photo-no-caption.json"),
    include_str!("../../tests/data/botapi_fixtures/update-text-at-limit.json"),
    include_str!("../../tests/data/botapi_fixtures/update-widget-query.json"),
];

/// Names that appear in updates, mixed with random ones, so that the fields of a random update are often ones the
/// converters read.
const KEYS: &[&str] = &[
    "update_id",
    "message",
    "edited_message",
    "channel_post",
    "edited_channel_post",
    "callback_query",
    "inline_query",
    "business_connection",
    "business_message",
    "edited_business_message",
    "widget_query",
    "shared_widget_query",
    "guest_message",
    "message_reaction",
    "message_reaction_count",
    "deleted_business_messages",
    "message_id",
    "ephemeral_message_id",
    "from",
    "chat",
    "date",
    "text",
    "caption",
    "entities",
    "caption_entities",
    "photo",
    "document",
    "sticker",
    "id",
    "type",
    "is_bot",
    "first_name",
    "last_name",
    "username",
    "data",
    "chat_instance",
    "reply_markup",
    "inline_keyboard",
    "offset",
    "length",
    "sender_chat",
    "message_thread_id",
    "business_connection_id",
];

/// The live path's two steps: parse the update, then turn it into TL for a bot whose own id is `me`.
fn convert_value(value: Value) {
    if let Ok(update) = serde_json::from_value::<bot::Update>(value) {
        let _ = convert::update(update, &mut Peers::new(777_000));
    }
}

fn convert_bytes(bytes: &[u8]) {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        convert_value(value);
    }
}

fn random_string(rng: &mut Rng) -> String {
    let len = rng.below(24);
    String::from_utf8_lossy(&rng.bytes(len)).into_owned()
}

fn key(rng: &mut Rng) -> String {
    if rng.below(2) == 0 { KEYS[rng.below(KEYS.len())].to_owned() } else { random_string(rng) }
}

/// A small JSON value of every kind, `depth` levels deep.
fn value(rng: &mut Rng, depth: u32) -> Value {
    let kind = if depth == 0 { rng.below(4) } else { rng.below(6) };
    match kind {
        0 => Value::Null,
        1 => Value::Bool(rng.next() & 1 == 0),
        2 => Value::from(rng.next() as i64),
        3 => Value::String(random_string(rng)),
        4 => Value::Object((0..rng.below(5)).map(|_| (key(rng), value(rng, depth - 1))).collect()),
        _ => Value::Array((0..rng.below(5)).map(|_| value(rng, depth - 1)).collect()),
    }
}

/// A random update: a few fields of any kind under the names above, and an integer `update_id`, so it gets past that
/// required field to the converters.
fn update(rng: &mut Rng) -> Value {
    let mut fields: Map<String, Value> = (0..1 + rng.below(4)).map(|_| (key(rng), value(rng, 2))).collect();
    fields.insert("update_id".to_owned(), Value::from(rng.next() as i64));
    Value::Object(fields)
}

#[test]
fn mutated_bot_api_updates_never_panic() {
    for seed in SEEDS {
        let value: Value = serde_json::from_str(seed).expect("a fixture is JSON");
        serde_json::from_value::<bot::Update>(value).expect("a fixture is an update");
    }

    fuzz_loop("bot-api/updates", 0x0b07_a910_5eed_1234, 20_000, |rng, _| {
        let seed = SEEDS[rng.below(SEEDS.len())].as_bytes();
        convert_bytes(&rng.mutate(seed));

        let len = rng.below(96);
        convert_bytes(&rng.bytes(len));

        convert_value(value(rng, 3));
        convert_value(update(rng));
    });
}
