# Changelog

All notable changes to vaegram. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the crate follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.1] - 2027-01-01

### Changed

- Large transfers by a bot are faster and get fewer FLOOD_WAITs: by default they follow Telegram's own quota, 100 MiB in
  every 5 seconds each way, rather than an even 20 MiB/s. A user account without Premium goes by its own quota, where
  it had no pace before. `max_download_bytes_per_sec` and `max_upload_bytes_per_sec` still set an even rate, or none.
- File transfers need less memory: a part is read from the file straight into its request, only once it is its turn, and
  a downloaded one is copied twice less. A connection no longer keeps the last part it sent in memory.
- Over MTProto, a file of unknown size, such as one downloaded by its file id, comes in parts of 1 MiB, not 512 KiB,
  wherever that takes fewer of them: 1.5 to 1.75 times as fast in our tests. `MediaStream::next` then gives pieces of
  that size too.
- Over MTProto, a short byte range (`offset` and `limit`) fetches little more than itself, unless it crosses a multiple
  of 1 MiB, not every 512 KiB part it touches.
- The first file from another data center starts about 0.1 s sooner.
- Less CPU for each update a bot handles, and less code to compile, so a bot builds faster.
- Less memory for each known chat, for conversations, `ask` and handlers that wait, and for a file sent through the Bot
  API from memory, which is no longer copied.
- After a connection that worked for a minute or longer drops, the first redial comes within 50 ms.
- `Message::copy` sends the message as it is held, without fetching it first, so it also copies one that was edited or
  deleted since. `Client::copy_message` still copies the message as it is on Telegram now.
- PostgreSQL and MongoDB storage saves many chats in a few large writes instead of one write per chat.
- A bot that was offline fetches the missed messages of a channel 1,000 updates at a time, so it needs less memory.
- Users a call or a message mentions and the client hasn't met yet are looked up in one request.
- `run` takes updates in a task of its own on a multi-thread runtime, so filters and stop hooks don't see a
  `task_local!` value or a tracing span put around it.
- After `disconnect` or `close`, the client lets go of its handlers, and warnings from then on go to stderr.
- `stop` during `recover_gaps` ends it with `Error::Disconnected`, and a `stop` before `run` skips the first catch-up.
  A `stop` during catch-up no longer waits for a server that doesn't answer: the channels still to be fetched are given
  up on after 5 seconds without an answer, or at the `stop_with_timeout` deadline. They are reported as
  `UpdatesSkipped`, as are channels waiting for a retry when `stop` comes.

### Fixed

- A business request sent again under a new key and then moved to another data center gets a new key there too.
- A chat's stored username and phone number stay when Telegram later sends only its access hash. With `HybridStorage`,
  this holds for the chats its local side has.

## [0.5.0] - 2026-12-30

Each breaking change below is marked **Breaking:** and says how to update code written for 0.4.0.

### Added

- `Client::set_bot_settings` changes the bot's own settings, such as inline mode, privacy mode and forum topics, which
  is Bot API 10.5's `setMySettings`. `enums::CallbackQueryMode` picks how callback queries arrive.
- Telegram API layer 239: 48 new functions, among them feeds, AI agents and TON staking.
- `FileLocation` implements `FromStr`, so a file id can be read with `parse`.
- `random_id` on the message sends (text, media, albums, forwards, copies and inline results), so one that timed out can
  be repeated without posting twice. The messages of an album or a forward get ids counted from it. Not over the Bot
  API, and not on ephemeral messages, stories or quick replies.
- `Message::is_forward`, true for every forward, also one whose origin Telegram doesn't tell.
- `edit_inline_media`, and `CallbackQuery::edit_message_media` on an inline message, take a new file: it is stored on
  Telegram first, without a message. Not over the Bot API.
- `InlineMessageId::owner_id`, `message_id` and `access_hash`.
- `CallbackQuery::message_thread_id`: the forum topic of the message a button was pressed on. Over MTProto it is read
  from the message cache.
- `reply_markup` and `min_interval` on `stream_message` and `stream_rich_message`: buttons on the last message, and
  the least time between two drafts.
