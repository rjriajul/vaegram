//! Live tests against Telegram, one module per area, in one program because each program links the whole library again.
//! All are ignored by default. Run one area with `cargo test --test live_more chat_info:: -- --ignored --test-threads=1`:
//! they share session files, and several change the account. `support` lists the environment they need.

mod account_bots;
mod bot_api;
mod chat_info;
mod chat_info_2;
mod chat_photo;
mod chat_results;
mod client_control;
mod client_options;
mod gift_actions;
mod gift_fields;
mod gifts;
mod guest_answer_edit;
mod link_previews;
mod links;
mod listeners;
mod media_dc;
mod media_thumbs;
mod message_fields;
mod message_helpers;
mod messages_extras;
mod methods_0_2;
mod msg_actions;
mod msg_fields;
mod msg_replies;
mod msg_service;
mod observe;
mod open_items;
mod recover_gaps;
mod replace_callback_message;
mod report_methods;
mod small_methods;
mod storage_core;
mod storage_import;
mod storage_resolve;
mod stories_stickers;
mod story_fields;
mod story_filters;
mod takeout;
mod taplm_and_audit;
mod ton_wallet;
mod transfers;
mod type_helpers;
mod updates_0_2;
mod uploads;
mod user_info;
mod w4_auth_codes;
mod w4_caches;
mod w4_card_payments;
mod w4_connector;
mod w4_dm_topics;
mod w4_dns;
mod w4_fetch;
mod w4_fetch_reads;
mod w4_filters;
mod w4_iterators;
mod w4_keyboards;
mod w4_no_paid_messages;
mod w4_options;
mod w4_parse;
mod w4_pipeline;
mod w4_privacy;
mod w4_proxy;
mod w4_regex;
mod w4_rich_read;
mod w4_share_theme;
mod w4_story_edits;
mod w4_transport;
mod w4_web_proxy;
mod w4_websocket;

#[path = "../support/mod.rs"]
#[allow(dead_code)] // which tests compile depends on the features
mod support;
