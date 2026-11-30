//! Dialogues, their scopes and storage, and how middleware, groups and filters treat them.
//!
//! Every test drives a test client: no network, no credentials.

use std::future::{Future, Ready, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::dialogue::{Dialogue, DialogueKey, DialogueRouter, DialogueStorage, MemoryStorage, Scope};
use vaegram::enums::ClientEvent;
use vaegram::filters;
use vaegram::handlers::{Next, Router, UpdateContext, UpdateKind};
use vaegram::test::{CallKind, Recorder, TestCallbackQuery, TestChat, TestMessage, TestUser};
use vaegram::{Client, Error, Result};

type Log = Arc<Mutex<Vec<String>>>;

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.expect("it hung")
}

fn log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn push(log: &Log, entry: &str) {
    log.lock().unwrap().push(entry.to_owned());
}

fn take(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// A handler that writes `name` to `log`.
fn note<T: 'static>(log: &Log, name: &'static str) -> impl Fn(T) -> Ready<Result<()>> + Send + Sync + 'static {
    let log = log.clone();
    move |_| {
        log.lock().unwrap().push(name.to_owned());
        ready(Ok(()))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Name,
    Age,
}

/// `/signup` asks for a name, a text answers it and asks for an age, another text ends the conversation.
fn signup() -> DialogueRouter<Step> {
    let mut flow = DialogueRouter::new("signup", MemoryStorage::<Step>::new());
    flow.on_message(filters::no_state(), filters::command("signup"), |msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Name).await?;
        msg.reply("Name?").await
    });
    flow.on_message(filters::state_is(Step::Name), filters::text(), |msg, dlg| async move {
        dlg.set(Step::Age).await?;
        msg.reply("Age?").await
    });
    flow.on_message(filters::state_is(Step::Age), filters::text(), |msg, dlg| async move {
        dlg.clear().await?;
        msg.reply("Done.").await
    });
    flow
}

async fn say(recorder: &Recorder, chat: &TestChat, user: i64, text: &str) {
    soon(recorder.feed(TestMessage::in_chat(chat.clone(), TestUser::new(user), text))).await;
}

async fn state_of(flow: &DialogueRouter<Step>, chat: i64, user: i64) -> Option<Step> {
    flow.dialogue(flow.key(chat, user)).await.unwrap().state()
}

#[tokio::test]
async fn the_user_scope_follows_a_user_into_another_chat() {
    let (client, recorder) = Client::recording();
    let flow = signup().scope(Scope::User);
    let probe = flow.clone();
    client.include_router(flow.into_router());
    let group = TestChat::supergroup(77);

    say(&recorder, &group, 1, "/signup").await;
    // Another member's text is no step's: their own conversation has no state.
    say(&recorder, &group, 2, "Bob").await;
    // The same user's answer in their private chat carries the conversation the group started.
    soon(recorder.feed(TestMessage::private(1, "Ann"))).await;

    assert_eq!(recorder.sent_texts(group.id()), ["Name?"]);
    assert_eq!(recorder.sent_texts(1), ["Age?"]);
    // The scope keys by the user alone, so `0` stands for the chat.
    assert_eq!(probe.dialogue(probe.key(0, 1)).await.unwrap().state(), Some(Step::Age));
    assert_eq!(probe.dialogue(probe.key(0, 2)).await.unwrap().state(), None);
}

#[tokio::test]
async fn the_chat_scope_shares_one_state_between_the_members() {
    let (client, recorder) = Client::recording();
    let flow = signup().scope(Scope::Chat);
    let probe = flow.clone();
    client.include_router(flow.into_router());
    let group = TestChat::supergroup(77);

    say(&recorder, &group, 1, "/signup").await;
    // Another member moves the one conversation the chat has.
    say(&recorder, &group, 2, "Ann").await;
    // A private chat is another chat, with no conversation of its own.
    soon(recorder.feed(TestMessage::private(1, "Ann"))).await;

    assert_eq!(recorder.sent_texts(group.id()), ["Name?", "Age?"]);
    assert!(recorder.sent_texts(1).is_empty());
    // The scope keys by the chat alone, so `0` stands for the user.
    assert_eq!(probe.dialogue(probe.key(group.id(), 0)).await.unwrap().state(), Some(Step::Age));
}

