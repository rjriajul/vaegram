<div align="center">

# vaegram

**A Telegram client in Rust, for bots and user accounts**

[Documentation](https://docs.rs/vaegram) • [Examples](https://github.com/rjriajul/vaegram/tree/main/examples) • [Changelog](https://github.com/rjriajul/vaegram/blob/main/CHANGELOG.md)

[![Crates.io](https://img.shields.io/crates/v/vaegram)](https://crates.io/crates/vaegram)
[![Docs.rs](https://img.shields.io/docsrs/vaegram)](https://docs.rs/vaegram)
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

vaegram speaks [MTProto](https://core.telegram.org/mtproto), the protocol of Telegram's own apps, so a bot needs no
Bot API server and a user account works too.

## Install

```bash
cargo add vaegram
cargo add tokio --features macros,rt-multi-thread
```

Get an `api_id` and `api_hash` from [my.telegram.org](https://my.telegram.org), and a bot token from
[@BotFather](https://t.me/BotFather). To log in as a user, leave out `.bot_token(..)`: `start()` then asks for the
phone number, the login code and the 2FA password.

A bot that already ran on `api.telegram.org` must call `logOut` there once, or its updates keep going there.

For a debug build folder less than half the size, add this to your bot's `Cargo.toml`. Panics in your dependencies
still show their line numbers:

```toml
[profile.dev.package."*"]
debug = "line-tables-only"
```

Debug builds also encrypt slowly, which shows in big transfers. These lines optimize only the encryption:

```toml
[profile.dev.package]
warpcrypto.opt-level = 3
sha2.opt-level = 3
```

A busy bot that mostly answers messages can run on one thread, with `#[tokio::main(flavor = "current_thread")]`. In our
benchmark that took about a quarter of the CPU per update, but the fastest downloads were almost half as fast. A
handler that blocks the thread then holds up the whole bot.

## What's in it

- Handlers, filters, routers, conversations and dialogues.
- Methods for chats, media, stories, payments, gifts and business accounts, and `invoke` for any function of API
  layer 239.
- FLOOD_WAIT retries, reconnects that fetch missed updates, and file transfers that carry on after a lost connection.
- Fifteen plugins (beta), such as menus, broadcasts, a captcha and flood limits, each added in one line.
- A test kit that runs your bot without Telegram, and recorded traffic to replay in tests.
- The HTTP Bot API and webhooks behind the same `Client` (experimental).

Most extras are cargo features; [docs.rs](https://docs.rs/vaegram) lists them. The
[examples](https://github.com/rjriajul/vaegram/tree/main/examples) are whole programs to start from.

## Sessions

The first run logs in and writes `my_bot.session`, and later runs reuse it. That file is the login itself: anyone who
has it is logged in as that account, so never commit or share it.

## License

[Apache-2.0](https://github.com/rjriajul/vaegram/blob/main/LICENSE). Every copy and fork must keep the
[NOTICE](https://github.com/rjriajul/vaegram/blob/main/NOTICE) file crediting vaegram and Riajul, and may not use the
vaegram or vae name to promote itself.
