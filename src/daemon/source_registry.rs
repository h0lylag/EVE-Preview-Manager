//! Live source windows and what each was admitted as
//!
//! The registry is the single owner of which windows are tracked, their discovery order,
//! the admission invariants, and each EVE client's session history. A registered window
//! keeps its kind, and a custom source its alias, until it is removed. Only an EVE
//! client's session changes, and it records the last accepted title observation even if
//! the preview fails to follow. Cycling, focus, visibility, minimization, and previews
//! read it; none of them own it.

use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::Hash;
use tracing::{debug, info, warn};
use x11rb::protocol::xproto::Window;

use crate::common::types::{SourceIdentity, SourceKind};

/// An EVE client's session, as last observed from its window title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EveSession {
    LoggedIn(String),
    /// On the login screen; `last` is the character it was last logged in as, if any.
    LoggedOut {
        last: Option<String>,
    },
}

impl EveSession {
    fn new(character: String) -> Self {
        if character.is_empty() {
            Self::LoggedOut { last: None }
        } else {
            Self::LoggedIn(character)
        }
    }

    /// Apply an accepted title observation: a character logs in or swaps; the login
    /// screen logs out and keeps the previous character as history. Returns whether the
    /// session changed.
    fn observe(&mut self, character: String) -> bool {
        if !character.is_empty() {
            if self.live() == Some(character.as_str()) {
                return false;
            }
            *self = Self::LoggedIn(character);
        } else if let Self::LoggedIn(previous) = self {
            *self = Self::LoggedOut {
                last: Some(std::mem::take(previous)),
            };
        } else {
            return false;
        }
        true
    }

    fn live(&self) -> Option<&str> {
        match self {
            Self::LoggedIn(character) => Some(character),
            Self::LoggedOut { .. } => None,
        }
    }

    /// The live character, or the last one while logged out.
    fn remembered(&self) -> Option<&str> {
        match self {
            Self::LoggedIn(character) => Some(character),
            Self::LoggedOut { last } => last.as_deref(),
        }
    }
}

/// What a registered window was admitted as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedSource {
    Eve(EveSession),
    /// A configured custom source, named by its rule alias (which may be empty).
    Custom {
        alias: String,
    },
}

impl TrackedSource {
    /// An EVE client, logged out with no history when `character` is empty.
    pub fn eve(character: impl Into<String>) -> Self {
        Self::Eve(EveSession::new(character.into()))
    }

    pub fn custom(alias: impl Into<String>) -> Self {
        Self::Custom {
            alias: alias.into(),
        }
    }

    pub fn kind(&self) -> SourceKind {
        match self {
            Self::Eve(_) => SourceKind::Eve,
            Self::Custom { .. } => SourceKind::Custom,
        }
    }

    /// The identity the window shows right now; None for a logged-out EVE client.
    pub fn live_identity(&self) -> Option<SourceIdentity> {
        match self {
            Self::Eve(session) => session.live().map(SourceIdentity::eve),
            Self::Custom { alias } => Some(SourceIdentity::custom(alias.clone())),
        }
    }

    /// Whether the window currently shows `identity`, compared without allocating.
    fn shows(&self, identity: &SourceIdentity) -> bool {
        match self {
            Self::Eve(session) => {
                identity.kind.is_eve() && session.live() == Some(identity.name.as_str())
            }
            Self::Custom { alias } => identity.kind.is_custom() && *alias == identity.name,
        }
    }
}

/// The name that log messages use.
impl std::fmt::Display for TrackedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Eve(EveSession::LoggedIn(name)) | Self::Custom { alias: name } => {
                f.write_str(name)
            }
            Self::Eve(EveSession::LoggedOut { last: Some(name) }) => {
                write!(f, "{name} (logged out)")
            }
            Self::Eve(EveSession::LoggedOut { last: None }) => f.write_str("a login screen"),
        }
    }
}

#[cfg(test)]
impl TrackedSource {
    /// A logged-out EVE client that was last logged in as `character`.
    pub fn logged_out_after(character: impl Into<String>) -> Self {
        Self::Eve(EveSession::LoggedOut {
            last: Some(character.into()),
        })
    }
}

