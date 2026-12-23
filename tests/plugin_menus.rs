//! The inline menus plugin, driven through the public test kit.
#![cfg(feature = "plugins")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use vaegram::RpcError;
use vaegram::plugins::{Menu, MenuPress, Menus};
use vaegram::prelude::*;
use vaegram::test::{CallKind, CallRecorder, RecordedCall, TestCallbackQuery};
use vaegram::types::InlineAction;

type Hits = Arc<AtomicUsize>;
type Errors = Arc<Mutex<Vec<String>>>;

/// A menu button's handler that counts its runs in the `Hits` the client provides.
async fn count(_query: CallbackQuery, Dep(hits): Dep<Hits>) -> Result<()> {
    hits.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

async fn ignore(_query: CallbackQuery) -> Result<()> {
    Ok(())
}

/// A client with `menu` installed, and how often `count` ran.
fn bot(menu: &Menu) -> (Client, CallRecorder, Hits) {
    let (client, recorder) = Client::recording();
    let hits = Hits::default();
    client.provide(hits.clone());
    client.plugin(Menus::new(menu.clone())).unwrap();
    (client, recorder, hits)
}

/// Why `menu` can't be installed.
fn refusal(menu: Menu) -> String {
    let (client, _recorder) = Client::recording();
    client.plugin(Menus::new(menu)).unwrap_err().to_string()
}

fn errors(client: &Client) -> Errors {
    let errors = Errors::default();
    let seen = errors.clone();
    client.on_error(move |error| {
        seen.lock().unwrap().push(error.error.to_string());
        async {}
    });
    errors
}

/// Counts the presses that reach the bot's own handlers, in `group`.
fn count_passed(client: &Client, group: i32) -> Hits {
    let hits = Hits::default();
    let seen = hits.clone();
    client
        .on_callback_query(filters::all(), move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .group(group);
    hits
}

fn runs(hits: &Hits) -> usize {
    hits.load(Ordering::SeqCst)
}

/// The callback data of a button of `menu`'s keyboard.
fn data(menu: &Menu, row: usize, column: usize) -> String {
    match &menu.keyboard().unwrap().rows[row][column].action {
        InlineAction::Callback(data) => data.clone(),
        action => panic!("not a callback button: {action:?}"),
    }
}

async fn press(recorder: &CallRecorder, data: impl Into<String>) {
    recorder.feed(TestCallbackQuery::new(42, 42, 7, data)).await;
}

fn answers(calls: &[RecordedCall]) -> usize {
    calls.iter().filter(|call| matches!(call.kind, CallKind::AnswerCallbackQuery { .. })).count()
}

/// The texts of the edits, `None` for one of the keyboard alone.
fn edits(calls: &[RecordedCall]) -> Vec<Option<&str>> {
    calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::EditMessage { text, .. } => Some(text.as_deref()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_press_runs_its_handler_once_and_is_answered() {
    let main = Menu::new("main").text("Pick").button("Save", count);
    let (_client, recorder, hits) = bot(&main);

    press(&recorder, data(&main, 0, 0)).await;

    assert_eq!(runs(&hits), 1);
    let calls = recorder.take_calls();
    assert_eq!(answers(&calls), 1);
    assert!(edits(&calls).is_empty());
}

#[tokio::test]
async fn a_submenu_press_is_answered_then_edits_text_and_keyboard_in_one_call() {
    let about = Menu::new("about").text("About us").back("Back");
    let main = Menu::new("main").text("Pick").submenu("About", about);
    let (_client, recorder, _) = bot(&main);

    press(&recorder, data(&main, 0, 0)).await;

    let calls = recorder.take_calls();
    assert!(matches!(calls.first().map(|call| &call.kind), Some(CallKind::AnswerCallbackQuery { .. })));
    assert_eq!(answers(&calls), 1);
    assert_eq!(edits(&calls), [Some("About us")]);
}

#[tokio::test]
async fn a_submenu_without_text_edits_only_the_keyboard() {
    let main = Menu::new("main").text("Pick").submenu("Plain", Menu::new("plain").back("Back"));
    let (_client, recorder, _) = bot(&main);

    press(&recorder, data(&main, 0, 0)).await;

    let calls = recorder.take_calls();
    assert_eq!(answers(&calls), 1);
    assert_eq!(edits(&calls), [None]);
}

#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn an_edit_carries_the_keyboard_of_the_page_it_shows() {
    let about = Menu::new("about").text("About us").back("Back");
    let main = Menu::new("main").submenu("About", about).submenu("Plain", Menu::new("plain").back("Back"));
    let (_client, recorder, _) = bot(&main);

    for (column, page) in ["about", "plain"].into_iter().enumerate() {
        press(&recorder, data(&main, 0, column)).await;
        let calls = recorder.take_calls();
        let edit = calls.iter().find(|call| matches!(call.kind, CallKind::EditMessage { .. })).unwrap();
        let back = format!("vg:menus:main/{page}/0");
        assert!(edit.body().windows(back.len()).any(|bytes| bytes == back.as_bytes()), "{page}");
    }
}

#[tokio::test]
async fn back_returns_to_the_parent_at_any_depth() {
    let leaf = Menu::new("leaf").text("Leaf").back("Back");
    let mid = Menu::new("mid").text("Mid").submenu("Leaf", leaf).row().back("Back");
    let main = Menu::new("main").text("Main").submenu("Mid", mid).button("Save", ignore);
    let (_client, recorder, _) = bot(&main);

    for button in ["main/0", "mid/0", "leaf/0", "mid/1"] {
        press(&recorder, format!("vg:menus:main/{button}")).await;
    }

    let calls = recorder.take_calls();
    assert_eq!(answers(&calls), 4);
    assert_eq!(edits(&calls), [Some("Mid"), Some("Leaf"), Some("Mid"), Some("Main")]);
}

#[tokio::test]
async fn auto_answer_false_leaves_the_answer_to_the_handler() {
    let main = Menu::new("main").text("Pick").auto_answer(false).button("Save", count);
    let (_client, recorder, hits) = bot(&main);

    press(&recorder, data(&main, 0, 0)).await;

    assert_eq!(runs(&hits), 1);
    assert_eq!(answers(&recorder.take_calls()), 0);
}

#[tokio::test]
async fn a_childs_settings_reach_the_tree() {
    let child = Menu::new("child").auto_answer(false).fingerprint();
    let main = Menu::new("main").text("Pick").button("Save", count).submenu("Child", child);
    let (_client, recorder, hits) = bot(&main);

    let save = data(&main, 0, 0);
    assert!(save.contains('-'), "{save} has no stamp");
    press(&recorder, save).await;

    assert_eq!(runs(&hits), 1);
    assert_eq!(answers(&recorder.take_calls()), 0);
}

#[tokio::test]
async fn owned_presses_stay_from_the_bots_handlers_and_others_reach_them() {
    let main = Menu::new("main")
        .text("Pick")
        .button("Save", count)
        .submenu("About", Menu::new("about").text("About us"))
        .extra(InlineKeyboardButton::callback("Own", "own"));
    let (client, recorder, hits) = bot(&main);
    let (early, late) = (count_passed(&client, -5), count_passed(&client, 5));

    press(&recorder, data(&main, 0, 0)).await;
    press(&recorder, data(&main, 0, 1)).await;
    press(&recorder, "vg:menus:main/main/99").await;
    assert_eq!((runs(&hits), runs(&early), runs(&late)), (1, 0, 0));
    recorder.take_calls();

    press(&recorder, "vg:menus:other/other/0").await;
    press(&recorder, data(&main, 0, 2)).await;
    assert_eq!((runs(&hits), runs(&early), runs(&late)), (1, 2, 2));
    assert_eq!(answers(&recorder.take_calls()), 0);
}

#[tokio::test]
async fn an_unknown_page_is_answered_and_fails_the_update() {
    let main = Menu::new("main").text("Pick").button("Save", count);
    let (client, recorder, hits) = bot(&main);
    let errors = errors(&client);

    press(&recorder, "vg:menus:main/missing/0").await;

    let errors = errors.lock().unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("missing"), "{errors:?}");
    assert_eq!(runs(&hits), 0);
    assert_eq!(answers(&recorder.take_calls()), 1);
}

#[tokio::test]
async fn made_up_data_shows_the_page_and_runs_nothing() {
    let main = Menu::new("main").text("Pick").payload("Mine", "1", count).button("Save", count);
    let (_client, recorder, hits) = bot(&main);

    let made_up = ["main/0/2", "main/0", "main/1/1", "main/2", "main/-1", "main/x", "main/", "main", "main/1-ffff"];
    for button in made_up {
        press(&recorder, format!("vg:menus:main/{button}")).await;
        let calls = recorder.take_calls();
        assert_eq!(answers(&calls), 1, "{button}");
        assert_eq!(edits(&calls), [Some("Pick")], "{button}");
    }
    assert_eq!(runs(&hits), 0);

    press(&recorder, data(&main, 0, 0)).await;
    assert_eq!(runs(&hits), 1);
}

#[tokio::test]
async fn only_keeps_a_strangers_valid_data_from_handlers_and_pages() {
    let main =
        Menu::new("admin").text("Admin").button("Ban", count).submenu("Users", Menu::new("users").text("All users"));
    let (client, recorder) = Client::recording();
    let hits = Hits::default();
    client.provide(hits.clone());
    client.plugin(Menus::new(main.clone()).only([42, 43]).only_alert("Admins only")).unwrap();
    let (errors, passed) = (errors(&client), count_passed(&client, 0));

    // Each names a real button or this menu; the last page doesn't exist, which a stranger isn't told either.
    for data in [data(&main, 0, 0), data(&main, 0, 1), "vg:menus:admin/missing/0".to_owned()] {
        recorder.feed(TestCallbackQuery::new(13, 13, 7, data.as_str())).await;
        let calls = recorder.take_calls();
        assert_eq!(calls.len(), 1, "{data}: {calls:?}");
        let alerted = matches!(
            &calls[0].kind,
            CallKind::AnswerCallbackQuery { text: Some(text), alert: true, .. } if text == "Admins only"
        );
        assert!(alerted, "{data}: {calls:?}");
    }
    assert_eq!((runs(&hits), runs(&passed)), (0, 0));
    assert!(errors.lock().unwrap().is_empty());

    // Presses of other buttons aren't the menu's to refuse.
    recorder.feed(TestCallbackQuery::new(13, 13, 7, "other")).await;
    assert_eq!(runs(&passed), 1);

    for admin in [42, 43] {
        recorder.feed(TestCallbackQuery::new(admin, admin, 7, data(&main, 0, 0))).await;
    }
    assert_eq!(runs(&hits), 2);
    recorder.take_calls();
    press(&recorder, data(&main, 0, 1)).await;
    assert_eq!(edits(&recorder.take_calls()), [Some("All users")]);
}

#[tokio::test]
async fn an_expired_press_still_runs_its_handler_or_shows_its_page() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    let hits = Hits::default();
    client.provide(hits.clone());
    let main = Menu::new("main").button("Save", count).submenu("About", Menu::new("about").text("About us"));
    client.plugin(Menus::new(main.clone())).unwrap();
    let errors = errors(&client);
    let expired = || RpcError::new(400, "QUERY_ID_INVALID", None);

    script.fail_next("messages.setBotCallbackAnswer", expired());
    press(script.recorder(), data(&main, 0, 0)).await;
    assert_eq!(runs(&hits), 1);

    script.take_calls();
    script.fail_next("messages.setBotCallbackAnswer", expired());
    press(script.recorder(), data(&main, 0, 1)).await;
    assert_eq!(edits(&script.take_calls()), [Some("About us")]);

    let errors = errors.lock().unwrap();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|error| error.contains("QUERY_ID_INVALID")), "{errors:?}");
}