#[tokio::test]
async fn the_default_scope_keeps_one_users_chats_apart() {
    let (client, recorder) = Client::recording();
    let flow = signup();
    let probe = flow.clone();
    client.include_router(flow.into_router());
    let (first, second) = (TestChat::group(5), TestChat::group(6));

    say(&recorder, &first, 1, "/signup").await;
    // The same user in another chat has no conversation there.
    say(&recorder, &second, 1, "Ann").await;
    assert!(recorder.sent_texts(second.id()).is_empty());

    say(&recorder, &first, 1, "Ann").await;
    assert_eq!(recorder.sent_texts(first.id()), ["Name?", "Age?"]);
    assert_eq!(state_of(&probe, first.id(), 1).await, Some(Step::Age));
    assert_eq!(state_of(&probe, second.id(), 1).await, None);
}

#[tokio::test]
async fn the_topic_scope_keeps_a_plain_message_out_of_a_topics_conversation() {
    let (client, recorder) = Client::recording();
    let flow = signup().scope(Scope::UserInTopic);
    let probe = flow.clone();
    client.include_router(flow.into_router());
    let forum = TestChat::supergroup(77).forum(true);
    let in_topic =
        |topic: i32, text: &str| TestMessage::in_chat(forum.clone(), TestUser::new(1), text).thread_id(topic);

    soon(recorder.feed(in_topic(10, "/signup"))).await;
    // Outside a topic the scope behaves as `UserInChat`: no conversation there.
    soon(recorder.feed(TestMessage::in_chat(forum.clone(), TestUser::new(1), "Ann"))).await;
    soon(recorder.feed(in_topic(10, "Ann"))).await;

    assert_eq!(recorder.sent_texts(forum.id()), ["Name?", "Age?"]);
    assert_eq!(probe.dialogue(probe.key(forum.id(), 1).thread(Some(10))).await.unwrap().state(), Some(Step::Age));
    assert_eq!(probe.dialogue(probe.key(forum.id(), 1)).await.unwrap().state(), None);
}