- `get_slow_mode`: a supergroup's delay between messages and when the account may send next.
- `get_chat_history(..).fetch_extras(false)` and `get_messages_without_extras` skip the lookups that `fetch_replies`,
  `fetch_topics`, `fetch_stories` and `fetch_stickers` ask for.
- `StickerSetRef::dice` names the sticker set of a dice emoji, `Sticker::set_title` the title of a sticker's set.
- `MessageReactions::recent_reactions`: who reacted last, and with what.
- `ChatPhoto::stripped_thumbnail`: the tiny preview of a profile photo, without a download.
- `RetryContext::slow_mode_wait` tells a chat's slow mode apart from a FLOOD_WAIT.
- Test kit: `TestUpdate::pre_checkout_query` with its builder `TestPreCheckoutQuery`, `TestMessage::successful_payment`
  and `refunded_payment`, and `TestBuilder::fetch_replies`.
- `Photo::parse` (`unstable-raw`).
- `Client::remember_peers` (`unstable-raw`) keeps the users and chats of a raw answer, so later calls can name them by
  id.
- `variant_name` on every raw enum: the variant's name, such as `MessageMediaPhoto`, without matching each one.
- `AppConfig::limit`: a limit for accounts with or without Premium, by name.
- `on_unhandled_update` takes the chat and text filters, such as `filters::text()`.
- Plugins, in beta behind the `plugins` feature: `Client::plugin` adds a ready-made feature in one line, and the
  `Plugin` trait lets anyone write one, with handlers, middleware around the whole bot, start and stop hooks,
  background work and a look at what the client sends. Fifteen come with it: `Admins`, `Albums`, `AutoDelete`,
  `Broadcast`, `Calls`, `Captcha`, `ErrorReports`, `FloodLimit`, `ForceJoin`, `I18n`, `Menus`, `Pager`, `Scheduler`,
  `Sessions` and `SuggestCommand`. A plugin's `Setup::gate` looks at an update before vaegram parses it, so an update no
  handler wants stays cheap.

### Changed

- **Breaking:** the raw API (`vaegram::raw`, what `Client::invoke` sends) follows layer 239 rather than 234.
  `base::Update` and `base::WalletTransactionPeer` gain variants, so an exhaustive `match` over either needs the new
  arms, and struct literals of the types and functions Telegram extended need the new fields: a new optional field is
  `None`, a new flag `false`.
- Recordings and call JSON also cut SIM binding calls and the API key in `agent.connect`.
- Over MTProto, a message that fails with a 500 `INTERDC_*` error, trouble between Telegram's own data centers, is sent
  again up to three times by default, with the same `random_id`.
- A file transfer that can open no connection at all, because each is refused or unreachable, dials twice more, after 1
  and 2 seconds, before it fails.
- Bot API mode: common errors get their MTProto names, so the `Error::is_*` helpers match. **Breaking:** code that
  compares names must follow, for example `BOT_WAS_BLOCKED_BY_THE_USER` is now `USER_IS_BLOCKED`, and
  `MESSAGE_TO_EDIT_NOT_FOUND` is `MESSAGE_ID_INVALID`.
- Bot API mode: a press on a business message arrives as `UpdateBusinessBotCallbackQuery`, as over MTProto.
- Bot API mode: another `getUpdates` of the same bot, or three polls in a row that failed, is reported as
  `ClientEvent::DifferenceFailed`.
- Bot API mode: `run` tells Telegram which updates it took before it returns, which can take up to 5 seconds.
- Reading updates, matching commands, parsing HTML and Markdown, and unpacking compressed answers take less time and
  memory. Many open conversations no longer slow down every update.
- Downloads to a file or to memory ask for all their first parts at once.
- A bot's uploads of 8 MiB or more go at up to 20 MiB/s by default, as its downloads do; it was 19.5 MiB/s.
- Once Telegram no longer knows the session's key, every later request fails with that error, `Transport(404)`, and no
  longer with `Disconnected`.

### Fixed

- Bot API mode: a text message into a private chat's topic lands in the topic; Telegram refused it before.
- Bot API mode: a forward or copy of several messages that meets a FLOOD_WAIT goes on after it; it sent the ones before
  it again.
- Bot API mode: a message can be edited into a rich message.
- Bot API mode: `get_star_transactions` marks refunds.
- Bot API mode: a sent ephemeral message has its own id; it was always 0.
- `answer_ephemeral` with `replace_callback_query_message` works for a button on an inline or guest message. In Bot API
  mode it works there without `replace_callback_query_message` too.