#[tokio::test]
async fn a_stale_stamp_shows_the_new_page_without_running_the_handler() {
    let old = Menu::new("main").text("Pick").fingerprint().button("Save", count);
    let _old_bot = bot(&old);
    let new = Menu::new("main").text("Pick").fingerprint().button("Delete", count);
    let (_client, recorder, hits) = bot(&new);

    press(&recorder, data(&old, 0, 0)).await;
    assert_eq!(runs(&hits), 0);
    let calls = recorder.take_calls();
    assert_eq!(edits(&calls), [Some("Pick")]);
    assert_eq!(answers(&calls), 1);

    press(&recorder, data(&new, 0, 0)).await;
    assert_eq!(runs(&hits), 1);
}

#[tokio::test]
async fn a_handler_reads_a_payload_with_a_slash_and_refreshes() {
    let save = |query: CallbackQuery, Dep(press): Dep<MenuPress>| async move {
        query.answer().text(format!("{} {}", press.page(), press.payload())).await?;
        press.refresh().await
    };
    let main = Menu::new("main").text("Pick").auto_answer(false).payload("Save", "a/b", save);
    let (_client, recorder, _) = bot(&main);

    press(&recorder, data(&main, 0, 0)).await;

    let calls = recorder.take_calls();
    let answer = calls.iter().find_map(|call| match &call.kind {
        CallKind::AnswerCallbackQuery { text, .. } => text.as_deref(),
        _ => None,
    });
    assert_eq!(answer, Some("main a/b"));
    assert_eq!(answers(&calls), 1);
    assert_eq!(edits(&calls), [Some("Pick")]);
}

