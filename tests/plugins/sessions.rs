//! The sessions plugin, driven through the public test kit as a bot's own tests would drive it.
#![cfg(feature = "plugins")]

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use vaegram::RpcError;
use vaegram::dialogue::{DialogueKey, DialogueMemoryStorage, DialogueRecord, DialogueStorage};
use vaegram::plugins::{Session, Sessions};
use vaegram::prelude::*;
use vaegram::storage::StorageFuture;
use vaegram::test::{CallRecorder, TestBuilder, TestCallbackQuery, TestChat, TestMessage, TestUser};

#[derive(Clone, Default, Debug, PartialEq)]
struct Prefs {
    pizzas: u32,
}

type Memory = Arc<DialogueMemoryStorage<Prefs>>;
/// One of the constructors of `Sessions`.
type PerScope = fn(Memory) -> Sessions<Prefs>;
/// The chat, user and pizzas of each saved session.
type Saved = Vec<(i64, i64, u32)>;

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.expect("it hung")
}

async fn say(recorder: &CallRecorder, chat: &TestChat, user: i64, text: &str) {
    soon(recorder.feed(TestMessage::in_chat(chat.clone(), TestUser::new(user), text))).await;
}

async fn state(storage: &DialogueMemoryStorage<Prefs>, key: DialogueKey) -> Option<Prefs> {
    let record = DialogueStorage::<Prefs>::get(storage, &key).await.unwrap();
    record.map(|record| record.state)
}

/// Adds a pizza for each text and answers with the count; `/clear` ends the session.
fn count_pizzas(client: &Client) {
    let mut router = Router::new();
    router.message().handle(filters::command("clear"), |_msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        prefs.clear();
        Ok(())
    });
    router.message().handle(filters::text(), |msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        prefs.update(|prefs| prefs.pizzas += 1);
        msg.reply(prefs.get().pizzas.to_string()).await
    });
    client.include_router(router);
}

/// Counts writes, and fails reads or writes when told to.
#[derive(Default)]
struct Spy {
    inner: DialogueMemoryStorage<Prefs>,
    gets: AtomicUsize,
    sets: AtomicUsize,
    broken_get: AtomicBool,
    broken_set: AtomicBool,
}

impl DialogueStorage<Prefs> for Spy {
    fn get<'a>(&'a self, key: &'a DialogueKey) -> StorageFuture<'a, Option<DialogueRecord<Prefs>>> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        if self.broken_get.load(Ordering::Relaxed) {
            return Box::pin(std::future::ready(Err(io::Error::other("the disk is gone"))));
        }
        self.inner.get(key)
    }

    fn set<'a>(&'a self, key: &'a DialogueKey, record: DialogueRecord<Prefs>) -> StorageFuture<'a, ()> {
        if self.broken_set.load(Ordering::Relaxed) {
            return Box::pin(std::future::ready(Err(io::Error::other("the disk is full"))));
        }
        self.sets.fetch_add(1, Ordering::Relaxed);
        self.inner.set(key, record)
    }

    fn remove<'a>(&'a self, key: &'a DialogueKey) -> StorageFuture<'a, ()> {
        self.inner.remove(key)
    }
}

#[tokio::test]
async fn changes_carry_over_and_clear_starts_again() {
    let (client, recorder) = Client::recording();
    let storage = Memory::default();
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage)).namespace("prefs")).unwrap();
    count_pizzas(&client);

    let (ann, bob) = (TestChat::private(42), TestChat::private(43));
    for _ in 0..3 {
        say(&recorder, &ann, 42, "more").await;
    }
    say(&recorder, &bob, 43, "more").await;
    assert_eq!(recorder.sent_texts(42), ["1", "2", "3"]);
    assert_eq!(recorder.sent_texts(43), ["1"]);
    assert_eq!(state(&storage, DialogueKey::new("prefs", 0, 42)).await, Some(Prefs { pizzas: 3 }));

    say(&recorder, &ann, 42, "/clear").await;
    assert_eq!(storage.len(), 1, "only the other user's data is left");
    say(&recorder, &ann, 42, "more").await;
    assert_eq!(recorder.sent_texts(42).last().map(String::as_str), Some("1"));
}