- The docs of `answer_ephemeral` say that the press still needs `answer`; they said that the message answers it.
- `RichButton` keeps the custom emoji icon of its keyboard button.
- Requests sent again after a new salt or a new session keep their order, and only the lost ones are sent again.
- A request given up on before it went out, as after a timeout during a reconnect, is no longer sent.
- A slow link that is still bringing a big answer is no longer taken for dead, and neither is a connection whose answer
  the program was too busy to read.
- A server that refuses every connection with -429 is dialed less and less often.
- Setting the computer's clock back no longer shuts out the server's messages for minutes.
- A large download no longer hangs beside a stream nobody reads, and one goes on after its data center lost the key.
- Edits and deletions skipped after a long time away no longer leave old messages in the message cache.
- A widget that changes in a channel no longer moves the account's own update counter.
- `Text::split` ends on an entity that starts inside an emoji, and unclosed `<a:` tags no longer make parsing slow.
- `get_messages` with the same id twice fills both places.
- `click` on a reply button in a forum topic answers in that topic.
- A storage engine that fails no longer starts a full write for each new user, and one that never answers no longer
  keeps `run` from returning.
- A name a user gave up no longer finds them until the next save, and a slow lookup no longer brings back older data.
- `connect` can be tried again right after it failed: the session file's lock is let go of first.
- Bot API mode: a handler that stops the bot no longer gets the same update again at the next start.
- Bot API mode: update ids that start again lower after a quiet week are followed.
- Bot API mode: a FLOOD_WAIT on an album, a media edit, a copy, a deletion or a download is slept off too.
- Webhooks: an update whose request Telegram gave up on is taken when it comes again, and one that comes while the bot
  stops is left to Telegram.

## [0.4.0] - 2026-12-05

Each breaking change below is marked **Breaking:** and says how to update code written for 0.3.0.

### Added

- **Dialogues:** the `dialogue` module keeps a multi-step flow's state in a storage between updates, so it carries
  on after a restart with a persistent one: `DialogueRouter`, `Dialogue`, the `DialogueMemoryStorage` and
  `JsonFileStorage` (feature `dialogue-json`) stores, the scope and timeout settings, and the state filters
  `filters::state`, `state_is`, `any_state` and `no_state`.
- **Conversations:** `Client::conversation` registers a multi-step flow written as one async function, and
  `Client::enter_conversation`/`exit_conversation` start and end it. `Conversation` awaits each next answer with
  `wait`, `wait_for`, `wait_for_callback_query` and the other `wait_*` methods, or reads a typed value with
  `form()`, so no step is replayed after it runs.
- **Routers and middleware:** `Router` groups handlers into modules, nests other routers, takes outer and inner
  middleware, and provides values that handlers receive as `Dep` arguments. `include_router` adds a router to a
  client or another router.
- **Commands:** the `commands::BotCommands` trait parses `/command` text into an enum, with its error and help
  text; feature `macros` adds `#[derive(BotCommands)]`, which writes that trait from an enum and reads its
  `#[command(rename_rule, prefix, prefixes, case_sensitive, ...)]` settings and each variant's
  `#[command(rename, aliases, description, hide)]`.
- **Keyboard builders:** `InlineKeyboardMarkup` and `ReplyKeyboardMarkup` gain chained `button`, `buttons`,
  `callback`, `url`, `text` and `row` methods, which add to the last row or start the next one; empty rows are
  skipped when sent.
- **Bot API mode (experimental: it may change in any 0.4.x release):** feature `bot-api` adds `bot_api::BotApi`, a
  raw client for the HTTPS Bot API, and `ClientBuilder::bot_api`, which sends the whole friendly `Client` through it.
  Updates come from `getUpdates` with `run`, or from a webhook: `Client::webhook` builds a receiver that checks the
  secret token and drops a repeated delivery, `delete_webhook` switches back, and `get_webhook_info` shows the
  webhook's state. Feature `webhook-server` adds `bot_api::Webhook::serve`, a built-in HTTP server for it.
