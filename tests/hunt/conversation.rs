//! Conversations under pressure: two starts at once, a timeout racing an answer, bursts, forum topics, presses,
//! commands and panics. Every test drives the public API through the test kit, and each comment names the documented
//! behaviour it holds the code to.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::Client;
use vaegram::conversation::{Conversation, Scope};
use vaegram::enums::ClientEvent;
use vaegram::filters;
use vaegram::test::{CallKind, CallRecorder, TestCallbackQuery, TestChat, TestMessage, TestUser};
use vaegram::types::{CallbackQuery, Message};

/// Runs `f` and fails if it takes 5 seconds: a test client answers at once.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.expect("it hung")
}

/// Waits until `done` holds. A conversation runs on a task of its own, and what it passes on reaches the handlers
/// once the dispatcher routes it again, so this settles and looks again until it holds.
async fn until(recorder: &CallRecorder, done: impl Fn() -> bool) -> bool {
    let reached = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            recorder.settle().await;
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    reached.is_ok()
}

/// Waits until the client has sent exactly `expected` to `chat`.
async fn texts(recorder: &CallRecorder, chat: i64, expected: &[&str]) {
    let reached = until(recorder, || recorder.sent_texts(chat) == expected).await;
    assert!(reached, "sent {:?}, expected {expected:?}", recorder.sent_texts(chat));
}

/// The texts of the button press answers the client sent.
fn answers(recorder: &CallRecorder) -> Vec<String> {
    let answer = |call: vaegram::test::RecordedCall| match call.kind {
        CallKind::AnswerCallbackQuery { text, .. } => Some(text.unwrap_or_default()),
        _ => None,
    };
    recorder.calls().into_iter().filter_map(answer).collect()
}

/// Waits until the client has answered exactly `expected` to button presses.
async fn answered(recorder: &CallRecorder, expected: &[&str]) {
    let reached = until(recorder, || answers(recorder) == expected).await;
    assert!(reached, "answered {:?}, expected {expected:?}", answers(recorder));
}

/// The errors `on_error` gets, as text.
fn errors(client: &Client) -> Arc<Mutex<Vec<String>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    client.on_error(move |e| {
        let sink = Arc::clone(&sink);
        async move { sink.lock().unwrap().push(e.error.to_string()) }
    });
    log
}

/// Starts the conversation named after `/go `, e.g. `/go ants`.
fn go(client: &Client) {
    client.on_message(filters::command("go"), |msg| async move {
        let name = msg.text().trim_start_matches("/go").trim().to_owned();
        msg.client().enter_conversation(&name, msg.clone())
    });
}

/// Answers every text nobody else wanted, so a leaked update shows up as `"echo"`.
fn echo(client: &Client) {
    client.on_message(filters::text(), |msg| async move { msg.reply("echo").await });
}

async fn say(recorder: &CallRecorder, chat: &TestChat, user: i64, text: &str) {
    soon(recorder.feed(TestMessage::in_chat(chat.clone(), TestUser::new(user), text))).await;
}

/// A text from `user` in the forum topic `thread`.
async fn written(recorder: &CallRecorder, chat: &TestChat, user: i64, thread: i32, text: &str) {
    soon(recorder.feed(TestMessage::in_chat(chat.clone(), TestUser::new(user), text).thread_id(thread))).await;
}

fn press(chat: &TestChat, user: i64, message_id: i32, data: &str) -> TestCallbackQuery {
    TestCallbackQuery::new(user, chat.id(), message_id, data).chat(chat.clone())
}

