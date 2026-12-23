//! What it costs to turn a raw update into the types a handler gets: `cargo bench --bench updates --features
//! unstable-raw`, with part of a row's name after `--` to run that row alone. Each case takes its updates by value, so
//! each includes one copy of them; the "copy" rows are that copy alone.

#[path = "support/timing.rs"]
mod timing;

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use timing::bench;
use vaegram::prelude::*;
use vaegram::raw::{base, types};
use vaegram::test::{CallRecorder, TestUpdate};
use vaegram::utils::{get_channel_id, get_peer};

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
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const GROUP: i64 = 20;

fn user(id: i64) -> base::User {
    let user = types::User {
        access_hash: Some(id * 7),
        first_name: Some("Alice".into()),
        last_name: Some("Smith".into()),
        username: Some(format!("alice_{id}")),
        lang_code: Some("en".into()),
        ..types::User::new(id)
    };
    base::User::User(Box::new(user))
}

fn group() -> base::Chat {
    let title = "A busy group".to_owned();
    let channel = types::Channel {
        access_hash: Some(9),
        megagroup: true,
        username: Some("busy_group".into()),
        ..types::Channel::new(GROUP, title, base::ChatPhoto::ChatPhotoEmpty, 0)
    };
    base::Chat::Channel(Box::new(channel))
}

/// `messages` new messages of one supergroup, by `users` senders in turn.
fn batch(messages: i32, users: i64, text: &str) -> base::Updates {
    let message = |id: i32| {
        let from = get_peer(100 + i64::from(id) % users);
        let message = types::Message {
            from_id: Some(from),
            ..types::Message::new(id, get_peer(get_channel_id(GROUP)), 1_700_000_000, text.into())
        };
        let message = base::Message::Message(Box::new(message));
        let update = types::UpdateNewChannelMessage { message, pts: id, pts_count: 1 };
        base::Update::UpdateNewChannelMessage(Box::new(update))
    };
    base::Updates::Updates(Box::new(types::Updates {
        updates: (1..=messages).map(message).collect(),
        users: (0..users).map(|n| user(100 + n)).collect(),
        chats: vec![group()],
        date: 1_700_000_000,
        seq: 0,
    }))
}

const COMMANDS: [&str; 24] = [
    "start", "help", "about", "settings", "ban", "unban", "mute", "unmute", "kick", "warn", "warns", "rules",
    "setrules", "report", "admins", "pin", "unpin", "purge", "filter", "filters", "stop", "notes", "save", "lang",
];

fn case(name: &str, mut f: impl FnMut()) {
    if std::env::args().skip(1).find(|arg| !arg.starts_with('-')).is_some_and(|only| !name.contains(&only)) {
        return;
    }
    f();
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    f();
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
    bench(name, &mut f);
    println!("{:<28} {allocations:>12} allocations", "");
}

fn main() {
    timing::header();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _in_runtime = runtime.enter();
    let feed = |name: &str, recorder: &CallRecorder, updates: &base::Updates| {
        case(name, || runtime.block_on(recorder.dispatch(TestUpdate::Raw(updates.clone()))));
    };
    let one = batch(1, 1, "hello there");
    let page = batch(100, 50, "hello there");

    case("copy x1", || drop(black_box(one.clone())));
    case("copy x100", || drop(black_box(page.clone())));

    {
        let (_client, recorder) = Client::recording();
        feed("no handler x1", &recorder, &one);
        feed("no handler x100", &recorder, &page);
    }
    {
        let (client, _recorder) = Client::recording();
        let sent = types::Message::new(0, get_peer(7), 0, String::new());
        case("parse a message", || {
            black_box(Message::from_updates(&client, one.clone(), sent.clone()).unwrap());
        });
        let message = Message::from_updates(&client, one.clone(), sent).unwrap();
        case("clone a message", || drop(black_box(message.clone())));
    }
    {
        let (client, recorder) = Client::recording();
        for name in COMMANDS {
            client.on_message(filters::command(name), |_| async { Ok(()) });
        }
        feed("24 commands, plain text", &recorder, &one);
        feed("24 commands, unknown one", &recorder, &batch(1, 1, "/search"));
    }
    for waiting in [1, 1000] {
        let (client, recorder) = Client::recording();
        for n in 0..waiting {
            let client = client.clone();
            runtime.spawn(async move {
                let timeout = Duration::from_secs(3600);
                let _ = client.listen::<Message>().chat(get_channel_id(GROUP)).user(5000 + n).timeout(timeout).await;
            });
        }
        runtime.block_on(async {
            for _ in 0..2 * waiting {
                tokio::task::yield_now().await;
            }
        });
        feed(&format!("{waiting} listeners, no match"), &recorder, &one);
    }
}