- **Bot API 10.5 types:** `bot_api::raw` holds the 426 types and 194 methods of Bot API 10.5, and requests that upload
  files go out as multipart. Telegram's errors come back as `Error::Rpc`, with `retry_after` on `FLOOD_WAIT`.
- **Per-chat send limits:** `ChatRateLimits` caps what goes to any one chat (a message a second, and 20 a minute in a
  group). `RateLimits::per_chat` and `no_per_chat` turn it on and off, `RateLimits::user_account` is the default a
  user account gets, and `daily_limit` caps a category for 24 hours.
- **Test kit:** the `test` module runs a bot without Telegram: `Client::recording` answers the common bot requests
  itself and records what was sent, `Client::scripted` answers request by request, `TestBuilder` sets the account
  first, and `CallRecorder::feed`/`push_stream` hand it updates built from `TestMessage`, `TestCallbackQuery` and
  `TestUpdate`.
- **New handlers:** `on_draft`, `on_new_login`, `on_service_notification`, `on_transcription` and
  `on_unhandled_update`; the `Update` an unhandled update arrives as names its `UpdateKind`.
- Feature `full`: turns on every optional feature at once, so `--features full` builds the whole crate.
- Feature `serde`: `serde::Serialize` for the friendly types users receive (`Message`, `User`, `Chat`, events, ...),
  so they can be logged or stored as JSON.
- `invite_users_to_bot`, `WriteAccessAllowed::inviter`, and `ChatSettings::bot_inviter`/`bot_owner` for bot invites
  and their owners.
- `SentGuestMessage::edit_text` and `edit_reply_markup` edit an inline bot's guest answer after it was sent.
- 27 helpers for calls that had only the raw API: among them `set_chat_available_reactions`,
  `get_messages_reactions`, `report_reaction`, `get_fact_check`, `toggle_peer_translations`,
  `set_default_history_ttl`, `toggle_sponsored_messages`, `get_notify_exceptions`, `edit_close_friends`,
  `get_emoji_groups` and `get_premium_gift_code_options`.
- `check_search_posts_flood`, `check_sticker_set_name`, `get_config`, `cached_message`, `Client::invoke_for_chat`,
  and `Client::business` (`unstable-raw`).
- `escape_html` and `escape_markdown` at the crate root, for text that must not be read as formatting.
- New `Error` helpers for `PEER_FLOOD`, `AUTH_KEY_DUPLICATED`, `FROZEN_METHOD_INVALID`,
  `PRIVACY_PREMIUM_REQUIRED`, `QUOTE_TEXT_INVALID`, `EFFECT_ID_INVALID` and `EFFECT_CHAT_INVALID`, and
  `From<RpcError> for Error`.
- `Client::stop_with_timeout`, which stops the client and gives its running handlers until the deadline, and
  `Client::close`, which stops the client and saves and closes its storage in place of blocking the thread.
- `KeyboardButton::with_contact`, `with_location`, `with_managed_bot`, `with_users`, `with_chat`, `with_poll` and
  `with_web_app` build a button that sends or opens exactly one thing, instead of setting a request field by hand.
- Typed errors for vaegram's own failures: `Error::MissingDependency(..)`, `Error::Conversation(ConversationError)`
  and `Error::ChatMigrated { chat_id }`; `Error::Other` stays for a handler's own error, and
  `Error::downcast_ref` still looks only inside it.
- `CommandDescription::owned` and `CommandDescriptions::owned` let a command set built at run time write its help
  text: `CommandDescription::aliases` takes any iterator of strings, and the derive keeps its literals static.
- Telegram API layer 234: 11 new functions, forum topics in the difference and in dialog replies, and the changed
  literals.
- **Member filters:** `filters::member_change(old, new)` and `my_member_change` match a membership change on both
  sides, each side a `MemberQuery` (`In`, `Out`, `Unrestricted`, `Admin`, `NotAdmin`, `RestrictedMember`,
  `RestrictedNonMember` or a `Raw` status) or a list of them; `ChatMember::is_in` asks the same of one member.
- `InlineKeyboardMarkup::validate`, `ReplyKeyboardMarkup::validate` and `ForceReply::validate` check a keyboard
  against Telegram's documented limits (callback data 1-64 bytes, `pay` and game buttons first in the first row, a
  1-64 character placeholder) and name the offending button or value in the new
  `Error::InvalidKeyboard { row, button, text, reason }`.

