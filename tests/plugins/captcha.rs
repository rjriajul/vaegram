//! The captcha plugin: who is asked, what each press leads to, and what ends the wait.
#![cfg(feature = "plugins")]
// Joins, member updates and Telegram's answers about members are built from TL types.
#![cfg(feature = "unstable-raw")]

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use vaegram::RpcError;
use vaegram::handlers::HandlerError;
use vaegram::plugins::{Captcha, Plugin, Setup};
use vaegram::prelude::*;
use vaegram::raw::{Serializable, base, types};
use vaegram::session::AutoSleep;
use vaegram::test::{CallKind, RecordedCall, Reply, Script, TestBuilder, TestCallbackQuery, TestUpdate};
use vaegram::types::{InlineAction, ReplyMarkup};
use vaegram::utils::{get_channel_id, get_peer};

/// The TL id of the supergroup.
const GROUP: i64 = 9;
const USER: i64 = 7;
const STRANGER: i64 = 8;
const ADMIN: i64 = 1;
/// The id of the test client's bot.
const BOT: i64 = 1000;
const SECOND: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(120);
const EDIT: &str = "channels.editBanned";
const GET: &str = "channels.getParticipant";
const MESSAGES: &str = "channels.getMessages";
const DELETE: &str = "channels.deleteMessages";

/// The Unix time the dates of updates here count from: a join from long ago is not asked about.
static START: LazyLock<i32> =
    LazyLock::new(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().try_into().unwrap());

/// A question the bot sent.
#[derive(Clone, Debug)]
struct Question {
    chat_id: i64,
    id: i32,
    text: String,
    /// The text and the data of each button.
    buttons: Vec<(String, String)>,
}

impl Question {
    /// The data of the button the question asks for: the text ends in its name, a small letter.
    fn right(&self) -> &str {
        self.data(true)
    }

    fn wrong(&self) -> &str {
        self.data(false)
    }

    fn data(&self, right: bool) -> &str {
        let answer = self.text.rsplit(' ').next().unwrap().to_uppercase();
        &self.buttons.iter().find(|(emoji, _)| (*emoji == answer) == right).unwrap().1
    }
}

/// Keeps what the bot sends.
struct Sent(Arc<Mutex<Vec<Question>>>);

impl Plugin for Sent {
    fn name(&self) -> &str {
        "sent"
    }

    fn install(self, setup: &mut Setup) -> Result<()> {
        setup.after_send(move |message| {
            let Some(ReplyMarkup::Inline(keyboard)) = message.reply_markup() else { return };
            let button = |button: &InlineKeyboardButton| match &button.action {
                InlineAction::Callback(data) => (button.text.clone(), data.clone()),
                other => panic!("{other:?}"),
            };
            let buttons = keyboard.rows.iter().flatten().map(button).collect();
            let question =
                Question { chat_id: message.chat.id, id: message.id, text: message.text().to_owned(), buttons };
            self.0.lock().unwrap().push(question);
        });
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    Mute,
    Lift,
    Ban,
}

struct Group {
    client: Client,
    script: Script,
    sent: Arc<Mutex<Vec<Question>>>,
    /// Where Telegram has the users who aren't ordinary members. The bot's own edits show here too.
    places: Arc<Mutex<HashMap<i64, Participant>>>,
}

/// A bot with the plugin, for which everyone but `ADMIN` is an ordinary member at first.
fn group(plugin: Captcha) -> Group {
    group_of(TestBuilder::new(), plugin)
}

fn group_of(builder: TestBuilder, plugin: Captcha) -> Group {
    let (client, script) = builder.scripted();
    script.auto_reply(true);
    let places = Arc::new(Mutex::new(HashMap::from([(ADMIN, admin(ADMIN))])));
    let edited = places.clone();
    script.on_call(EDIT, move |call| {
        let (user, mut places) = (id_before(call, 12), edited.lock().unwrap());
        match edit_of(call) {
            Edit::Mute => places.insert(user, restricted(user, BOT, false, false)),
            Edit::Ban => places.insert(user, restricted(user, BOT, true, true)),
            Edit::Lift => places.remove(&user),
        };
        done()
    });
    let asked = places.clone();
    // The member asked about is the last thing in the request.
    script.on_call(GET, move |call| {
        let user = id_before(call, 0);
        found(asked.lock().unwrap().get(&user).cloned().unwrap_or_else(|| member(user, 100)))
    });
    script.on_call(MESSAGES, |_| messages(vec![]));
    let sent = Arc::new(Mutex::new(Vec::new()));
    client.plugin(Sent(sent.clone())).unwrap();
    client.plugin(plugin.emojis(["a", "b", "c", "d", "e", "f"].map(|n| (n.to_uppercase(), n)))).unwrap();
    Group { client, script, sent, places }
}

/// Telegram's answer to an edit of someone's rights.
fn done() -> Reply {
    let updates = types::Updates { updates: vec![], users: vec![], chats: vec![], date: 1, seq: 0 };
    Reply::Raw(base::Updates::Updates(Box::new(updates)).to_bytes())
}

fn edit_of(call: &RecordedCall) -> Edit {
    // `chatBannedRights` ends the request: its constructor, its flags and the end date.
    let at = call.body().len() - 8;
    match u32::from_le_bytes(call.body()[at..at + 4].try_into().unwrap()) {
        0 => Edit::Lift,
        flags if flags & 1 != 0 => Edit::Ban,
        _ => Edit::Mute,
    }
}

fn captcha() -> Captcha {
    Captcha::new().question("{user} {answer}")
}

/// The user id in the `inputPeerUser` that ends `tail` bytes before the end of the request.
fn id_before(call: &RecordedCall, tail: usize) -> i64 {
    let end = call.body().len() - tail - 8;
    i64::from_le_bytes(call.body()[end - 8..end].try_into().unwrap())
}

impl Group {
    async fn feed(&self, update: TestUpdate) {
        self.script.dispatch(update).await;
        self.settle().await;
    }

