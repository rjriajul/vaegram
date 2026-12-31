//! `I18n`: which language a user gets, how files are read, and what becomes of the values put into a text.
#![cfg(feature = "plugins")]

use std::io;
use std::sync::{Arc, Mutex};

use vaegram::dialogue::{DialogueKey, DialogueMemoryStorage, DialogueRecord, DialogueStorage};
use vaegram::enums::ClientEvent;
use vaegram::handlers::{FromContext, Next, UpdateContext};
use vaegram::plugins::{I18n, Lang, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::storage::StorageFuture;
use vaegram::test::{CallKind, CallRecorder, TestBuilder, TestCallbackQuery, TestChat, TestMessage, TestUser};

const HINDI: i64 = 1;
const BRAZILIAN: i64 = 2;
const JAPANESE: i64 = 3;
const UNKNOWN: i64 = 4;

const EN: &str = "hi = Hello, {name}!\nbye = Bye\nsaved = Saved";
const HI: &str = "hi = नमस्ते, {name}!\nbye = अलविदा\nsaved = सहेजा गया";
const PT: &str = "hi = Olá, {name}!";

/// Gives the users above the app languages `TestUser` doesn't carry.
struct Apps;

impl Plugin for Apps {
    fn name(&self) -> &str {
        "apps"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.outer_middleware(|mut ctx: UpdateContext, next: Next| async move {
            let code = match ctx.user_id() {
                Some(HINDI) => Some("hi"),
                Some(BRAZILIAN) => Some("pt-br"),
                Some(JAPANESE) => Some("ja"),
                _ => None,
            };
            if let Some(user) = ctx.event_mut::<Message>().and_then(|message| message.from_user.as_deref_mut()) {
                user.language_code = code.map(str::to_owned);
            }
            if let Some(query) = ctx.event_mut::<CallbackQuery>() {
                query.from_user.language_code = code.map(str::to_owned);
            }
            next.run(ctx).await
        });
        Ok(())
    }
}

fn texts() -> I18n {
    let i18n = I18n::new("en").locale("hi", HI).unwrap();
    i18n.locale("pt", PT).unwrap().locale("en", EN).unwrap()
}

/// A bot that answers a key with its text, and takes the language to store from a button's data.
fn bot(i18n: I18n) -> (Client, CallRecorder) {
    let (client, recorder) = Client::recording();
    client.plugin(Apps).unwrap();
    client.plugin(i18n).unwrap();
    let mut router = Router::new();
    router.message().handle(filters::all(), |msg: Message, Dep(lang): Dep<Lang>| async move {
        msg.answer(lang.t(msg.text()).arg("name", "Ann")).await
    });
    router.callback_query().handle(filters::all(), |query: CallbackQuery, Dep(i18n): Dep<I18n>| async move {
        match i18n.set_language(query.from_user.id, &query.data).await {
            Ok(lang) => query.answer().text(lang.t("saved")).await,
            Err(_) => query.answer().text("refused").await,
        }
    });
    client.include_router(router);
    (client, recorder)
}

fn in_group(chat: &TestChat, user_id: i64, text: &str) -> TestMessage {
    TestMessage::in_chat(chat.clone(), TestUser::new(user_id), text)
}

fn answers(recorder: &CallRecorder) -> Vec<String> {
    let calls = recorder.calls().into_iter();
    calls
        .filter_map(|call| match call.kind {
            CallKind::AnswerCallbackQuery { text, .. } => text,
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn users_of_one_group_each_get_their_language() {
    let (_client, recorder) = bot(texts());
    let group = TestChat::supergroup(5);
    for user in [HINDI, BRAZILIAN, JAPANESE, UNKNOWN, HINDI] {
        recorder.feed(in_group(&group, user, "hi")).await;
    }
    let sent = recorder.sent_texts(group.id());
    assert_eq!(sent, ["नमस्ते, Ann!", "Olá, Ann!", "Hello, Ann!", "Hello, Ann!", "नमस्ते, Ann!"]);
}

#[tokio::test]
async fn a_missing_key_comes_from_the_default_locale_and_then_shows_itself() {
    let (_client, recorder) = bot(texts());
    recorder.feed(TestMessage::private(BRAZILIAN, "bye")).await;
    recorder.feed(TestMessage::private(BRAZILIAN, "nothing.here")).await;
    assert_eq!(recorder.sent_texts(BRAZILIAN), ["Bye", "nothing.here"]);
}

#[tokio::test]
async fn a_stored_choice_beats_the_apps_language_for_that_user_alone() {
    let (_client, recorder) = bot(texts());
    let group = TestChat::supergroup(5);
    recorder.feed(TestCallbackQuery::new(BRAZILIAN, group.id(), 9, "hi")).await;
    // The answer to the choice is in the new language already.
    assert_eq!(answers(&recorder), ["सहेजा गया"]);
    recorder.feed(in_group(&group, BRAZILIAN, "bye")).await;
    recorder.feed(in_group(&group, UNKNOWN, "bye")).await;
    recorder.feed(TestMessage::private(BRAZILIAN, "bye")).await;
    assert_eq!(recorder.sent_texts(group.id()), ["अलविदा", "Bye"]);
    assert_eq!(recorder.sent_texts(BRAZILIAN), ["अलविदा"]);
}

#[tokio::test]
async fn a_made_up_language_is_refused_and_keeps_the_choice() {
    let (_client, recorder) = bot(texts());
    for data in ["hi", "xx", "", "-"] {
        recorder.feed(TestCallbackQuery::new(UNKNOWN, UNKNOWN, 9, data)).await;
    }
    assert_eq!(answers(&recorder), ["सहेजा गया", "refused", "refused", "refused"]);
    recorder.feed(TestMessage::private(UNKNOWN, "bye")).await;
    assert_eq!(recorder.sent_texts(UNKNOWN), ["अलविदा"]);
}

#[tokio::test]
async fn choices_in_a_storage_survive_a_restart() {
    let storage = Arc::new(DialogueMemoryStorage::<String>::new());
    let (_client, recorder) = bot(texts().storage(storage.clone()));
    recorder.feed(TestCallbackQuery::new(UNKNOWN, UNKNOWN, 9, "hi")).await;

    let (_client, recorder) = bot(texts().storage(storage.clone()));
    recorder.feed(TestMessage::private(UNKNOWN, "bye")).await;
    assert_eq!(recorder.sent_texts(UNKNOWN), ["अलविदा"]);

    // The bot dropped the language since: the user gets what their app says.
    let (_client, recorder) = bot(I18n::new("en").locale("en", EN).unwrap().storage(storage));
    recorder.feed(TestMessage::private(UNKNOWN, "bye")).await;
    assert_eq!(recorder.sent_texts(UNKNOWN), ["Bye"]);
}

/// Notes the language a middleware of its own finds.
struct Watch(Arc<Mutex<Vec<String>>>);

impl Plugin for Watch {
    fn name(&self) -> &str {
        "watch"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.outer_middleware(move |ctx: UpdateContext, next: Next| {
            let lang = Dep::<Lang>::from_context(&ctx).map(|lang| lang.code().to_owned());
            self.0.lock().unwrap().push(lang.unwrap_or_default());
            next.run(ctx)
        });
        Ok(())
    }
}

#[tokio::test]
async fn another_plugins_middleware_takes_the_language_of_the_user() {
    let (client, recorder) = bot(texts());
    let seen = Arc::new(Mutex::new(Vec::new()));
    client.plugin(Watch(seen.clone())).unwrap();
    recorder.feed(TestCallbackQuery::new(UNKNOWN, UNKNOWN, 9, "hi")).await;
    recorder.feed(TestMessage::private(UNKNOWN, "bye")).await;
    recorder.feed(TestMessage::private(BRAZILIAN, "bye")).await;
    assert_eq!(*seen.lock().unwrap(), ["en", "hi", "pt"]);
}

struct Broken;

impl DialogueStorage<String> for Broken {
    fn get<'a>(&'a self, _: &'a DialogueKey) -> StorageFuture<'a, Option<DialogueRecord<String>>> {
        Box::pin(async { Err(io::Error::other("down")) })
    }

    fn set<'a>(&'a self, _: &'a DialogueKey, _: DialogueRecord<String>) -> StorageFuture<'a, ()> {
        Box::pin(async { Err(io::Error::other("down")) })
    }

    fn remove<'a>(&'a self, _: &'a DialogueKey) -> StorageFuture<'a, ()> {
        Box::pin(async { Err(io::Error::other("down")) })
    }
}

#[tokio::test]
async fn a_failing_storage_is_reported_and_the_handler_still_answers() {
    let (client, recorder) = bot(texts().storage(Broken));
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    client.on_event(move |event| {
        if let ClientEvent::StorageFailed { error, .. } = event {
            seen.lock().unwrap().push(error.to_string());
        }
    });
    recorder.feed(TestMessage::private(HINDI, "bye")).await;
    assert_eq!(recorder.sent_texts(HINDI), ["अलविदा"]);
    let events = events.lock().unwrap().clone();
    assert!(matches!(&events[..], [error] if error.contains("down")), "{events:?}");

    // A choice that wasn't kept isn't confirmed.
    recorder.feed(TestCallbackQuery::new(HINDI, HINDI, 9, "pt")).await;
    assert_eq!(answers(&recorder), ["refused"]);
}

#[tokio::test]
async fn memory_forgets_the_oldest_choice_first() {
    let i18n = texts();
    for user in 1..=10_000 {
        i18n.set_language(user, "hi").await.unwrap();
    }
    // Chosen again, so user 2 has the oldest choice now.
    i18n.set_language(1, "hi").await.unwrap();
    i18n.set_language(10_001, "hi").await.unwrap();
    for (user, code) in [(1, "hi"), (2, "en"), (3, "hi"), (10_001, "hi")] {
        assert_eq!(i18n.language(user, None).await.unwrap().code(), code, "user {user}");
    }
}

#[tokio::test]
async fn codes_match_in_any_spelling_and_the_closest_locale_wins() {
    let mut i18n = I18n::new("en");
    for code in ["en", "pt", "pt-BR", "zh-hans"] {
        i18n = i18n.locale(code, "x = x").unwrap();
    }
    let cases =
        [("PT_br", "pt-BR"), ("pt-pt", "pt"), ("zh-Hans-CN", "zh-hans"), ("zh", "en"), ("p", "en"), ("é-", "en")];
    for (app, code) in cases {
        assert_eq!(i18n.language(7, Some(app)).await.unwrap().code(), code, "{app}");
    }
}

#[tokio::test]
async fn a_count_picks_the_languages_plural_form() {
    let forms = "n[one] = one {count}\nn[few] = few {count}\nn[many] = many {count}\nn = other {count}";
    let cases: [(&str, &[(i64, &str)]); 11] = [
        ("en", &[(0, "other"), (1, "one"), (2, "other"), (21, "other"), (-1, "one")]),
        ("hi", &[(0, "one"), (1, "one"), (2, "other")]),
        (
            "ru",
            &[(0, "many"), (1, "one"), (3, "few"), (5, "many"), (11, "many"), (12, "many"), (21, "one"), (22, "few")],
        ),
        ("pl", &[(1, "one"), (2, "few"), (5, "many"), (12, "many"), (21, "many"), (22, "few")]),
        ("cs", &[(0, "other"), (1, "one"), (4, "few"), (5, "other"), (22, "other")]),
        ("sr", &[(1, "one"), (11, "other"), (21, "one"), (24, "few"), (25, "other")]),
        ("ro", &[(0, "few"), (1, "one"), (19, "few"), (20, "other"), (101, "few")]),
        ("lt", &[(1, "one"), (9, "few"), (10, "other"), (11, "other"), (21, "one")]),
        ("pt-BR", &[(0, "one"), (1, "one"), (2, "other"), (1_000_000, "many")]),
        ("pt-PT", &[(0, "other"), (1, "one"), (2_000_000, "many")]),
        ("ja", &[(1, "other"), (2, "other")]),
    ];
    for (code, counts) in cases {
        let lang = I18n::new(code).locale(code, forms).unwrap().language(7, None).await.unwrap();
        for (count, form) in counts {
            assert_eq!(lang.t("n").count(*count).to_string(), format!("{form} {count}"), "{code}");
        }
    }
}

#[tokio::test]
async fn a_plural_from_the_default_locale_follows_that_locales_rule() {
    let i18n = I18n::new("en").locale("en", "n[one] = one\nn = other").unwrap().locale("ru", "x = x").unwrap();
    let lang = i18n.language(7, Some("ru")).await.unwrap();
    assert_eq!(lang.t("n").count(21).to_string(), "other");
}

#[tokio::test]
async fn files_hold_long_texts_braces_and_comments() {
    let file = "\u{feff}# Greeting\r\nhelp =\r\n  First, a = b\r\n\r\n# not text\r\n\t# second {{x}}\r\n\r\n\
                one = 1 {left} {n}\r\n";
    let i18n = I18n::new("en").locale("en", file).unwrap().locale("EN", "one = 2 {n}{n}").unwrap();
    let lang = i18n.language(7, None).await.unwrap();
    assert_eq!(lang.t("help").to_string(), "First, a = b\n\n# second {x}");
    // A second file replaces the keys it has. A value isn't read again.
    assert_eq!(lang.t("one").arg("n", "{n}").to_string(), "2 {n}{n}");
    let first = I18n::new("en").locale("en", file).unwrap().language(7, None).await.unwrap();
    assert_eq!(first.t("one").arg("n", 5).to_string(), "1 {left} 5");
}

#[test]
fn a_bad_file_names_its_line() {
    let cases = [
        ("a = 1\n\nno text here", 3),
        ("# x\n  lost line", 2),
        ("a = 1\nb =\nc = 3", 2),
        ("a = 1\na = 2", 2),
        ("a = 1\na[other] = 2", 2),
        ("a b = 1", 1),
        ("a[two] = 1\na = 2", 1),
        ("a = 1\nb[one] = 1", 2),
        ("a = 1\n  still {name", 2),
        ("a = } 1", 1),
        ("a = {first name}", 1),
        ("a = {}", 1),
    ];
    for (file, line) in cases {
        let error = I18n::new("en").locale("hi", file).expect_err(file).to_string();
        assert!(error.starts_with(&format!("locale hi, line {line}: ")), "{file:?}: {error}");
    }
}

#[tokio::test]
async fn a_default_locale_without_texts_fails_to_install() {
    let (client, _recorder) = Client::recording();
    let error = client.plugin(I18n::new("en").locale("hi", HI).unwrap()).unwrap_err();
    assert!(matches!(error, Error::InvalidArgument(_)));
}

#[tokio::test]
async fn a_plain_text_is_sent_as_typed_whatever_the_clients_parse_mode() {
    let (client, recorder) = TestBuilder::new().parse_mode(ParseMode::Html).recording();
    let lang = texts().language(7, None).await.unwrap();
    client.send_message(7, lang.t("hi").arg("name", "<b>Bob</b> &amp;")).await.unwrap();
    assert_eq!(recorder.sent_texts(7), ["Hello, <b>Bob</b> &amp;!"]);
}

#[tokio::test]
async fn values_in_html_and_markdown_stay_text() {
    let file = "html = <b>Hi</b> <a href=\"tg://user?id={id}\">{name}</a> <a href=\"{url}\">x</a>\n\
                markdown = **Hi** [{name}](tg://user?id={id}) `{name}`";
    let lang = I18n::new("en").locale("en", file).unwrap().language(7, None).await.unwrap();

    let url = "https://a.b/?q=\"><b>&c=)";
    let name = "<i>*A*</i> &amp; `b` **c**";
    let html = lang.t("html").arg("id", 42).arg("name", name).arg("url", url).html();
    let expected = Text::new().bold("Hi").plain(" ").mention(name, 42).plain(" ").link("x", url);
    assert_eq!(html, expected);

    let markdown = lang.t("markdown").arg("id", 42).arg("name", name).markdown();
    assert_eq!(markdown, Text::new().bold("Hi").plain(" ").mention(name, 42).plain(" ").code(name));
    // A key nobody has is no markup either.
    assert_eq!(lang.t("<b>").html().as_str(), "<b>");
}
