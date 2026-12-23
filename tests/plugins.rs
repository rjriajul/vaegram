//! The plugin base: what a plugin adds through `Setup`, and how it sits next to the bot's own handlers.
#![cfg(feature = "plugins")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use vaegram::enums::ClientEvent;
use vaegram::handlers::{Next, UpdateContext, UpdateKind};
use vaegram::plugins::{Gate, Glance, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::test::{TestCallbackQuery, TestChat, TestMessage, TestUser};

type Log = Arc<Mutex<Vec<String>>>;

fn note(log: &Log, line: impl Into<String>) {
    log.lock().unwrap().push(line.into());
}

fn lines(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// A plugin from a name and a closure.
struct With<F>(&'static str, F);

impl<F: FnOnce(&mut Setup) -> Result<()>> Plugin for With<F> {
    fn name(&self) -> &str {
        self.0
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        (self.1)(setup)
    }
}

#[tokio::test]
async fn a_middleware_sees_every_message_and_can_keep_it_from_all_handlers() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let seen = log.clone();
    let gate = move |setup: &mut Setup| {
        setup.outer_middleware(move |ctx: UpdateContext, next: Next| {
            note(&seen, format!("gate {}", ctx.message().map(|m| m.text()).unwrap_or_default()));
            async move { if ctx.user_id() == Some(13) { Ok(()) } else { next.run(ctx).await } }
        });
        Ok(())
    };
    client.plugin(With("gate", gate)).unwrap();
    // Registered after the plugin, and in two groups: the middleware is around both.
    let (first, second) = (log.clone(), log.clone());
    client.on_message(filters::command("start"), move |_| {
        note(&first, "start");
        async { Ok(()) }
    });
    client
        .on_message(filters::all(), move |_| {
            note(&second, "all");
            async { Ok(()) }
        })
        .group(1);

    recorder.feed(TestMessage::private(7, "/start")).await;
    assert_eq!(lines(&log), ["gate /start", "start", "all"]);
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(lines(&log), ["gate hi", "all"]);
    recorder.feed(TestMessage::private(13, "/start")).await;
    assert_eq!(lines(&log), ["gate /start"]);
}

#[tokio::test]
async fn the_first_plugins_middleware_is_outermost_and_values_reach_the_handlers() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    for name in ["outer", "inner"] {
        let log = log.clone();
        let add = move |setup: &mut Setup| {
            setup.outer_middleware(move |mut ctx: UpdateContext, next: Next| {
                let log = log.clone();
                async move {
                    note(&log, format!("{name} in"));
                    ctx.provide(name);
                    let result = next.run(ctx).await;
                    note(&log, format!("{name} out"));
                    result
                }
            });
            Ok(())
        };
        client.plugin(With(name, add)).unwrap();
    }
    let value = |setup: &mut Setup| {
        setup.provide(5_u8);
        Ok(())
    };
    client.plugin(With("value", value)).unwrap();
    let handled = log.clone();
    let mut router = Router::new();
    router.message().handle(filters::all(), move |_: Message, Dep(name): Dep<&'static str>, Dep(n): Dep<u8>| {
        note(&handled, format!("handler {name} {n}"));
        async { Ok(()) }
    });
    client.include_router(router);
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(lines(&log), ["outer in", "inner in", "handler inner 5", "inner out", "outer out"]);
}

#[tokio::test]
async fn a_scoped_middleware_gets_a_kind_without_handlers_and_leaves_it_unhandled() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let (scoped, any, unhandled) = (log.clone(), log.clone(), log.clone());
    let add = move |setup: &mut Setup| {
        setup.outer_middleware_for(UpdateKind::CallbackQuery, move |ctx: UpdateContext, next: Next| {
            note(&scoped, "press");
            next.run(ctx)
        });
        setup.outer_middleware(move |ctx: UpdateContext, next: Next| {
            note(&any, "any");
            next.run(ctx)
        });
        setup.on_unhandled(filters::all(), move |update| {
            note(&unhandled, format!("unhandled {:?}", update.kind().unwrap()));
            async { Ok(()) }
        });
        Ok(())
    };
    client.plugin(With("scoped", add)).unwrap();
    recorder.feed(TestCallbackQuery::new(7, 7, 3, "go")).await;
    assert_eq!(lines(&log), ["press", "any", "unhandled CallbackQuery"]);
    // No handler takes messages, so the middleware for every kind isn't asked about one.
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(lines(&log), ["unhandled Message"]);
}

