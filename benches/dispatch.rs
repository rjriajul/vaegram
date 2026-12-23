//! What one update costs from the raw update to the end of its handler, without a network, and what each plugin adds:
//! `cargo bench --bench dispatch --features plugins`. "wanted" is a message a handler answers to, "unwanted" one that
//! no handler's filter takes, "press" a button press nobody handles. Time and allocations are per update, the best of
//! several rounds.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vaegram::dialogue::DialogueMemoryStorage;
use vaegram::plugins::{Admins, AutoDelete, ErrorReports, FloodLimit, I18n, Menu, Menus, Sessions, SuggestCommand};
use vaegram::prelude::*;
use vaegram::test::{CallRecorder, TestCallbackQuery, TestChat, TestMessage, TestUpdate, TestUser};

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

/// Updates fed before the handlers are waited for, as a busy bot gets them in one batch.
const BATCH: usize = 200;
const ROUNDS: usize = 60;
const GROUP: i64 = -1_000_000_000_020;

fn bot(plugins: impl FnOnce(&Client) -> Result<()>) -> (Client, CallRecorder) {
    let (client, recorder) = Client::recording();
    plugins(&client).unwrap();
    client.on_message(filters::command("start"), |_| async { Ok(()) });
    client.on_message(filters::command(["help", "about", "settings"]), |_| async { Ok(()) });
    client.on_callback_query(filters::data("go"), |_| async { Ok(()) });
    (client, recorder)
}

fn message(user: i64, text: &str) -> TestUpdate {
    TestMessage::in_chat(TestChat::supergroup(GROUP), TestUser::new(user), text).into()
}

fn press(user: i64) -> TestUpdate {
    TestCallbackQuery::new(user, GROUP, 5, "other").into()
}

async fn measure(recorder: &CallRecorder, update: impl Fn(i64) -> TestUpdate) -> (Duration, u64) {
    let (mut best, mut allocations) = (Duration::MAX, u64::MAX);
    for _ in 0..ROUNDS {
        let updates: Vec<TestUpdate> = (0..BATCH as i64).map(|n| update(100 + n)).collect();
        let (start, before) = (Instant::now(), ALLOCATIONS.load(Ordering::Relaxed));
        for update in updates {
            recorder.dispatch(update).await;
        }
        recorder.settle().await;
        best = best.min(start.elapsed());
        allocations = allocations.min(ALLOCATIONS.load(Ordering::Relaxed) - before);
        recorder.take_calls();
    }
    (best / BATCH as u32, allocations / BATCH as u64)
}

async fn case(name: &str, plugins: impl FnOnce(&Client) -> Result<()>) {
    let (_client, recorder) = bot(plugins);
    let wanted = measure(&recorder, |user| message(user, "/start")).await;
    let unwanted = measure(&recorder, |user| message(user, "hello there")).await;
    let pressed = measure(&recorder, press).await;
    print!("{name:<16}");
    for (time, allocations) in [wanted, unwanted, pressed] {
        print!(" {:>12} {allocations:>7}", time.as_nanos());
    }
    println!();
}

fn i18n() -> Result<I18n> {
    I18n::new("en").locale("en", "hello = Hello")?.locale("hi", "hello = Namaste")
}

fn menu() -> Menu {
    Menu::new("main").text("Pick one").submenu("About", Menu::new("about").text("About").back("Back"))
}

fn main() {
    let minute = Duration::from_secs(60);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    print!("{:<16}", "per update");
    for column in ["wanted ns", "unwanted ns", "press ns"] {
        print!(" {column:>12} {:>7}", "allocs");
    }
    println!();
    runtime.block_on(async {
        {
            // What feeding a test update costs by itself: no handler, so nothing is parsed for one.
            let (_client, recorder) = Client::recording();
            let (time, allocations) = measure(&recorder, |user| message(user, "hello there")).await;
            println!("{:<16} {:>12} {:>7} {:>12} {allocations:>7}", "no handler", "", "", time.as_nanos());
        }
        case("no plugin", |_| Ok(())).await;
        case("FloodLimit", |client| client.plugin(FloodLimit::per_user(u32::MAX))).await;
        case("Admins", |client| client.plugin(Admins::new())).await;
        case("AutoDelete", |client| client.plugin(AutoDelete::new().sent_in_groups(minute).commands(minute))).await;
        case("I18n", |client| client.plugin(i18n()?)).await;
        case("Sessions", |client| client.plugin(Sessions::<u32>::per_user(DialogueMemoryStorage::new()))).await;
        case("Menus", |client| client.plugin(Menus::new(menu()))).await;
        case("ErrorReports", |client| client.plugin(ErrorReports::to(1).include_text())).await;
        case("SuggestCommand", |client| client.plugin(SuggestCommand::new(["start", "help"]))).await;
        case("all of them", |client| {
            client.plugin(ErrorReports::to(1).include_text())?;
            client.plugin(FloodLimit::per_user(u32::MAX))?;
            client.plugin(Admins::new())?;
            client.plugin(AutoDelete::new().sent_in_groups(minute).commands(minute))?;
            client.plugin(I18n::new("en").locale("en", "hello = Hello")?)?;
            client.plugin(Sessions::<u32>::per_user(DialogueMemoryStorage::new()))?;
            client.plugin(Menus::new(menu()))?;
            client.plugin(SuggestCommand::new(["start", "help"]))
        })
        .await;
    });
}
