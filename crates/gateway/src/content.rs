//! What each role may see (#258).
//!
//! Unit IDs are for operators and admins. A listener is sent its own
//! encoding of every event, made from the fields this version knows, with
//! the unit IDs taken out: nothing of the engine's bytes reaches it, so a
//! field a newer engine adds does not either.

use trunker_wire::{Event, Role};

/// Whether `role` receives unit IDs. A role this version does not know
/// counts as a listener.
pub fn sees_unit_ids(role: Role) -> bool {
    match role {
        Role::Operator | Role::Admin => true,
        Role::Listener | Role::Unknown => false,
    }
}

/// `event` as a listener may have it; `None` when nothing is left to say.
pub fn for_listener(event: &Event) -> Option<Event> {
    let mut event = event.clone();
    match &mut event {
        Event::CallStart { source, .. } => *source = None,
        Event::CallUpdate {
            source,
            emergency,
            encrypted,
            ..
        } => {
            *source = None;
            if emergency.is_none() && encrypted.is_none() {
                return None;
            }
        }
        // Named one by one, so that a new event is decided on here before
        // it compiles.
        Event::CallEnd { .. }
        | Event::PatchStarted(_)
        | Event::PatchUpdated(_)
        | Event::PatchEnded(_)
        | Event::ClearTheAirStarted(_)
        | Event::ClearTheAirEnded(_)
        | Event::Talkgroups(_)
        | Event::InvestigateReply(_)
        | Event::Unsupported { .. }
        | Event::SignedIn { .. }
        | Event::AuthFailed { .. }
        | Event::AuthExpired
        | Event::Profile(_)
        | Event::ProfileSaved { .. }
        | Event::ProfileFailed { .. }
        | Event::Users { .. }
        | Event::GatewayStatus(_)
        | Event::GatewayHistory(_)
        | Event::UserProfile { .. }
        | Event::UserProfileSaved { .. }
        | Event::UserFailed { .. } => {}
        Event::Unknown => return None,
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use trunker_wire::CallId;

    use super::*;

    /// A synthetic unit ID, never a real radio's.
    const UNIT: u32 = 7_000_001;

    fn update(source: Option<u32>, emergency: Option<bool>, encrypted: Option<bool>) -> Event {
        Event::CallUpdate {
            call_id: CallId(1),
            source,
            emergency,
            encrypted,
        }
    }

    #[test]
    fn only_operators_and_admins_see_unit_ids() {
        assert!(sees_unit_ids(Role::Admin));
        assert!(sees_unit_ids(Role::Operator));
        assert!(!sees_unit_ids(Role::Listener));
        assert!(!sees_unit_ids(Role::Unknown));
    }

    #[test]
    fn an_update_keeps_its_labels_and_one_with_only_a_unit_is_dropped() {
        assert_eq!(for_listener(&update(Some(UNIT), None, None)), None);
        for (emergency, encrypted) in [(Some(true), None), (None, Some(true))] {
            assert_eq!(
                for_listener(&update(Some(UNIT), emergency, encrypted)),
                Some(update(None, emergency, encrypted))
            );
        }
    }
}