#[tokio::test]
async fn a_new_or_cleared_session_reads_the_types_own_default() {
    #[derive(Clone)]
    struct Lives(u32);

    impl Default for Lives {
        fn default() -> Self {
            Lives(7)
        }
    }

    let (client, recorder) = Client::recording();
    client.plugin(Sessions::<Lives>::per_user(DialogueMemoryStorage::new())).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::text(), |msg: Message, Dep(lives): Dep<Session<Lives>>| async move {
        let before = lives.get().0;
        lives.set(Lives(1));
        if msg.text() == "clear" {
            lives.clear();
        }
        msg.reply(format!("{before} {}", lives.get().0)).await
    });
    client.include_router(router);

    for text in ["play", "clear", "play"] {
        say(&recorder, &TestChat::private(42), 42, text).await;
    }
    assert_eq!(recorder.sent_texts(42), ["7 1", "1 7", "7 1"]);
}

#[tokio::test]
async fn only_a_change_is_written_and_once_an_update() {
    let (client, recorder) = Client::recording();
    let storage = Arc::new(Spy::default());
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage))).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::text(), |msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        if msg.text() != "read" {
            prefs.set(Prefs { pizzas: 4 });
            // The closure may read the session it changes.
            let same = prefs.clone();
            prefs.update(|prefs| prefs.pizzas = same.get().pizzas + 1);
        }
        msg.reply(prefs.get().pizzas.to_string()).await
    });
    client.include_router(router);

    let chat = TestChat::private(42);
    say(&recorder, &chat, 42, "read").await;
    assert_eq!(storage.sets.load(Ordering::Relaxed), 0);
    say(&recorder, &chat, 42, "change").await;
    assert_eq!(storage.sets.load(Ordering::Relaxed), 1);
    say(&recorder, &chat, 42, "read").await;
    assert_eq!(storage.sets.load(Ordering::Relaxed), 1);
    assert_eq!(recorder.sent_texts(42), ["0", "5", "5"]);
}

#[tokio::test]
async fn a_message_no_handler_wants_reads_no_session() {
    let (client, recorder) = Client::recording();
    let storage = Arc::new(Spy::default());
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage))).unwrap();
    client.on_message(filters::command("start"), |msg| async move { msg.reply("hi").await });
    let mut router = Router::new();
    router.message().handle(filters::command("eat"), |msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        msg.reply(prefs.get().pizzas.to_string()).await
    });
    client.include_router(router);

    let chat = TestChat::private(42);
    say(&recorder, &chat, 42, "just talk").await;
    assert_eq!(storage.gets.load(Ordering::Relaxed), 0);
    say(&recorder, &chat, 42, "/eat").await;
    assert_eq!(storage.gets.load(Ordering::Relaxed), 1);
    assert_eq!(recorder.sent_texts(42), ["0"]);
}

#[tokio::test]
async fn a_handlers_error_keeps_its_change_and_a_panic_does_not() {
    let (client, recorder) = Client::recording();
    client.on_error(|_| async {});
    let storage = Memory::default();
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage)).namespace("prefs")).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::text(), |msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        prefs.update(|prefs| prefs.pizzas += 1);
        assert_ne!(msg.text(), "panic", "a handler's bug");
        Err::<(), _>(Error::Rpc(RpcError::new(400, "MESSAGE_ID_INVALID", None)))
    });
    client.include_router(router);

    let chat = TestChat::private(42);
    let key = DialogueKey::new("prefs", 0, 42);
    say(&recorder, &chat, 42, "more").await;
    assert_eq!(state(&storage, key.clone()).await, Some(Prefs { pizzas: 1 }));
    say(&recorder, &chat, 42, "panic").await;
    assert_eq!(state(&storage, key.clone()).await, Some(Prefs { pizzas: 1 }));
    // The panic left the session free for the next update.
    say(&recorder, &chat, 42, "more").await;
    assert_eq!(state(&storage, key).await, Some(Prefs { pizzas: 2 }));
}