### Changed

- **Breaking:** `User::has_topics_sidebar` is now `User::has_topic_sidebar`, and `User::inline_needs_location` is now
  `User::needs_inline_query_location`, matching Bot API 10.5; rename the field reads.
- **Breaking:** `TransactionPartner::AffiliateProgram`'s `sponsor_user` is `Option<User>` instead of `User`: a
  commission can arrive with no sponsoring bot named, which 0.3.0 had no way to say. Match it as `Some(user)`.
- `bot_api::raw` is documented as exempt from semver: a Bot API update may add or change a raw type, field or method
  in any 0.4.x release.
- **Breaking:** the raw API (`vaegram::raw`, what `Client::invoke` sends) follows layer 234 rather than 233. The
  friendly types it changed are `#[non_exhaustive]`, so only raw code breaks. `base::MessageAction` gains
  `MessageActionStarGiftOnchainOffer` and `MessageActionBotInvite`, and `base::WalletTransactionPeer` gains
  `WalletTransactionPeerOnchainGift`, so an exhaustive `match` over either needs the new arms. Struct literals need
  the new fields of `functions::messages::GetForumTopics` (`icon_emoji_id`, `closed`),
  `functions::payments::GetResaleStarGifts` (`ton_only`, `fragment_only`) and the types `CommunityFull`, `Config`,
  `DraftMessage`, `DraftMessageEmpty`, `MessageActionGramTransfer`, `PageBlockBlockquoteBlocks`, `PeerSettings`,
  `StarGiftUnique`, `UpdateChannelTooLong`, `WalletTransaction`, `messages::Dialogs`, `messages::DialogsSlice`,
  `messages::ForumTopics`, `messages::PeerDialogs`, `updates::ChannelDifference`,
  `updates::ChannelDifferenceTooLong`, `updates::Difference` and `updates::DifferenceSlice`: a new optional field
  is `None`, a new flag `false`.
- **Breaking:** `CallbackQuery::answer_ephemeral` now returns `SendEphemeralMessage` instead of `Result<...>`. A
  button on an inline message is accepted: the request names no chat, and it refuses media, `reply_to` and
  `message_thread_id` when awaited rather than up front.
- **Breaking:** `RichBlock::expandable_blockquote` takes the blocks to quote (`impl IntoIterator<Item = RichBlock>`)
  instead of one `RichText`, so the quote can hold pictures and widget blocks like Bot API 10.5 does. To match,
  `RichBlockKind::ExpandableBlockQuote` holds `blocks: Vec<RichBlock>` in place of `text`; a plain text quote reads
  as one paragraph block.
- **Breaking:** `Message::reply_sticker`, `Message::answer_sticker`, `Story::reply_sticker` and `SendSticker` take a
  `StickerSource`; a `FileSource` still converts into it.
- **Breaking:** `InputSticker::existing` takes an `impl ExistingSticker` instead of an `impl Into<FileLocation>`.
  Every argument 0.3.0 took still works, and a `Sticker` or `Document` now names its own format. Code that passes on
  its own `impl Into<FileLocation>` converts it first: `let file: FileLocation = file.into();`.
- **Breaking:** `Client::get_app_config` returns an `AppConfig` instead of the `Json`: it keeps the last
  configuration and only asks Telegram whether it changed. `AppConfig::get` reads one value, and
  `config.json().clone()` gives back the 0.3.0 `Json`.
- **Breaking:** `Client::transcribe_audio` returns a `Transcription` instead of a `TranscribedAudio`. It reads as the
  `TranscribedAudio` through `Deref`, and its `wait` waits for a pending transcription's final text; `(*t).clone()`
  gives back the 0.3.0 value.
- **Breaking:** `Client::delete_messages` returns a `DeleteMessages` request instead of a future, with `revoke(false)`
  to delete only for this account. `.await` works as before; code that keeps the future to await later calls
  `IntoFuture::into_future` on the request first.
- **Breaking:** `Client::get_sticker_set` takes an `impl Into<StickerSetRef>` instead of a `&str`, so it also takes
  `Sticker::set_ref` and `StickerSet::set_ref`. A `&str`, `String` or `&String` converts; dereference anything else
  to a `&str` first.
