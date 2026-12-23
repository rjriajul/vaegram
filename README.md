<div align="center">

# vaegram

**A Telegram MTProto client in Rust, for bots and user accounts**

[Documentation](https://docs.rs/vaegram) • [Examples](examples) • [Releases](https://github.com/rjriajul/vaegram/releases)

[![Crates.io](https://img.shields.io/crates/v/vaegram)](https://crates.io/crates/vaegram)
[![Docs.rs](https://img.shields.io/docsrs/vaegram)](https://docs.rs/vaegram)
[![Downloads](https://img.shields.io/crates/d/vaegram)](https://crates.io/crates/vaegram)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)](https://www.rust-lang.org)
[![License](https://img.shields.io/github/license/rjriajul/vaegram)](https://github.com/rjriajul/vaegram/blob/main/LICENSE)

</div>

```rust
use vaegram::prelude::*;

#[tokio::main]
async fn main() -> Result<()> {
    let app = Client::builder("my_bot", 12345, "0123456789abcdef0123456789abcdef")
        .bot_token("123456:ABC-DEF")
        .start()
        .await?;

    app.on_message(filters::command("start") & filters::private(), |msg| async move {
        msg.answer("Hello from vaegram!").await?;
        Ok(())
    });

    app.run().await
}
```

vaegram talks to Telegram's main API over [MTProto](https://core.telegram.org/mtproto), the protocol the official
apps use. A bot can use it in place of the Bot API, and a user account can use it as a custom client. The transport,
encryption and session are written from scratch in Rust, and the types for every function of API layer 239 are
generated from Telegram's schema.

## Features

- Bot login with a token, and user login with a phone code, a 2FA password or a QR code.
- `on_*` handlers and hooks, with filters you combine with `&`, `|` and `!`.
- Conversations with `ask`, `listen`, `wait_for_click` and next-step handlers.
- Friendly methods for chats, messages, media, stories, payments, gifts and business accounts, and `invoke` for
  any raw function.
- HTML widgets over MTProto: bots send widgets and answer queries; user accounts read widgets, send queries and
  poll shared data. Shared-widget copies retain their id. Rendering HTML requires a host application.
- A session file that keeps the login, the chats the client has seen and the update state, so a restart picks up
  the updates it missed. SQLite, redb, PostgreSQL, Redis, MongoDB, S3 and Vault storage come behind cargo features.
- Transfers that survive a dead connection, a server error or a FLOOD_WAIT. Uploads, and downloads of a file whose
  size is known, go over several connections, and of those a bot's transfers of 8 MiB or more are paced at what
  Telegram allows a bot (about 20 MB/s each way, measured with one bot; chunks served by a CDN are not paced).
- Rate limiting, FLOOD_WAIT retries, and reconnects that fill update gaps.
- An observer for every request, events for failures, and recorded traffic you can replay in tests.
- Plugins (beta): menus, broadcasts, a captcha, forced joins, translations and ten more, each added in one line.
- The `serde` cargo feature makes the types you receive (`Message`, `User`, `Chat`, events, ...) `Serialize`, so you can
  log or store them as JSON.
- Crypto from [WarpCrypto](https://github.com/rjriajul/WarpCrypto).

## Installing

```toml
[dependencies]
vaegram = "0.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

vaegram needs Rust 1.85 or newer. The `vae` crate is the same library under a shorter name: `vae = "0.4"`, then
`use vae::Client;`.

Get an `api_id` and `api_hash` from [my.telegram.org](https://my.telegram.org). A bot also needs a token from
[@BotFather](https://t.me/BotFather).

> A bot that ran on the cloud Bot API (`api.telegram.org`) first must call `logOut` there once. Until then Telegram
> keeps sending its updates to the Bot API and an MTProto login receives none.

## Logging in as a user

Leave out `.bot_token(..)` and `start()` asks for the phone number, the login code and the 2FA password:

```rust
let app = Client::builder("my_account", api_id, api_hash).start().await?;
let me = app.get_me().await?;
println!("Logged in as {}", me.first_name);
app.send_message("me", "Hello from vaegram").await?;
```

## Examples

Buttons and callback queries ([examples/demo_bot.rs](examples/demo_bot.rs)):

```rust
app.on_message(filters::command("menu"), |msg| async move {
    let keyboard = InlineKeyboardMarkup::default().callback("Yes", "yes").callback("No", "no");
    msg.answer("Pick one").reply_markup(keyboard).await?;
    Ok(())
});

app.on_callback_query(filters::all(), |query| async move {
    query.answer().text(format!("You pressed {}", query.data)).await?;
    Ok(())
});
```

A question and its answer:

```rust
app.on_message(filters::command("name"), |msg| async move {
    let answer = msg.client().ask(msg.chat.id, "What's your name?").filter(filters::text()).await?;
    answer.reply(format!("Hi {}", answer.text())).await?;
    Ok(())
});
```

Raw API calls and Telegram errors:

```rust
use vaegram::raw::functions;

let config = app.invoke(&functions::help::GetConfig {}).await?;

match app.send_message(chat_id, "hi").await {
    Err(e) if e.is("CHAT_WRITE_FORBIDDEN") => println!("no rights to write there"),
    Err(e) if e.flood_wait().is_some() => println!("rate limited"),
    other => { other?; }
}
```

Chat ids follow the Bot API: users are positive, groups negative, and channels start with `-100`. A method that takes
a chat also accepts `"me"`, `"@username"`, a `t.me` link, or a `&Chat`, `&User` or `&Message`.

## Sessions

The first run logs in and writes `my_bot.session`, and later runs reuse it. One client at a time can open a session
file. `.in_memory()` keeps nothing on disk, `.storage_engine(..)` stores the session anywhere, and
`export_session_string()` puts the login in a single line for an environment variable.

> A session file or string is the login itself. Anyone who has it is logged in as that account, so never commit or
> share it.

## Plugins

With the `plugins` feature, a plugin adds a ready-made feature to a bot in one line. The feature is in beta: it may
change in any release.

```rust
app.plugin(FloodLimit::per_user(5).per(Duration::from_secs(3)))?;
app.plugin(ForceJoin::new(["@my_channel"]))?;
app.plugin(AutoDelete::new().sent_in_groups(Duration::from_secs(60)))?;
```

| Plugin | What it does |
|---|---|
| `Admins` | Tells whether a user is an admin of a chat, and remembers it for a while |
| `Albums` | Hands the photos of an album to one handler together |
| `AutoDelete` | Deletes what the bot sends in groups, and commands sent to it, after a while |
| `Broadcast` | Sends one message to many chats, paced, and lists the chats that are gone |
| `Calls` | Places and answers phone calls of a user account: everything but the audio |
| `Captcha` | Has new members of a group press the right button before they can write |
| `ErrorReports` | Sends the bot's errors to its owner on Telegram |
| `FloodLimit` | Ignores a user who sends too much |
| `ForceJoin` | Has users join your channels before the bot answers them |
| `I18n` | Answers each user in their language |
| `Menus` | Button menus with pages, submenus and a back button |
| `Pager` | Long lists with buttons to turn the page |
| `Scheduler` | Runs jobs every so often, every day at a time, or once later |
| `Sessions` | Keeps your own data for each user or chat |
| `SuggestCommand` | Answers `/strat` with "Did you mean /start?" |

To write your own, implement `Plugin`: a name, and an `install` function that asks for handlers, middleware, values,
hooks and background work. [examples/plugins.rs](examples/plugins.rs) has a bot with several plugins, one of its own
among them.

## Bot API

With the `bot-api` feature, a bot can talk to Telegram over the HTTP Bot API instead of MTProto. The feature is
experimental: it may change in any 0.4.x release. Swap `.bot_token(..)` for `.bot_api(..)`; methods, types, filters
and handlers stay the same:

```rust
let app = Client::builder("my_bot", api_id, api_hash).bot_api(token).start().await?;
```

Updates come one of two ways, never both: Telegram refuses `getUpdates` while a webhook is set.

- **Polling** (the default): `app.run()` long-polls `getUpdates`. It needs no public address. If a webhook is set,
  `run` ends with Telegram's 409 error; it never removes the webhook itself. Call `app.delete_webhook()` to switch.
- **Webhook**: Telegram posts each update to your HTTPS URL. `app.webhook(secret)` makes a receiver that refuses
  any request without that secret token, and answers as soon as the update is queued, so slow handlers don't cause
  retries. It also drops an update Telegram delivers again, if that receiver (or a clone of it) queued it among the
  last 4096 in the same process; a restart or a second receiver doesn't remember it. `register(url)` sets the
  webhook with the same secret.

The built-in server (feature `webhook-server`) listens over plain HTTP and serves at most 256 connections at once.
Keep it behind a reverse proxy that terminates TLS, reachable only from that proxy:

```rust
let webhook = app.webhook(std::env::var("WEBHOOK_SECRET")?)?;
webhook.register("https://bot.example.com/telegram").await?;
webhook.serve("127.0.0.1:8080").await?; // runs the handlers until `app.stop()`
```

To use your own HTTP server, pass each request's body and headers to `handle`, answer with the status it returns,
and run the handlers with `webhook.run()`:

```rust
// Inside your POST route, with `body: Bytes` and `headers: HeaderMap`:
let status = webhook.handle(&body, &headers).await.status();
```

`app.get_webhook_info()` shows the webhook's URL, the updates waiting and the last delivery error.

## Testing offline

`.record("bot.rec")` writes everything a client sends and receives, and `session::Replay` serves that file back on
localhost. Your handlers then run against real Telegram traffic with no network or credentials.
[examples/replay_test.rs](examples/replay_test.rs) shows the whole loop.

## Development

```bash
cargo test --workspace                                         # offline tests
cargo test --features unstable-raw --test live -- --ignored    # live tests against Telegram
cargo bench --bench tl                                         # benchmarks
```

## License

[Apache-2.0](LICENSE). Use it, fork it, change it, ship it. Every copy and fork must keep the [NOTICE](NOTICE) file
crediting vaegram and Riajul, and may not use the vaegram or vae name to promote itself.
