use crate::dispatcher::Entities;
use crate::raw::base;
use crate::types::{PaidReactor, PeerReaction, ReactionCount};

/// The reactions on a message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct MessageReactions {
    /// Each reaction on the message with its count.
    pub reactions: Vec<ReactionCount>,
    /// The reactions are tags on a message in Saved Messages.
    pub are_tags: bool,
    /// The top senders of paid reactions.
    pub paid_reactors: Vec<PaidReactor>,
    /// Who reacted last, and with what. Only the few Telegram sent along, and empty where it sent none;
    /// [`get_message_reactions_list`](crate::Client::get_message_reactions_list) reads them all.
    pub recent_reactions: Vec<PeerReaction>,
    /// The list of who reacted with what can be fetched.
    pub can_get_added_reactions: bool,
    /// Telegram left out the account's own reactions, as it does in some updates: [`ReactionCount::chosen_order`],
    /// [`PaidReactor::is_me`] and [`PeerReaction::is_mine`] are then unset even where the account reacted.
    pub is_partial: bool,
}

impl MessageReactions {
    pub(crate) fn parse(raw: &base::MessageReactions, entities: &Entities) -> MessageReactions {
        let base::MessageReactions::MessageReactions(r) = raw;
        MessageReactions {
            reactions: r.results.iter().filter_map(ReactionCount::parse).collect(),
            are_tags: r.reactions_as_tags,
            paid_reactors: r.top_reactors.iter().flatten().map(|p| PaidReactor::parse(p, entities)).collect(),
            recent_reactions: r.recent_reactions.iter().flatten().filter_map(PeerReaction::parse).collect(),
            can_get_added_reactions: r.can_see_list,
            is_partial: r.min,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MessageReactions;
    use crate::dispatcher::Entities;
    use crate::raw::{base, types};
    use crate::types::ReactionType;

    fn count(emoticon: &str, count: i32) -> base::ReactionCount {
        let reaction = base::Reaction::ReactionEmoji(Box::new(types::ReactionEmoji { emoticon: emoticon.into() }));
        base::ReactionCount::ReactionCount(Box::new(types::ReactionCount { chosen_order: None, reaction, count }))
    }

    fn reactions(raw: types::MessageReactions) -> MessageReactions {
        MessageReactions::parse(&base::MessageReactions::MessageReactions(Box::new(raw)), &Entities::default())
    }

    #[test]
    fn reads_a_min_block_of_tags() {
        let raw = types::MessageReactions {
            min: true,
            can_see_list: false,
            reactions_as_tags: true,
            results: vec![count("👍", 2)],
            recent_reactions: None,
            top_reactors: None,
        };
        let parsed = reactions(raw);
        assert!(parsed.are_tags && !parsed.can_get_added_reactions && parsed.paid_reactors.is_empty());
        assert!(parsed.is_partial);
        let counts: Vec<_> = parsed.reactions.iter().map(|r| (r.kind.clone(), r.total_count)).collect();
        assert_eq!(counts, [(ReactionType::Emoji("👍".into()), 2)]);
    }

    #[test]
    fn reads_who_reacted_last() {
        let recent = |peer_id, emoticon: &str, my: bool| {
            let reaction = base::Reaction::ReactionEmoji(Box::new(types::ReactionEmoji { emoticon: emoticon.into() }));
            let peer_id = crate::utils::get_peer(peer_id);
            let raw = types::MessagePeerReaction { big: false, unread: !my, my, peer_id, date: 9, reaction };
            base::MessagePeerReaction::MessagePeerReaction(Box::new(raw))
        };
        let raw = types::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: false,
            results: vec![count("👍", 1), count("🔥", 1)],
            recent_reactions: Some(vec![recent(7, "👍", true), recent(-5, "🔥", false)]),
            top_reactors: None,
        };
        let parsed = reactions(raw);
        let recent: Vec<_> =
            parsed.recent_reactions.iter().map(|r| (r.peer_id, r.reaction.clone(), r.is_mine, r.is_unread)).collect();
        let expected =
            [(7, ReactionType::Emoji("👍".into()), true, false), (-5, ReactionType::Emoji("🔥".into()), false, true)];
        assert_eq!(recent, expected);
    }

    #[test]
    fn reads_top_paid_reactors() {
        let reactor = types::MessageReactor { top: true, my: true, anonymous: false, peer_id: None, count: 5 };
        let raw = types::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: false,
            results: Vec::new(),
            recent_reactions: None,
            top_reactors: Some(vec![base::MessageReactor::MessageReactor(Box::new(reactor))]),
        };
        let parsed = reactions(raw);
        assert!(parsed.can_get_added_reactions && !parsed.are_tags && !parsed.is_partial);
        assert_eq!(parsed.paid_reactors.iter().map(|p| (p.star_count, p.is_me)).collect::<Vec<_>>(), [(5, true)]);
    }
}
