use crate::Client;
use crate::dispatcher::Entities;
use crate::raw::base;
use crate::types::{Chat, Message};
use crate::utils::get_peer_id;

/// A chat in the account's chat list, with its last message and unread counters.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Dialog {
    /// The chat the entry stands for.
    pub chat: Chat,
    /// The latest message. `None` when Telegram sent no message for it.
    pub top_message: Option<Message>,
    /// Number of unread messages in the chat.
    pub unread_messages_count: i32,
    /// Number of unread messages that mention the account.
    pub unread_mentions_count: i32,
    /// Number of unread reactions to the account's messages.
    pub unread_reactions_count: i32,
    /// Whether the chat was marked as unread by hand.
    pub is_marked_as_unread: bool,
    /// Whether the chat is pinned in its list.
    pub is_pinned: bool,
    /// Id of the peer folder holding the chat, `1` for the archive. `None` for the main chat list.
    pub chat_list: Option<i32>,
    /// Id of the last incoming message the account has read.
    pub last_read_inbox_message_id: i32,
    /// Id of the last outgoing message the other side has read.
    pub last_read_outbox_message_id: i32,
    /// Number of unread votes in the account's non-anonymous polls.
    pub unread_poll_vote_count: i32,
    /// Auto-delete timer for new messages, in seconds. `None` when it is off.
    pub ttl_period: Option<i32>,
}

impl Dialog {
    pub(crate) fn unpack(client: &Client, page: base::messages::Dialogs) -> (Vec<Dialog>, Option<i32>) {
        let (dialogs, mut messages, users, chats, topics, count) = match page {
            base::messages::Dialogs::Dialogs(d) => (d.dialogs, d.messages, d.users, d.chats, d.topics, None),
            base::messages::Dialogs::DialogsSlice(d) => {
                (d.dialogs, d.messages, d.users, d.chats, d.topics, Some(d.count))
            }
            base::messages::Dialogs::DialogsNotModified(d) => return (Vec::new(), Some(d.count)),
        };
        let entities = Entities::new(client, users, chats);
        client.0.caches.store_topics(topics.into_iter().flatten(), &entities);
        let dialogs = dialogs
            .iter()
            .filter_map(|d| match d {
                // Folders and communities aren't chats.
                base::Dialog::Dialog(d) => Some(d),
                _ => None,
            })
            .map(|d| {
                let chat_id = get_peer_id(&d.peer);
                let at = messages.iter().position(|m| match m {
                    base::Message::Message(m) => m.id == d.top_message && get_peer_id(&m.peer_id) == chat_id,
                    base::Message::MessageService(m) => m.id == d.top_message && get_peer_id(&m.peer_id) == chat_id,
                    base::Message::MessageEmpty(_) => false,
                });
                let top_message = at.and_then(|at| Message::from_raw(client, messages.swap_remove(at), &entities));
                Dialog {
                    chat: Chat::parse(&d.peer, &entities, false),
                    top_message,
                    unread_messages_count: d.unread_count,
                    unread_mentions_count: d.unread_mentions_count,
                    unread_reactions_count: d.unread_reactions_count,
                    is_marked_as_unread: d.unread_mark,
                    is_pinned: d.pinned,
                    chat_list: d.folder_id,
                    last_read_inbox_message_id: d.read_inbox_max_id,
                    last_read_outbox_message_id: d.read_outbox_max_id,
                    unread_poll_vote_count: d.unread_poll_votes_count,
                    ttl_period: d.ttl_period,
                }
            })
            .collect();
        (dialogs, count)
    }
}

#[cfg(test)]
mod tests {
    use super::Dialog;
    use crate::Client;
    use crate::dispatcher::cache::Caches;
    use crate::enums::ChatType;
    use crate::raw::{base, types};
    use crate::types::messages_and_media::message::tests::service;
    use crate::utils::{get_channel_id, get_peer};
    use std::sync::Arc;

    fn notify_settings() -> base::PeerNotifySettings {
        base::PeerNotifySettings::PeerNotifySettings(Box::new(types::PeerNotifySettings {
            show_previews: None,
            silent: None,
            mute_until: None,
            ios_sound: None,
            android_sound: None,
            other_sound: None,
            stories_muted: None,
            stories_hide_sender: None,
            stories_ios_sound: None,
            stories_android_sound: None,
            stories_other_sound: None,
        }))
    }

