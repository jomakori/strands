//! Pure merge of stored chats, LID↔PN aliases, and cached rosters into the
//! picker's identity rows, plus the bounded background refresher that learns
//! missing LID→PN aliases. Status requests only read the merged snapshot.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use strands_api_types::{
    IdentityState, WhatsAppChatIdentity, WhatsAppChatMember, WhatsAppMembers, WhatsAppMembersState,
    WhatsAppMessageCount,
};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::error::AppError;

use super::bridge::{BufferedMessage, Jid, WhatsAppSession};
use super::store::{self, AliasSource};

/// Maximum lookups in flight in one refresher run.
pub const REFRESH_CONCURRENCY: usize = 8;
/// Maximum chats walked in one refresher run; the rest wait for a later trigger.
pub const REFRESH_BATCH_LIMIT: usize = 100;

/// One stored chat as the merge sees it, with the allowlist decision already
/// resolved for its own JID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryChat {
    pub jid: Jid,
    pub display_name: Option<String>,
    pub is_group: bool,
    pub allowed: bool,
}

/// One persisted LID→PN alias plus the allowlist state of both JIDs, so a
/// merged identity can require every alias to be allowlisted without another
/// allowlist lookup inside the pure merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasMapping {
    pub lid_jid: Jid,
    pub pn_jid: Jid,
    pub lid_allowed: bool,
    pub pn_allowed: bool,
}

impl AliasMapping {
    pub fn new(lid_jid: Jid, pn_jid: Jid) -> Self {
        Self {
            lid_jid,
            pn_jid,
            lid_allowed: false,
            pn_allowed: false,
        }
    }
}

/// Cached roster for one group, with the members stored in `whatsapp_chats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub members: Vec<WhatsAppChatMember>,
    pub fetched_at: Option<DateTime<Utc>>,
}

/// Merge chats that belong to one person or group into one identity row.
pub fn merge_identities(
    chats: &[DirectoryChat],
    aliases: &[AliasMapping],
    rosters: &HashMap<Jid, RosterEntry>,
) -> Vec<WhatsAppChatIdentity> {
    let mut lid_to_pn: HashMap<Jid, Jid> = HashMap::new();
    let mut pn_to_lids: HashMap<Jid, Vec<Jid>> = HashMap::new();
    let mut alias_allowed: HashMap<Jid, bool> = HashMap::new();

    for alias in aliases {
        if !is_lid(&alias.lid_jid) || pn_digits(&alias.pn_jid).is_none() {
            continue;
        }
        lid_to_pn
            .entry(alias.lid_jid.clone())
            .or_insert_with(|| alias.pn_jid.clone());
        pn_to_lids
            .entry(alias.pn_jid.clone())
            .or_default()
            .push(alias.lid_jid.clone());
        alias_allowed
            .entry(alias.lid_jid.clone())
            .and_modify(|allowed| *allowed &= alias.lid_allowed)
            .or_insert(alias.lid_allowed);
        alias_allowed
            .entry(alias.pn_jid.clone())
            .and_modify(|allowed| *allowed &= alias.pn_allowed)
            .or_insert(alias.pn_allowed);
    }

    let mut chat_allowed: HashMap<Jid, bool> = HashMap::new();
    for chat in chats {
        chat_allowed
            .entry(chat.jid.clone())
            .and_modify(|allowed| *allowed &= chat.allowed)
            .or_insert(chat.allowed);
    }

    let mut accumulators: Vec<Accumulator> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    for chat in chats {
        let kind = classify(chat, &lid_to_pn);
        let key = match &kind {
            IdentityKind::Group(jid) => format!("jid:{jid}"),
            IdentityKind::DirectPn(digits) => format!("pn:{digits}"),
            IdentityKind::DirectLid(jid) => format!("jid:{jid}"),
        };
        let index = match by_id.get(&key) {
            Some(index) => *index,
            None => {
                let index = accumulators.len();
                accumulators.push(Accumulator::new(key.clone(), &kind));
                by_id.insert(key, index);
                index
            }
        };
        let accumulator = &mut accumulators[index];
        if kind.state() == IdentityState::Resolved {
            accumulator.state = IdentityState::Resolved;
        }
        accumulator.add_chat(chat, &kind, &pn_to_lids);
    }

    accumulators
        .into_iter()
        .map(|accumulator| accumulator.finish(&chat_allowed, &alias_allowed, rosters))
        .collect()
}