#[tokio::test]
async fn a_plugins_router_runs_first_and_stop_keeps_what_it_took() {
    let (client, recorder) = Client::recording();
    client.on_message(filters::all(), |msg| async move { msg.reply("bot").await });
    let pinger = |setup: &mut Setup| {
        let mut router = Router::new();
        router.on_message(filters::command("ping"), |msg| async move { msg.reply("pong").await });
        setup.include_router(router).stop();
        Ok(())
    };
    let greeter = |setup: &mut Setup| {
        let mut router = Router::new();
        router.on_message(filters::command("hi"), |msg| async move { msg.reply("hello").await });
        setup.include_router(router);
        Ok(())
    };
    client.plugin(With("pinger", pinger)).unwrap();
    client.plugin(With("greeter", greeter)).unwrap();
    recorder.feed(TestMessage::private(7, "/ping")).await;
    recorder.feed(TestMessage::private(7, "/hi")).await;
    recorder.feed(TestMessage::private(7, "text")).await;
    assert_eq!(recorder.sent_texts(7), ["pong", "hello", "bot", "bot"]);
}

#[tokio::test]
async fn a_plugin_that_fails_or_repeats_a_name_adds_nothing() {
    let (client, recorder) = Client::recording();
    client.on_message(filters::all(), |msg| async move { msg.reply("bot").await });
    let kept = |ok: bool| {
        move |setup: &mut Setup| {
            setup.outer_middleware(|_ctx: UpdateContext, _next: Next| async { Ok(()) });
            if ok { Ok(()) } else { Err(Error::InvalidArgument("bad settings")) }
        }
    };
    let error = client.plugin(With("one", kept(false))).unwrap_err();
    assert!(matches!(error, Error::InvalidArgument("bad settings")));
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(recorder.sent_texts(7), ["bot"], "a failed plugin's middleware runs");

    client.plugin(With("two", |_: &mut Setup| Ok(()))).unwrap();
    assert!(matches!(client.plugin(With("two", kept(true))), Err(Error::InvalidArgument(_))));
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(recorder.sent_texts(7), ["bot", "bot"], "a refused plugin's middleware runs");
    // Not even its `install` runs, which may hand something to what its caller kept.
    let repeated = |_: &mut Setup| panic!("a plugin with a name in use was asked to install");
    assert!(client.plugin(With("two", repeated)).is_err());

    // A kind no middleware runs for is refused, not left without its gate.
    let gate = |setup: &mut Setup| {
        setup.outer_middleware_for(UpdateKind::Unhandled, |_ctx: UpdateContext, _next: Next| async { Ok(()) });
        Ok(())
    };
    assert!(matches!(client.plugin(With("gate", gate)), Err(Error::InvalidArgument(_))));
}