    /// Waits for the handlers, then for the members' own tasks: the clock moves on once none has anything to do.
    async fn settle(&self) {
        self.script.settle().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// Puts `USER` in this place, as an administrator did without the bot hearing of it.
    fn put(&self, place: Participant) {
        self.places.lock().unwrap().insert(USER, place);
    }

    /// Waits until the bot sent a request of this method that wasn't waited for before.
    async fn sent_request(&self, method: &str) {
        while self.script.recv().await.expect("the client is gone").method != method {}
    }

    /// `user` presses the button with `data` under the message `id`.
    async fn press(&self, user: i64, id: i32, data: &str) {
        self.script.dispatch(press(user, id, data)).await;
        self.settle().await;
    }

    fn questions(&self) -> Vec<Question> {
        self.sent.lock().unwrap().clone()
    }

    /// The one question sent so far.
    fn question(&self) -> Question {
        let questions = self.questions();
        assert_eq!(questions.len(), 1, "{questions:?}");
        questions[0].clone()
    }

    /// What was done to the rights of `user`, in order.
    fn edits(&self, user: i64) -> Vec<Edit> {
        let calls = self.script.calls();
        calls.iter().filter(|c| c.method == EDIT && id_before(c, 12) == user).map(edit_of).collect()
    }

    fn deleted(&self) -> Vec<i32> {
        let deleted = |call: RecordedCall| match call.kind {
            CallKind::DeleteMessages { message_ids, .. } => message_ids,
            _ => Vec::new(),
        };
        self.script.calls().into_iter().flat_map(deleted).collect()
    }

    /// How many presses were answered: with an alert, and in all.
    fn answers(&self) -> (usize, usize) {
        let alert = |call: &RecordedCall| match call.kind {
            CallKind::AnswerCallbackQuery { alert, .. } => Some(alert),
            _ => None,
        };
        let answers: Vec<bool> = self.script.calls().iter().filter_map(alert).collect();
        (answers.iter().filter(|&&alert| alert).count(), answers.len())
    }
}

fn press(user: i64, id: i32, data: &str) -> TestCallbackQuery {
    TestCallbackQuery::new(user, get_channel_id(GROUP), id, data)
}

fn user(id: i64, name: &str, bot: bool) -> base::User {
    let user = types::User {
        access_hash: Some(1),
        first_name: Some(name.into()),
        bot,
        bot_info_version: bot.then_some(1),
        ..types::User::new(id)
    };
    base::User::User(Box::new(user))
}

fn update(group: i64, update: base::Update, users: Vec<base::User>) -> TestUpdate {
    let chat = types::Channel {
        access_hash: Some(1),
        megagroup: true,
        ..types::Channel::new(group, "Group".into(), base::ChatPhoto::ChatPhotoEmpty, 0)
    };
    let chats = vec![base::Chat::Channel(Box::new(chat))];
    let updates = types::Updates { updates: vec![update], users, chats, date: 1, seq: 0 };
    TestUpdate::Raw(base::Updates::Updates(Box::new(updates)))
}

fn users(ids: &[i64]) -> Vec<base::User> {
    ids.iter().map(|&id| user(id, "Ann", false)).collect()
}

/// The service message that `by` did `action`.
fn service(by: i64, date: i32, action: base::MessageAction, named: Vec<base::User>) -> TestUpdate {
    let service = types::MessageService {
        from_id: Some(get_peer(by)),
        ..types::MessageService::new(500, get_peer(get_channel_id(GROUP)), *START + date, action)
    };
    let message = base::Message::MessageService(Box::new(service));
    let new = types::UpdateNewChannelMessage { message, pts: 1, pts_count: 0 };
    update(GROUP, base::Update::UpdateNewChannelMessage(Box::new(new)), named)
}

/// The service message that `by` added `user`; one who joins adds themselves.
fn added(user: i64, by: i64, date: i32) -> TestUpdate {
    let action = types::MessageActionChatAddUser { users: vec![user] };
    service(by, date, base::MessageAction::MessageActionChatAddUser(Box::new(action)), users(&[user, by]))
}

type Participant = base::ChannelParticipant;

/// The update that `by` changed `user`'s place in `group`.
fn changed(
    group: i64,
    user: i64,
    by: i64,
    date: i32,
    old: Option<Participant>,
    new: Option<Participant>,
) -> TestUpdate {
    let change = types::UpdateChannelParticipant {
        via_chatlist: false,
        channel_id: group,
        date: *START + date,
        actor_id: by,
        user_id: user,
        prev_participant: old,
        new_participant: new,
        invite: None,
        qts: 0,
    };
    update(group, base::Update::UpdateChannelParticipant(Box::new(change)), users(&[user, by]))
}

/// The update that `user` joined.
fn joined(user: i64, date: i32) -> TestUpdate {
    changed(GROUP, user, user, date, None, Some(member(user, date)))
}

fn member(user_id: i64, date: i32) -> Participant {
    let member = types::ChannelParticipant { user_id, date, subscription_until_date: None, rank: None };
    base::ChannelParticipant::ChannelParticipant(Box::new(member))
}

fn admin(user_id: i64) -> Participant {
    base::ChannelParticipant::ChannelParticipantAdmin(Box::new(types::ChannelParticipantAdmin {
        can_edit: false,
        is_self: false,
        user_id,
        inviter_id: None,
        promoted_by: 2,
        date: 1,
        admin_rights: base::ChatAdminRights::ChatAdminRights(Box::default()),
        rank: None,
    }))
}

/// `user_id` with rights taken away by `by`: muted, or `banned`; in the group unless `left`.
fn restricted(user_id: i64, by: i64, banned: bool, left: bool) -> Participant {
    let rights = types::ChatBannedRights { view_messages: banned, send_plain: true, ..types::ChatBannedRights::new(0) };
    base::ChannelParticipant::ChannelParticipantBanned(Box::new(types::ChannelParticipantBanned {
        left,
        peer: get_peer(user_id),
        kicked_by: by,
        date: 1,
        banned_rights: base::ChatBannedRights::ChatBannedRights(Box::new(rights)),
        rank: None,
    }))
}

fn muted(by: i64) -> Option<Participant> {
    Some(restricted(USER, by, false, false))
}

fn found(participant: Participant) -> Reply {
    let found = types::channels::ChannelParticipant { participant, chats: vec![], users: vec![] };
    Reply::Raw(base::channels::ChannelParticipant::ChannelParticipant(Box::new(found)).to_bytes())
}

fn messages(messages: Vec<base::Message>) -> Reply {
    let page = types::messages::ChannelMessages {
        inexact: false,
        pts: 1,
        count: messages.len() as i32,
        offset_id_offset: None,
        messages,
        topics: vec![],
        chats: vec![],
        users: vec![],
    };
    Reply::Raw(base::messages::Messages::ChannelMessages(Box::new(page)).to_bytes())
}

/// The bot's message `id` with one button that carries `data`.
fn message_with(id: i32, data: &str) -> base::Message {
    let callback = types::InlineButtonTypeCallback { requires_password: false, data: data.as_bytes().to_vec() };
    let r#type = base::InlineButtonType::InlineButtonTypeCallback(Box::new(callback));
    let button = types::KeyboardInlineButton { style: None, text: "A".into(), r#type };
    let buttons = vec![base::KeyboardInlineButton::KeyboardInlineButton(Box::new(button))];
    let row = types::KeyboardInlineButtonRow { buttons };
    let rows = vec![base::KeyboardInlineButtonRow::KeyboardInlineButtonRow(Box::new(row))];
    let markup = types::ReplyInlineMarkup { force_reply: false, rows };
    let message = types::Message {
        out: true,
        reply_markup: Some(base::ReplyMarkup::ReplyInlineMarkup(Box::new(markup))),
        ..types::Message::new(id, get_peer(get_channel_id(GROUP)), 1, "old".into())
    };
    base::Message::Message(Box::new(message))
}

#[tokio::test(start_paused = true)]
async fn the_right_button_lets_a_member_in_and_a_join_counts_once() {
    // Whichever of the two updates about a join comes first.
    for service_first in [true, false] {
        let group = group(captcha());
        let (service, update) = (added(USER, USER, 100), joined(USER, 100));
        let (first, second) = if service_first { (service, update) } else { (update, service) };
        group.feed(first).await;
        group.feed(second.clone()).await;
        let question = group.question();
        assert!(question.text.starts_with("Ann "), "{question:?}");
        assert_eq!(question.buttons.len(), 6);
        assert_eq!(group.edits(USER), [Edit::Mute]);

        group.press(USER, question.id, question.right()).await;
        assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
        assert_eq!(group.deleted(), [question.id]);
        assert_eq!(group.answers(), (0, 1));

        // The second update can also come after the answer, and the clock is off.
        group.feed(second).await;
        tokio::time::sleep(2 * TIMEOUT).await;
        assert_eq!(group.questions().len(), 1);
        assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
    }
}

#[tokio::test(start_paused = true)]
async fn one_wrong_press_is_forgiven_and_the_second_removes() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let question = group.question();
    group.press(USER, question.id, question.wrong()).await;
    assert_eq!((group.answers(), group.deleted().len()), ((1, 1), 0));
    group.press(USER, question.id, question.right()).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);