    #[test]
    fn unpacks_chats_and_skips_folders() {
        let peer = base::Peer::PeerChat(types::PeerChat { chat_id: 7 });
        let dialog = types::Dialog {
            pinned: true,
            unread_mark: true,
            view_forum_as_messages: false,
            spam: false,
            peer: peer.clone(),
            top_message: 3,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 4,
            unread_mentions_count: 1,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: notify_settings(),
            pts: None,
            draft: None,
            folder_id: Some(1),
            ttl_period: None,
        };
        let folder = types::DialogFolder {
            pinned: true,
            folder: base::Folder::Folder(Box::new(types::Folder {
                autofill_new_broadcasts: false,
                autofill_public_groups: false,
                autofill_new_correspondents: false,
                id: 1,
                title: "Archive".into(),
                photo: None,
            })),
            peer,
            top_message: 3,
            unread_muted_peers_count: 0,
            unread_unmuted_peers_count: 0,
            unread_muted_messages_count: 0,
            unread_unmuted_messages_count: 0,
        };
        let chat = types::ChatForbidden { id: 7, title: "Old group".into() };
        let page = base::messages::Dialogs::DialogsSlice(Box::new(types::messages::DialogsSlice {
            topics: None,
            count: 40,
            dialogs: vec![base::Dialog::DialogFolder(Box::new(folder)), base::Dialog::Dialog(Box::new(dialog))],
            messages: Vec::new(),
            chats: vec![base::Chat::ChatForbidden(Box::new(chat))],
            users: Vec::new(),
        }));

        let (dialogs, count) = Dialog::unpack(&Client::offline(), page);
        assert_eq!((dialogs.len(), count), (1, Some(40)));
        let d = &dialogs[0];
        assert_eq!((d.chat.id, d.chat.kind, d.chat.title.as_deref()), (-7, ChatType::Group, Some("Old group")));
        assert_eq!((d.unread_messages_count, d.unread_mentions_count), (4, 1));
        assert_eq!(
            (d.is_pinned, d.is_marked_as_unread, d.top_message.is_none(), d.chat_list),
            (true, true, true, Some(1))
        );
    }

    #[test]
    fn reads_read_positions_poll_votes_and_ttl() {
        let dialog = types::Dialog {
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            spam: false,
            peer: base::Peer::PeerChat(types::PeerChat { chat_id: 7 }),
            top_message: 9,
            read_inbox_max_id: 8,
            read_outbox_max_id: 6,
            unread_count: 1,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 2,
            notify_settings: notify_settings(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: Some(86400),
        };
        let page = base::messages::Dialogs::Dialogs(Box::new(types::messages::Dialogs {
            topics: None,
            dialogs: vec![base::Dialog::Dialog(Box::new(dialog))],
            messages: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        }));
        let (dialogs, _) = Dialog::unpack(&Client::offline(), page);
        let d = &dialogs[0];
        let read =
            (d.last_read_inbox_message_id, d.last_read_outbox_message_id, d.unread_poll_vote_count, d.ttl_period);
        assert_eq!(read, (8, 6, 2, Some(86400)));
    }

    #[test]
    fn topics_in_a_dialog_page_are_cached() {
        let topic = |id, short| {
            base::ForumTopic::ForumTopic(Box::new(types::ForumTopic {
                my: true,
                closed: false,
                pinned: false,
                short,
                hidden: false,
                title_missing: false,
                id,
                date: 1,
                peer: get_peer(get_channel_id(9)),
                title: "t".into(),
                icon_color: 0,
                icon_emoji_id: None,
                top_message: id,
                read_inbox_max_id: 0,
                read_outbox_max_id: 0,
                unread_count: 0,
                unread_mentions_count: 0,
                unread_reactions_count: 0,
                unread_poll_votes_count: 0,
                from_id: get_peer(7),
                notify_settings: notify_settings(),
                draft: None,
            }))
        };
        let page = base::messages::Dialogs::Dialogs(Box::new(types::messages::Dialogs {
            topics: Some(vec![topic(6, false), topic(7, true)]),
            dialogs: Vec::new(),
            messages: Vec::new(),
            chats: Vec::new(),
            users: Vec::new(),
        }));
        let mut client = Client::offline();
        Arc::get_mut(&mut client.0).unwrap().caches = Caches::new(0, 10);

        Dialog::unpack(&client, page);

        let forum = get_channel_id(9);
        assert_eq!(client.0.caches.topic(forum, 6).map(|t| (t.id, t.is_short)), Some((6, false)));
        assert_eq!(client.0.caches.topic(forum, 7), None);
    }

    #[test]
    fn a_service_message_is_a_top_message() {
        let peer = base::Peer::PeerChat(types::PeerChat { chat_id: 7 });
        let dialog = types::Dialog {
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            spam: false,
            peer: peer.clone(),
            top_message: 3,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: notify_settings(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        };
        let title = types::MessageActionChatEditTitle { title: "Renamed".into() };
        let renamed = types::MessageService {
            id: 3,
            peer_id: peer,
            ..service(base::MessageAction::MessageActionChatEditTitle(Box::new(title)))
        };
        let page = base::messages::Dialogs::Dialogs(Box::new(types::messages::Dialogs {
            topics: None,
            dialogs: vec![base::Dialog::Dialog(Box::new(dialog))],
            messages: vec![base::Message::MessageService(Box::new(renamed))],
            chats: Vec::new(),
            users: Vec::new(),
        }));
        let (dialogs, _) = Dialog::unpack(&Client::offline(), page);
        assert_eq!(dialogs[0].top_message.as_ref().map(|m| m.id), Some(3));
    }
}