#[cfg(test)]
impl From<SourceIdentity> for TrackedSource {
    fn from(identity: SourceIdentity) -> Self {
        match identity.kind {
            SourceKind::Eve => Self::eve(identity.name),
            SourceKind::Custom => Self::custom(identity.name),
        }
    }
}

/// How a preview backend names a source window: an X11 window id, or a KWin window id.
pub trait SourceKey: Copy + Eq + Hash + Debug {}

impl<T: Copy + Eq + Hash + Debug> SourceKey for T {}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
pub struct SourceRegistry<K = Window> {
    sources: HashMap<K, TrackedSource>,
    /// Registered windows in first-detected order, for unidentified logged-out cycling.
    order: Vec<K>,
}

#[cfg(test)]
impl<K: SourceKey> PartialEq for SourceRegistry<K> {
    fn eq(&self, other: &Self) -> bool {
        self.sources == other.sources && self.order == other.order
    }
}

impl<K> Default for SourceRegistry<K> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            order: Vec::new(),
        }
    }
}

impl<K: SourceKey> SourceRegistry<K> {
    /// Admit a source window, or apply a title observation to an admitted EVE client.
    ///
    /// Admission is final: a registered window keeps its kind, and a custom source its
    /// alias, until it is removed. Any other change is rejected without mutation and
    /// returns false, so the caller must not act on it. For an admitted EVE client only
    /// the observed live character matters; its history is kept.
    pub fn register(&mut self, window: K, source: TrackedSource) -> bool {
        match (self.sources.get_mut(&window), source) {
            (None, source) => {
                match source.kind() {
                    SourceKind::Eve => info!(?window, "Found EVE client: {source}"),
                    SourceKind::Custom => info!(?window, "Found custom source: {source}"),
                }
                self.order.push(window);
                self.sources.insert(window, source);
            }
            (Some(TrackedSource::Eve(session)), TrackedSource::Eve(observed)) => {
                let character = match observed {
                    EveSession::LoggedIn(character) => character,
                    EveSession::LoggedOut { .. } => String::new(),
                };
                observe_session(window, session, character);
            }
            (Some(TrackedSource::Custom { alias }), TrackedSource::Custom { alias: new })
                if *alias == new => {}
            (Some(existing), rejected) => {
                warn!(existing = ?existing, rejected = ?rejected, window = ?window, "Ignoring identity change for admitted source");
                return false;
            }
        }
        true
    }

    /// Apply an accepted title observation to an admitted EVE client (login, swap, or
    /// logout). Never admits a window and never applies to custom sources.
    pub fn update_character(&mut self, window: K, new_name: String) {
        match self.sources.get_mut(&window) {
            Some(TrackedSource::Eve(session)) => observe_session(window, session, new_name),
            _ => debug!(
                window = ?window,
                "Ignoring character update for a window not admitted as EVE"
            ),
        }
    }

    /// Give a logged-out client without history the character that the previous daemon saw in it.
    pub fn recall(&mut self, window: K, character: &str) {
        if let Some(TrackedSource::Eve(EveSession::LoggedOut { last: last @ None })) =
            self.sources.get_mut(&window)
            && !character.is_empty()
        {
            info!(?window, "The login screen last showed {character}");
            *last = Some(character.to_string());
        }
    }

    /// Every EVE client's live or last character.
    pub fn remembered_characters(&self) -> HashMap<K, String> {
        self.sources
            .keys()
            .filter_map(|&window| Some((window, self.remembered_character(window)?.to_string())))
            .collect()
    }

    /// Forget a destroyed source and its history, returning what it was admitted as.
    pub fn remove(&mut self, window: K) -> Option<TrackedSource> {
        let removed = self.sources.remove(&window)?;
        info!(?window, "Closed: {removed}");
        self.order.retain(|tracked| *tracked != window);
        Some(removed)
    }

    pub fn contains(&self, window: K) -> bool {
        self.sources.contains_key(&window)
    }

    pub fn get(&self, window: K) -> Option<&TrackedSource> {
        self.sources.get(&window)
    }

