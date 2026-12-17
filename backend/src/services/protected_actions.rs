//! Recent two-factor proof for high-impact media actions (design.md Q168, issue #65).
//!
//! Deleting a file from disk or moving duplicates to the trash takes an administrator *and* a
//! fresh code from that administrator's authenticator app (or one recovery code):
//!
//! 1. **Challenge.** `beginProtectedAction` names one action and its targets. The server checks
//!    the targets, counts what the action affects and returns an opaque challenge token, bound
//!    to the account and the session that asked.
//! 2. **Proof.** `confirmProtectedAction` takes a code and the affected count typed back (the
//!    explicit bulk confirmation). A right code swaps the challenge for a different, one-time
//!    proof token; a wrong one counts against the challenge and the account's sign-in limiter.
//! 3. **Use.** The protected mutation passes the proof as `verification`. It is accepted only
//!    from the same account and session, for the same action, for each named target once,
//!    before it expires. Target permissions are checked again when the action is applied.
//!
//! Tokens are 32 random bytes, kept only as their SHA-256, process-local and short-lived: a
//! restart forgets them, which asks people to verify again (the safe direction). Nothing here
//! logs a token or a code.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use rand::Rng;
use sha2::{Digest, Sha256};

/// How long a challenge waits for its code.
pub const CHALLENGE_TTL: Duration = Duration::from_secs(5 * 60);
/// How long a proof works once the code was right.
pub const PROOF_TTL: Duration = Duration::from_secs(5 * 60);
/// Wrong codes one challenge allows before it is dropped.
pub const MAX_ATTEMPTS: u32 = 5;
/// The most targets one verification covers.
pub const MAX_TARGETS: usize = 100;
/// Challenges and proofs one session may hold at once; the oldest goes first.
pub const MAX_PER_SESSION: usize = 8;
/// Everyone's challenges and proofs together.
pub const MAX_ENTRIES: usize = 4096;

pub const EXPIRED_MESSAGE: &str = "This verification has expired or was cancelled. Verify again.";
pub const REQUIRED_MESSAGE: &str =
    "This action needs a code from your authenticator app. Verify and try again.";
pub const TWO_FACTOR_REQUIRED_MESSAGE: &str = "Turn on two-factor sign-in in your profile first: this action needs a code from your authenticator app.";
pub const COUNT_MISMATCH_MESSAGE: &str = "Type the number of items this affects to confirm.";
pub const TOO_MANY_MESSAGE: &str = "Choose at most 100 items at a time.";
pub const NO_TARGETS_MESSAGE: &str = "Choose what this applies to.";
pub const CHANGED_MESSAGE: &str = "More items are affected than you confirmed. Verify again.";
pub const BUSY_MESSAGE: &str = "Too many verifications are waiting. Try again in a few minutes.";

/// A high-impact media action that needs recent proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, async_graphql::Enum)]
#[graphql(name = "ProtectedActionKind")]
pub enum ProtectedAction {
    /// `deleteMediaFileFromDisk`: one target per media file. Cannot be undone.
    DeleteMediaFileFromDisk,
    /// `trashDuplicateScanIssue`: one target per duplicate scan issue. Recoverable.
    TrashDuplicate,
    /// `settleDuplicateScanIssues`: one library; every open duplicate in it. Recoverable.
    SettleDuplicates,
    /// `enableLibraryAutoResolveDuplicates`: one library whose scans will then settle its
    /// duplicates unattended. The affected count is the open duplicates the next scan would
    /// settle, typed back as the explicit review. Recoverable.
    EnableAutoResolveDuplicates,
    /// `upgradeServer`: exact verified server release (`<version>@<manifestSha256>`).
    UpgradeServer,
    /// `rollbackServer`: exact installed previous server release (`<version>`).
    RollbackServer,
}

impl ProtectedAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeleteMediaFileFromDisk => "delete_media_file_from_disk",
            Self::TrashDuplicate => "trash_duplicate",
            Self::SettleDuplicates => "settle_duplicates",
            Self::EnableAutoResolveDuplicates => "enable_auto_resolve_duplicates",
            Self::UpgradeServer => "upgrade_server",
            Self::RollbackServer => "rollback_server",
        }
    }

    /// Whether what it does can be undone (the library's `.librarian-trash`, or managed rollback).
    pub fn recoverable(self) -> bool {
        !matches!(self, Self::DeleteMediaFileFromDisk)
    }

    /// Whether it names exactly one target (a library, or one exact release version).
    pub fn single_scope(self) -> bool {
        matches!(
            self,
            Self::SettleDuplicates
                | Self::EnableAutoResolveDuplicates
                | Self::UpgradeServer
                | Self::RollbackServer
        )
    }
}