#[tokio::test]
async fn the_chat_topic_scope_shares_a_topic_between_the_members() {
    let (client, recorder) = Client::recording();
    let flow = signup().scope(Scope::ChatTopic);
    let probe = flow.clone();
    client.include_router(flow.into_router());
    let forum = TestChat::supergroup(77).forum(true);
    let in_topic = |user: i64, topic: i32, text: &str| {
        TestMessage::in_chat(forum.clone(), TestUser::new(user), text).thread_id(topic)
    };

    soon(recorder.feed(in_topic(1, 10, "/signup"))).await;
    soon(recorder.feed(in_topic(2, 10, "Ann"))).await;
    // Another topic is another conversation, still without a state.
    soon(recorder.feed(in_topic(2, 20, "Ann"))).await;
    soon(recorder.feed(in_topic(1, 20, "/signup"))).await;
    soon(recorder.feed(in_topic(2, 20, "Bob"))).await;

    assert_eq!(recorder.sent_texts(forum.id()), ["Name?", "Age?", "Name?", "Age?"]);
    let ten = probe.dialogue(probe.key(forum.id(), 0).thread(Some(10))).await.unwrap().state();
    let twenty = probe.dialogue(probe.key(forum.id(), 0).thread(Some(20))).await.unwrap().state();
    assert_eq!((ten, twenty), (Some(Step::Age), Some(Step::Age)));
    assert_eq!(probe.dialogue(probe.key(forum.id(), 0)).await.unwrap().state(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updates_for_one_chat_scope_conversation_run_one_at_a_time() {
    let (client, recorder) = Client::recording();
    let mut counter = DialogueRouter::new("count", MemoryStorage::<u32>::new()).scope(Scope::Chat);
    counter.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<u32>| async move {
        dlg.set(0).await
    });
    counter.on_message(filters::any_state(), filters::text(), |_msg, dlg: Dialogue<u32>| async move {
        let seen = dlg.state().unwrap_or_default();
        // Every member's tick is the same conversation here; without the lock they would read the same count.
        tokio::task::yield_now().await;
        dlg.set(seen + 1).await
    });
    let probe = counter.clone();
    client.include_router(counter.into_router());
    let group = TestChat::supergroup(77);

    soon(recorder.feed(TestMessage::in_chat(group.clone(), TestUser::new(1), "/start"))).await;
    for user in 1..=10 {
        recorder.dispatch(TestMessage::in_chat(group.clone(), TestUser::new(user), "tick")).await;
    }
    soon(recorder.settle()).await;
    assert_eq!(probe.dialogue(probe.key(group.id(), 0)).await.unwrap().state(), Some(10));
}

#[tokio::test]
async fn a_dialogue_takes_its_group_and_the_later_groups_still_run() {
    let (client, recorder) = Client::recording();
    let log = log();
    client.on_message(filters::command("signup"), note(&log, "before")).group(-1);
    client.include_router(signup().into_router());
    client.on_message(filters::all(), note(&log, "after")).group(1);

    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    assert_eq!(take(&log), ["before", "after"]);
    assert_eq!(recorder.sent_texts(42), ["Name?"]);
}

#[tokio::test]
async fn stopping_the_include_ends_the_later_groups_only_for_updates_a_step_took() {
    // Without `stop` a later group still gets an update a step took.
    let (client, recorder) = Client::recording();
    let early = log();
    client.include_router(signup().into_router());
    client.on_message(filters::all(), note(&early, "catch-all")).group(1);
    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    assert_eq!(take(&early), ["catch-all"]);
    assert_eq!(recorder.sent_texts(42), ["Name?"]);

    // With `stop` it doesn't, and an update no step takes still goes on.
    let (client, recorder) = Client::recording();
    let log = log();
    client.include_router(signup().into_router()).stop();
    client.on_message(filters::all(), note(&log, "catch-all")).group(1);
    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    assert!(take(&log).is_empty(), "a later group ran after a step took the update");
    soon(recorder.feed(TestMessage::private(43, "hello"))).await;
    assert_eq!(take(&log), ["catch-all"]);
    assert!(recorder.sent_texts(43).is_empty());
}

#[tokio::test]
async fn an_update_no_step_takes_goes_on_to_the_later_routes() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut flow = DialogueRouter::new("signup", MemoryStorage::<Step>::new());
    // The state filter misses: the conversation hasn't started.
    flow.on_message(filters::state_is(Step::Name), filters::text(), |msg, _dlg: Dialogue<Step>| async move {
        msg.reply("step").await
    });
    // The update filter misses.
    flow.on_message(filters::no_state(), filters::command("go"), |msg, _dlg: Dialogue<Step>| async move {
        msg.reply("go").await
    });
    let probe = flow.clone();
    client.include_router(flow.into_router());
    client.on_message(filters::all(), note(&log, "later")).group(1);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert_eq!(take(&log), ["later"]);
    assert!(recorder.sent_texts(42).is_empty());
    assert_eq!(state_of(&probe, 42, 42).await, None);

    // The step whose filter passes runs, and the later group still gets the update.
    soon(recorder.feed(TestMessage::private(42, "/go"))).await;
    assert_eq!(take(&log), ["later"]);
    assert_eq!(recorder.sent_texts(42), ["go"]);
}

#[tokio::test]
async fn only_the_first_step_whose_filter_and_state_match_runs() {
    let (client, recorder) = Client::recording();
    let mut flow = DialogueRouter::new("first", MemoryStorage::<Step>::new());
    flow.on_message(
        filters::any_state() | filters::no_state(),
        filters::text(),
        |msg, dlg: Dialogue<Step>| async move {
            dlg.set(Step::Name).await?;
            msg.reply("one").await
        },
    );
    flow.on_message(
        filters::any_state() | filters::no_state(),
        filters::text(),
        |msg, _dlg: Dialogue<Step>| async move { msg.reply("two").await },
    );
    let probe = flow.clone();
    client.include_router(flow.into_router());

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert_eq!(recorder.sent_texts(42), ["one"]);
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Name));
}

#[tokio::test]
async fn a_failing_step_reaches_on_error_and_stops_the_later_groups() {
    let (client, recorder) = Client::recording();
    let log = log();
    let failures = Arc::new(Mutex::new(Vec::<(UpdateKind, Option<i64>, Option<i64>)>::new()));
    let seen = Arc::clone(&failures);
    client.on_error(move |error| {
        seen.lock().unwrap().push((error.kind, error.chat_id, error.user_id));
        async {}
    });
    let mut flow = DialogueRouter::new("fail", MemoryStorage::<Step>::new());
    flow.on_message(filters::no_state(), filters::command("signup"), |msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Name).await?;
        msg.reply("Name?").await
    });
    flow.on_message(filters::state_is(Step::Name), filters::text(), |msg, dlg: Dialogue<Step>| async move {
        if msg.text() == "boom" {
            return Err(Error::Unexpected("step failed"));
        }
        dlg.set(Step::Age).await?;
        msg.reply("ok").await
    });
    let probe = flow.clone();
    client.include_router(flow.into_router()).stop();
    client.on_message(filters::all(), note(&log, "later")).group(1);

    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    soon(recorder.feed(TestMessage::private(42, "boom"))).await;
    assert_eq!(*failures.lock().unwrap(), [(UpdateKind::Message, Some(42), Some(42))]);
    assert!(take(&log).is_empty(), "a later group ran after the step failed");
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Name), "the failed step changed the state");

    // The conversation is left unlocked, and the next step runs.
    soon(recorder.feed(TestMessage::private(42, "fine"))).await;
    assert_eq!(recorder.sent_texts(42), ["Name?", "ok"]);
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Age));
}