- **Breaking:** `ChatAction` is no longer `Copy`: the new `EmojiInteraction` and `EmojiInteractionSeen` actions carry
  text. `.clone()` an action that is used more than once.
- **Breaking:** `ClientEvent` gains variants, among them `HandlerPanicked`, `UpdatesDropped` and `UpdatesSkipped`, so
  exhaustive `match`es over it need the new arms. A panicking handler is reported through `ClientEvent` instead of
  ending update delivery.
- Per-chat limits are on for user accounts by default: a message a second per chat, and 20 a minute in a group. A
  `FLOOD_WAIT` or `SLOWMODE_WAIT` a call sleeps off holds that chat back and no other. Bots keep the Bot API-speed
  category limits and no per-chat limit unless they ask for one.
- `ReplyKeyboardMarkup::default()` now turns `resize` on, like `new([])`; build it with
  `ReplyKeyboardMarkup::default().resize(false)` to keep the old default.
- Closing a client now ends its handlers cleanly and waits for the connection; a handler still running at a
  `stop_with_timeout` deadline is cancelled and reported with `Error::Timeout`.
- Forum topics carried by differences, dialogs and message pages are cached, so a page of messages or a dialog no
  longer resolves the same topic again.
- A packet that fails decryption or the MTProto checks now closes the connection and re-dials, as Telegram's
  security guidelines recommend; the reconnect resends the pending requests, which then complete.
- A session string, or a session file record, whose auth key is all zero is refused when it is read, instead of
  reaching the data center and failing there with `Transport(404)`. A session with no connection (offline, Bot API
  mode, the test kit) has no auth key: the string it exports is refused when read back, and a stored session holding
  such a client's key, in any storage engine, is refused when a client would connect with it, both with
  `Error::InvalidSession("session string has no real auth key; log in again")`.
- A user account without Premium uploads a file of 8 MiB or more on 8 connections with one part in flight on each,
  instead of 4 with two on each, unless its DC is 2 or 4. The same 4 MiB is in flight either way.
  `ClientBuilder::upload_connections` still sets the count, with two parts on each as before.
- A download of known size by a user account without Premium keeps two chunks in flight on each of its 4 connections
  instead of one: 4 MiB rather than 2 MiB. Premium downloads, a bot's, and those a CDN serves go as before.
- Sending or editing a message, or answering an inline query, with a keyboard that breaks the limits `validate`
  checks now fails with `Error::InvalidKeyboard` before any request is made, including name lookups and uploads,
  instead of with a `400` error from Telegram. `RichButton::new` and `TextButton::action` refuse callback data
  outside 1-64 bytes with `Error::InvalidArgument`.

### Removed

- The text-only `RichBlock::expandable_blockquote(text)` constructor and the `Result`-returning
  `CallbackQuery::answer_ephemeral` are gone; use the block-based constructor and await the returned request, as
  under Changed.

### Fixed

- Ephemeral-message callback taps are answered on the right query, and a guest query's answer can be edited after
  it was sent.
- Markdown written from a quote that ends in a line break keeps the last empty `>` line, so parsing and writing it
  back no longer loses the quote.
- Update tracking no longer loses or repeats updates, and clients close their connection and tasks cleanly.
- Pagination stops at the end instead of looping, impossible peer ids are refused, a chat stuck busy is unfrozen,
  and a bad `msg_id` is recovered from.
- The Bot API client maps Telegram's errors to `Error::Rpc` and keeps `retry_after` as `FLOOD_WAIT`, and uploads a
  file as multipart when a method takes one.

### Security

- The key exchange and the two-step password step refuse a DH generator that does not generate the prime-order
  subgroup, as the MTProto spec requires.
- `pq` must split into two distinct primes; squares and other composites are refused.
- A file id unpacks to at most 1 KiB and may not carry bytes after its fields.
- The Bot API webhook receiver refuses any request that does not carry the secret token, and answers as soon as the
  update is queued so a slow handler does not cause a retry.

[0.5.1]: https://github.com/rjriajul/vaegram/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/rjriajul/vaegram/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/rjriajul/vaegram/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/rjriajul/vaegram/releases/tag/v0.3.0