    group.feed(joined(STRANGER, 100)).await;
    let question = group.questions()[1].clone();
    group.press(STRANGER, question.id, question.wrong()).await;
    group.press(STRANGER, question.id, question.wrong()).await;
    // Banned and unbanned: out of the group, and free to join again.
    let removed = [Edit::Mute, Edit::Ban, Edit::Lift];
    assert_eq!(group.edits(STRANGER), removed);
    assert!(group.deleted().contains(&question.id));

    group.feed(joined(STRANGER, 200)).await;
    assert_eq!(group.questions().len(), 3, "joining again brings a new question");
}

#[tokio::test(start_paused = true)]
async fn a_member_who_does_not_answer_in_time_is_removed() {
    let group = group(captcha().timeout(60 * SECOND));
    group.feed(joined(USER, 100)).await;
    tokio::time::sleep(59 * SECOND).await;
    assert_eq!(group.edits(USER), [Edit::Mute]);
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Ban, Edit::Lift]);
    assert_eq!(group.deleted(), [group.question().id]);
    group.feed(joined(USER, 200)).await;
    assert_eq!(group.questions().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_right_press_and_the_timeout_together_have_one_outcome() {
    for just_before in [true, false] {
        let group = group(captcha());
        group.feed(joined(USER, 100)).await;
        let question = group.question();
        let pressed = press(USER, question.id, question.right());
        if just_before {
            // Asking took a millisecond already.
            tokio::time::sleep(TIMEOUT - Duration::from_millis(2)).await;
            group.script.dispatch(pressed).await;
            tokio::time::advance(Duration::from_millis(1)).await;
            group.settle().await;
        } else {
            tokio::time::sleep(TIMEOUT).await;
            group.script.feed(pressed).await;
        }
        tokio::time::sleep(5 * SECOND).await;
        let edits = group.edits(USER);
        let (passed, removed) = ([Edit::Mute, Edit::Lift], [Edit::Mute, Edit::Ban, Edit::Lift]);
        assert!(edits == passed || edits == removed, "{edits:?}");
        assert_eq!(group.deleted(), [question.id]);
        assert_eq!((group.questions().len(), group.answers().1), (1, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn a_strangers_press_and_a_made_up_one_change_nothing() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let question = group.question();
    group.press(STRANGER, question.id, question.right()).await;
    assert_eq!(group.answers(), (1, 1));
    // The right shape with a token the bot never gave out, then no shape at all.
    group.press(USER, question.id, &format!("vg:captcha:{USER}:xyz:0")).await;
    let (head, place) = question.right().rsplit_once(':').unwrap();
    let token = head.rsplit_once(':').unwrap().1;
    let other = if token == "00000001" { "00000002" } else { "00000001" };
    group.press(USER, question.id, &format!("vg:captcha:{USER}:{other}:{place}")).await;
    assert_eq!(group.answers(), (2, 3));
    assert_eq!((group.edits(USER), group.deleted().len()), (vec![Edit::Mute], 0));

    group.press(USER, question.id, question.right()).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
}

#[tokio::test(start_paused = true)]
async fn bots_and_members_let_in_by_an_admin_are_not_asked() {
    let group = group(captcha());
    group.feed(added(USER, ADMIN, 100)).await;
    group.feed(changed(GROUP, USER, ADMIN, 100, None, Some(member(USER, 100)))).await;

    let approved = base::MessageAction::MessageActionChatJoinedByRequest;
    group.feed(service(USER, 200, approved, users(&[USER]))).await;

    let action = types::MessageActionChatAddUser { users: vec![50] };
    let action = base::MessageAction::MessageActionChatAddUser(Box::new(action));
    group.feed(service(STRANGER, 300, action, vec![user(50, "Bot", true), user(STRANGER, "Eve", false)])).await;
    assert!(group.questions().is_empty(), "{:?}", group.questions());
    assert!(group.edits(USER).is_empty() && group.edits(50).is_empty());

    // An ordinary member vouches for nobody.
    group.feed(added(USER, STRANGER, 400)).await;
    assert_eq!(group.question().text.split(' ').next(), Some("Ann"));
}

#[tokio::test(start_paused = true)]
async fn leaving_does_not_shake_off_an_admins_mute() {
    let group = group(captcha());
    group.put(restricted(USER, ADMIN, false, false));
    let away = Some(restricted(USER, ADMIN, false, true));
    group.feed(changed(GROUP, USER, USER, 100, away, muted(ADMIN))).await;
    group.feed(added(USER, USER, 100)).await;
    assert!(group.questions().is_empty());
    assert!(group.edits(USER).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_member_who_leaves_is_forgotten_and_asked_anew_when_back() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    // The bot's own mute, as Telegram reports it back, is no reason to stop waiting.
    group.feed(changed(GROUP, USER, BOT, 101, Some(member(USER, 100)), muted(BOT))).await;
    assert!(group.deleted().is_empty());

    group.feed(changed(GROUP, USER, USER, 110, muted(BOT), Some(restricted(USER, BOT, false, true)))).await;
    assert_eq!(group.deleted(), [group.question().id]);
    // Telegram would keep the mute for their next visit.
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
    tokio::time::sleep(2 * TIMEOUT).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);

    group.feed(joined(USER, 111)).await;
    assert_eq!(group.questions().len(), 2);
    // The service message about their first stay, late: they are still here.
    let gone = types::MessageActionChatDeleteUser { user_id: USER };
    let gone = base::MessageAction::MessageActionChatDeleteUser(gone);
    group.feed(service(USER, 110, gone, users(&[USER]))).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift, Edit::Mute]);
}

#[tokio::test(start_paused = true)]
async fn an_admin_has_the_last_word() {
    let out = Some(restricted(USER, ADMIN, true, true));
    for new in [out, Some(member(USER, 100)), muted(ADMIN), Some(admin(USER))] {
        let group = group(captcha());
        group.feed(joined(USER, 100)).await;
        let question = group.question();
        group.put(new.clone().unwrap());
        group.feed(changed(GROUP, USER, ADMIN, 110, muted(BOT), new)).await;
        assert_eq!(group.deleted(), [question.id]);
        // Neither the time nor a press on the message, still on their screen, undoes it.
        group.press(USER, question.id, question.right()).await;
        tokio::time::sleep(2 * TIMEOUT).await;
        assert_eq!(group.edits(USER), [Edit::Mute]);
        assert_eq!(group.answers(), (1, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn one_who_leaves_and_comes_back_at_once_is_still_asked() {
    let group = group(captcha());
    // The first handler is still asking when the other two run.
    group.script.dispatch(joined(USER, 100)).await;
    group.sent_request(EDIT).await;
    let away = Some(restricted(USER, BOT, false, true));
    group.script.dispatch(changed(GROUP, USER, USER, 101, muted(BOT), away.clone())).await;
    group.script.dispatch(changed(GROUP, USER, USER, 102, away, muted(BOT))).await;
    group.settle().await;

    let questions = group.questions();
    let deleted = group.deleted();
    let open: Vec<_> = questions.iter().filter(|question| !deleted.contains(&question.id)).collect();
    assert_eq!(open.len(), 1, "{questions:?} {deleted:?}");
    assert_eq!(group.edits(USER).last(), Some(&Edit::Mute), "they got in without an answer");
    group.press(USER, open[0].id, open[0].right()).await;
    assert_eq!(group.edits(USER).last(), Some(&Edit::Lift));
    assert_eq!(group.answers(), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn a_raid_asks_fifty_and_removes_the_rest() {
    let group = group(captcha());
    for user in 101..=150 {
        group.feed(joined(user, 100)).await;
    }
    assert_eq!(group.questions().len(), 50);
    group.feed(joined(151, 100)).await;
    assert_eq!(group.questions().len(), 50);
    assert_eq!(group.edits(151), [Edit::Ban, Edit::Lift]);

    // Another group has its own fifty.
    group.feed(changed(10, 151, 151, 100, None, Some(member(151, 100)))).await;
    assert_eq!(group.questions()[50].chat_id, get_channel_id(10));

    let first = group.questions()[0].clone();
    group.press(101, first.id, first.right()).await;
    group.feed(joined(152, 100)).await;
    assert_eq!(group.questions().len(), 52, "a place that got free is used");
}

#[tokio::test(start_paused = true)]
async fn after_a_restart_the_old_message_brings_a_new_question() {
    // From a run this client knows nothing of.
    let old = format!("vg:captcha:{USER}:0000beef:2");
    let group = group(captcha());
    group.script.on_call(MESSAGES, {
        let old = old.clone();
        move |_| messages(vec![message_with(40, &old)])
    });
    group.script.on_call(GET, |_| found(restricted(USER, BOT, false, false)));

    group.press(STRANGER, 40, &old).await;
    // Made up: the message has no such button.
    group.press(USER, 40, &format!("vg:captcha:{USER}:0000beef:3")).await;
    // Muted by an administrator meanwhile.
    group.script.reply_next(GET, found(restricted(USER, ADMIN, false, false)));
    group.press(USER, 40, &old).await;
    // Telegram doesn't say who muted them, as in Bot API mode: it can have been an administrator.
    group.script.reply_next(GET, found(restricted(USER, 0, false, false)));
    group.press(USER, 40, &old).await;
    assert_eq!(group.answers(), (4, 4));
    assert!(group.questions().is_empty() && group.edits(USER).is_empty());

    group.press(USER, 40, &old).await;
    let question = group.question();
    assert_eq!(group.deleted(), [40]);
    group.press(USER, question.id, question.right()).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
    assert_eq!(group.deleted(), [40, question.id]);
}

#[tokio::test(start_paused = true)]
async fn a_bot_that_cannot_mute_or_write_leaves_nobody_stuck() {
    let group = group(captcha());
    let errors = Arc::new(Mutex::new(Vec::new()));
    let log = errors.clone();
    group.client.on_error(move |e: HandlerError| {
        log.lock().unwrap().push(e.error.to_string());
        async {}
    });
    group.script.fail_next(EDIT, RpcError::new(400, "CHAT_ADMIN_REQUIRED", None));
    group.feed(joined(USER, 100)).await;
    assert!(group.questions().is_empty());
    assert_eq!(errors.lock().unwrap().len(), 1);

    group.script.fail_next("messages.sendMessage", RpcError::new(403, "CHAT_WRITE_FORBIDDEN", None));
    group.feed(joined(STRANGER, 100)).await;
    assert_eq!(group.edits(STRANGER), [Edit::Mute, Edit::Lift]);
    assert_eq!(errors.lock().unwrap().len(), 2);
    tokio::time::sleep(2 * TIMEOUT).await;
    assert_eq!(group.edits(STRANGER), [Edit::Mute, Edit::Lift], "nobody waits for an answer");
}

#[tokio::test(start_paused = true)]
async fn the_bots_handlers_get_every_join_and_a_missing_right_is_reported_once_an_hour() {
    let group = group(captcha());
    let (welcomed, errors) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
    let count = welcomed.clone();
    group.client.on_message(filters::new_chat_members(), move |_| {
        *count.lock().unwrap() += 1;
        async { Ok(()) }
    });
    let count = welcomed.clone();
    group.client.on_chat_member_updated(filters::all(), move |_| {
        *count.lock().unwrap() += 1;
        async { Ok(()) }
    });
    let count = errors.clone();
    group.client.on_error(move |e: HandlerError| {
        assert!(e.error.is("CHAT_ADMIN_REQUIRED"));
        *count.lock().unwrap() += 1;
        async {}
    });
    group.script.on_call(EDIT, |_| RpcError::new(400, "CHAT_ADMIN_REQUIRED", None).into());
    group.feed(added(USER, USER, 100)).await;
    group.feed(joined(STRANGER, 100)).await;
    assert_eq!((*welcomed.lock().unwrap(), *errors.lock().unwrap()), (2, 1));

    // Another group is another owner's to fix.
    group.feed(changed(10, USER, USER, 100, None, Some(member(USER, 100)))).await;
    assert_eq!(*errors.lock().unwrap(), 2);
    tokio::time::sleep(3601 * SECOND).await;
    group.feed(joined(50, 4000)).await;
    assert_eq!((*welcomed.lock().unwrap(), *errors.lock().unwrap()), (4, 3));
}

#[tokio::test(start_paused = true)]
async fn what_an_admin_did_in_the_second_of_the_join_stays() {
    let banned = || restricted(USER, ADMIN, true, true);
    let own_mute = || restricted(USER, ADMIN, false, false);
    let cases = [
        (banned(), false, false),
        (own_mute(), false, false),
        (own_mute(), true, false),
        (own_mute(), false, true),
        // They left, and were banned before the bot heard of it.
        (banned(), false, true),
    ];
    for (place, answers, leaves) in cases {
        let group = group(captcha());
        group.feed(joined(USER, 100)).await;
        let question = group.question();
        group.put(place.clone());
        group.feed(changed(GROUP, USER, ADMIN, 100, muted(BOT), Some(place))).await;
        if answers {
            group.press(USER, question.id, question.right()).await;
        }
        if leaves {
            group.feed(changed(GROUP, USER, USER, 110, muted(ADMIN), None)).await;
        }
        tokio::time::sleep(2 * TIMEOUT).await;
        assert_eq!(group.edits(USER), [Edit::Mute]);
        assert_eq!(group.deleted(), [question.id]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_old_join_does_not_touch_one_banned_or_muted_since() {
    for banned in [true, false] {
        let group = group(captcha());
        group.put(restricted(USER, ADMIN, banned, banned));
        group.feed(joined(USER, 100)).await;
        assert!(group.questions().is_empty());
        assert!(group.edits(USER).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_leaves_nobody_muted() {
    // Telegram may have muted them although the answer never came.
    let unsure = group(captcha());
    unsure.put(restricted(USER, BOT, false, false));
    unsure.script.reply_next(GET, found(member(USER, 100))).fail_next(EDIT, Error::Timeout);
    unsure.feed(joined(USER, 100)).await;
    assert!(unsure.questions().is_empty());
    assert_eq!(unsure.edits(USER), [Edit::Mute, Edit::Lift]);

    // The mute couldn't be taken off as they left: it is tried again.
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    group.script.fail_next(EDIT, Error::Timeout);
    let start = tokio::time::Instant::now();
    group.script.feed(changed(GROUP, USER, USER, 110, muted(BOT), None)).await;
    assert!(start.elapsed() < SECOND, "the bot's own handlers wait for the new tries");
    tokio::time::sleep(6 * SECOND).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift, Edit::Lift]);
}

#[tokio::test(start_paused = true)]
async fn a_server_error_to_the_mute_leaves_nobody_muted() {
    let group = group(captcha());
    group.put(restricted(USER, BOT, false, false));
    group.script.reply_next(GET, found(member(USER, 100)));
    group.script.fail_next(EDIT, RpcError::new(-503, "Timeout", None));
    group.feed(joined(USER, 100)).await;
    assert!(group.questions().is_empty());
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
}

#[tokio::test(start_paused = true)]
async fn a_second_press_while_the_first_is_carried_out_brings_no_new_question() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let question = group.question();
    let (id, data) = (question.id, question.right().to_owned());
    group.script.on_call(MESSAGES, move |_| messages(vec![message_with(id, &data)]));
    // The mute is taken off only at the second try.
    group.script.fail_next(EDIT, Error::Timeout);
    group.press(USER, id, question.right()).await;
    group.press(USER, id, question.right()).await;
    assert_eq!(group.answers(), (1, 2));
    tokio::time::sleep(2 * TIMEOUT).await;
    assert_eq!(group.questions().len(), 1);
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift, Edit::Lift]);
    assert_eq!(group.deleted(), [id]);
}

#[tokio::test(start_paused = true)]
async fn a_lift_still_being_tried_does_not_free_one_who_is_back() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let first = group.question();
    group.script.fail_next(EDIT, Error::Timeout);
    let away = Some(restricted(USER, BOT, false, true));
    group.feed(changed(GROUP, USER, USER, 110, muted(BOT), away.clone())).await;
    group.feed(changed(GROUP, USER, USER, 112, away, muted(BOT))).await;
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift, Edit::Mute]);
    assert_eq!((group.questions().len(), group.deleted()), (2, vec![first.id]));
}

#[tokio::test(start_paused = true)]
async fn a_ban_the_mute_took_the_place_of_is_put_back() {
    let banned = || Some(restricted(USER, ADMIN, true, true));
    let muted_away = || restricted(USER, BOT, false, true);
    // Telegram tells of the mute that replaced the ban, or only of the ban.
    let updates = [
        changed(GROUP, USER, BOT, 100, banned(), Some(muted_away())),
        changed(GROUP, USER, ADMIN, 101, Some(member(USER, 100)), banned()),
    ];
    for update in updates {
        let group = group(captcha());
        group.feed(joined(USER, 100)).await;
        group.put(muted_away());
        group.feed(update).await;
        tokio::time::sleep(2 * TIMEOUT).await;
        assert_eq!(group.edits(USER), [Edit::Mute, Edit::Ban]);
        assert_eq!(group.deleted(), [group.question().id]);
    }
}

/// A group whose client sleeps off flood waits inside the request, as one does unless told otherwise.
fn patient_group(plugin: Captcha) -> Group {
    group_of(TestBuilder::new().auto_sleep(AutoSleep::default()), plugin)
}

#[tokio::test(start_paused = true)]
async fn a_ban_that_was_lifted_is_not_put_back() {
    // Whether the bot hears of the unban, and whether they join again.
    for (unbanned, back) in [(true, true), (false, true), (true, false)] {
        let group = patient_group(captcha());
        // All of it happens while the mute waits; then it lands on whatever is there.
        group.script.fail_next(EDIT, RpcError::new(420, "FLOOD_WAIT", Some(30)));
        group.feed(joined(USER, 100)).await;
        let banned = || Some(restricted(USER, ADMIN, true, true));
        group.feed(changed(GROUP, USER, ADMIN, 110, Some(member(USER, 100)), banned())).await;
        if unbanned {
            group.feed(changed(GROUP, USER, ADMIN, 111, banned(), None)).await;
        }
        if back {
            group.feed(joined(USER, 112)).await;
        }
        tokio::time::sleep(60 * SECOND).await;
        let edits = group.edits(USER);
        assert!(!edits.contains(&Edit::Ban), "{edits:?}");
        let last = if back { Edit::Mute } else { Edit::Lift };
        assert_eq!(edits.last(), Some(&last), "{edits:?}");
        let open = group.questions().len() - group.deleted().len();
        assert_eq!(open, usize::from(back));
    }
}

#[tokio::test(start_paused = true)]
async fn a_restriction_the_mute_took_the_place_of_leaves_the_question_open() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let question = group.question();
    // Telegram has them under the bot's mute, which came after.
    group.feed(changed(GROUP, USER, ADMIN, 101, Some(member(USER, 100)), muted(ADMIN))).await;
    assert!(group.deleted().is_empty(), "they are muted without a question");
    group.press(USER, question.id, question.right()).await;
    assert_eq!(group.answers(), (0, 1));
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
    assert_eq!(group.deleted(), [question.id]);
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_inside_the_client_does_not_outlive_the_time_to_answer() {
    for method in [EDIT, "messages.sendMessage"] {
        let group = patient_group(captcha().timeout(30 * SECOND));
        group.script.fail_next(method, RpcError::new(420, "FLOOD_WAIT", Some(60)));
        group.feed(joined(USER, 100)).await;
        assert_eq!(group.edits(USER), [Edit::Mute]);
        tokio::time::sleep(31 * SECOND).await;
        assert_eq!(group.edits(USER), [Edit::Mute, Edit::Ban, Edit::Lift], "{method}");
        tokio::time::sleep(2 * TIMEOUT).await;
        assert!(group.questions().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn one_found_gone_at_a_late_lift_does_not_stay_muted() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    group.put(restricted(USER, BOT, false, true));
    group.feed(changed(GROUP, USER, BOT, 103, muted(BOT), Some(member(USER, 100)))).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift]);
    assert_eq!(group.deleted(), [group.question().id]);
}

#[tokio::test(start_paused = true)]
async fn a_join_from_long_ago_is_not_asked_about() {
    let group = group(captcha());
    group.feed(joined(USER, -400)).await;
    group.feed(added(STRANGER, STRANGER, -400)).await;
    assert!(group.questions().is_empty());
    assert!(group.edits(USER).is_empty() && group.edits(STRANGER).is_empty());
    group.feed(joined(USER, -200)).await;
    assert_eq!(group.questions().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn flood_limits_let_nobody_in_without_an_answer() {
    let flood = |seconds| RpcError::new(420, "FLOOD_WAIT", Some(seconds));
    let group = group(captcha());
    group.script.fail_next(EDIT, flood(30));
    group.feed(joined(USER, 100)).await;
    assert!(group.questions().is_empty());
    tokio::time::sleep(31 * SECOND).await;
    assert_eq!(group.question().text.split(' ').next(), Some("Ann"));
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Mute]);

    // Too long to wait for, whether the mute or the question is refused.
    group.script.fail_next("messages.sendMessage", flood(300));
    group.feed(joined(STRANGER, 100)).await;
    assert_eq!(group.edits(STRANGER), [Edit::Mute, Edit::Ban, Edit::Lift]);
    group.script.fail_next(EDIT, flood(300));
    group.feed(joined(50, 100)).await;
    assert_eq!(group.edits(50), [Edit::Mute, Edit::Ban, Edit::Lift]);
    assert_eq!(group.questions().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_join_that_failed_for_a_passing_reason_is_not_remembered() {
    let group = group(captcha());
    group.script.fail_next(GET, Error::Timeout);
    group.feed(joined(USER, 100)).await;
    assert!(group.questions().is_empty());
    group.feed(added(USER, USER, 100)).await;
    assert_eq!(group.question().text.split(' ').next(), Some("Ann"));
}

#[tokio::test(start_paused = true)]
async fn one_approved_through_an_invite_link_is_not_asked() {
    let invite = types::ChatInviteExported {
        revoked: false,
        permanent: false,
        request_needed: true,
        link: "https://t.me/+abc".into(),
        admin_id: ADMIN,
        date: 1,
        start_date: None,
        expire_date: None,
        usage_limit: None,
        usage: None,
        requested: None,
        subscription_expired: None,
        title: None,
        subscription_pricing: None,
    };
    let change = types::UpdateChannelParticipant {
        via_chatlist: false,
        channel_id: GROUP,
        date: *START + 100,
        actor_id: USER,
        user_id: USER,
        prev_participant: None,
        new_participant: Some(member(USER, 100)),
        invite: Some(base::ExportedChatInvite::ChatInviteExported(Box::new(invite))),
        qts: 0,
    };
    let group = group(captcha());
    group.feed(update(GROUP, base::Update::UpdateChannelParticipant(Box::new(change)), users(&[USER]))).await;
    assert!(group.questions().is_empty() && group.edits(USER).is_empty());
}

// In real time: `run` waits for the storage's own thread, and a paused clock jumps to the next timer meanwhile.
#[tokio::test]
async fn stopping_finishes_a_removal_and_leaves_those_who_wait() {
    let group = group(captcha());
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    group.client.on_start(move |_| {
        let _ = started.send(());
        async { Ok(()) }
    });
    let running = group.client.clone();
    let run = tokio::spawn(async move { running.run().await });
    starts.recv().await.unwrap();
    let soon = Duration::from_millis(10);
    let limit = Duration::from_secs(20);

    group.feed(joined(STRANGER, 100)).await;
    tokio::time::timeout(limit, async {
        while group.questions().is_empty() {
            tokio::time::sleep(soon).await;
        }
    })
    .await
    .expect("no question for the first");
    group.feed(joined(USER, 100)).await;
    tokio::time::timeout(limit, async {
        while group.questions().len() < 2 {
            tokio::time::sleep(soon).await;
        }
    })
    .await
    .expect("no question for the second");

    let question = group.questions()[1].clone();
    // The ban works and the unban doesn't: it would be done again in 5 seconds.
    group.put(restricted(USER, BOT, true, true));
    group.script.reply_next(GET, found(restricted(USER, BOT, false, false)));
    group.script.reply_next(EDIT, done()).fail_next(EDIT, Error::Timeout);
    group.press(USER, question.id, question.wrong()).await;
    group.press(USER, question.id, question.wrong()).await;
    tokio::time::timeout(limit, async {
        while group.edits(USER).len() < 3 {
            tokio::time::sleep(soon).await;
        }
    })
    .await
    .expect("not removed");
    let stopped = tokio::time::Instant::now();
    group.client.stop();
    tokio::time::timeout(limit, run).await.expect("run hangs").unwrap().unwrap();
    assert!(stopped.elapsed() < 4 * SECOND, "one who only waits for an answer held it up");
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Ban, Edit::Lift, Edit::Lift]);
    assert_eq!(group.edits(STRANGER), [Edit::Mute]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_unban_is_done_again() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let question = group.question();
    // Muted when the time is up; then the ban works and the unban doesn't.
    group.put(restricted(USER, BOT, true, true));
    group.script.reply_next(GET, found(restricted(USER, BOT, false, false)));
    group.script.reply_next(EDIT, done()).fail_next(EDIT, Error::Timeout).fail_next(EDIT, Error::Timeout);
    tokio::time::sleep(TIMEOUT + 30 * SECOND).await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Ban, Edit::Lift, Edit::Lift, Edit::Lift]);
    assert_eq!(group.deleted(), [question.id]);
}

#[tokio::test(start_paused = true)]
async fn the_bots_own_late_lift_does_not_end_the_next_question() {
    let group = group(captcha());
    group.feed(joined(USER, 100)).await;
    let away = Some(restricted(USER, BOT, false, true));
    group.script.dispatch(changed(GROUP, USER, USER, 101, muted(BOT), away.clone())).await;
    // They are back while the bot still takes the first question down.
    group.sent_request(DELETE).await;
    group.script.dispatch(changed(GROUP, USER, USER, 102, away, muted(BOT))).await;
    group.settle().await;
    assert_eq!(group.edits(USER), [Edit::Mute, Edit::Lift, Edit::Mute]);

    group.feed(changed(GROUP, USER, BOT, 103, muted(BOT), Some(member(USER, 102)))).await;
    let question = group.questions()[1].clone();
    assert!(!group.deleted().contains(&question.id), "the member is muted without a question");
    group.press(USER, question.id, question.right()).await;
    assert_eq!(group.edits(USER).last(), Some(&Edit::Lift));
    assert_eq!(group.answers(), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn a_name_is_shown_as_it_is() {
    let group = group_of(TestBuilder::new().parse_mode(ParseMode::Html), captcha());
    let link = types::MessageActionChatJoinedByLink { inviter_id: ADMIN };
    let link = base::MessageAction::MessageActionChatJoinedByLink(link);
    group.feed(service(USER, 100, link, vec![user(USER, "<b>{answer}</b>", false)])).await;
    let question = group.question();
    assert!(question.text.starts_with("<b>{answer}</b> "), "{question:?}");
}

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    let (client, _script) = Client::scripted();
    let refused = [
        Captcha::new().timeout(SECOND),
        Captcha::new().emojis([("🐱", "cat")]),
        Captcha::new().emojis(["a", "b", "c", "d", "e", "e"].map(|name| (name, name))),
        Captcha::new().question("Press the {answer}"),
        Captcha::new().wrong("x".repeat(201)),
    ];
    for plugin in refused {
        assert!(matches!(client.plugin(plugin), Err(Error::InvalidArgument(_))));
    }
    client.plugin(Captcha::new()).unwrap();
}