#[tokio::test]
async fn a_panicking_step_is_reported_as_a_panic_and_leaves_the_conversation_usable() {
    let (client, recorder) = Client::recording();
    let panics = Arc::new(Mutex::new(Vec::<(UpdateKind, Option<i64>, Option<String>)>::new()));
    let seen = Arc::clone(&panics);
    client.on_event(move |event| {
        if let ClientEvent::HandlerPanicked { kind, chat_id, message, .. } = event {
            seen.lock().unwrap().push((kind, chat_id, message));
        }
    });
    let log = log();
    let mut flow = DialogueRouter::new("panic", MemoryStorage::<Step>::new());
    flow.on_message(filters::no_state(), filters::text(), |msg, dlg: Dialogue<Step>| async move {
        if msg.text() == "boom" {
            panic!("step boom");
        }
        dlg.set(Step::Name).await?;
        msg.reply("ok").await
    });
    let probe = flow.clone();
    client.include_router(flow.into_router()).stop();
    client.on_message(filters::all(), note(&log, "later")).group(1);

    soon(recorder.feed(TestMessage::private(42, "boom"))).await;
    let got = panics.lock().unwrap().clone();
    assert_eq!(got, [(UpdateKind::Message, Some(42), Some("step boom".to_owned()))]);
    assert!(take(&log).is_empty(), "a later group ran after the step panicked");
    assert_eq!(state_of(&probe, 42, 42).await, None, "the panicking step changed the state");

    // The conversation's lock went with the panic: the next update runs the step.
    soon(recorder.feed(TestMessage::private(42, "fine"))).await;
    assert_eq!(recorder.sent_texts(42), ["ok"]);
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Name));
}

/// The texts of the button answers recorded, in order.
fn answers(recorder: &Recorder) -> Vec<Option<String>> {
    recorder
        .calls()
        .into_iter()
        .filter_map(|call| match call.kind {
            CallKind::AnswerCallbackQuery { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_callback_step_moves_the_conversation_a_message_started() {
    let (client, recorder) = Client::recording();
    let mut flow = DialogueRouter::new("signup", MemoryStorage::<Step>::new());
    flow.on_message(filters::no_state(), filters::command("signup"), |msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Name).await?;
        msg.reply("Name?").await
    });
    flow.on_callback_query(
        filters::state_is(Step::Name),
        filters::data("ok"),
        |query, dlg: Dialogue<Step>| async move {
            dlg.set(Step::Age).await?;
            query.answer().text("Saved").await
        },
    );
    let probe = flow.clone();
    client.include_router(flow.into_router());

    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    soon(recorder.feed(TestCallbackQuery::new(42, 42, 1, "ok"))).await;

    assert_eq!(answers(&recorder), [Some("Saved".to_owned())]);
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Age));
}

#[tokio::test]
async fn a_press_no_step_takes_goes_on_to_the_later_route() {
    let (client, recorder) = Client::recording();
    let mut flow = DialogueRouter::new("press", MemoryStorage::<Step>::new());
    flow.on_callback_query(
        filters::state_is(Step::Name),
        filters::data("ok"),
        |query, _dlg: Dialogue<Step>| async move { query.answer().text("dialogue").await },
    );
    let probe = flow.clone();
    client.include_router(flow.into_router());
    client.on_callback_query(filters::all(), |query| async move { query.answer().text("later").await });

    // No state yet: the step's state filter misses.
    soon(recorder.feed(TestCallbackQuery::new(42, 42, 1, "ok"))).await;
    assert_eq!(answers(&recorder), [Some("later".to_owned())]);

    // With the state in place the same press is the step's.
    probe.dialogue(probe.key(42, 42)).await.unwrap().set(Step::Name).await.unwrap();
    soon(recorder.feed(TestCallbackQuery::new(42, 42, 1, "ok"))).await;
    assert_eq!(answers(&recorder), [Some("later".to_owned()), Some("dialogue".to_owned())]);
}