#[tokio::test]
async fn a_broken_storage_is_reported_and_a_handlers_own_error_comes_first() {
    let (client, recorder) = Client::recording();
    let errors = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&errors);
    client.on_error(move |failed| {
        log.lock().unwrap().push(matches!(failed.error, Error::Io(_)));
        async {}
    });
    let storage = Arc::new(Spy::default());
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage))).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::text(), |msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        prefs.set(Prefs { pizzas: 1 });
        msg.reply("handled").await?;
        if msg.text() == "fail" { Err(Error::Rpc(RpcError::new(400, "MESSAGE_ID_INVALID", None))) } else { Ok(()) }
    });
    client.include_router(router);

    let chat = TestChat::private(42);
    storage.broken_set.store(true, Ordering::Relaxed);
    say(&recorder, &chat, 42, "hi").await;
    say(&recorder, &chat, 42, "fail").await;
    assert_eq!(*errors.lock().unwrap(), [true, false], "true is the storage's error");
    assert_eq!(recorder.sent_texts(42).len(), 2);

    storage.broken_get.store(true, Ordering::Relaxed);
    say(&recorder, &chat, 42, "hi").await;
    assert_eq!(*errors.lock().unwrap(), [true, false, true]);
    assert_eq!(recorder.sent_texts(42).len(), 2, "a handler ran without the saved data");
}

#[tokio::test]
async fn each_scope_shares_a_session_between_its_own_updates() {
    let (first, second) = (TestChat::group(77), TestChat::group(78));
    let (one, other) = (first.id(), second.id());
    // User 1 writes in both groups, then user 2 in the first one.
    let cases: [(PerScope, Saved); 3] = [
        (Sessions::per_user, vec![(0, 1, 2), (0, 2, 1)]),
        (Sessions::per_chat, vec![(one, 0, 2), (other, 0, 1)]),
        (Sessions::per_user_in_chat, vec![(one, 1, 1), (other, 1, 1), (one, 2, 1)]),
    ];
    for (sessions, expected) in cases {
        let (client, recorder) = Client::recording();
        let storage = Memory::default();
        client.plugin(sessions(Arc::clone(&storage)).namespace("prefs")).unwrap();
        count_pizzas(&client);
        say(&recorder, &first, 1, "more").await;
        say(&recorder, &second, 1, "more").await;
        say(&recorder, &first, 2, "more").await;
        assert_eq!(storage.len(), expected.len());
        for (chat, user, pizzas) in expected {
            let found = state(&storage, DialogueKey::new("prefs", chat, user)).await;
            assert_eq!(found, Some(Prefs { pizzas }), "chat {chat}, user {user}");
        }
    }
}

#[tokio::test]
async fn a_press_shares_the_session_of_the_messages() {
    let (client, recorder) = Client::recording();
    let storage = Memory::default();
    client.plugin(Sessions::<Prefs>::per_user_in_chat(Arc::clone(&storage)).namespace("prefs")).unwrap();
    count_pizzas(&client);
    let mut router = Router::new();
    router.callback_query().handle(
        filters::all(),
        |_query: CallbackQuery, Dep(prefs): Dep<Session<Prefs>>| async move {
            prefs.update(|prefs| prefs.pizzas += 10);
            Ok(())
        },
    );
    client.include_router(router);

    let group = TestChat::group(77);
    say(&recorder, &group, 7, "more").await;
    soon(recorder.feed(TestCallbackQuery::new(7, group.id(), 1, "press"))).await;
    soon(recorder.feed(TestCallbackQuery::new(8, group.id(), 1, "press"))).await;
    assert_eq!(state(&storage, DialogueKey::new("prefs", group.id(), 7)).await, Some(Prefs { pizzas: 11 }));
    assert_eq!(state(&storage, DialogueKey::new("prefs", group.id(), 8)).await, Some(Prefs { pizzas: 10 }));
}