/// Who may continue a challenge or use a proof: the account and the session that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBinding {
    pub user_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    Challenge { attempts: u32 },
    Proof { remaining: BTreeSet<String> },
}

#[derive(Debug, Clone)]
struct Entry {
    binding: SessionBinding,
    action: ProtectedAction,
    targets: BTreeSet<String>,
    affected: u32,
    stage: Stage,
    created_at: Instant,
    expires_at: Instant,
}

/// A challenge as the code step sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChallengeView {
    pub action: ProtectedAction,
    pub target_count: usize,
    pub affected: u32,
}

/// Why a proof was not accepted. Each maps to one public message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Unknown, expired, cancelled, already used up, or held by another session.
    Expired,
    /// The proof is for another action or doesn't name this target (or named it and was used).
    NotCovered,
    /// More would be affected now than the person confirmed.
    Changed,
}

impl Refusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::Expired | Self::NotCovered => EXPIRED_MESSAGE,
            Self::Changed => CHANGED_MESSAGE,
        }
    }
}

fn token_key(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Normalise requested targets: trimmed, without blanks or repeats, at most [`MAX_TARGETS`].
pub fn normalize_targets(
    action: ProtectedAction,
    targets: &[String],
) -> Result<BTreeSet<String>, &'static str> {
    let set: BTreeSet<String> = targets
        .iter()
        .map(|target| target.trim())
        .filter(|target| !target.is_empty())
        .map(str::to_string)
        .collect();
    if set.is_empty() {
        return Err(NO_TARGETS_MESSAGE);
    }
    if set.len() > MAX_TARGETS || (action.single_scope() && set.len() != 1) {
        return Err(TOO_MANY_MESSAGE);
    }
    Ok(set)
}

/// Challenges and proofs by the SHA-256 of their token.
#[derive(Default)]
pub struct ProtectedActions {
    entries: Mutex<HashMap<String, Entry>>,
}

impl ProtectedActions {
    fn sweep(entries: &mut HashMap<String, Entry>, now: Instant) {
        entries.retain(|_, entry| entry.expires_at > now);
    }