    /// Kind fixed at admission, or None for an unregistered window.
    #[cfg(test)]
    pub fn kind(&self, window: K) -> Option<SourceKind> {
        self.get(window).map(TrackedSource::kind)
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn windows(&self) -> impl Iterator<Item = K> + '_ {
        self.sources.keys().copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (K, &TrackedSource)> {
        self.sources
            .iter()
            .map(|(&window, source)| (window, source))
    }

    /// Count EVE windows independently of rendering, groups, skip state, or live names.
    pub fn eve_client_count(&self) -> usize {
        self.sources
            .values()
            .filter(|source| source.kind().is_eve())
            .count()
    }

    /// The identity the window shows right now; None for a logged-out EVE client.
    pub fn live_identity(&self, window: K) -> Option<SourceIdentity> {
        self.get(window)?.live_identity()
    }

    /// Live identity first; a logged-out EVE client falls back to its last character.
    pub fn effective_identity(&self, window: K) -> Option<SourceIdentity> {
        match self.get(window)? {
            TrackedSource::Eve(session) => session.remembered().map(SourceIdentity::eve),
            source => source.live_identity(),
        }
    }

    /// An EVE client's live character, or its last one while logged out.
    pub fn remembered_character(&self, window: K) -> Option<&str> {
        match self.get(window)? {
            TrackedSource::Eve(session) => session.remembered(),
            TrackedSource::Custom { .. } => None,
        }
    }

    /// A window currently showing `identity`. Duplicate identities resolve arbitrarily.
    pub fn window_for_identity(&self, identity: &SourceIdentity) -> Option<K> {
        self.iter()
            .find_map(|(window, source)| source.shows(identity).then_some(window))
    }

    /// A logged-out EVE client last logged in as `identity`.
    pub fn logged_out_window_for(&self, identity: &SourceIdentity) -> Option<K> {
        if !identity.kind.is_eve() || identity.name.is_empty() {
            return None;
        }

        self.iter().find_map(|(window, source)| {
            matches!(source, TrackedSource::Eve(EveSession::LoggedOut { last: Some(last) })
                if *last == identity.name)
            .then_some(window)
        })
    }

    /// Logged-out EVE clients that were never identified, in discovery order.
    pub fn unidentified_logged_out(&self) -> Vec<K> {
        self.order
            .iter()
            .copied()
            .filter(|window| {
                matches!(
                    self.get(*window),
                    Some(TrackedSource::Eve(EveSession::LoggedOut { last: None }))
                )
            })
            .collect()
    }
}

/// Apply a title observation to an admitted EVE client. Changes are logged at info level,
/// so default logs show which character each window was last tied to.
fn observe_session<K: SourceKey>(window: K, session: &mut EveSession, character: String) {
    let before = session.live().map(str::to_string);
    if session.observe(character) {
        match (before, session.live()) {
            (Some(before), Some(now)) => info!(?window, "{before} changed to {now}"),
            (Some(before), None) => info!(?window, "{before} logged out"),
            (None, now) => info!(?window, "{} logged in", now.unwrap_or_default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observations_report_only_session_changes() {
        let mut session = EveSession::new(String::new());
        // The login screen and repeated titles leave the session as it is.
        assert!(!session.observe(String::new()));
        assert!(session.observe("Alice".into()));
        assert!(!session.observe("Alice".into()));
        // A swap and a logout each change it once.
        assert!(session.observe("Bob".into()));
        assert!(session.observe(String::new()));
        assert!(!session.observe(String::new()));
        assert_eq!(
            session,
            EveSession::LoggedOut {
                last: Some("Bob".into())
            }
        );
    }

    #[test]
    fn log_names_tell_logged_out_clients_apart() {
        for (source, name) in [
            (TrackedSource::eve("Alice"), "Alice"),
            (
                TrackedSource::logged_out_after("Alice"),
                "Alice (logged out)",
            ),
            (TrackedSource::eve(""), "a login screen"),
            (TrackedSource::custom("Browser"), "Browser"),
        ] {
            assert_eq!(source.to_string(), name);
        }
    }

    #[test]
    fn only_logged_out_clients_without_history_recall_a_character() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve(""));
        sources.register(2, TrackedSource::eve("Bob"));
        sources.register(3, TrackedSource::custom("Browser"));
        sources.register(4, TrackedSource::logged_out_after("Carol"));
        for window in 1..=5 {
            sources.recall(window, "Alice");
        }
        let expected = [(1, "Alice"), (2, "Bob"), (4, "Carol")];
        let expected = expected.map(|(window, name)| (window, name.to_string()));
        assert_eq!(sources.remembered_characters(), expected.into());
        assert!(!sources.contains(5));
        assert_eq!(
            sources.get(1),
            Some(&TrackedSource::logged_out_after("Alice"))
        );
    }

    #[test]
    fn identity_queries_prefer_live_names_and_require_registration() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::custom("Alice"));
        sources.register(2, TrackedSource::logged_out_after("Alice"));
        sources.register(4, TrackedSource::eve(""));
        let custom = Some(SourceIdentity::custom("Alice"));
        assert_eq!(sources.live_identity(1), custom);
        assert_eq!(sources.effective_identity(1), custom);
        assert_eq!(sources.remembered_character(1), None);
        assert_eq!(sources.live_identity(2), None);
        assert_eq!(
            sources.effective_identity(2),
            Some(SourceIdentity::eve("Alice"))
        );
        assert_eq!(sources.remembered_character(2), Some("Alice"));
        for window in [3, 4] {
            assert_eq!(sources.effective_identity(window), None);
            assert_eq!(sources.remembered_character(window), None);
        }
        sources.register(2, TrackedSource::eve("Bob"));
        assert_eq!(sources.live_identity(2), Some(SourceIdentity::eve("Bob")));
        assert_eq!(
            sources.effective_identity(2),
            Some(SourceIdentity::eve("Bob"))
        );
    }

