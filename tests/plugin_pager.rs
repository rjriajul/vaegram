//! The pager plugin as a bot's users meet it: the buttons are pressed with the data the sent keyboards carry.
#![cfg(feature = "plugins")]
// The keyboards are read from the recorded requests, whose bytes only `unstable-raw` shows.
#![cfg(feature = "unstable-raw")]

use std::future::{Ready, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use vaegram::plugins::{Page, PageRequest, Pager, PagerHandle};
use vaegram::prelude::*;
use vaegram::raw::{Deserializable, base};
use vaegram::test::{CallKind, CallRecorder, RecordedCall, TestCallbackQuery};
use vaegram::{Error, RpcError};

const GROUP: i64 = -1001234567890;

/// A list of the numbers below `total`, which also counts how often it is loaded.
#[derive(Clone, Default)]
struct Numbers {
    total: Arc<AtomicUsize>,
    loads: Arc<AtomicUsize>,
}

impl Numbers {
    fn of(total: usize) -> Self {
        let numbers = Numbers::default();
        numbers.total.store(total, Ordering::SeqCst);
        numbers
    }

    fn pager(&self, name: &str) -> Pager {
        let numbers = self.clone();
        Pager::new(name, 10, move |request| numbers.load(request))
    }

    fn load(&self, request: PageRequest) -> Ready<Result<Page>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        let total = self.total.load(Ordering::SeqCst);
        let items: Vec<String> =
            (0..total).skip(request.page * request.page_size).take(request.page_size).map(|i| i.to_string()).collect();
        let text = format!("{}: {}", request.arg.as_deref().unwrap_or("all"), items.join(" "));
        ready(Ok(Page::new(text, total)))
    }

    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

fn add(client: &Client, pager: Pager) -> PagerHandle {
    let handle = pager.handle();
    client.plugin(pager).unwrap();
    handle
}

/// The labels and data of the callback buttons a send or an edit carries.
fn buttons(call: &RecordedCall) -> Vec<(String, String)> {
    let inline = 0xb2b15770_u32.to_le_bytes();
    let body = call.body();
    let Some(at) = body.windows(4).rposition(|bytes| bytes == inline) else { return Vec::new() };
    let Ok(base::ReplyMarkup::ReplyInlineMarkup(markup)) = base::ReplyMarkup::from_bytes(&body[at..]) else {
        panic!("not an inline keyboard: {call:?}");
    };
    let mut all = Vec::new();
    for row in &markup.rows {
        let base::KeyboardInlineButtonRow::KeyboardInlineButtonRow(row) = row;
        for button in &row.buttons {
            let base::KeyboardInlineButton::KeyboardInlineButton(button) = button;
            let base::InlineButtonType::InlineButtonTypeCallback(callback) = &button.r#type else {
                panic!("not a callback button: {button:?}");
            };
            all.push((button.text.clone(), String::from_utf8(callback.data.clone()).unwrap()));
        }
    }
    all
}

/// What a message shows: its text and buttons.
struct Shown {
    text: String,
    buttons: Vec<(String, String)>,
}

impl Shown {
    fn labels(&self) -> Vec<&str> {
        self.buttons.iter().map(|(label, _)| label.as_str()).collect()
    }

    fn data(&self, label: &str) -> String {
        let button = self.buttons.iter().find(|(l, _)| l == label);
        button.unwrap_or_else(|| panic!("no {label} in {:?}", self.buttons)).1.clone()
    }
}

/// The last message sent or edited since the recorder was last emptied, if any.
fn shown(recorder: &CallRecorder) -> Option<Shown> {
    recorder.take_calls().iter().rev().find_map(|call| match &call.kind {
        CallKind::SendMessage { text, .. } | CallKind::EditMessage { text: Some(text), .. } => {
            Some(Shown { text: text.clone(), buttons: buttons(call) })
        }
        _ => None,
    })
}

/// The text and alert flag of each callback answer among `calls`.
fn answers(calls: &[RecordedCall]) -> Vec<(Option<&str>, bool)> {
    calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::AnswerCallbackQuery { text, alert, .. } => Some((text.as_deref(), *alert)),
            _ => None,
        })
        .collect()
}

async fn press(recorder: &CallRecorder, user: i64, chat: i64, message: i32, data: String) {
    recorder.feed(TestCallbackQuery::new(user, chat, message, data)).await;
}

