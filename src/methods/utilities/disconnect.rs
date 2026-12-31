use std::sync::atomic::Ordering;

use crate::Client;

impl Client {
    /// Closes every connection for good. `run` returns, and requests waiting or made later fail with
    /// `Error::Disconnected`, on every data center; so does `restart`. Build a new client to connect again.
    ///
    /// It doesn't wait for `run`, so a handler can call it. To let the running handlers finish first: `stop`,
    /// await `run`, then `disconnect`.
    ///
    /// A reconnect being reported meanwhile, to the [`on_event`](Self::on_event) listener as
    /// [`ClientEvent::Reconnected`](crate::enums::ClientEvent::Reconnected), is waited out first, for 5 seconds at
    /// most, so no connection is reported back after this returns. A listener that blocks waiting for this
    /// `disconnect` holds it up those 5 seconds, and goes on after it returns.
    ///
    /// The storage is saved and closed here, or as the running `run` returns, even while clones of the client live,
    /// so a new client can open the same session file. Nothing is read from or written to it after that. The final
    /// save takes up to 10 seconds: it blocks this thread when nothing runs, while a running `run` awaits it before it
    /// returns. A `run` whose future is dropped instead blocks the thread that drops it.
    ///
    /// After that the client lets go of its handlers, hooks, callbacks and plugins, so one that holds a clone of the
    /// client no longer keeps it in memory. The stop hook and an [`on_disconnect`](Self::on_disconnect) hook run
    /// first.
    ///
    /// ```no_run
    /// # async fn f(client: &vaegram::Client) -> vaegram::Result<()> {
    /// client.disconnect();
    /// # Ok(()) }
    /// ```
    pub fn disconnect(&self) {
        self.stop();
        self.session().close();
        self.0.transfers.shut();
        // SeqCst on both sides: `run` ending clears `running`, then checks this, so one of the two closes the storage
        // and lets go of the callbacks.
        self.0.disconnected.store(true, Ordering::SeqCst);
        if !self.0.running.load(Ordering::SeqCst) {
            self.0.finish_store();
            self.let_go();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::mpsc;

    use crate::Client;
    use crate::errors::{Error, Result};
    use crate::filters;
    use crate::raw::{Serializable, base, functions, types};
    use crate::session::test_dc::TestDc;
    use crate::session::{Incoming, UpdatesRx};
    use crate::storage::{FileStorage, Storage, UpdateState};

    /// Registers one of everything a client keeps, each holding a clone of `client`.
    fn holding_itself(client: &Client) {
        let own = client.clone();
        client.on_message(filters::all(), move |_| {
            let _own = own.clone();
            async { Ok(()) }
        });
        let own = client.clone();
        client.on_error(move |_| {
            let _own = own.clone();
            async {}
        });
        let own = client.clone();
        client.on_event(move |_| {
            let _own = &own;
        });
    }

    #[tokio::test]
    async fn a_disconnected_client_lets_go_of_the_callbacks_that_hold_it() {
        let (client, _sent) = Client::scripted_raw(Vec::new());
        holding_itself(&client);
        let held = Arc::downgrade(&client.0);
        client.disconnect();
        drop(client);
        assert!(held.upgrade().is_none(), "its own callbacks keep it alive");

        let (client, _sent) = Client::scripted_raw(Vec::new());
        holding_itself(&client);
        let held = Arc::downgrade(&client.0);
        client.close().await;
        drop(client);
        assert!(held.upgrade().is_none(), "its own callbacks keep it alive after close");
    }

    // The callbacks are needed until `run` has ended: the handler that calls `disconnect` fails after it, and the stop
    // hook runs last.
    #[tokio::test]
    async fn a_run_disconnected_by_its_handler_reports_and_stops_before_it_lets_go() {
        let me = vec![base::User::UserEmpty(types::UserEmpty { id: 1 })];
        let empty = base::updates::Difference::DifferenceEmpty(types::updates::DifferenceEmpty { date: 2, seq: 3 });
        let (client, _sent) = Client::scripted_raw(vec![Ok(me.to_bytes()), Ok(empty.to_bytes())]);
        *client.0.state.lock().unwrap() = Some(UpdateState { pts: 10, date: 1, ..Default::default() });
        let (updates, rx) = UpdatesRx::channel();
        *client.0.updates.lock().await = rx;
        let (log, mut logged) = mpsc::unbounded_channel();
        let (own, tx) = (client.clone(), log.clone());
        client.on_event(move |event| {
            let _own = &own;
            if matches!(event, crate::enums::ClientEvent::HandlerFailed { .. }) {
                let _ = tx.send("failed");
            }
        });
        let own = client.clone();
        client.on_raw_update(move |_, _| {
            own.disconnect();
            async { Err::<(), _>(Error::Unexpected("after disconnect")) }
        });
        let own = client.clone();
        client.on_stop(move |_| {
            let _own = &own;
            let _ = log.send("stop");
            async { Ok(()) }
        });
        let status = types::UpdateUserStatus { user_id: 7, status: base::UserStatus::UserStatusEmpty };
        let update = types::UpdateShort { update: base::Update::UpdateUserStatus(Box::new(status)), date: 2 };
        let updates_short = base::Updates::UpdateShort(Box::new(update));
        updates.send(Incoming { updates: updates_short, from_request: false }).await.unwrap();

        let result: Result<()> = tokio::time::timeout(Duration::from_secs(5), client.run()).await.expect("run hangs");
        assert!(result.is_ok(), "{result:?}");
        let logged: Vec<_> = std::iter::from_fn(|| logged.try_recv().ok()).collect();
        assert_eq!(logged, ["failed", "stop"]);
        let held = Arc::downgrade(&client.0);
        drop(client);
        assert!(held.upgrade().is_none(), "its own callbacks keep it alive after run");
    }

    #[tokio::test]
    async fn the_disconnect_hook_and_its_error_come_before_the_letting_go() {
        let dc = TestDc::start([5; 256], false).await;
        let client = dc.client([5; 256]).await;
        let own = client.clone();
        client.on_disconnect(move |_| {
            let _own = own.clone();
            async {
                // Long enough for the connection to be over before the hook fails.
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err::<(), _>(Error::Unexpected("in the hook"))
            }
        });
        let (tx, mut failed) = mpsc::unbounded_channel();
        client.on_error(move |e| {
            let _ = tx.send(e.kind);
            async {}
        });
        let held = Arc::downgrade(&client.0);
        client.disconnect();
        drop(client);
        let kind = tokio::time::timeout(Duration::from_secs(10), failed.recv()).await.unwrap();
        assert_eq!(kind, Some(crate::handlers::UpdateKind::Disconnect));
        let gone = async {
            while held.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        assert!(tokio::time::timeout(Duration::from_secs(10), gone).await.is_ok(), "its hook keeps it alive");
    }

    // Clones can live on anywhere in the program, so the file can't wait for the last one to go.
    #[tokio::test]
    async fn disconnect_lets_go_of_the_session_file_while_a_clone_lives() {
        let dir = std::env::temp_dir().join(format!("vaegram-disconnect-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut client, _sent) = Client::scripted_raw(Vec::new());
        Arc::get_mut(&mut client.0).unwrap().set_store(Arc::new(FileStorage::new(dir.join("bot"))));
        client.0.me.lock().unwrap().id = 1001;
        client.save().await.unwrap();
        *client.0.state.lock().unwrap() = Some(UpdateState { pts: 50, date: 1, ..Default::default() });
        let clone = client.clone();

        let second = FileStorage::new(dir.join("bot"));
        let while_live = second.open().await.err().map(|e| e.kind());
        client.disconnect();
        let after_disconnect = second.open().await;
        let saved = second.load_state().await.unwrap().and_then(|s| s.update).map(|u| u.pts);
        drop((client, clone));
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(while_live, Some(std::io::ErrorKind::ResourceBusy), "two live clients on one file");
        assert!(after_disconnect.is_ok(), "{after_disconnect:?}");
        assert_eq!(saved, Some(50), "the update state is saved before the file is let go");
    }

    #[tokio::test]
    async fn disconnect_ends_every_connection() {
        let dc = TestDc::start([5; 256], false).await;
        let client = dc.client([5; 256]).await;
        let ping = functions::Ping { ping_id: 1 };
        assert!(client.invoke(&ping).await.is_ok());
        let lease = client.transfer_sessions(client.dc(4).unwrap(), 1).await.unwrap();

        client.disconnect();
        assert!(matches!(client.invoke(&ping).await, Err(Error::Disconnected)));
        assert!(matches!(lease.sessions[0].invoke(&ping).await, Err(Error::Disconnected)));
        assert!(matches!(client.restart(), Err(Error::Disconnected)));
        assert!(*client.0.stop.borrow(), "a running run() wouldn't stop");
        let home = client.dc(2).unwrap();
        assert!(
            matches!(client.transfer_sessions(home, 1).await, Err(Error::Disconnected)),
            "a download could still run"
        );
    }
}