    #[test]
    fn eve_sessions_keep_history_across_logout_until_removal() {
        let mut sources = SourceRegistry::default();
        sources.register(1, TrackedSource::eve("Alice"));
        assert_eq!(sources.remembered_character(1), Some("Alice"));

        // Logging out keeps the character; repeated logouts and re-detection keep it too.
        sources.update_character(1, String::new());
        sources.update_character(1, String::new());
        sources.register(1, TrackedSource::eve(""));
        assert_eq!(
            sources.get(1),
            Some(&TrackedSource::logged_out_after("Alice"))
        );

        // Login, swap, and a later logout remember the newest character.
        sources.update_character(1, "Bob".into());
        assert_eq!(sources.get(1), Some(&TrackedSource::eve("Bob")));
        sources.register(1, TrackedSource::eve("Carol"));
        sources.update_character(1, String::new());
        assert_eq!(
            sources.get(1),
            Some(&TrackedSource::logged_out_after("Carol"))
        );

        // Custom and unregistered windows never gain history.
        sources.register(2, TrackedSource::custom("YouTube"));
        sources.update_character(2, "Impostor".into());
        sources.update_character(3, "Ghost".into());
        assert_eq!(sources.remembered_character(2), None);
        assert_eq!(sources.get(3), None);

        // Removal drops history, so a reused window ID starts fresh.
        assert_eq!(
            sources.remove(1),
            Some(TrackedSource::logged_out_after("Carol"))
        );
        sources.register(1, TrackedSource::eve(""));
        assert_eq!(sources.remembered_character(1), None);
        assert_eq!(sources.unidentified_logged_out(), vec![1]);
    }

    #[test]
    fn eve_count_tracks_windows_independently_of_names() {
        let mut sources = SourceRegistry::default();
        assert_eq!(sources.eve_client_count(), 0);
        sources.register(10, TrackedSource::eve("Alice"));
        sources.register(10, TrackedSource::eve("Alice"));
        assert_eq!(sources.eve_client_count(), 1);
        sources.register(20, TrackedSource::eve(""));
        sources.register(30, TrackedSource::custom("Alice"));
        sources.register(40, TrackedSource::custom(""));
        assert_eq!(sources.eve_client_count(), 2);
        sources.update_character(10, "Bob".into());
        sources.update_character(10, String::new());
        assert_eq!(sources.eve_client_count(), 2);
        assert_eq!(sources.remove(20), Some(TrackedSource::eve("")));
        assert_eq!(sources.remove(20), None);
        assert_eq!(sources.remove(999), None);
        assert_eq!(sources.eve_client_count(), 1);
        sources.remove(10);
        assert_eq!(sources.eve_client_count(), 0);
        assert_eq!(sources.windows().count(), 2);
    }