#[tokio::test]
async fn an_outer_middleware_that_skips_next_keeps_the_update_from_the_dialogue_too() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut gate = Router::new();
    let seen = log.clone();
    gate.outer_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            if ctx.user_id() == Some(1) {
                next.run(ctx).await
            } else {
                // Kept: the dialogue and the routes after the router in this group don't see it.
                push(&seen, "kept");
                Ok(())
            }
        }
    });
    let mut flow = DialogueRouter::new("gate", MemoryStorage::<u8>::new());
    flow.on_message(filters::no_state(), filters::text(), |msg, dlg: Dialogue<u8>| async move {
        dlg.set(1).await?;
        msg.reply("step").await
    });
    gate.include_router(flow.into_router());
    client.include_router(gate);
    client.on_message(filters::all(), note(&log, "later group")).group(1);

    soon(recorder.feed(TestMessage::private(1, "hi"))).await;
    soon(recorder.feed(TestMessage::private(2, "hi"))).await;
    assert_eq!(take(&log), ["later group", "kept", "later group"]);
    assert_eq!(recorder.sent_texts(1), ["step"]);
    assert!(recorder.sent_texts(2).is_empty(), "a kept update reached the dialogue");
}

#[tokio::test]
async fn a_router_filter_keeps_the_dialogue_from_the_updates_it_does_not_want() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    parent.message().filter(filters::private());
    parent.include_router(signup().into_router());
    client.include_router(parent);
    client.on_message(filters::all(), note(&log, "fallback")).group(1);
    let group = TestChat::group(5);

    say(&recorder, &group, 1, "/signup").await;
    assert_eq!(take(&log), ["fallback"]);
    assert!(recorder.sent_texts(group.id()).is_empty());

    soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
    assert_eq!(take(&log), ["fallback"]);
    assert_eq!(recorder.sent_texts(42), ["Name?"]);
}

#[tokio::test]
async fn a_parents_inner_middleware_runs_around_a_dialogues_step() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner before");
            let result = next.run(ctx).await;
            push(&seen, "inner after");
            result
        }
    });
    let mut flow = DialogueRouter::new("wrapped", MemoryStorage::<u8>::new());
    let step = log.clone();
    flow.on_message(filters::no_state(), filters::text(), move |_msg, dlg: Dialogue<u8>| {
        let step = step.clone();
        async move {
            push(&step, "step");
            dlg.set(1).await
        }
    });
    parent.include_router(flow.into_router());
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    // `Router::inner_middleware`: "runs around each handler of this router, and of the routers included in it".
    assert_eq!(take(&log), ["inner before", "step", "inner after"]);
}

#[tokio::test]
async fn a_parents_inner_middleware_keeps_wrapping_a_dialogues_step_after_a_route_is_added() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner before");
            let result = next.run(ctx).await;
            push(&seen, "inner after");
            result
        }
    });
    let mut flow = DialogueRouter::new("wrapped-route", MemoryStorage::<u8>::new());
    let step = log.clone();
    flow.on_message(filters::no_state(), filters::text(), move |_msg, dlg: Dialogue<u8>| {
        let step = step.clone();
        async move {
            push(&step, "step");
            dlg.set(1).await
        }
    });
    let mut routed = flow.into_router();
    routed.on_message(filters::command("other"), note(&log, "other"));
    parent.include_router(routed);
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert_eq!(take(&log), ["inner before", "step", "inner after"]);

    // The added route runs inside the dialogue router, so the parent's inner middleware wraps it as it wraps a step.
    soon(recorder.feed(TestMessage::private(42, "/other"))).await;
    assert_eq!(take(&log), ["inner before", "other", "inner after"]);
}

#[tokio::test]
async fn a_step_whose_state_does_not_match_does_not_run_the_inner_middleware() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            next.run(ctx).await
        }
    });
    let mut flow = DialogueRouter::new("state", MemoryStorage::<u8>::new());
    flow.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<u8>| async move {
        dlg.set(1).await
    });
    flow.dialogue(DialogueKey::new("state", 42, 42)).await.unwrap().set(1).await.unwrap();
    let mut routed = flow.into_router();
    routed.on_message(filters::command("start"), note(&log, "other"));
    parent.include_router(routed);
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "/start"))).await;
    // The step's state filter leaves the update to the added route; the inner middleware wraps that route once, not
    // once more around a step that the state said cannot run.
    assert_eq!(take(&log), ["inner", "other"]);
}