#[tokio::test]
async fn panics_in_background_and_unhandled_work_are_reported() {
    let (client, recorder) = Client::recording();
    let (told, mut events) = tokio::sync::mpsc::unbounded_channel();
    let worker = move |setup: &mut Setup| {
        setup.background(|_| async {
            tokio::task::yield_now().await;
            panic!("the worker broke");
        });
        // Before its future exists: the closure itself panics.
        setup.on_unhandled(filters::all(), |_| -> std::future::Ready<Result<()>> { panic!("the closure broke") });
        setup.on_event(move |event| {
            if let ClientEvent::HandlerPanicked { chat_id, message, .. } = event {
                let _ = told.send((*chat_id, message.clone().unwrap_or_default()));
            }
        });
        Ok(())
    };
    client.plugin(With("worker", worker)).unwrap();
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(events.recv().await.unwrap(), (Some(7), "the closure broke".to_owned()));

    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    assert_eq!(event.expect("nobody heard of the panic").unwrap(), (None, "the worker broke".to_owned()));
    client.stop();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_middleware_leaves_the_choice_of_handlers_as_it_was() {
    // Every group's filter is asked before any handler runs, with a plugin's middleware around them or without, and
    // with another plugin's router before them that has nothing for the message.
    for (middleware, router) in [(false, false), (true, false), (false, true), (true, true)] {
        let (client, recorder) = Client::recording();
        if router {
            let other = |setup: &mut Setup| {
                let mut router = Router::new();
                router.on_message(filters::command("other"), |msg| async move { msg.reply("other").await });
                setup.include_router(router);
                Ok(())
            };
            client.plugin(With("other", other)).unwrap();
        }
        if middleware {
            let pass = |setup: &mut Setup| {
                setup.outer_middleware(|ctx: UpdateContext, next: Next| next.run(ctx));
                Ok(())
            };
            client.plugin(With("pass", pass)).unwrap();
        }
        let waiting = Arc::new(Mutex::new(false));
        let (set, asked) = (waiting.clone(), waiting.clone());
        client.on_message(filters::command("start"), move |msg| {
            *set.lock().unwrap() = true;
            async move { msg.reply("Your name?").await }
        });
        client
            .on_message(filters::create(move |_: &Message| *asked.lock().unwrap()), |msg| async move {
                msg.reply("Hello!").await
            })
            .group(1);
        recorder.feed(TestMessage::private(7, "/start")).await;
        assert_eq!(recorder.sent_texts(7), ["Your name?"], "middleware: {middleware}, router: {router}");
        recorder.feed(TestMessage::private(7, "Ann")).await;
        assert_eq!(recorder.sent_texts(7), ["Your name?", "Hello!"], "middleware: {middleware}, router: {router}");
    }
}

#[tokio::test]
async fn a_middleware_fetches_nothing_for_a_message_no_handler_wants() {
    let (client, recorder) = vaegram::test::TestBuilder::new().fetch_replies(true).recording();
    let pass = |setup: &mut Setup| {
        setup.outer_middleware(|ctx: UpdateContext, next: Next| next.run(ctx));
        Ok(())
    };
    client.plugin(With("pass", pass)).unwrap();
    client.on_message(filters::command("start"), |_| async { Ok(()) });
    recorder.feed(TestMessage::private(7, "hi").reply_to(3)).await;
    assert!(recorder.calls().is_empty(), "{:?}", recorder.calls());
    recorder.feed(TestMessage::private(7, "/start").reply_to(3)).await;
    assert_eq!(recorder.calls().len(), 1, "a wanted message comes with the one it answers");
}

#[tokio::test]
async fn a_failing_unhandled_plugin_leaves_the_update_to_the_bots_own() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let (watched, errors, own) = (log.clone(), log.clone(), log.clone());
    let failing = move |setup: &mut Setup| {
        setup.on_unhandled(filters::all(), |_| async { Err::<(), _>(Error::Unexpected("plugin")) });
        setup.on_error(move |error| note(&watched, format!("seen {}", error.error)));
        Ok(())
    };
    client.plugin(With("failing", failing)).unwrap();
    client.on_error(move |error| {
        note(&errors, format!("on_error {:?} in {:?}", error.kind, error.chat_id));
        async {}
    });
    client.on_unhandled_update(filters::all(), move |_| {
        note(&own, "bot");
        async { Ok(()) }
    });
    recorder.feed(TestMessage::private(7, "hi")).await;
    let lines = lines(&log);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].starts_with("seen ") && lines[2] == "bot", "{lines:?}");
    assert_eq!(lines[1], "on_error Unhandled in Some(7)");
}

#[tokio::test(start_paused = true)]
async fn an_update_whose_handler_a_middleware_cut_short_is_not_unhandled() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let unhandled = log.clone();
    let hurry = move |setup: &mut Setup| {
        setup.outer_middleware(|ctx: UpdateContext, next: Next| async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), next.run(ctx)).await;
            Ok(())
        });
        setup.on_unhandled(filters::all(), move |_| {
            note(&unhandled, "unhandled");
            async { Ok(()) }
        });
        Ok(())
    };
    client.plugin(With("hurry", hurry)).unwrap();
    client.on_message(filters::all(), |_| std::future::pending::<Result<()>>());
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert!(lines(&log).is_empty());
}