/// Lets the conversations run up to their next wait, for a wait that must be armed before its update arrives.
async fn armed() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn two_names_for_one_key_let_the_first_run_and_refuse_the_second() {
    let (client, recorder) = Client::recording();
    let errors = errors(&client);
    client
        .conversation("first", |mut conv: Conversation, msg: Message| async move {
            msg.reply("first asks").await?;
            let said = conv.wait_for(filters::text()).await?;
            msg.reply(format!("first got {}", said.text())).await?;
            Ok(())
        })
        .ignore_commands();
    client
        .conversation("second", |mut conv: Conversation, msg: Message| async move {
            msg.reply("second asks").await?;
            let said = conv.wait_for(filters::text()).await?;
            msg.reply(format!("second got {}", said.text())).await?;
            Ok(())
        })
        .ignore_commands();
    client.on_message(
        filters::command("first"),
        |msg| async move { msg.client().enter_conversation("first", msg.clone()) },
    );
    client.on_message(filters::command("second"), |msg| async move {
        msg.client().enter_conversation("second", msg.clone())
    });
    client.on_message(filters::command("done"), |msg| async move {
        let ended = msg.client().exit_conversation("first", &msg);
        msg.reply(format!("ended {ended}")).await
    });
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/first"))).await;
    texts(&recorder, 42, &["first asks"]).await;
    // Another conversation name under the same key is refused, and the error names the one that runs.
    soon(recorder.feed(TestMessage::private(42, "/second"))).await;
    let refused = until(&recorder, || {
        errors.lock().unwrap().iter().any(|e| e.contains("already running") && e.contains("first"))
    })
    .await;
    assert!(refused, "{errors:?}");
    // Ending the first frees the key: the second starts and its answer reaches it.
    soon(recorder.feed(TestMessage::private(42, "/done"))).await;
    texts(&recorder, 42, &["first asks", "ended 1"]).await;
    soon(recorder.feed(TestMessage::private(42, "/second"))).await;
    texts(&recorder, 42, &["first asks", "ended 1", "second asks"]).await;
    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    texts(&recorder, 42, &["first asks", "ended 1", "second asks", "second got hi"]).await;
}

