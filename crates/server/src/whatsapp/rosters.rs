//! On-demand group rosters: per-group single-flight, cached freshness, and the
//! bridge-to-API member mapping (plus alias hints the roster uncovered).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use strands_api_types::WhatsAppChatMember;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

use super::bridge::{GroupMember, Jid};

/// How long a stored group roster is served before a new fetch is required.
pub const ROSTER_TTL_HOURS: i64 = 24;

/// Whether a cached roster timestamp is still inside the 24-hour TTL.
pub fn roster_is_fresh(fetched_at: Option<DateTime<Utc>>) -> bool {
    fetched_at.is_some_and(|fetched_at| {
        Utc::now().signed_duration_since(fetched_at) < Duration::hours(ROSTER_TTL_HOURS)
    })
}

type FlightKey = (Uuid, String);
type FlightMap = HashMap<FlightKey, Arc<AsyncMutex<()>>>;

struct Inner {
    locks: Mutex<FlightMap>,
}

/// One async mutex per `(user, group)` pair, so concurrent expands of the same
/// group make one vendor fetch and the waiters read the freshly cached roster.
pub struct RosterFlights {
    inner: Arc<Inner>,
}

impl Default for RosterFlights {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                locks: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl RosterFlights {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for the group's in-flight fetch (or become it), returning a guard
    /// that releases and prunes the per-group gate when dropped.
    pub async fn lock(&self, user_id: Uuid, jid: &Jid) -> GroupFlight {
        let key = (user_id, jid.as_str().to_owned());
        let gate = {
            let mut locks = self
                .inner
                .locks
                .lock()
                .expect("roster flight map is never poisoned");
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let guard = Arc::clone(&gate).lock_owned().await;
        GroupFlight {
            inner: Arc::clone(&self.inner),
            key,
            gate: Some(gate),
            guard: Some(guard),
        }
    }
}

/// Held while one group's roster lookup runs; dropping it lets the next
/// waiter proceed and removes the map entry when nobody else references it.
pub struct GroupFlight {
    inner: Arc<Inner>,
    key: FlightKey,
    gate: Option<Arc<AsyncMutex<()>>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for GroupFlight {
    fn drop(&mut self) {
        drop(self.guard.take());
        let Some(gate) = self.gate.take() else {
            return;
        };
        let Ok(mut locks) = self.inner.locks.lock() else {
            return;
        };
        // Our local Arc plus the map's Arc are the only holders when no waiter
        // already cloned the gate; removing then cannot strand a fresh waiter.
        let only_map_and_local = Arc::strong_count(&gate) == 2;
        if only_map_and_local
            && locks
                .get(&self.key)
                .is_some_and(|held| Arc::ptr_eq(held, &gate))
        {
            locks.remove(&self.key);
        }
    }
}

/// A converted roster member and, when both JIDs were present, the LID→PN
/// mapping the roster revealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedMember {
    pub member: WhatsAppChatMember,
    pub alias_hint: Option<(Jid, Jid)>,
}

/// Map one bridge-reported member into the API shape, normalising numbers to
/// digits and collecting a LID→PN hint without ever inventing a missing one.
pub fn convert_member(raw: GroupMember) -> Option<ConvertedMember> {
    let primary = Jid::parse(&raw.jid).ok()?;
    let mut aliases = Vec::new();
    push_unique(&mut aliases, primary.clone());
    for alias in &raw.alias_jids {
        if let Ok(jid) = Jid::parse(alias) {
            push_unique(&mut aliases, jid);
        }
    }
    let phone_number = raw
        .phone_number
        .as_deref()
        .and_then(normalize_phone)
        .or_else(|| aliases.iter().find_map(phone_from_jid));
    let pn_jid = phone_number
        .as_ref()
        .and_then(|digits| Jid::parse(&format!("{digits}@s.whatsapp.net")).ok());
    if let Some(pn_jid) = pn_jid.as_ref() {
        push_unique(&mut aliases, pn_jid.clone());
    }
    let lid_jid = aliases
        .iter()
        .find(|jid| jid.as_str().ends_with("@lid"))
        .cloned();
    let alias_hint = lid_jid.zip(pn_jid);
    let display_name = raw
        .display_name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    Some(ConvertedMember {
        member: WhatsAppChatMember {
            jid: primary.to_string(),
            display_name,
            phone_number,
            is_admin: raw.is_admin,
            alias_jids: aliases.into_iter().map(|jid| jid.to_string()).collect(),
        },
        alias_hint,
    })
}

fn push_unique(aliases: &mut Vec<Jid>, jid: Jid) {
    if !aliases.contains(&jid) {
        aliases.push(jid);
    }
}

fn normalize_phone(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

fn phone_from_jid(jid: &Jid) -> Option<String> {
    let (local, server) = jid.as_str().split_once('@')?;
    (server == "s.whatsapp.net"
        && !local.is_empty()
        && local.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| local.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(phone: Option<&str>, aliases: &[&str]) -> GroupMember {
        GroupMember {
            jid: "12345@lid".to_owned(),
            display_name: Some("  Ada  ".to_owned()),
            phone_number: phone.map(str::to_owned),
            is_admin: true,
            alias_jids: aliases.iter().map(|jid| (*jid).to_owned()).collect(),
        }
    }

    #[test]
    fn maps_a_member_and_keeps_the_lid_pn_hint() {
        let converted = convert_member(raw(Some("+1 555 0100"), &["12345@lid"])).expect("member");
        assert_eq!(converted.member.jid, "12345@lid");
        assert_eq!(converted.member.display_name.as_deref(), Some("Ada"));
        assert_eq!(converted.member.phone_number.as_deref(), Some("15550100"));
        assert!(converted.member.is_admin);
        assert!(
            converted
                .member
                .alias_jids
                .contains(&"15550100@s.whatsapp.net".to_owned())
        );
        assert_eq!(
            converted.alias_hint,
            Some((
                Jid::parse("12345@lid").expect("lid"),
                Jid::parse("15550100@s.whatsapp.net").expect("pn")
            ))
        );
    }

    #[test]
    fn a_member_without_a_reported_number_never_gets_one_guessed() {
        let converted = convert_member(raw(None, &["12345@lid"])).expect("member");
        assert_eq!(converted.member.phone_number, None);
        assert_eq!(converted.alias_hint, None);
    }
}