#[tokio::test]
async fn pages_turn_forward_and_back_and_keep_the_argument() {
    let (client, recorder) = Client::recording();
    let pager = add(&client, Numbers::of(25).pager("users"));
    let id = pager.send(42).arg("active").await.unwrap().id;
    let first = shown(&recorder).unwrap();
    assert_eq!(first.text, "active: 0 1 2 3 4 5 6 7 8 9");
    assert_eq!(first.labels(), ["1/3", "›"]);

    press(&recorder, 42, 42, id, first.data("›")).await;
    let second = shown(&recorder).unwrap();
    assert_eq!(second.text, "active: 10 11 12 13 14 15 16 17 18 19");
    assert_eq!(second.labels(), ["‹", "2/3", "›"]);

    press(&recorder, 42, 42, id, second.data("›")).await;
    let last = shown(&recorder).unwrap();
    assert_eq!(last.text, "active: 20 21 22 23 24");
    assert_eq!(last.labels(), ["‹", "3/3"]);

    press(&recorder, 42, 42, id, last.data("‹")).await;
    assert_eq!(shown(&recorder).unwrap().text, second.text);
}

#[tokio::test]
async fn a_page_past_the_end_shows_the_last_one() {
    let (client, recorder) = Client::recording();
    let numbers = Numbers::of(35);
    let pager = add(&client, numbers.pager("users"));
    let id = pager.send(42).await.unwrap().id;
    press(&recorder, 42, 42, id, shown(&recorder).unwrap().data("›")).await;
    let second = shown(&recorder).unwrap();

    numbers.total.store(5, Ordering::SeqCst);
    press(&recorder, 42, 42, id, second.data("›")).await;
    let left = shown(&recorder).unwrap();
    assert_eq!(left.text, "all: 0 1 2 3 4");
    assert!(left.buttons.is_empty(), "{:?}", left.buttons);

    numbers.total.store(0, Ordering::SeqCst);
    press(&recorder, 42, 42, id, second.data("›")).await;
    let emptied = shown(&recorder).unwrap();
    assert_eq!(emptied.text, "Nothing here yet.");
    assert!(emptied.buttons.is_empty());
}

#[tokio::test]
async fn a_list_of_unknown_length_goes_back_when_a_page_is_gone() {
    let (client, recorder) = Client::recording();
    let total = Arc::new(AtomicUsize::new(3));
    let seen = total.clone();
    let pager = Pager::new("feed", 1, move |request: PageRequest| {
        let total = seen.load(Ordering::SeqCst);
        ready(Ok(if request.page < total {
            Page::unknown_total(format!("item {}", request.page), request.page + 1 < total)
        } else {
            Page::new("", 0)
        }))
    });
    let pager = add(&client, pager);
    let id = pager.send(42).await.unwrap().id;
    press(&recorder, 42, 42, id, shown(&recorder).unwrap().data("›")).await;
    let second = shown(&recorder).unwrap();
    assert_eq!(second.labels(), ["‹", "2", "›"]);

    total.store(1, Ordering::SeqCst);
    press(&recorder, 42, 42, id, second.data("›")).await;
    let left = shown(&recorder).unwrap();
    assert_eq!(left.text, "item 0");
    assert!(left.buttons.is_empty(), "{:?}", left.buttons);
}

#[tokio::test]
async fn a_stranger_cant_turn_an_owners_pages() {
    let (client, recorder) = Client::recording();
    let numbers = Numbers::of(25);
    let pager = add(&client, numbers.pager("users").owner_only().owner_alert("Not yours."));
    let refused = pager.send(GROUP).await.unwrap_err();
    assert!(matches!(refused, Error::InvalidArgument(_)), "{refused}");

    let id = pager.send(GROUP).user(7).await.unwrap().id;
    let next = shown(&recorder).unwrap().data("›");
    let loads = numbers.loads();

    press(&recorder, 8, GROUP, id, next.clone()).await;
    let calls = recorder.take_calls();
    assert_eq!(answers(&calls), [(Some("Not yours."), true)]);
    assert!(!calls.iter().any(|call| call.method == "messages.editMessage"), "{calls:?}");
    assert_eq!(numbers.loads(), loads);

    press(&recorder, 7, GROUP, id, next).await;
    let second = shown(&recorder).unwrap();
    assert_eq!(second.text, "all: 10 11 12 13 14 15 16 17 18 19");
    // The owner stays the owner on the pages after.
    press(&recorder, 8, GROUP, id, second.data("‹")).await;
    assert_eq!(answers(&recorder.take_calls()), [(Some("Not yours."), true)]);
}