#[tokio::test]
async fn two_starts_at_once_run_one_conversation_and_report_the_other() {
    let (client, recorder) = Client::recording();
    let errors = errors(&client);
    let starts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&starts);
    client
        .conversation("race", move |mut conv: Conversation, msg: Message| {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                msg.reply("race started").await?;
                conv.wait_for(filters::text()).await?;
                Ok(())
            }
        })
        .ignore_commands();
    go(&client);

    // Two updates in flight at once: both handlers run before either update is settled.
    soon(recorder.dispatch(TestMessage::private(42, "/go race"))).await;
    soon(recorder.dispatch(TestMessage::private(42, "/go race"))).await;
    let once = until(&recorder, || starts.load(Ordering::SeqCst) == 1 && errors.lock().unwrap().len() == 1).await;
    assert!(once, "{} starts", starts.load(Ordering::SeqCst));
    let reported = errors.lock().unwrap().clone();
    assert!(reported.len() == 1 && reported[0].contains("already running"), "{reported:?}");
    // Exactly one conversation answered, and it is still waiting.
    texts(&recorder, 42, &["race started"]).await;
    recorder.settle().await;
    armed().await;
    assert_eq!(recorder.sent_texts(42), ["race started"]);
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_wait_can_be_caught_and_the_late_answer_still_counts() {
    let (client, recorder) = Client::recording();
    let errors = errors(&client);
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client.conversation("slow", move |mut conv: Conversation, msg: Message| {
        let gate = Arc::clone(&held);
        async move {
            msg.reply("first?").await?;
            match conv.wait_for(filters::text()).timeout(Duration::from_secs(5)).await {
                Ok(said) => {
                    msg.reply(format!("early {}", said.text())).await?;
                }
                Err(_) => {
                    msg.reply("too slow").await?;
                    // The conversation runs its own code now: an answer here is kept for the next wait.
                    gate.notified().await;
                }
            }
            let late = conv.wait_for(filters::text()).no_timeout().await?;
            msg.reply(format!("late {}", late.text())).await?;
            Ok(())
        }
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go slow"))).await;
    texts(&recorder, 42, &["first?"]).await;
    // The wait's five seconds pass with no answer: the timeout is a `Result`, not the end of the flow.
    tokio::time::sleep(Duration::from_secs(6)).await;
    texts(&recorder, 42, &["first?", "too slow"]).await;
    soon(recorder.feed(TestMessage::private(42, "hello"))).await;
    gate.notify_one();
    // The answer that came between the waits is the next wait's, not the echo's.
    texts(&recorder, 42, &["first?", "too slow", "late hello"]).await;
    recorder.settle().await;
    assert!(errors.lock().unwrap().is_empty(), "{errors:?}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_already_buffered_counts_even_when_the_timeout_would_fire_at_once() {
    let (client, recorder) = Client::recording();
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client.conversation("prompt", move |mut conv: Conversation, msg: Message| {
        let gate = Arc::clone(&held);
        async move {
            msg.reply("name?").await?;
            // Held while the answer arrives, so the wait starts with it already waiting.
            gate.notified().await;
            let said = conv.wait_for(filters::text()).timeout(Duration::from_millis(1)).await?;
            msg.reply(format!("hi {}", said.text())).await?;
            Ok(())
        }
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go prompt"))).await;
    texts(&recorder, 42, &["name?"]).await;
    soon(recorder.feed(TestMessage::private(42, "Ann"))).await;
    gate.notify_one();
    // The answer that was already there beats the one-millisecond deadline instead of timing out.
    texts(&recorder, 42, &["name?", "hi Ann"]).await;
}

#[tokio::test]
async fn a_burst_between_waits_keeps_sixty_four_and_hands_the_rest_to_the_handlers() {
    let (client, recorder) = Client::recording();
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client.conversation("sink", move |mut conv: Conversation, msg: Message| {
        let gate = Arc::clone(&held);
        async move {
            msg.reply("ready").await?;
            gate.notified().await;
            // The inbox keeps 64 updates for the next waits; the 65th and later were the handlers' all along.
            let mut taken = Vec::new();
            for _ in 0..64 {
                taken.push(conv.wait_for(filters::text()).await?.text().to_owned());
            }
            msg.reply(taken.join(" ")).await?;
            Ok(())
        }
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go sink"))).await;
    texts(&recorder, 42, &["ready"]).await;
    for i in 1..=70 {
        soon(recorder.feed(TestMessage::private(42, format!("m{i}")))).await;
    }
    // Six of the seventy were past the 64 kept: they reached the echo while the conversation ran no wait.
    let mut leaked = vec!["ready".to_owned()];
    leaked.extend((0..6).map(|_| "echo".to_owned()));
    let capped = until(&recorder, || recorder.sent_texts(42) == leaked).await;
    assert!(capped, "sent {:?}", recorder.sent_texts(42));

    gate.notify_one();
    let mut all = leaked.clone();
    let kept: Vec<String> = (1..=64).map(|i| format!("m{i}")).collect();
    all.push(kept.join(" "));
    let drained = until(&recorder, || recorder.sent_texts(42) == all).await;
    assert!(drained, "sent {:?}", recorder.sent_texts(42));
}

#[tokio::test]
async fn a_burst_during_a_wait_takes_the_first_match_and_keeps_the_rest() {
    let (client, recorder) = Client::recording();
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client.conversation("pick", move |mut conv: Conversation, msg: Message| {
        let gate = Arc::clone(&held);
        async move {
            msg.reply("waiting").await?;
            let first = conv.wait_for(filters::text_starts_with("a")).await?;
            msg.reply(format!("one {}", first.text())).await?;
            gate.notified().await;
            let second = conv.wait_for(filters::text_starts_with("a")).await?;
            msg.reply(format!("two {}", second.text())).await?;
            Ok(())
        }
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go pick"))).await;
    texts(&recorder, 42, &["waiting"]).await;
    // Fails the wait's filter: the handlers get it.
    soon(recorder.feed(TestMessage::private(42, "b1"))).await;
    texts(&recorder, 42, &["waiting", "echo"]).await;
    // Two arrive while the wait is armed, before the conversation is polled again: the first is the answer.
    soon(recorder.dispatch(TestMessage::private(42, "a1"))).await;
    soon(recorder.dispatch(TestMessage::private(42, "a2"))).await;
    recorder.settle().await;
    texts(&recorder, 42, &["waiting", "echo", "one a1"]).await;
    // The second one waits for the next wait; it is not echoed and not dropped.
    gate.notify_one();
    texts(&recorder, 42, &["waiting", "echo", "one a1", "two a2"]).await;
}

#[tokio::test]
async fn a_parallel_conversation_keeps_nothing_between_its_waits() {
    let (client, recorder) = Client::recording();
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client
        .conversation("toss", move |mut conv: Conversation, msg: Message| {
            let gate = Arc::clone(&held);
            async move {
                msg.reply("ready").await?;
                gate.notified().await;
                let said = conv.wait_for(filters::text()).await?;
                msg.reply(format!("toss got {}", said.text())).await?;
                Ok(())
            }
        })
        .parallel();
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go toss"))).await;
    texts(&recorder, 42, &["ready"]).await;
    // A parallel conversation never holds up updates another might wait for: the handlers get this one.
    soon(recorder.feed(TestMessage::private(42, "hello"))).await;
    texts(&recorder, 42, &["ready", "echo"]).await;
    gate.notify_one();
    armed().await;
    soon(recorder.feed(TestMessage::private(42, "next"))).await;
    texts(&recorder, 42, &["ready", "echo", "toss got next"]).await;
}

#[tokio::test]
async fn a_conversation_keeps_what_arrives_between_its_waits() {
    let (client, recorder) = Client::recording();
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = Arc::clone(&gate);
    client.conversation("keep", move |mut conv: Conversation, msg: Message| {
        let gate = Arc::clone(&held);
        async move {
            msg.reply("ready").await?;
            gate.notified().await;
            let first = conv.wait_for(filters::text()).await?;
            msg.reply(format!("keep a {}", first.text())).await?;
            let second = conv.wait_for(filters::text()).await?;
            msg.reply(format!("keep b {}", second.text())).await?;
            Ok(())
        }
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go keep"))).await;
    texts(&recorder, 42, &["ready"]).await;
    // Between waits the conversation keeps it: no echo, and the very next wait reads it.
    soon(recorder.feed(TestMessage::private(42, "hello"))).await;
    texts(&recorder, 42, &["ready"]).await;
    gate.notify_one();
    armed().await;
    soon(recorder.feed(TestMessage::private(42, "next"))).await;
    texts(&recorder, 42, &["ready", "keep a hello", "keep b next"]).await;
}

#[tokio::test]
async fn a_topic_conversation_ignores_another_topic_and_another_user() {
    let (client, recorder) = Client::recording();
    client
        .conversation("topic", |mut conv: Conversation, msg: Message| async move {
            msg.reply("topic ask").await?;
            let said = conv.wait_for(filters::text()).await?;
            msg.reply(format!("topic got {} says {}", said.text(), msg.message_thread_id.unwrap_or(0))).await?;
            Ok(())
        })
        .scope(Scope::UserInTopic);
    client.on_message(
        filters::command("ask"),
        |msg| async move { msg.client().enter_conversation("topic", msg.clone()) },
    );
    echo(&client);

    let forum = TestChat::supergroup(77).forum(true);
    soon(recorder.feed(TestMessage::in_chat(forum.clone(), TestUser::new(1), "/ask").thread_id(5).id(500))).await;
    texts(&recorder, forum.id(), &["topic ask"]).await;
    // The same user in another topic is not this conversation's.
    written(&recorder, &forum, 1, 6, "in six").await;
    texts(&recorder, forum.id(), &["topic ask", "echo"]).await;
    // Another member in this topic is not either: the scope keys by user.
    written(&recorder, &forum, 2, 5, "in five by two").await;
    texts(&recorder, forum.id(), &["topic ask", "echo", "echo"]).await;
    // A reply inside the topic is still in the topic.
    let reply = TestMessage::in_chat(forum.clone(), TestUser::new(1), "right").thread_id(5).reply_to(500);
    soon(recorder.feed(reply)).await;
    texts(&recorder, forum.id(), &["topic ask", "echo", "echo", "topic got right says 5"]).await;
}

#[tokio::test]
async fn a_chat_topic_conversation_takes_any_members_answer_in_its_topic() {
    let (client, recorder) = Client::recording();
    client
        .conversation("room", |mut conv: Conversation, msg: Message| async move {
            msg.reply("room ask").await?;
            let said = conv.wait_for(filters::text()).await?;
            said.reply(format!("room shared {} got {}", conv.user_id().is_none(), said.text())).await?;
            Ok(())
        })
        .scope(Scope::ChatTopic);
    client.on_message(
        filters::command("room"),
        |msg| async move { msg.client().enter_conversation("room", msg.clone()) },
    );
    echo(&client);

    let forum = TestChat::supergroup(77).forum(true);
    soon(recorder.feed(TestMessage::in_chat(forum.clone(), TestUser::new(1), "/room").thread_id(5))).await;
    texts(&recorder, forum.id(), &["room ask"]).await;
    // Another topic belongs to another conversation.
    written(&recorder, &forum, 2, 6, "elsewhere").await;
    texts(&recorder, forum.id(), &["room ask", "echo"]).await;
    // A whole topic is one conversation, so another member's text in it is the answer.
    written(&recorder, &forum, 3, 5, "yes").await;
    texts(&recorder, forum.id(), &["room ask", "echo", "room shared true got yes"]).await;
}

#[tokio::test]
async fn another_members_press_is_not_the_conversations_answer() {
    let (client, recorder) = Client::recording();
    client.conversation("confirm", |mut conv: Conversation, msg: Message| async move {
        msg.reply("press yes").await?;
        let pressed = conv.wait_for_callback_query(filters::data("yes")).await?;
        pressed.answer().text("counted").await?;
        msg.reply("counted").await?;
        Ok(())
    });
    client.on_callback_query(filters::all(), |q| async move { q.answer().text("not yours").await });
    go(&client);

    let group = TestChat::supergroup(77);
    say(&recorder, &group, 1, "/go confirm").await;
    texts(&recorder, group.id(), &["press yes"]).await;
    // Another member's press is the handler's, and the conversation keeps waiting.
    soon(recorder.feed(press(&group, 2, 500, "yes"))).await;
    answered(&recorder, &["not yours"]).await;
    texts(&recorder, group.id(), &["press yes"]).await;
    // The member's own press ends the wait.
    soon(recorder.feed(press(&group, 1, 500, "yes"))).await;
    answered(&recorder, &["not yours", "counted"]).await;
    texts(&recorder, group.id(), &["press yes", "counted"]).await;
}

#[tokio::test]
async fn a_press_during_a_text_wait_and_a_text_during_a_press_wait_go_to_the_handlers() {
    let (client, recorder) = Client::recording();
    client.conversation("both", |mut conv: Conversation, msg: Message| async move {
        msg.reply("name?").await?;
        let name = conv.wait_for(filters::text()).await?.text().to_owned();
        msg.reply(format!("hi {name}")).await?;
        let pressed = conv.wait_for_callback_query(filters::data("ok")).await?;
        pressed.answer().text("taken").await?;
        msg.reply("done").await?;
        Ok(())
    });
    client.on_callback_query(filters::all(), |q| async move { q.answer().text("early").await });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go both"))).await;
    texts(&recorder, 42, &["name?"]).await;
    // A wait for text never takes a press, and a wait for a press never takes text.
    soon(recorder.feed(press(&TestChat::private(42), 42, 7, "ok"))).await;
    answered(&recorder, &["early"]).await;
    soon(recorder.feed(TestMessage::private(42, "Ann"))).await;
    texts(&recorder, 42, &["name?", "hi Ann"]).await;
    soon(recorder.feed(TestMessage::private(42, "extra"))).await;
    texts(&recorder, 42, &["name?", "hi Ann", "echo"]).await;
    soon(recorder.feed(press(&TestChat::private(42), 42, 7, "ok"))).await;
    answered(&recorder, &["early", "taken"]).await;
    texts(&recorder, 42, &["name?", "hi Ann", "echo", "done"]).await;
}

#[tokio::test]
async fn a_conversation_started_by_a_press_waits_for_a_message() {
    let (client, recorder) = Client::recording();
    client.conversation("press-start", |mut conv: Conversation, query: CallbackQuery| async move {
        query.answer().text("started").await?;
        let said = conv.wait_for(filters::text()).await?;
        let ids = format!("{} {}", conv.chat_id().unwrap_or(0), conv.user_id().unwrap_or(0));
        said.reply(format!("press-start {ids} {}", said.text())).await?;
        Ok(())
    });
    client.on_callback_query(filters::data("begin"), |q| async move {
        q.client().enter_conversation("press-start", q.clone())
    });
    echo(&client);

    soon(recorder.feed(press(&TestChat::private(42), 42, 5, "begin"))).await;
    answered(&recorder, &["started"]).await;
    soon(recorder.feed(TestMessage::private(42, "hi"))).await;
    texts(&recorder, 42, &["press-start 42 42 hi"]).await;
}

#[tokio::test]
async fn entering_with_the_wrong_kind_or_an_unknown_name_starts_nothing() {
    let (client, recorder) = Client::recording();
    let errors = errors(&client);
    client.conversation("press-only", |mut conv: Conversation, query: CallbackQuery| async move {
        query.answer().await?;
        conv.wait_for(filters::text()).await?;
        Ok(())
    });
    client.on_message(filters::command("wrong"), |msg| async move {
        msg.client().enter_conversation("press-only", msg.clone())
    });
    client.on_message(filters::command("missing"), |msg| async move {
        msg.client().enter_conversation("nowhere", msg.clone())
    });

    soon(recorder.feed(TestMessage::private(42, "/wrong"))).await;
    soon(recorder.feed(TestMessage::private(42, "/missing"))).await;
    let named = until(&recorder, || {
        let errors = errors.lock().unwrap();
        errors.iter().any(|e| e.contains("another kind of update"))
            && errors.iter().any(|e| e.contains("no conversation is registered"))
    })
    .await;
    assert!(named, "{errors:?}");
    recorder.settle().await;
    assert_eq!(errors.lock().unwrap().len(), 2);
    // Neither refusal started a conversation: no press was answered and nothing started waiting.
    assert!(answers(&recorder).is_empty(), "{:?}", answers(&recorder));
}

#[tokio::test]
async fn two_parallel_conversations_of_one_name_both_end_on_exit() {
    let (client, recorder) = Client::recording();
    client
        .conversation("pair", |mut conv: Conversation, msg: Message| async move {
            msg.reply("pair in").await?;
            let said = conv.wait_for(filters::text()).await?;
            msg.reply(format!("pair one {}", said.text())).await?;
            conv.wait_for(filters::text()).await?;
            msg.reply("pair two").await?;
            Ok(())
        })
        .parallel()
        .ignore_commands();
    client.on_message(
        filters::command("join"),
        |msg| async move { msg.client().enter_conversation("pair", msg.clone()) },
    );
    client.on_message(filters::command("stop"), |msg| async move {
        let ended = msg.client().exit_conversation("pair", &msg);
        let active = msg.client().is_conversation_active("pair", &msg);
        msg.reply(format!("ended {ended} active {active}")).await
    });
    echo(&client);

    say(&recorder, &TestChat::private(42), 42, "/join").await;
    texts(&recorder, 42, &["pair in"]).await;
    // Two of one name may run side by side when both are parallel.
    say(&recorder, &TestChat::private(42), 42, "/join").await;
    texts(&recorder, 42, &["pair in", "pair in"]).await;
    // One exit ends both, and the key is free for the next text.
    say(&recorder, &TestChat::private(42), 42, "/stop").await;
    texts(&recorder, 42, &["pair in", "pair in", "ended 2 active false"]).await;
    say(&recorder, &TestChat::private(42), 42, "after").await;
    texts(&recorder, 42, &["pair in", "pair in", "ended 2 active false", "echo"]).await;
}

#[tokio::test]
async fn a_panic_inside_an_otherwise_is_reported_and_frees_the_key() {
    let (client, recorder) = Client::recording();
    let panics = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&panics);
    client.on_event(move |event| {
        if let ClientEvent::HandlerPanicked { message, .. } = event {
            sink.lock().unwrap().push(message.unwrap_or_default());
        }
    });
    client.conversation("pick", |mut conv: Conversation, msg: Message| async move {
        msg.reply("pick?").await?;
        let number: u32 = conv
            .form()
            .number()
            .otherwise(|m: Message| async move {
                if m.text() == "boom" {
                    panic!("bad pick");
                }
                m.reply("a number, please.").await
            })
            .await?;
        msg.reply(format!("number {number}")).await?;
        Ok(())
    });
    go(&client);
    echo(&client);

    soon(recorder.feed(TestMessage::private(42, "/go pick"))).await;
    texts(&recorder, 42, &["pick?"]).await;
    soon(recorder.feed(TestMessage::private(42, "abc"))).await;
    texts(&recorder, 42, &["pick?", "a number, please."]).await;
    soon(recorder.feed(TestMessage::private(42, "boom"))).await;
    let reported = until(&recorder, || panics.lock().unwrap().iter().any(|p| p.contains("bad pick"))).await;
    assert!(reported, "{panics:?}");
    // The panic freed the key: the same flow starts again and goes on.
    soon(recorder.feed(TestMessage::private(42, "/go pick"))).await;
    texts(&recorder, 42, &["pick?", "a number, please.", "pick?"]).await;
    soon(recorder.feed(TestMessage::private(42, "42"))).await;
    texts(&recorder, 42, &["pick?", "a number, please.", "pick?", "number 42"]).await;
}

#[tokio::test]
async fn the_user_scope_follows_its_user_to_another_chat() {
    let (client, recorder) = Client::recording();
    client
        .conversation("follow", |mut conv: Conversation, msg: Message| async move {
            msg.reply("where?").await?;
            let said = conv.wait_for(filters::text()).await?;
            said.reply(format!("follow got {}", said.text())).await?;
            Ok(())
        })
        .scope(Scope::User)
        .ignore_commands();
    client.on_message(filters::command("follow"), |msg| async move {
        msg.client().enter_conversation("follow", msg.clone())
    });
    echo(&client);

    // Started in the private chat, the conversation follows its user into a group.
    soon(recorder.feed(TestMessage::private(42, "/follow"))).await;
    texts(&recorder, 42, &["where?"]).await;
    let group = TestChat::supergroup(55);
    // Another member's text is not this user's answer.
    say(&recorder, &group, 7, "not mine").await;
    texts(&recorder, group.id(), &["echo"]).await;
    say(&recorder, &group, 42, "here").await;
    texts(&recorder, group.id(), &["echo", "follow got here"]).await;
}

#[tokio::test]
async fn a_press_under_a_topic_scope_is_refused_with_a_reason_that_names_it() {
    let (client, recorder) = Client::recording();
    let errors = errors(&client);
    client
        .conversation("vote", |mut conv: Conversation, _query: CallbackQuery| async move {
            conv.wait_for(filters::text()).await?;
            Ok(())
        })
        .scope(Scope::UserInTopic);
    client
        .on_callback_query(filters::data("start"), |q| async move { q.client().enter_conversation("vote", q.clone()) });

    let forum = TestChat::supergroup(77).forum(true);
    soon(recorder.feed(press(&forum, 1, 500, "start"))).await;
    let refused = until(&recorder, || errors.lock().unwrap().iter().any(|e| e.contains("scope"))).await;
    assert!(refused, "{errors:?}");
    // The press has a chat and a user; only its topic is unknown, so the refusal should say that.
    let text = errors.lock().unwrap().join(" | ");
    assert!(text.contains("topic") || text.contains("press"), "the refusal names the wrong cause: {text}");
}