#[tokio::test]
async fn an_inner_middleware_that_skips_takes_the_dialogues_turn() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |_ctx: UpdateContext, _next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            Ok(())
        }
    });
    let mut flow = DialogueRouter::new("skip", MemoryStorage::<u8>::new());
    let step = log.clone();
    flow.on_message(filters::no_state(), filters::text(), move |_msg, dlg: Dialogue<u8>| {
        let step = step.clone();
        async move {
            push(&step, "step");
            dlg.set(1).await
        }
    });
    let mut routed = flow.into_router();
    routed.on_message(filters::text(), note(&log, "sibling"));
    parent.include_router(routed);
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    // Returning without `next` skips the step, and still takes the group's turn: the added route after it gets
    // nothing, as `Router::inner_middleware` says of a skipped handler.
    assert_eq!(take(&log), ["inner"]);
}

#[tokio::test]
async fn a_parents_inner_middleware_does_not_wrap_a_route_less_router() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            next.run(ctx).await
        }
    });
    let mut only_outer = Router::new();
    let outer = log.clone();
    only_outer.message().outer_middleware(move |ctx: UpdateContext, next: Next| {
        let outer = outer.clone();
        async move {
            push(&outer, "outer");
            next.run(ctx).await
        }
    });
    parent.include_router(only_outer);
    parent.on_message(filters::command("go"), note(&log, "h"));
    client.include_router(parent);

    // Nothing matches: the route-less router's own outer middleware runs, and no handler matched, so the inner
    // middleware runs not at all.
    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert_eq!(take(&log), ["outer"]);

    // The sibling is a matched handler: the inner middleware wraps it once, and the route-less router's outer
    // middleware stays outside it, as `Router::inner_middleware` says.
    soon(recorder.feed(TestMessage::private(42, "/go"))).await;
    assert_eq!(take(&log), ["outer", "inner", "h"]);
}

#[tokio::test]
async fn a_router_with_no_routes_does_not_run_the_inner_middleware() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            next.run(ctx).await
        }
    });
    // No route, and no outer middleware either: the walk has nothing to wrap.
    parent.include_router(Router::new());
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    assert!(take(&log).is_empty(), "the inner middleware ran for a router with no routes");
}

#[tokio::test]
async fn a_parents_inner_middleware_does_not_run_for_an_update_no_handler_takes() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            next.run(ctx).await
        }
    });
    let mut flow = DialogueRouter::new("unmatched", MemoryStorage::<u8>::new());
    flow.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<u8>| async move {
        dlg.set(1).await
    });
    let mut routed = flow.into_router();
    routed.on_message(filters::command("other"), note(&log, "other"));
    parent.include_router(routed);
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "plain text"))).await;
    // `Router::inner_middleware`: "runs around each handler ... whose filter matched".
    assert!(take(&log).is_empty(), "the inner middleware ran for an update nothing took");
}

#[tokio::test]
async fn a_parents_inner_middleware_runs_once_for_each_route_that_runs() {
    let (client, recorder) = Client::recording();
    let log = log();
    let mut parent = Router::new();
    let seen = log.clone();
    parent.inner_middleware(move |ctx: UpdateContext, next: Next| {
        let seen = seen.clone();
        async move {
            push(&seen, "inner");
            next.run(ctx).await
        }
    });
    let mut flow = DialogueRouter::new("groups", MemoryStorage::<u8>::new());
    flow.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<u8>| async move {
        dlg.set(1).await
    });
    let mut routed = flow.into_router();
    routed.on_message(filters::text(), note(&log, "first"));
    routed.on_message(filters::text(), note(&log, "second")).group(1);
    parent.include_router(routed);
    client.include_router(parent);

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    // Once around each handler call, not once around the whole walk.
    assert_eq!(take(&log), ["inner", "first", "inner", "second"]);
}