#[tokio::test]
async fn made_up_data_and_the_page_number_are_answered_and_change_nothing() {
    let (client, recorder) = Client::recording();
    client.on_callback_query(filters::all(), |query| async move { query.answer().text("bot").await });
    let numbers = Numbers::of(25);
    let pager = add(&client, numbers.pager("users"));
    let id = pager.send(42).await.unwrap().id;
    let number = shown(&recorder).unwrap().data("1/3");
    let loads = numbers.loads();

    let long = format!("vg:pager:users:1::{}", "a".repeat(60));
    let made_up = [
        number.as_str(),
        "vg:pager:users:x::",
        "vg:pager:users:-1::",
        "vg:pager:users:99999999999999999999::",
        "vg:pager:users:1:me:",
        "vg:pager:users:1",
        long.as_str(),
    ];
    for data in made_up {
        press(&recorder, 42, 42, id, data.to_owned()).await;
        let calls = recorder.take_calls();
        assert_eq!(answers(&calls), [(None, false)], "{data}");
        assert_eq!(calls.len(), 1, "{data}: {calls:?}");
    }
    assert_eq!(numbers.loads(), loads);
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_no_error() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    let errors = Arc::new(AtomicUsize::new(0));
    let count = errors.clone();
    client.on_error(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        async {}
    });
    let pager = add(&client, Numbers::of(25).pager("users"));
    let id = pager.send(42).await.unwrap().id;
    let next = shown(script.recorder()).unwrap().data("›");

    script.fail_next("messages.editMessage", RpcError::new(400, "MESSAGE_NOT_MODIFIED", None));
    press(script.recorder(), 42, 42, id, next.clone()).await;
    assert_eq!(answers(&script.take_calls()), [(None, false)]);
    assert_eq!(errors.load(Ordering::SeqCst), 0);

    script.fail_next("messages.editMessage", RpcError::new(400, "MESSAGE_ID_INVALID", None));
    press(script.recorder(), 42, 42, id, next).await;
    assert_eq!(answers(&script.take_calls()), [(None, false)], "answered though the edit failed");
    assert_eq!(errors.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_argument_too_long_for_a_button_is_refused_before_anything_is_sent() {
    let (client, recorder) = Client::recording();
    let numbers = Numbers::of(25);
    let pager = add(&client, numbers.pager("users"));
    let error = pager.send(42).arg("x".repeat(60)).await.unwrap_err();
    assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
    assert!(recorder.sent_texts(42).is_empty());
    assert_eq!(numbers.loads(), 0);
}

#[tokio::test]
async fn two_pagers_and_two_chats_dont_mix() {
    let (client, recorder) = Client::recording();
    let users = add(&client, Numbers::of(25).pager("users"));
    let bans = add(&client, Numbers::of(12).pager("users_banned"));

    let in_private = users.send(42).arg("a").await.unwrap().id;
    let private = shown(&recorder).unwrap();
    let in_group = bans.send(GROUP).arg("b").await.unwrap().id;
    let group = shown(&recorder).unwrap();

    press(&recorder, 7, GROUP, in_group, group.data("›")).await;
    assert_eq!(shown(&recorder).unwrap().text, "b: 10 11");
    press(&recorder, 42, 42, in_private, private.data("›")).await;
    assert_eq!(shown(&recorder).unwrap().text, "a: 10 11 12 13 14 15 16 17 18 19");
}

#[tokio::test]
async fn bad_settings_are_refused() {
    let (client, _recorder) = Client::recording();
    let numbers = Numbers::of(1);
    for name in ["", "Users", "a:b", "seventeen_letters"] {
        let error = client.plugin(numbers.pager(name)).unwrap_err();
        assert!(matches!(error, Error::InvalidArgument(_)), "{name}: {error}");
    }
    let load = numbers.clone();
    assert!(client.plugin(Pager::new("none", 0, move |request| load.load(request))).is_err());

    let pager = numbers.pager("later").handle();
    assert!(matches!(pager.send(42).await, Err(Error::InvalidArgument(_))));
}
