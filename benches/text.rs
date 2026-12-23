//! Parsing and splitting formatted text, one `send_message` from its builder to the sent `Message`, and an update that
//! reaches a client with many open conversations, without a network: `cargo bench --bench text`. Each case names its
//! allocations; "hostile" is markup written to make a parser scan the text again and again.

#[path = "support/timing.rs"]
mod timing;

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};

use vaegram::dialogue::{Dialogue, DialogueMemoryStorage, DialogueRouter};
use vaegram::enums::ParseMode;
use vaegram::prelude::*;
use vaegram::test::{CallRecorder, TestMessage, TestUser};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call goes to the system allocator as it came.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn bench(name: &str, mut f: impl FnMut()) {
    f();
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    f();
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
    timing::bench(&format!("{name:<34} {allocations:>6} allocs"), f);
}

const HTML: &str = "<b>Order 42</b> is <i>on its way</i>, 😀 see <a href=\"https://example.com/o/42\">the page</a>.\n";
const MARKDOWN: &str = "**Order 42** is __on its way__, 😀 see [the page](https://example.com/o/42).\n";
const PLAIN: &str = "Order 42 is on its way and should reach you tomorrow before noon, says the shop.\n";

fn parse(name: &str, text: &str, mode: ParseMode) {
    bench(name, || {
        black_box(Text::parse(black_box(text), mode));
    });
}

fn parsing() {
    parse("html short", HTML, ParseMode::Html);
    parse("markdown short", MARKDOWN, ParseMode::Markdown);
    parse("default short", MARKDOWN, ParseMode::Default);
    // About one full message, 4096 units.
    parse("html 4K", &HTML.repeat(40), ParseMode::Html);
    parse("markdown 4K", &MARKDOWN.repeat(50), ParseMode::Markdown);
    parse("default 4K", &MARKDOWN.repeat(50), ParseMode::Default);
    parse("html 4K, no markup", &PLAIN.repeat(50), ParseMode::Html);
    parse("markdown 4K, no markup", &PLAIN.repeat(50), ParseMode::Markdown);

    for kib in [4, 64] {
        let hostile = |unit: &str| unit.repeat((kib << 10) / unit.len());
        parse(&format!("hostile {kib}K <a"), &hostile("<a "), ParseMode::Html);
        parse(&format!("hostile {kib}K <a:"), &(hostile("<a:") + ">"), ParseMode::Html);
        parse(&format!("hostile {kib}K [a](<"), &hostile("[a](<"), ParseMode::Default);
        parse(&format!("hostile {kib}K links and bold"), &hostile("[a](u)**b** "), ParseMode::Markdown);
    }

    let long = Text::from_html(&HTML.repeat(700));
    bench("split 64K into messages", || {
        black_box(black_box(&long).split(4096));
    });
    let text = Text::from_html(&HTML.repeat(40));
    bench("to_html 4K", || {
        black_box(black_box(&text).to_html());
    });
}

fn sending(runtime: &tokio::runtime::Runtime) {
    let (client, recorder) = runtime.block_on(async { Client::recording() });
    recorder.know_user(TestUser::new(7));
    let keyboard = InlineKeyboardMarkup::new([
        vec![InlineKeyboardButton::callback("Yes", "yes"), InlineKeyboardButton::callback("No", "no")],
        vec![InlineKeyboardButton::url("Open", "https://example.com")],
    ]);
    bench("send_message plain", || {
        runtime.block_on(async { client.send_message(7, "Hello there").await.unwrap() });
        recorder.take_calls();
    });
    bench("send_message html", || {
        runtime.block_on(async { client.send_message(7, HTML).html().await.unwrap() });
        recorder.take_calls();
    });
    bench("send_message html, keyboard", || {
        let request = client.send_message(7, HTML).html().reply_markup(keyboard.clone());
        runtime.block_on(async { request.await.unwrap() });
        recorder.take_calls();
    });
}

async fn one(recorder: &CallRecorder, user: i64) {
    recorder.dispatch(TestMessage::private(user, "hello there")).await;
    recorder.settle().await;
    // A conversation's task takes its update on its own turn.
    tokio::task::yield_now().await;
}

fn conversations(runtime: &tokio::runtime::Runtime) {
    for open in [0, 100, 5000] {
        let (client, recorder) = runtime.block_on(async { Client::recording() });
        client.conversation("wait", |mut conv: Conversation, _: Message| async move {
            while conv.wait().no_timeout().await.is_ok() {}
            Ok(())
        });
        client.on_message(filters::command("start"), |msg| async move {
            msg.client().enter_conversation("wait", msg.clone())
        });
        client.on_message(filters::all(), |_| async { Ok(()) });
        runtime.block_on(async {
            for user in 0..open {
                recorder.dispatch(TestMessage::private(1000 + user, "/start")).await;
            }
            recorder.settle().await;
        });
        bench(&format!("other chat, {open} conversations"), || runtime.block_on(one(&recorder, 7)));
        if open > 0 {
            bench(&format!("own chat, {open} conversations"), || runtime.block_on(one(&recorder, 1000)));
        }
    }
}

fn dialogues(runtime: &tokio::runtime::Runtime) {
    let (client, recorder) = runtime.block_on(async { Client::recording() });
    let mut flow = DialogueRouter::new("form", DialogueMemoryStorage::<Vec<String>>::new());
    flow.on_message(filters::no_state(), filters::command("start"), |_, dlg: Dialogue<Vec<String>>| async move {
        dlg.set(vec!["an answer given before".to_owned(); 10]).await
    });
    flow.on_message(filters::any_state(), filters::text(), |_, _| async { Ok(()) });
    client.include_router(flow.into_router());
    runtime.block_on(async {
        recorder.dispatch(TestMessage::private(7, "/start")).await;
        recorder.settle().await;
    });
    bench("dialogue step, 10 strings of state", || runtime.block_on(one(&recorder, 7)));
    bench("dialogue, no state", || runtime.block_on(one(&recorder, 8)));
}

fn main() {
    timing::header();
    parsing();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    sending(&runtime);
    conversations(&runtime);
    dialogues(&runtime);
}