/// Fill each identity's distinct imported, pending and total message counts.
pub fn apply_message_counts(
    chats: &mut [WhatsAppChatIdentity],
    imported: &HashMap<String, HashSet<String>>,
    buffered: &[BufferedMessage],
    archived: &HashMap<String, HashSet<String>>,
) {
    for chat in chats {
        let (imported_count, pending_count) = {
            let aliases: HashSet<&str> = chat.aliases.iter().map(String::as_str).collect();
            let imported_ids: HashSet<&str> = chat
                .aliases
                .iter()
                .filter_map(|alias| imported.get(alias))
                .flat_map(|ids| ids.iter().map(String::as_str))
                .collect();
            let archived_ids = chat
                .aliases
                .iter()
                .filter_map(|alias| archived.get(alias))
                .flat_map(|ids| ids.iter().map(String::as_str));
            let buffered_ids = buffered
                .iter()
                .filter(|message| aliases.contains(message.jid.as_str()))
                .map(|message| message.message_id.as_str());
            let pending_ids: HashSet<&str> = archived_ids
                .chain(buffered_ids)
                .filter(|id| !imported_ids.contains(id))
                .collect();
            (imported_ids.len(), pending_ids.len())
        };
        chat.messages = WhatsAppMessageCount {
            imported: imported_count,
            pending: pending_count,
            total: imported_count + pending_count,
        };
    }
}

/// Per-user single-flight driver for background LID→PN resolution.
///
/// One task per account at a time; status reads [`DirectoryRefresher::is_running`]
/// without waiting on anything the task does. A failed or unmapped lookup leaves
/// the existing rows untouched, so a later trigger retries it.
#[derive(Default)]
pub struct DirectoryRefresher {
    active: Arc<Mutex<HashSet<Uuid>>>,
}

impl DirectoryRefresher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_running(&self, user_id: Uuid) -> bool {
        self.active
            .lock()
            .expect("active refresh set is never poisoned")
            .contains(&user_id)
    }

    /// Start one bounded resolution pass for `user_id` unless one is already
    /// running. Returns whether a new pass was spawned.
    pub fn trigger(
        self: &Arc<Self>,
        pool: PgPool,
        user_id: Uuid,
        session: Arc<dyn WhatsAppSession>,
    ) -> bool {
        if !session.state().is_linked() {
            return false;
        }
        if !self
            .active
            .lock()
            .expect("active refresh set is never poisoned")
            .insert(user_id)
        {
            return false;
        }
        let refresher = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = ActiveGuard {
                active: Arc::clone(&refresher.active),
                user_id,
            };
            if let Err(error) = refresh_pending(&pool, user_id, session).await {
                tracing::warn!(%user_id, ?error, "whatsapp directory refresh failed");
            }
        });
        true
    }
}

struct ActiveGuard {
    active: Arc<Mutex<HashSet<Uuid>>>,
    user_id: Uuid,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.user_id);
        }
    }
}