#[tokio::test]
async fn showing_the_page_already_shown_is_no_error() {
    let (client, script) = Client::scripted();
    script.auto_reply(true);
    let main = Menu::new("main").text("Pick").submenu("About", Menu::new("about").text("About us"));
    client.plugin(Menus::new(main.clone())).unwrap();
    let errors = errors(&client);

    script.fail_next("messages.editMessage", RpcError::new(400, "MESSAGE_NOT_MODIFIED", None));
    press(script.recorder(), data(&main, 0, 0)).await;
    assert!(errors.lock().unwrap().is_empty());

    script.fail_next("messages.editMessage", RpcError::new(400, "MESSAGE_ID_INVALID", None));
    press(script.recorder(), data(&main, 0, 0)).await;
    assert_eq!(errors.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_press_edits_the_message_in_its_own_chat() {
    let main = Menu::new("main").text("Pick").submenu("About", Menu::new("about").text("About us"));
    let (_client, recorder, _) = bot(&main);

    for (user, chat, message) in [(42, 42, 7), (43, -1001234567890, 9)] {
        recorder.feed(TestCallbackQuery::new(user, chat, message, data(&main, 0, 0))).await;
        let edited: Vec<_> = recorder
            .take_calls()
            .iter()
            .filter_map(|call| match call.kind {
                CallKind::EditMessage { chat_id, message_id, .. } => Some((chat_id, message_id)),
                _ => None,
            })
            .collect();
        assert_eq!(edited, [(chat, message)]);
    }
}

#[tokio::test]
async fn two_menus_work_side_by_side_and_a_root_id_is_taken_once() {
    let first = Menu::new("first").submenu("Open", Menu::new("page").text("First page"));
    let second = Menu::new("second").submenu("Open", Menu::new("page").text("Second page"));
    let (client, recorder, _) = bot(&first);
    client.plugin(Menus::new(second.clone())).unwrap();
    assert!(matches!(client.plugin(Menus::new(Menu::new("first"))), Err(Error::InvalidArgument(_))));

    press(&recorder, data(&second, 0, 0)).await;
    press(&recorder, data(&first, 0, 0)).await;

    let calls = recorder.take_calls();
    assert_eq!(answers(&calls), 2);
    assert_eq!(edits(&calls), [Some("Second page"), Some("First page")]);
}

#[tokio::test]
async fn a_keyboard_needs_the_menu_installed() {
    let main = Menu::new("main").text("Pick").button("Save", ignore);
    assert!(matches!(main.keyboard(), Err(Error::InvalidArgument(_))));
    let _bot = bot(&main);
    assert!(main.keyboard().is_ok());
}

#[tokio::test]
async fn an_extra_button_keeps_the_positions_of_the_others() {
    let link = InlineKeyboardButton::url("Docs", "https://docs.rs/vaegram");
    let main = Menu::new("main").extra(link).button("Save", count);
    let (_client, recorder, hits) = bot(&main);
    assert_eq!(data(&main, 0, 1), "vg:menus:main/main/0");
    press(&recorder, data(&main, 0, 1)).await;
    assert_eq!(runs(&hits), 1);
}

#[tokio::test]
async fn a_button_over_64_bytes_is_refused_with_details() {
    let menu = |size| Menu::new("main").payload("Save", "x".repeat(size), ignore);
    let fits = menu(43);
    let _bot = bot(&fits);
    assert_eq!(data(&fits, 0, 0).len(), 64);
    let error = refusal(menu(44));
    for detail in ["main", "Save", "65"] {
        assert!(error.contains(detail), "{error}");
    }

    // A stamp takes 5 bytes, in submenus too.
    let stamped = |size| {
        let child = Menu::new("abc").payload("Save", "x".repeat(size), ignore);
        Menu::new("main").fingerprint().submenu("Open", child)
    };
    let _bot = bot(&stamped(39));
    let error = refusal(stamped(40));
    assert!(error.contains("65"), "{error}");
}

#[tokio::test]
async fn a_broken_tree_is_refused() {
    refusal(Menu::new("ma/in"));
    refusal(Menu::new("main").submenu("A", Menu::new("a/b")));
    refusal(Menu::new("main").submenu("A", Menu::new("same")).submenu("B", Menu::new("same")));
    refusal(Menu::new("main").submenu("A", Menu::new("main")));
    refusal(Menu::new("main").back("Back"));
    refusal(Menu::new("main").extra(InlineKeyboardButton::callback("Empty", "")));
    refusal(Menu::new("main").extra(InlineKeyboardButton::callback("Long", "x".repeat(65))));
}