#[tokio::test]
async fn two_types_live_side_by_side_and_one_type_twice_is_refused() {
    #[derive(Clone, Default)]
    struct Cart(u32);

    let (client, recorder) = Client::recording();
    client.plugin(Sessions::<Prefs>::per_chat(DialogueMemoryStorage::new())).unwrap();
    client.plugin(Sessions::<Cart>::per_user(DialogueMemoryStorage::new())).unwrap();
    let again = client.plugin(Sessions::<Cart>::per_chat(DialogueMemoryStorage::new()));
    assert!(matches!(again, Err(Error::InvalidArgument(_))));

    let mut router = Router::new();
    router.message().handle(
        filters::text(),
        |msg: Message, Dep(prefs): Dep<Session<Prefs>>, Dep(cart): Dep<Session<Cart>>| async move {
            prefs.update(|prefs| prefs.pizzas += 1);
            cart.update(|cart| cart.0 += 1);
            // Different namespaces, so the two could share one storage.
            let apart = prefs.key().namespace() != cart.key().namespace();
            msg.reply(format!("{} {} {apart}", prefs.get().pizzas, cart.get().0)).await
        },
    );
    client.include_router(router);

    let group = TestChat::group(77);
    say(&recorder, &group, 1, "more").await;
    say(&recorder, &group, 2, "more").await;
    assert_eq!(recorder.sent_texts(group.id()), ["1 1 true", "2 1 true"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quick_updates_of_one_session_run_one_at_a_time() {
    let (client, recorder) = TestBuilder::new().max_concurrent_handlers(4).recording();
    let storage = Memory::default();
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage)).namespace("prefs")).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::text(), |_msg: Message, Dep(prefs): Dep<Session<Prefs>>| async move {
        let seen = prefs.get().pizzas;
        // Another update of this session would read the same count here, were they not run one at a time.
        tokio::task::yield_now().await;
        prefs.set(Prefs { pizzas: seen + 1 });
        Ok(())
    });
    client.include_router(router);

    for _ in 0..20 {
        recorder.dispatch(TestMessage::private(42, "more")).await;
    }
    soon(recorder.settle()).await;
    assert_eq!(state(&storage, DialogueKey::new("prefs", 0, 42)).await, Some(Prefs { pizzas: 20 }));
}

#[tokio::test]
async fn an_update_waiting_for_its_session_leaves_its_slot_to_other_users() {
    let (client, recorder) = TestBuilder::new().max_concurrent_handlers(2).recording();
    client.plugin(Sessions::<Prefs>::per_user(DialogueMemoryStorage::new())).unwrap();
    let release = Arc::new(Notify::new());
    let gate = Arc::clone(&release);
    let mut router = Router::new();
    router.message().handle(filters::text(), move |msg: Message, Dep(prefs): Dep<Session<Prefs>>| {
        let gate = Arc::clone(&gate);
        async move {
            if msg.text() == "hold" {
                gate.notified().await;
            }
            prefs.update(|prefs| prefs.pizzas += 1);
            msg.reply(prefs.get().pizzas.to_string()).await
        }
    });
    client.include_router(router);

    // The first message holds user 1's session and a slot; the second waits for the session, and must not keep the
    // other slot from user 2.
    recorder.dispatch(TestMessage::private(1, "hold")).await;
    recorder.dispatch(TestMessage::private(1, "more")).await;
    recorder.dispatch(TestMessage::private(2, "more")).await;
    soon(recorder.recv()).await.unwrap();
    assert_eq!(recorder.sent_texts(2), ["1"]);
    assert!(recorder.sent_texts(1).is_empty());

    release.notify_one();
    soon(recorder.settle()).await;
    assert_eq!(recorder.sent_texts(1), ["1", "2"]);
}

#[tokio::test]
async fn a_session_ends_after_its_timeout() {
    // The timeout goes by the wall clock, which a test can't pause; one of zero is over by the next update.
    for (timeout, expected) in [(Duration::ZERO, ["1", "1"]), (Duration::from_secs(3600), ["1", "2"])] {
        let (client, recorder) = Client::recording();
        client.plugin(Sessions::<Prefs>::per_user(DialogueMemoryStorage::new()).timeout(timeout)).unwrap();
        count_pizzas(&client);
        say(&recorder, &TestChat::private(42), 42, "more").await;
        say(&recorder, &TestChat::private(42), 42, "more").await;
        assert_eq!(recorder.sent_texts(42), expected);
    }
}

/// Hands back a record that has expired, as a storage that leaves the cleanup to its reader may.
#[derive(Default)]
struct Stale {
    removed: AtomicUsize,
}

impl DialogueStorage<Prefs> for Stale {
    fn get<'a>(&'a self, _key: &'a DialogueKey) -> StorageFuture<'a, Option<DialogueRecord<Prefs>>> {
        let record = DialogueRecord::new(Prefs { pizzas: 9 }).with_expiry(Some(SystemTime::UNIX_EPOCH));
        Box::pin(std::future::ready(Ok(Some(record))))
    }

    fn set<'a>(&'a self, _key: &'a DialogueKey, _record: DialogueRecord<Prefs>) -> StorageFuture<'a, ()> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn remove<'a>(&'a self, _key: &'a DialogueKey) -> StorageFuture<'a, ()> {
        self.removed.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::ready(Ok(())))
    }
}