    /// Start a challenge for `targets` (already normalised and checked) and return its token.
    pub fn begin(
        &self,
        binding: &SessionBinding,
        action: ProtectedAction,
        targets: BTreeSet<String>,
        affected: u32,
    ) -> Result<String, &'static str> {
        let now = Instant::now();
        let mut entries = self.entries.lock();
        Self::sweep(&mut entries, now);
        // One session can't fill the table: its oldest entries make room.
        let mut own: Vec<(String, Instant)> = entries
            .iter()
            .filter(|(_, entry)| entry.binding == *binding)
            .map(|(key, entry)| (key.clone(), entry.created_at))
            .collect();
        if own.len() >= MAX_PER_SESSION {
            own.sort_by_key(|(_, created)| *created);
            for (key, _) in own.iter().take(own.len() + 1 - MAX_PER_SESSION) {
                entries.remove(key);
            }
        }
        if entries.len() >= MAX_ENTRIES {
            return Err(BUSY_MESSAGE);
        }
        let token = new_token();
        entries.insert(
            token_key(&token),
            Entry {
                binding: binding.clone(),
                action,
                targets,
                affected,
                stage: Stage::Challenge { attempts: 0 },
                created_at: now,
                expires_at: now + CHALLENGE_TTL,
            },
        );
        Ok(token)
    }

    /// The live challenge behind `token`, if `binding` holds it.
    pub fn challenge(&self, token: &str, binding: &SessionBinding) -> Option<ChallengeView> {
        let now = Instant::now();
        let entries = self.entries.lock();
        let entry = entries.get(&token_key(token))?;
        (entry.expires_at > now
            && entry.binding == *binding
            && matches!(entry.stage, Stage::Challenge { .. }))
        .then_some(ChallengeView {
            action: entry.action,
            target_count: entry.targets.len(),
            affected: entry.affected,
        })
    }

    /// Count a wrong code; the challenge is dropped after [`MAX_ATTEMPTS`]. Returns whether it
    /// still stands.
    pub fn record_failure(&self, token: &str) -> bool {
        let key = token_key(token);
        let mut entries = self.entries.lock();
        let Some(entry) = entries.get_mut(&key) else {
            return false;
        };
        let Stage::Challenge { attempts } = &mut entry.stage else {
            return false;
        };
        *attempts += 1;
        if *attempts >= MAX_ATTEMPTS {
            entries.remove(&key);
            return false;
        }
        true
    }

    /// Swap a challenge whose code was right for a new proof token. The challenge token stops
    /// working, so the same challenge can't be confirmed twice.
    pub fn promote(
        &self,
        token: &str,
        binding: &SessionBinding,
    ) -> Option<(String, ChallengeView)> {
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let key = token_key(token);
        let live = entries.get(&key).is_some_and(|entry| {
            entry.expires_at > now
                && entry.binding == *binding
                && matches!(entry.stage, Stage::Challenge { .. })
        });
        if !live {
            return None;
        }
        let mut entry = entries.remove(&key)?;
        let view = ChallengeView {
            action: entry.action,
            target_count: entry.targets.len(),
            affected: entry.affected,
        };
        entry.stage = Stage::Proof {
            remaining: entry.targets.clone(),
        };
        entry.expires_at = now + PROOF_TTL;
        let proof = new_token();
        entries.insert(token_key(&proof), entry);
        Some((proof, view))
    }

    /// Spend `target` from a proof. Another session's use voids the proof altogether, since its
    /// token has leaked. A target is spent once; the proof is gone when every target is.
    /// `affected_now`, for actions whose one target stands for many, must not exceed what was
    /// confirmed.
    pub fn consume(
        &self,
        proof: &str,
        binding: &SessionBinding,
        action: ProtectedAction,
        target: &str,
        affected_now: Option<u32>,
    ) -> Result<(), Refusal> {
        let now = Instant::now();
        let key = token_key(proof);
        let mut entries = self.entries.lock();
        let Some(entry) = entries.get_mut(&key) else {
            return Err(Refusal::Expired);
        };
        if entry.expires_at <= now {
            entries.remove(&key);
            return Err(Refusal::Expired);
        }
        if entry.binding != *binding {
            entries.remove(&key);
            return Err(Refusal::Expired);
        }
        let Stage::Proof { remaining } = &mut entry.stage else {
            // A challenge token is never a proof.
            return Err(Refusal::Expired);
        };
        if entry.action != action || !remaining.contains(target.trim()) {
            return Err(Refusal::NotCovered);
        }
        if affected_now.is_some_and(|count| count > entry.affected) {
            entries.remove(&key);
            return Err(Refusal::Changed);
        }
        remaining.remove(target.trim());
        if remaining.is_empty() {
            entries.remove(&key);
        }
        Ok(())
    }

    /// Cancel a challenge or proof held by `binding`. Returns whether one was cancelled.
    pub fn cancel(&self, token: &str, binding: &SessionBinding) -> Option<ProtectedAction> {
        let key = token_key(token);
        let mut entries = self.entries.lock();
        let held = entries
            .get(&key)
            .is_some_and(|entry| entry.binding == *binding);
        if !held {
            return None;
        }
        entries.remove(&key).map(|entry| entry.action)
    }

    /// Drop everything one session holds, e.g. when it is found to be signed out.
    pub fn forget_session(&self, binding: &SessionBinding) {
        self.entries
            .lock()
            .retain(|_, entry| entry.binding != *binding);
    }

    #[cfg(test)]
    pub(crate) fn expire_all(&self) {
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        for entry in self.entries.lock().values_mut() {
            entry.expires_at = past;
        }
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(session: &str) -> SessionBinding {
        SessionBinding {
            user_id: "admin".into(),
            session_id: session.into(),
        }
    }

    fn targets(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn proof(store: &ProtectedActions, ids: &[&str]) -> String {
        let token = store
            .begin(
                &binding("s1"),
                ProtectedAction::DeleteMediaFileFromDisk,
                targets(ids),
                ids.len() as u32,
            )
            .unwrap();
        store.promote(&token, &binding("s1")).unwrap().0
    }

    #[test]
    fn targets_are_trimmed_deduplicated_and_bounded() {
        let action = ProtectedAction::DeleteMediaFileFromDisk;
        let set =
            normalize_targets(action, &[" a ".into(), "a".into(), "".into(), "b".into()]).unwrap();
        assert_eq!(set, targets(&["a", "b"]));
        assert_eq!(
            normalize_targets(action, &[" ".into()]),
            Err(NO_TARGETS_MESSAGE)
        );
        let many: Vec<String> = (0..=MAX_TARGETS).map(|n| n.to_string()).collect();
        assert_eq!(normalize_targets(action, &many), Err(TOO_MANY_MESSAGE));
        assert_eq!(
            normalize_targets(ProtectedAction::SettleDuplicates, &["a".into(), "b".into()]),
            Err(TOO_MANY_MESSAGE)
        );
    }

    #[test]
    fn a_proof_spends_each_target_once_then_disappears() {
        let store = ProtectedActions::default();
        let proof = proof(&store, &["a", "b"]);
        let action = ProtectedAction::DeleteMediaFileFromDisk;
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "a", None),
            Ok(())
        );
        // Replay of the same target.
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "a", None),
            Err(Refusal::NotCovered)
        );
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "b", None),
            Ok(())
        );
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "b", None),
            Err(Refusal::Expired)
        );
        assert_eq!(store.entry_count(), 0);
    }

    #[test]
    fn a_proof_is_bound_to_its_action_and_targets() {
        let store = ProtectedActions::default();
        let proof = proof(&store, &["a"]);
        assert_eq!(
            store.consume(
                &proof,
                &binding("s1"),
                ProtectedAction::TrashDuplicate,
                "a",
                None
            ),
            Err(Refusal::NotCovered)
        );
        assert_eq!(
            store.consume(
                &proof,
                &binding("s1"),
                ProtectedAction::DeleteMediaFileFromDisk,
                "other",
                None
            ),
            Err(Refusal::NotCovered)
        );
        // Still usable for what it covers.
        assert_eq!(
            store.consume(
                &proof,
                &binding("s1"),
                ProtectedAction::DeleteMediaFileFromDisk,
                "a",
                None
            ),
            Ok(())
        );
    }

    #[test]
    fn another_session_voids_the_proof() {
        let store = ProtectedActions::default();
        let proof = proof(&store, &["a"]);
        let action = ProtectedAction::DeleteMediaFileFromDisk;
        assert_eq!(
            store.consume(&proof, &binding("s2"), action, "a", None),
            Err(Refusal::Expired)
        );
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "a", None),
            Err(Refusal::Expired)
        );
    }

    #[test]
    fn a_challenge_token_is_not_a_proof_and_promotes_once() {
        let store = ProtectedActions::default();
        let action = ProtectedAction::DeleteMediaFileFromDisk;
        let token = store
            .begin(&binding("s1"), action, targets(&["a"]), 1)
            .unwrap();
        assert_eq!(
            store.consume(&token, &binding("s1"), action, "a", None),
            Err(Refusal::Expired)
        );
        assert!(store.promote(&token, &binding("s2")).is_none());
        let (proof, view) = store.promote(&token, &binding("s1")).unwrap();
        assert_eq!(view.affected, 1);
        assert_ne!(proof, token);
        assert!(store.promote(&token, &binding("s1")).is_none());
        assert!(store.challenge(&token, &binding("s1")).is_none());
    }

    #[test]
    fn wrong_codes_drop_the_challenge_after_the_limit() {
        let store = ProtectedActions::default();
        let token = store
            .begin(
                &binding("s1"),
                ProtectedAction::TrashDuplicate,
                targets(&["a"]),
                1,
            )
            .unwrap();
        for _ in 1..MAX_ATTEMPTS {
            assert!(store.record_failure(&token));
        }
        assert!(!store.record_failure(&token));
        assert!(store.challenge(&token, &binding("s1")).is_none());
    }

    #[test]
    fn expiry_and_cancellation_end_challenges_and_proofs() {
        let store = ProtectedActions::default();
        let action = ProtectedAction::DeleteMediaFileFromDisk;
        let token = store
            .begin(&binding("s1"), action, targets(&["a"]), 1)
            .unwrap();
        store.expire_all();
        assert!(store.challenge(&token, &binding("s1")).is_none());
        assert!(store.promote(&token, &binding("s1")).is_none());

        let proof = proof(&store, &["a"]);
        store.expire_all();
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "a", None),
            Err(Refusal::Expired)
        );

        let proof = self::proof(&store, &["a"]);
        assert_eq!(store.cancel(&proof, &binding("s2")), None);
        assert_eq!(store.cancel(&proof, &binding("s1")), Some(action));
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "a", None),
            Err(Refusal::Expired)
        );
    }

    #[test]
    fn a_settlement_refuses_more_than_was_confirmed() {
        let store = ProtectedActions::default();
        let action = ProtectedAction::SettleDuplicates;
        let token = store
            .begin(&binding("s1"), action, targets(&["lib"]), 3)
            .unwrap();
        let (proof, _) = store.promote(&token, &binding("s1")).unwrap();
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "lib", Some(4)),
            Err(Refusal::Changed)
        );
        let token = store
            .begin(&binding("s1"), action, targets(&["lib"]), 3)
            .unwrap();
        let (proof, _) = store.promote(&token, &binding("s1")).unwrap();
        assert_eq!(
            store.consume(&proof, &binding("s1"), action, "lib", Some(2)),
            Ok(())
        );
    }

    #[test]
    fn one_session_cannot_hold_more_than_its_share() {
        let store = ProtectedActions::default();
        let action = ProtectedAction::TrashDuplicate;
        let first = store
            .begin(&binding("s1"), action, targets(&["a"]), 1)
            .unwrap();
        for _ in 0..MAX_PER_SESSION {
            store
                .begin(&binding("s1"), action, targets(&["a"]), 1)
                .unwrap();
        }
        assert_eq!(store.entry_count(), MAX_PER_SESSION);
        assert!(store.challenge(&first, &binding("s1")).is_none());
        store.forget_session(&binding("s1"));
        assert_eq!(store.entry_count(), 0);
    }
}