    #[test]
    fn admission_fixes_kind_and_custom_alias() {
        let mut sources = SourceRegistry::default();
        assert!(sources.register(1, TrackedSource::custom("YouTube")));
        assert!(sources.register(2, TrackedSource::eve("")));
        assert!(sources.register(3, TrackedSource::eve("Pilot")));
        let order = sources.order.clone();

        // Custom sources can change neither kind nor alias, directly or via character updates.
        assert!(!sources.register(1, TrackedSource::eve("Impostor")));
        assert!(!sources.register(1, TrackedSource::eve("")));
        assert!(!sources.register(1, TrackedSource::custom("Discord")));
        assert!(sources.register(1, TrackedSource::custom("YouTube")));
        sources.update_character(1, "Impostor".into());
        sources.update_character(1, String::new());
        // EVE clients, logged in or out, never become custom sources.
        assert!(!sources.register(2, TrackedSource::custom("YouTube")));
        assert!(!sources.register(3, TrackedSource::custom("Pilot")));
        assert_eq!(sources.kind(1), Some(SourceKind::Custom));
        assert_eq!(sources.kind(2), Some(SourceKind::Eve));
        assert_eq!(sources.kind(3), Some(SourceKind::Eve));
        assert_eq!(sources.get(1), Some(&TrackedSource::custom("YouTube")));
        assert_eq!(sources.get(2), Some(&TrackedSource::eve("")));
        assert_eq!(sources.eve_client_count(), 2);

        // Login, swap and logout remain EVE session transitions.
        sources.update_character(2, "Alice".into());
        assert!(sources.register(3, TrackedSource::eve("Bob")));
        sources.update_character(3, String::new());
        assert_eq!(sources.get(2), Some(&TrackedSource::eve("Alice")));
        assert_eq!(
            sources.get(3),
            Some(&TrackedSource::logged_out_after("Bob"))
        );
        assert_eq!(sources.order, order);

        // Character updates never admit a window; removal ends the admission.
        sources.update_character(4, "Ghost".into());
        assert_eq!(sources.kind(4), None);
        assert_eq!(sources.eve_client_count(), 2);
        assert_eq!(sources.order, order);
        sources.remove(1);
        sources.register(1, TrackedSource::eve("Reused"));
        assert_eq!(sources.kind(1), Some(SourceKind::Eve));
    }

    #[test]
    fn logged_out_lookups_use_history_and_discovery_order() {
        let mut sources = SourceRegistry::default();
        sources.register(30, TrackedSource::eve(""));
        sources.register(10, TrackedSource::logged_out_after("Alice"));
        sources.register(20, TrackedSource::eve(""));
        sources.register(40, TrackedSource::eve("Live"));
        sources.register(50, TrackedSource::custom("Alice"));

        assert_eq!(sources.unidentified_logged_out(), vec![30, 20]);
        let alice = SourceIdentity::eve("Alice");
        assert_eq!(sources.logged_out_window_for(&alice), Some(10));
        assert_eq!(
            sources.logged_out_window_for(&SourceIdentity::custom("Alice")),
            None
        );
        // A live client is not a logged-out candidate for its own character.
        assert_eq!(
            sources.logged_out_window_for(&SourceIdentity::eve("Live")),
            None
        );
        assert_eq!(sources.window_for_identity(&alice), None);
        assert_eq!(
            sources.window_for_identity(&SourceIdentity::custom("Alice")),
            Some(50)
        );
        assert_eq!(
            sources.window_for_identity(&SourceIdentity::eve("Live")),
            Some(40)
        );

        sources.remove(30);
        assert_eq!(sources.unidentified_logged_out(), vec![20]);
    }
}