#[tokio::test]
async fn dialogues_sharing_a_storage_keep_their_records_apart_by_namespace() {
    let (client, recorder) = Client::recording();
    let storage = Arc::new(MemoryStorage::<Step>::new());
    let mut first = DialogueRouter::new("first", Arc::clone(&storage));
    first.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Name).await
    });
    let mut second = DialogueRouter::new("second", Arc::clone(&storage));
    second.on_message(filters::no_state(), filters::command("start"), |_msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Age).await
    });
    client.include_router(first.into_router());
    // A later group, so both dialogues see the update.
    client.include_router(second.into_router()).group(1);

    soon(recorder.feed(TestMessage::private(42, "/start"))).await;
    let first_key = DialogueKey::new("first", 42, 42);
    let second_key = DialogueKey::new("second", 42, 42);
    let first_state = DialogueStorage::<Step>::get(&*storage, &first_key).await.unwrap().map(|record| record.state);
    let second_state = DialogueStorage::<Step>::get(&*storage, &second_key).await.unwrap().map(|record| record.state);
    assert_eq!((first_state, second_state), (Some(Step::Name), Some(Step::Age)));
}

#[tokio::test]
async fn a_state_that_timed_out_starts_over_without_touching_other_conversations() {
    let (client, recorder) = Client::recording();
    let mut flow = DialogueRouter::new("timed", MemoryStorage::<Step>::new());
    flow.on_message(filters::no_state(), filters::text(), |msg, dlg: Dialogue<Step>| async move {
        dlg.set(Step::Name).await?;
        msg.reply("started").await
    });
    let probe = flow.clone();
    client.include_router(flow.into_router());

    probe.dialogue(probe.key(42, 42)).await.unwrap().set_for(Step::Age, Duration::ZERO).await.unwrap();
    probe.dialogue(probe.key(43, 43)).await.unwrap().set_for(Step::Age, Duration::from_secs(600)).await.unwrap();

    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    // The expired state reads as none, so the starting step runs again.
    assert_eq!(recorder.sent_texts(42), ["started"]);
    assert_eq!(state_of(&probe, 42, 42).await, Some(Step::Name));

    // The live one is untouched: no step of its state runs.
    soon(recorder.feed(TestMessage::private(43, "hi"))).await;
    assert!(recorder.sent_texts(43).is_empty());
    assert_eq!(state_of(&probe, 43, 43).await, Some(Step::Age));
}

#[tokio::test]
async fn updating_without_a_state_does_nothing_and_a_set_one_is_saved() {
    let flow = DialogueRouter::new("update", MemoryStorage::<Step>::new());
    let handle = flow.dialogue(flow.key(7, 7)).await.unwrap();
    assert!(!handle.update(|state| *state = Step::Age).await.unwrap(), "an update with no state reported a change");
    assert_eq!(handle.state(), None);
    assert!(!handle.is_active());

    handle.set(Step::Name).await.unwrap();
    assert!(handle.is_active());
    assert!(handle.update(|state| *state = Step::Age).await.unwrap(), "a set state could not be updated");
    assert_eq!(handle.state(), Some(Step::Age));
    // "saves it": a handle made afresh reads what the update wrote.
    assert_eq!(flow.dialogue(flow.key(7, 7)).await.unwrap().state(), Some(Step::Age));
}

#[tokio::test]
async fn clones_of_a_dialogue_share_the_state_they_change() {
    let flow = DialogueRouter::new("clones", MemoryStorage::<Step>::new());
    let first = flow.dialogue(flow.key(42, 42)).await.unwrap();
    let second = first.clone();

    first.set(Step::Name).await.unwrap();
    assert_eq!(second.state(), Some(Step::Name), "clones share the state");

    second.clear().await.unwrap();
    assert!(!first.is_active(), "a clear through one clone ended it only for that clone");
}

#[cfg(feature = "dialogue-json")]
mod json_file {
    use std::path::PathBuf;

    use vaegram::dialogue::{JsonFileStorage, Record};

    use super::*;

    /// A JSON file in the temp directory, removed when the guard drops.
    struct TempJson(PathBuf);