/// Resolve at most [`REFRESH_BATCH_LIMIT`] unmapped direct LID chats, with no
/// more than [`REFRESH_CONCURRENCY`] bridge lookups in flight at once.
pub async fn refresh_pending(
    pool: &PgPool,
    user_id: Uuid,
    session: Arc<dyn WhatsAppSession>,
) -> Result<usize, AppError> {
    let chats = store::chats(pool, user_id).await?;
    let aliases = store::aliases(pool, user_id).await?;
    let resolved: HashSet<Jid> = aliases
        .into_iter()
        .filter(|alias| is_lid(&alias.lid_jid) && pn_digits(&alias.pn_jid).is_some())
        .map(|alias| alias.lid_jid)
        .collect();
    let pending: Vec<Jid> = chats
        .into_iter()
        .filter(|chat| !chat.is_group && is_lid(&chat.jid) && !resolved.contains(&chat.jid))
        .map(|chat| chat.jid)
        .take(REFRESH_BATCH_LIMIT)
        .collect();

    let mut written = 0usize;
    for batch in pending.chunks(REFRESH_CONCURRENCY) {
        let mut tasks: JoinSet<(Jid, Result<Option<Jid>, super::bridge::WhatsAppError>)> =
            JoinSet::new();
        for lid in batch.iter().cloned() {
            let session = Arc::clone(&session);
            tasks.spawn(async move {
                let result = session.resolve_lid(lid.clone()).await;
                (lid, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let Ok((lid, result)) = joined else {
                continue;
            };
            match result {
                Ok(Some(pn_jid)) if is_lid(&lid) && pn_digits(&pn_jid).is_some() => {
                    store::upsert_alias(pool, user_id, &lid, &pn_jid, AliasSource::LidLookup)
                        .await?;
                    written += 1;
                }
                Ok(_) | Err(_) => {
                    // No mapping or a failed lookup: leave existing rows alone
                    // and let a later trigger retry.
                }
            }
        }
    }
    Ok(written)
}

/// Number of distinct direct LID chats that still have no valid LID→PN alias.
pub fn pending_resolution(chats: &[DirectoryChat], aliases: &[AliasMapping]) -> usize {
    let resolved: HashSet<&Jid> = aliases
        .iter()
        .filter(|alias| is_lid(&alias.lid_jid) && pn_digits(&alias.pn_jid).is_some())
        .map(|alias| &alias.lid_jid)
        .collect();
    let mut pending: HashSet<&Jid> = HashSet::new();
    for chat in chats {
        if !chat.is_group && is_lid(&chat.jid) && !resolved.contains(&chat.jid) {
            pending.insert(&chat.jid);
        }
    }
    pending.len()
}

enum IdentityKind {
    Group(Jid),
    DirectPn(String),
    DirectLid(Jid),
}

impl IdentityKind {
    fn state(&self) -> IdentityState {
        match self {
            Self::DirectPn(_) => IdentityState::Resolved,
            Self::DirectLid(_) => IdentityState::Unmapped,
            Self::Group(_) => IdentityState::Standalone,
        }
    }
}

fn classify(chat: &DirectoryChat, lid_to_pn: &HashMap<Jid, Jid>) -> IdentityKind {
    if chat.is_group || chat.jid.is_group() {
        return IdentityKind::Group(chat.jid.clone());
    }
    if is_lid(&chat.jid) {
        if let Some(pn_jid) = lid_to_pn.get(&chat.jid)
            && let Some(digits) = pn_digits(pn_jid)
        {
            return IdentityKind::DirectPn(digits.to_owned());
        }
        return IdentityKind::DirectLid(chat.jid.clone());
    }
    if let Some(digits) = pn_digits(&chat.jid) {
        return IdentityKind::DirectPn(digits.to_owned());
    }
    IdentityKind::DirectLid(chat.jid.clone())
}

struct Accumulator {
    id: String,
    is_group: bool,
    primary_jid: Jid,
    state: IdentityState,
    aliases: BTreeSet<Jid>,
    phone_numbers: BTreeSet<String>,
    lid_name: Option<String>,
    other_name: Option<String>,
}

impl Accumulator {
    fn new(id: String, kind: &IdentityKind) -> Self {
        let primary_jid = match kind {
            IdentityKind::Group(jid) | IdentityKind::DirectLid(jid) => jid.clone(),
            IdentityKind::DirectPn(_) => {
                Jid::parse("0@s.whatsapp.net").expect("constant valid JID")
            }
        };
        Self {
            id,
            is_group: matches!(kind, IdentityKind::Group(_)),
            primary_jid,
            state: kind.state(),
            aliases: BTreeSet::new(),
            phone_numbers: BTreeSet::new(),
            lid_name: None,
            other_name: None,
        }
    }

    fn add_chat(
        &mut self,
        chat: &DirectoryChat,
        kind: &IdentityKind,
        pn_to_lids: &HashMap<Jid, Vec<Jid>>,
    ) {
        match kind {
            IdentityKind::Group(jid) => {
                self.primary_jid = jid.clone();
                self.aliases.insert(jid.clone());
                set_name(&mut self.other_name, &chat.display_name);
            }
            IdentityKind::DirectPn(digits) => {
                self.phone_numbers.insert(digits.clone());
                self.aliases.insert(chat.jid.clone());
                if let Some(pn_jid) = self.pn_jid_from_chat_or_state(chat, kind) {
                    self.aliases.insert(pn_jid.clone());
                    if let Some(lids) = pn_to_lids.get(&pn_jid) {
                        self.aliases.extend(lids.iter().cloned());
                    }
                }
                if is_lid(&chat.jid) {
                    set_name(&mut self.lid_name, &chat.display_name);
                } else {
                    set_name(&mut self.other_name, &chat.display_name);
                }
            }
            IdentityKind::DirectLid(jid) => {
                self.primary_jid = jid.clone();
                self.aliases.insert(jid.clone());
                set_name(&mut self.lid_name, &chat.display_name);
            }
        }
    }

    fn pn_jid_from_chat_or_state(&self, chat: &DirectoryChat, kind: &IdentityKind) -> Option<Jid> {
        if !is_lid(&chat.jid) {
            return Some(chat.jid.clone());
        }
        match kind {
            IdentityKind::DirectPn(digits) => Jid::parse(&format!("{digits}@s.whatsapp.net")).ok(),
            _ => None,
        }
    }

    fn finish(
        self,
        chat_allowed: &HashMap<Jid, bool>,
        alias_allowed: &HashMap<Jid, bool>,
        rosters: &HashMap<Jid, RosterEntry>,
    ) -> WhatsAppChatIdentity {
        let allowed = !self.aliases.is_empty()
            && self.aliases.iter().all(|jid| {
                chat_allowed
                    .get(jid)
                    .or_else(|| alias_allowed.get(jid))
                    .copied()
                    .unwrap_or(false)
            });
        let members = if self.is_group {
            match rosters.get(&self.primary_jid) {
                Some(roster) => WhatsAppMembers {
                    state: WhatsAppMembersState::Ready,
                    count: Some(roster.members.len()),
                    fetched_at: roster.fetched_at,
                    error: None,
                    members: Vec::new(),
                },
                None => WhatsAppMembers {
                    state: WhatsAppMembersState::Unknown,
                    count: None,
                    fetched_at: None,
                    error: None,
                    members: Vec::new(),
                },
            }
        } else {
            WhatsAppMembers {
                state: WhatsAppMembersState::NotApplicable,
                count: None,
                fetched_at: None,
                error: None,
                members: Vec::new(),
            }
        };

        WhatsAppChatIdentity {
            id: self.id,
            display_name: self.lid_name.or(self.other_name),
            is_group: self.is_group,
            phone_numbers: self.phone_numbers.into_iter().collect(),
            aliases: self
                .aliases
                .into_iter()
                .map(|jid| jid.to_string())
                .collect(),
            allowed,
            identity_state: self.state,
            buffered_messages: 0,
            // Counts come from the ledger query, never from this pure merge.
            messages: WhatsAppMessageCount::default(),
            members,
            // Attached by the route from the user's durable backfill jobs.
            backfill: Default::default(),
        }
    }
}

fn set_name(slot: &mut Option<String>, candidate: &Option<String>) {
    if slot.is_none()
        && let Some(name) = candidate
        && !name.trim().is_empty()
    {
        *slot = Some(name.clone());
    }
}

fn is_lid(jid: &Jid) -> bool {
    jid.as_str().ends_with("@lid")
}

fn pn_digits(jid: &Jid) -> Option<&str> {
    let (local, server) = jid.as_str().split_once('@')?;
    if server != "s.whatsapp.net"
        || local.is_empty()
        || !local.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jid(raw: &str) -> Jid {
        Jid::parse(raw).expect("valid test JID")
    }

    fn chat(raw: &str, name: Option<&str>, is_group: bool, allowed: bool) -> DirectoryChat {
        DirectoryChat {
            jid: jid(raw),
            display_name: name.map(str::to_owned),
            is_group,
            allowed,
        }
    }

    #[test]
    fn merges_pn_and_lid_into_one_resolved_identity() {
        let chats = vec![
            chat(
                "15551234567@s.whatsapp.net",
                Some("Phone name"),
                false,
                true,
            ),
            chat("12345@lid", Some("LID name"), false, true),
        ];
        let aliases = vec![AliasMapping {
            lid_jid: jid("12345@lid"),
            pn_jid: jid("15551234567@s.whatsapp.net"),
            lid_allowed: true,
            pn_allowed: true,
        }];
        let identities = merge_identities(&chats, &aliases, &HashMap::new());

        assert_eq!(identities.len(), 1);
        let identity = &identities[0];
        assert_eq!(identity.id, "pn:15551234567");
        assert_eq!(identity.identity_state, IdentityState::Resolved);
        assert_eq!(identity.phone_numbers, vec!["15551234567".to_owned()]);
        assert!(
            identity
                .aliases
                .contains(&"15551234567@s.whatsapp.net".to_owned())
        );
        assert!(identity.aliases.contains(&"12345@lid".to_owned()));
        assert_eq!(identity.display_name.as_deref(), Some("LID name"));
        assert!(identity.allowed);
        assert_eq!(identity.members.state, WhatsAppMembersState::NotApplicable);
    }

    #[test]
    fn unmapped_lid_never_guesses_a_phone_number() {
        let chats = vec![chat("12345@lid", Some("Name ID"), false, false)];
        let identities = merge_identities(&chats, &[], &HashMap::new());

        assert_eq!(identities.len(), 1);
        let identity = &identities[0];
        assert_eq!(identity.id, "jid:12345@lid");
        assert_eq!(identity.identity_state, IdentityState::Unmapped);
        assert!(identity.phone_numbers.is_empty());
        assert_eq!(identity.aliases, vec!["12345@lid".to_owned()]);
        assert_eq!(identity.display_name.as_deref(), Some("Name ID"));
        let json = serde_json::to_value(identity).expect("serialize identity");
        assert_eq!(json["identity_state"], serde_json::json!("unmapped"));
        assert_eq!(json["phone_numbers"], serde_json::json!([]));
    }

    #[test]
    fn resolved_alias_without_a_pn_chat_still_merges() {
        let chats = vec![chat("12345@lid", Some("LID name"), false, true)];
        let aliases = vec![AliasMapping {
            lid_jid: jid("12345@lid"),
            pn_jid: jid("15551234567@s.whatsapp.net"),
            lid_allowed: true,
            pn_allowed: true,
        }];
        let identities = merge_identities(&chats, &aliases, &HashMap::new());

        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].id, "pn:15551234567");
        assert_eq!(identities[0].aliases.len(), 2);
        assert_eq!(identities[0].phone_numbers, vec!["15551234567".to_owned()]);
    }

    #[test]
    fn allowlist_requires_every_alias() {
        let chats = vec![chat("15551234567@s.whatsapp.net", None, false, true)];
        let aliases = vec![AliasMapping {
            lid_jid: jid("12345@lid"),
            pn_jid: jid("15551234567@s.whatsapp.net"),
            lid_allowed: false,
            pn_allowed: true,
        }];
        let identities = merge_identities(&chats, &aliases, &HashMap::new());
        assert!(!identities[0].allowed);

        let aliases = vec![AliasMapping {
            lid_jid: jid("12345@lid"),
            pn_jid: jid("15551234567@s.whatsapp.net"),
            lid_allowed: true,
            pn_allowed: true,
        }];
        let identities = merge_identities(&chats, &aliases, &HashMap::new());
        assert!(identities[0].allowed);
    }

    #[test]
    fn group_identity_uses_group_jid_and_cached_roster_summary() {
        let group = jid("120363@g.us");
        let mut rosters = HashMap::new();
        rosters.insert(
            group.clone(),
            RosterEntry {
                members: vec![
                    WhatsAppChatMember {
                        jid: "15550100@s.whatsapp.net".to_owned(),
                        display_name: Some("Alice".to_owned()),
                        phone_number: Some("15550100".to_owned()),
                        is_admin: true,
                        alias_jids: vec![],
                    },
                    WhatsAppChatMember {
                        jid: "15550200@s.whatsapp.net".to_owned(),
                        display_name: None,
                        phone_number: Some("15550200".to_owned()),
                        is_admin: false,
                        alias_jids: vec![],
                    },
                ],
                fetched_at: None,
            },
        );
        let chats = vec![chat("120363@g.us", Some("Family"), true, false)];
        let identities = merge_identities(&chats, &[], &rosters);

        assert_eq!(identities.len(), 1);
        let identity = &identities[0];
        assert_eq!(identity.id, "jid:120363@g.us");
        assert!(identity.is_group);
        assert_eq!(identity.identity_state, IdentityState::Standalone);
        assert_eq!(identity.members.state, WhatsAppMembersState::Ready);
        assert_eq!(identity.members.count, Some(2));
        assert!(identity.members.members.is_empty());
    }

    #[test]
    fn pending_resolution_counts_only_unmapped_direct_lids() {
        let chats = vec![
            chat("12345@lid", None, false, false),
            chat("67890@lid", None, false, false),
            chat("15551234567@s.whatsapp.net", None, false, false),
            chat("120363@g.us", None, true, false),
        ];
        let aliases = vec![AliasMapping::new(
            jid("12345@lid"),
            jid("15551234567@s.whatsapp.net"),
        )];
        assert_eq!(pending_resolution(&chats, &aliases), 1);
    }

    fn buffered_message(chat_jid: &str, id: &str) -> BufferedMessage {
        BufferedMessage {
            jid: jid(chat_jid),
            message_id: id.to_owned(),
            sent_at: Utc::now(),
            from_me: false,
            sender: None,
            body: "hello".to_owned(),
            media: None,
        }
    }

    #[test]
    fn message_counts_dedupe_across_aliases_and_pending_overlap() {
        let chats = vec![
            chat("15551234567@s.whatsapp.net", None, false, true),
            chat("12345@lid", None, false, true),
        ];
        let aliases = vec![AliasMapping::new(
            jid("12345@lid"),
            jid("15551234567@s.whatsapp.net"),
        )];
        let mut identities = merge_identities(&chats, &aliases, &HashMap::new());
        let mut imported = HashMap::from([
            (
                "15551234567@s.whatsapp.net".to_owned(),
                HashSet::from(["M1".to_owned(), "M2".to_owned()]),
            ),
            (
                "12345@lid".to_owned(),
                HashSet::from(["M2".to_owned(), "M3".to_owned()]),
            ),
        ]);
        let buffered = vec![
            buffered_message("15551234567@s.whatsapp.net", "M3"),
            buffered_message("12345@lid", "M4"),
            buffered_message("12345@lid", "M4"),
            buffered_message("15559999999@s.whatsapp.net", "M9"),
        ];

        let archived = HashMap::from([
            (
                "12345@lid".to_owned(),
                HashSet::from(["M4".to_owned(), "M5".to_owned()]),
            ),
            (
                "15551234567@s.whatsapp.net".to_owned(),
                HashSet::from(["M5".to_owned(), "M6".to_owned()]),
            ),
        ]);

        apply_message_counts(&mut identities, &imported, &buffered, &archived);

        let messages = &identities[0].messages;
        assert_eq!(messages.imported, 3);
        assert_eq!(messages.pending, 3, "M4, M5 and M6 deduped across aliases");
        assert_eq!(messages.total, 6);

        for (alias, id) in [
            ("15551234567@s.whatsapp.net", "M4"),
            ("15551234567@s.whatsapp.net", "M5"),
            ("15551234567@s.whatsapp.net", "M6"),
        ] {
            imported
                .entry(alias.to_owned())
                .or_default()
                .insert(id.to_owned());
        }
        apply_message_counts(&mut identities, &imported, &buffered, &archived);
        let messages = &identities[0].messages;
        assert_eq!(messages.imported, 6, "archived ids moved to imported");
        assert_eq!(messages.pending, 0);
        assert_eq!(messages.total, 6);
    }
}
