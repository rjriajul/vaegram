//! The handler bound is `Future<Output = Result<T>>`: each closure below must compile with no
//! annotations. Registering needs no connection, but building a `Client` does, so this only
//! has to type-check.

use vaegram::enums::{ClientEvent, SkipReason};
use vaegram::handlers::{HandlerError, UpdateKind};
use vaegram::{Client, Error, Result, filters};

fn io() -> Result<()> {
    Ok(())
}

fn register(app: &Client) {
    app.on_message(filters::all(), |_| async { Ok(()) });
    app.on_message(filters::all(), |m| async move { m.reply("hi").await });
    app.on_message(filters::command("start"), |m| async move {
        io()?;
        m.reply("hi").await?;
        Ok(())
    })
    .group(-1)
    .stop();
    app.on_edited_message(filters::all(), |m| async move { m.delete().await }).group(2);
    app.on_callback_query(filters::all(), |q| async move { q.answer().await });
    app.on_raw_update(|_, _| async { Ok(1) });
    app.on_error(|e| async move {
        if e.kind == UpdateKind::Message {
            let _: (Option<i64>, Error) = (e.chat_id, e.error);
        }
    });
}

#[test]
fn closures_type_check() {
    let _ = register as fn(&Client);
}

#[test]
fn events_and_handler_errors_build_outside_the_crate() {
    let event = ClientEvent::handler_failed(HandlerError::new(UpdateKind::Message, Error::InvalidArgument("test")));
    match event {
        ClientEvent::HandlerFailed { error, .. } => {
            assert_eq!(error.kind, UpdateKind::Message);
            assert!(error.chat_id.is_none());
            assert!(error.query_id.is_none());
        }
        _ => panic!("expected HandlerFailed"),
    }

    match ClientEvent::updates_skipped(Some(-100123), 1, 2, SkipReason::NoPts) {
        ClientEvent::UpdatesSkipped { chat_id, from, to, reason, .. } => {
            assert_eq!(chat_id, Some(-100123));
            assert_eq!(from, 1);
            assert_eq!(to, 2);
            assert_eq!(reason, SkipReason::NoPts);
        }
        _ => panic!("expected UpdatesSkipped"),
    }

    match ClientEvent::packet_dropped("bad") {
        ClientEvent::PacketDropped { reason, .. } => assert_eq!(reason, "bad"),
        _ => panic!("expected PacketDropped"),
    }

    let mut error = HandlerError::new(UpdateKind::CallbackQuery, Error::InvalidArgument("test"));
    error.chat_id = Some(-100123);
    error.query_id = Some(42);
    assert_eq!(error.chat_id, Some(-100123));
    assert_eq!(error.query_id, Some(42));
}