    impl TempJson {
        fn new(name: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};

            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_nanos());
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let file = format!("vaegram-hunt-dialogue-{name}-{}-{nanos}-{number}.json", std::process::id());
            TempJson(std::env::temp_dir().join(file))
        }
    }

    impl Drop for TempJson {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// `1` asks for a name, `2` for an age.
    fn json_signup(storage: JsonFileStorage) -> DialogueRouter<u8> {
        let mut flow = DialogueRouter::new("signup", storage);
        flow.on_message(filters::no_state(), filters::command("signup"), |msg, dlg: Dialogue<u8>| async move {
            dlg.set(1).await?;
            msg.reply("Name?").await
        });
        flow.on_message(filters::state_is(1u8), filters::text(), |msg, dlg| async move {
            dlg.set(2).await?;
            msg.reply("Age?").await
        });
        flow.on_message(filters::state_is(2u8), filters::text(), |msg, dlg| async move {
            dlg.clear().await?;
            msg.reply("Done.").await
        });
        flow
    }

    #[tokio::test]
    async fn a_json_file_carries_a_conversation_across_a_restart() {
        let file = TempJson::new("restart");
        let (client, recorder) = Client::recording();
        client.include_router(json_signup(JsonFileStorage::new(file.0.clone())).into_router());
        soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
        assert_eq!(recorder.sent_texts(42), ["Name?"]);

        // Another client over the same file, as after a restart, carries the conversation on.
        let (client, recorder) = Client::recording();
        client.include_router(json_signup(JsonFileStorage::new(file.0.clone())).into_router());
        soon(recorder.feed(TestMessage::private(42, "Ann"))).await;
        soon(recorder.feed(TestMessage::private(42, "42"))).await;
        assert_eq!(recorder.sent_texts(42), ["Age?", "Done."]);
    }

    #[tokio::test]
    async fn a_json_file_of_another_version_is_refused_and_left_alone() {
        let file = TempJson::new("foreign");
        let foreign = br#"{"version": 9, "entries": {}}"#;
        std::fs::write(&file.0, foreign).unwrap();
        let (client, recorder) = Client::recording();
        let errors = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&errors);
        client.on_error(move |_| {
            *seen.lock().unwrap() += 1;
            async {}
        });
        client.include_router(json_signup(JsonFileStorage::new(file.0.clone())).into_router());

        soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
        assert_eq!(*errors.lock().unwrap(), 1, "the refused file's error did not reach on_error");
        assert!(recorder.sent_texts(42).is_empty());
        assert_eq!(std::fs::read(&file.0).unwrap(), foreign.to_vec(), "the refused file was overwritten");
    }

    #[tokio::test]
    async fn a_state_of_another_shape_reads_as_no_state_so_the_conversation_starts_over() {
        let file = TempJson::new("shape");
        let key = DialogueKey::new("signup", 42, 42);
        let old = JsonFileStorage::new(file.0.clone());
        let record = Record::new(serde_json::json!({ "step": 1 }));
        DialogueStorage::<serde_json::Value>::set(&old, &key, record).await.unwrap();

        let (client, recorder) = Client::recording();
        client.include_router(json_signup(JsonFileStorage::new(file.0.clone())).into_router());
        soon(recorder.feed(TestMessage::private(42, "/signup"))).await;
        assert_eq!(recorder.sent_texts(42), ["Name?"]);
    }

    #[tokio::test]
    async fn two_dialogues_share_one_json_storage_without_losing_each_others_records() {
        let file = TempJson::new("shared");
        let storage = Arc::new(JsonFileStorage::new(file.0.clone()));
        let (client, recorder) = Client::recording();
        let mut first: DialogueRouter<u8> = DialogueRouter::new("first", Arc::clone(&storage));
        first.on_message(filters::no_state(), filters::command("first"), |msg, dlg: Dialogue<u8>| async move {
            dlg.set(1).await?;
            msg.reply("first").await
        });
        let mut second: DialogueRouter<u8> = DialogueRouter::new("second", Arc::clone(&storage));
        second.on_message(filters::no_state(), filters::command("second"), |msg, dlg: Dialogue<u8>| async move {
            dlg.set(2).await?;
            msg.reply("second").await
        });
        client.include_router(first.into_router());
        client.include_router(second.into_router()).group(1);

        soon(recorder.feed(TestMessage::private(42, "/first"))).await;
        soon(recorder.feed(TestMessage::private(42, "/second"))).await;
        assert_eq!(recorder.sent_texts(42), ["first", "second"]);

        // A storage made fresh over the file reads both dialogues' records.
        let fresh = JsonFileStorage::new(file.0.clone());
        let first_key = DialogueKey::new("first", 42, 42);
        let second_key = DialogueKey::new("second", 42, 42);
        let first_state = DialogueStorage::<u8>::get(&fresh, &first_key).await.unwrap().map(|record| record.state);
        let second_state = DialogueStorage::<u8>::get(&fresh, &second_key).await.unwrap().map(|record| record.state);
        assert_eq!((first_state, second_state), (Some(1), Some(2)));
    }
}