#[tokio::test]
async fn an_expired_record_from_the_storage_is_removed_and_not_used() {
    let (client, recorder) = Client::recording();
    let storage = Arc::new(Stale::default());
    client.plugin(Sessions::<Prefs>::per_user(Arc::clone(&storage))).unwrap();
    count_pizzas(&client);
    say(&recorder, &TestChat::private(42), 42, "more").await;
    assert_eq!(recorder.sent_texts(42), ["1"]);
    assert_eq!(storage.removed.load(Ordering::Relaxed), 1);
}

/// Updates the kit has no builder for.
#[cfg(feature = "unstable-raw")]
mod raw_updates {
    use vaegram::raw::{base, types};
    use vaegram::test::TestUpdate;
    use vaegram::types::DeletedBusinessMessages;
    use vaegram::utils::get_peer;

    use super::*;

    fn carrying(update: base::Update) -> TestUpdate {
        let updates = types::Updates { updates: vec![update], users: Vec::new(), chats: Vec::new(), date: 0, seq: 0 };
        TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
    }

    #[tokio::test]
    async fn an_inline_query_has_a_session_per_user_and_none_per_chat() {
        let cases: [(PerScope, bool); 3] =
            [(Sessions::per_user, true), (Sessions::per_chat, false), (Sessions::per_user_in_chat, false)];
        for (sessions, expected) in cases {
            let (client, recorder) = Client::recording();
            let storage = Memory::default();
            client.plugin(sessions(Arc::clone(&storage)).namespace("prefs")).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            let mut router = Router::new();
            router.inline_query().handle(
                filters::all(),
                move |_query: InlineQuery, prefs: Option<Dep<Session<Prefs>>>| {
                    log.lock().unwrap().push(prefs.is_some());
                    if let Some(Dep(prefs)) = prefs {
                        prefs.set(Prefs { pizzas: 1 });
                    }
                    async { Ok(()) }
                },
            );
            client.include_router(router);

            let query = types::UpdateBotInlineQuery::new(1, 7, "hi".to_owned(), String::new());
            soon(recorder.feed(carrying(base::Update::UpdateBotInlineQuery(Box::new(query))))).await;
            assert_eq!(*seen.lock().unwrap(), [expected]);
            let saved = state(&storage, DialogueKey::new("prefs", 0, 7)).await;
            assert_eq!(saved, expected.then_some(Prefs { pizzas: 1 }));
        }
    }

    #[tokio::test]
    async fn a_business_connection_has_sessions_of_its_own() {
        let (client, recorder) = Client::recording();
        let storage = Memory::default();
        client.plugin(Sessions::<Prefs>::per_chat(Arc::clone(&storage)).namespace("prefs")).unwrap();
        count_pizzas(&client);
        let mut router = Router::new();
        router.callback_query().handle(
            filters::all(),
            |_query: CallbackQuery, Dep(prefs): Dep<Session<Prefs>>| async move {
                prefs.update(|prefs| prefs.pizzas += 10);
                Ok(())
            },
        );
        router.deleted_business_messages().handle(
            filters::all(),
            |_deleted: DeletedBusinessMessages, Dep(prefs): Dep<Session<Prefs>>| async move {
                prefs.update(|prefs| prefs.pizzas += 100);
                Ok(())
            },
        );
        client.include_router(router);

        say(&recorder, &TestChat::private(7), 7, "more").await;
        let message = types::Message::new(5, get_peer(7), 0, "menu".to_owned());
        let press = types::UpdateBusinessBotCallbackQuery {
            query_id: 1,
            user_id: 7,
            connection_id: "conn".to_owned(),
            message: base::Message::Message(Box::new(message)),
            reply_to_message: None,
            chat_instance: 3,
            data: Some(b"yes".to_vec()),
        };
        soon(recorder.feed(carrying(base::Update::UpdateBusinessBotCallbackQuery(Box::new(press))))).await;
        let deleted = types::UpdateBotDeleteBusinessMessage {
            connection_id: "conn".to_owned(),
            peer: get_peer(7),
            messages: vec![5],
            qts: 0,
        };
        soon(recorder.feed(carrying(base::Update::UpdateBotDeleteBusinessMessage(Box::new(deleted))))).await;

        let own = DialogueKey::new("prefs", 7, 0);
        let business = own.clone().business_connection(Some("conn"));
        assert_eq!(state(&storage, own).await, Some(Prefs { pizzas: 1 }));
        assert_eq!(state(&storage, business).await, Some(Prefs { pizzas: 110 }));
    }
}