#[tokio::test]
async fn with_ordered_chats_and_a_cap_a_middleware_keeps_each_chats_order() {
    let (client, recorder) = vaegram::test::TestBuilder::new().ordered(true).max_concurrent_handlers(2).recording();
    let pass = |setup: &mut Setup| {
        setup.outer_middleware(|ctx: UpdateContext, next: Next| async move {
            tokio::task::yield_now().await;
            next.run(ctx).await
        });
        Ok(())
    };
    client.plugin(With("pass", pass)).unwrap();
    client.on_message(filters::all(), |msg| async move { msg.reply(msg.text()).await });
    let sent: Vec<String> = (0..20).map(|n| n.to_string()).collect();
    for text in &sent {
        recorder.dispatch(TestMessage::private(7, text.as_str())).await;
    }
    recorder.settle().await;
    assert_eq!(recorder.sent_texts(7), sent);
}

#[tokio::test]
async fn hooks_start_before_the_bots_and_stop_after_it_and_background_work_ends() {
    let (client, _recorder) = Client::recording();
    let log = Log::default();
    let (start, stop) = (log.clone(), log.clone());
    client.on_start(move |_| {
        note(&start, "bot start");
        async { Ok(()) }
    });
    client.on_stop(move |_| {
        note(&stop, "bot stop");
        async { Ok(()) }
    });
    for name in ["a", "b"] {
        let log = log.clone();
        let add = move |setup: &mut Setup| {
            let (start, stop) = (log.clone(), log);
            setup.on_start(move |_| {
                note(&start, format!("{name} start"));
                async { Ok(()) }
            });
            setup.on_stop(move |_| {
                note(&stop, format!("{name} stop"));
                async { Ok(()) }
            });
            Ok(())
        };
        client.plugin(With(name, add)).unwrap();
    }
    let alive = Arc::new(());
    let held = Arc::downgrade(&alive);
    let slot = Mutex::new(Some(alive));
    let (ticked, mut ticks) = tokio::sync::mpsc::unbounded_channel();
    let worker = move |setup: &mut Setup| {
        setup.background(move |_client| {
            let (alive, ticked) = (slot.lock().unwrap().take(), ticked.clone());
            async move {
                let _alive = alive;
                let _ = ticked.send(());
                std::future::pending::<()>().await;
            }
        });
        Ok(())
    };
    client.plugin(With("worker", worker)).unwrap();

    let running = client.clone();
    let run = tokio::spawn(async move { running.run().await });
    ticks.recv().await.unwrap();
    client.stop();
    run.await.unwrap().unwrap();
    assert_eq!(lines(&log), ["a start", "b start", "bot start", "bot stop", "b stop", "a stop"]);
    // An aborted task is dropped at its next poll.
    tokio::time::timeout(Duration::from_secs(5), async {
        while held.strong_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the background task outlived run");
}

#[tokio::test]
async fn a_gate_is_asked_once_and_sees_the_same_with_a_listener_open() {
    let mut seen = Vec::new();
    for listening in [false, true] {
        let (client, recorder) = Client::recording();
        let log = Log::default();
        let asked = log.clone();
        let gate = move |setup: &mut Setup| {
            setup.gate(move |update: &mut Glance<'_>| {
                let ids = (update.chat_id(), update.user_id(), update.sender_id(), update.message_id());
                let texts = (update.text(), update.callback_data(), update.media_group_id());
                let marks = [update.is_outgoing(), update.is_service(), update.is_channel_post()];
                let more = [update.is_automatic_forward(), update.is_direct_messages()];
                let kinds = (update.kind(), update.chat_type());
                note(&asked, format!("{ids:?} {texts:?} {marks:?} {more:?} {kinds:?}"));
                Gate::pass()
            });
            Ok(())
        };
        client.plugin(With("gate", gate)).unwrap();
        client.on_message(filters::command("start"), |_| async { Ok(()) });
        client.on_callback_query(filters::data("go"), |_| async { Ok(()) });
        let waiting = client.clone();
        let waiting = listening.then(|| {
            tokio::spawn(async move {
                tokio::join!(waiting.listen::<Message>().chat(99), waiting.listen::<CallbackQuery>().chat(99))
            })
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(waiting.as_ref().is_none_or(|waiting| !waiting.is_finished()), "nobody listens");

        let group = TestChat::supergroup(20);
        recorder.feed(TestMessage::private(7, "/start")).await;
        recorder.feed(TestMessage::in_chat(group.clone(), TestUser::new(7), "hi").reply_to(3)).await;
        recorder.feed(TestMessage::private(7, "mine").outgoing(true)).await;
        recorder.feed(TestCallbackQuery::new(7, group.id(), 5, "go")).await;
        recorder.feed(TestCallbackQuery::new(7, group.id(), 5, "other")).await;
        let lines = lines(&log);
        assert_eq!(lines.len(), 5, "{lines:#?}");
        seen.push(lines);
        if let Some(waiting) = waiting {
            waiting.abort();
        }
    }
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn what_a_gate_keeps_or_panics_on_reaches_no_handler_and_no_later_gate() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let (panics, later, taken, unhandled) = (log.clone(), log.clone(), log.clone(), log.clone());
    let first = move |setup: &mut Setup| {
        setup.gate(|update: &mut Glance<'_>| match update.text() {
            "keep" => Gate::keep(),
            "panic" => panic!("the gate broke"),
            _ => Gate::pass(),
        });
        setup.on_event(move |event| {
            if let ClientEvent::HandlerPanicked { chat_id, message, .. } = event {
                note(&panics, format!("{chat_id:?} {}", message.as_deref().unwrap_or_default()));
            }
        });
        Ok(())
    };
    let second = move |setup: &mut Setup| {
        setup.gate(move |update: &mut Glance<'_>| {
            note(&later, format!("gate {}", update.text()));
            Gate::pass()
        });
        Ok(())
    };
    client.plugin(With("first", first)).unwrap();
    client.plugin(With("second", second)).unwrap();
    client.on_message(filters::command("start"), move |_| {
        note(&taken, "start");
        async { Ok(()) }
    });
    client.on_unhandled_update(filters::all(), move |_| {
        note(&unhandled, "unhandled");
        async { Ok(()) }
    });
    for (text, expected) in [
        ("/start", &["gate /start", "start"][..]),
        ("hi", &["gate hi", "unhandled"]),
        ("keep", &[]),
        ("panic", &["Some(7) the gate broke"]),
    ] {
        recorder.feed(TestMessage::private(7, text)).await;
        assert_eq!(lines(&log), expected, "{text}");
    }
}

#[tokio::test]
async fn around_handlers_runs_for_updates_a_handler_takes_and_can_keep_them() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let (around, taken) = (log.clone(), log.clone());
    let plugin = move |setup: &mut Setup| {
        setup.around_handlers(move |ctx: UpdateContext, next: Next| {
            note(&around, "around");
            async move { if ctx.user_id() == Some(13) { Ok(()) } else { next.run(ctx).await } }
        });
        let mut router = Router::new();
        router.on_message(filters::command("other"), |_| async { Ok(()) });
        setup.include_router(router);
        Ok(())
    };
    client.plugin(With("around", plugin)).unwrap();
    client.on_message(filters::command("start"), move |_| {
        note(&taken, "start");
        async { Ok(()) }
    });
    recorder.feed(TestMessage::private(7, "hi")).await;
    assert_eq!(lines(&log), [""; 0]);
    recorder.feed(TestMessage::private(7, "/start")).await;
    assert_eq!(lines(&log), ["around", "start"]);
    recorder.feed(TestMessage::private(13, "/start")).await;
    assert_eq!(lines(&log), ["around"]);
}

#[tokio::test]
async fn send_hooks_change_and_see_what_the_client_sends() {
    let (client, recorder) = Client::recording();
    let log = Log::default();
    let sent = log.clone();
    let add = move |setup: &mut Setup| {
        setup.before_send(|draft| draft.set_silent(true));
        setup.after_send(move |message| note(&sent, format!("{} silent={}", message.id, message.silent)));
        Ok(())
    };
    client.plugin(With("quiet", add)).unwrap();
    let message = client.send_message(7, "hi").await.unwrap();
    assert_eq!(recorder.sent_texts(7), ["hi"]);
    assert!(message.silent);
    assert_eq!(lines(&log), [format!("{} silent=true", message.id)]);
}
