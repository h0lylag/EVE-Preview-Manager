//! Hotkey cycle state management
//!
//! Navigates the sources in a `SourceRegistry` for hotkey-based cycling. Normal cycling
//! follows configured cycle groups. Optional logged-out modes can include remembered
//! logged-out clients or unidentified login-screen clients.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tracing::{debug, warn};
use x11rb::protocol::xproto::Window;

use super::source_registry::{SourceKey, SourceRegistry};
use crate::common::types::SourceIdentity;
use crate::config::profile::{CycleSlot, LoggedOutUnidentifiedCycleMode, Profile};
use crate::input::listener::CycleDirection;

/// State for a single cycle group
#[derive(Debug, Clone)]
struct GroupState {
    order: Vec<SourceIdentity>,
    current_index: usize,
}

impl CycleDirection {
    /// The index after `index` in this direction, of `len` that form a circle.
    fn step(self, index: usize, len: usize) -> usize {
        match self {
            Self::Forward => (index + 1) % len,
            Self::Backward => (index + len - 1) % len,
        }
    }

    /// The index from which a step leads to the first of `len` entries in this direction.
    fn before_first(self, len: usize) -> usize {
        match self {
            Self::Forward => len - 1,
            Self::Backward => 0,
        }
    }
}

/// The window to switch to, and the source it is if that is known.
pub type CycleActivation<K = Window> = (K, Option<SourceIdentity>);

/// The profile's choices about cycling.
#[derive(Debug, Clone, Copy)]
struct CycleOptions {
    /// Logged-out clients take part as their last character.
    include_logged_out: bool,
    /// The clients that never had a character come after the entries of each group.
    append_unidentified: bool,
    /// A group starts at its first entry again after another group was used.
    restart_groups: bool,
}

impl CycleOptions {
    /// The source that `window` takes part as.
    fn identity_of<K: SourceKey>(
        self,
        sources: &SourceRegistry<K>,
        window: K,
    ) -> Option<SourceIdentity> {
        if self.include_logged_out {
            sources.effective_identity(window)
        } else {
            sources.live_identity(window)
        }
    }

    /// The window that takes part as `identity`.
    fn window_of<K: SourceKey>(
        self,
        sources: &SourceRegistry<K>,
        identity: &SourceIdentity,
    ) -> Option<K> {
        let logged_out = || sources.logged_out_window_for(identity);
        sources
            .window_for_identity(identity)
            .or_else(|| self.include_logged_out.then(logged_out).flatten())
    }
}

/// Cycle positions, cursor, and skip state over the registered sources.
pub struct CycleState<K = Window> {
    options: CycleOptions,

    /// Active cycle groups: group_name -> GroupState
    groups: HashMap<String, GroupState>,

    /// Latest requested source while activation is pending, otherwise observed focus.
    /// Used to resolve starting position for cycling, especially for detached sources.
    current_window: Option<K>,

    /// Sources temporarily skipped from cycling.
    skipped_sources: HashSet<SourceIdentity>,

    /// The name of the cycle group that was last active (used for reset logic)
    last_active_group: Option<String>,
}

impl<K: SourceKey> CycleState<K> {
    /// Fails if the names of the profile's cycle groups do not tell them apart.
    pub fn new(profile: &Profile) -> Result<Self> {
        profile
            .validate_cycle_group_names()
            .map_err(anyhow::Error::msg)?;
        let groups = profile.cycle_groups.iter().map(|group| {
            let order = group.cycle_list.iter().map(|slot| match slot {
                CycleSlot::Eve(name) => SourceIdentity::eve(name.clone()),
                CycleSlot::Source(name) => SourceIdentity::custom(name.clone()),
            });
            let state = GroupState {
                order: order.collect(),
                current_index: 0,
            };
            (group.name.clone(), state)
        });

        Ok(Self {
            options: CycleOptions {
                include_logged_out: profile.hotkey_logged_out_cycle,
                append_unidentified: profile.hotkey_logged_out_unidentified_cycle_mode
                    == LoggedOutUnidentifiedCycleMode::AppendToGroups,
                restart_groups: profile.hotkey_cycle_reset_index,
            },
            groups: groups.collect(),
            current_window: None,
            skipped_sources: HashSet::new(),
            last_active_group: None,
        })
    }

    /// Keep cycle positions valid after `window` left the registry.
    /// Call only when the registry actually removed it.
    pub(super) fn source_removed(&mut self, window: K) {
        // If a tracked window disappeared, keep group indices in range.
        self.clamp_indices();

        // Clear current_window if it matches
        if self.current_window == Some(window) {
            self.current_window = None;
        }
    }

    /// Toggle skip status for a source.
    /// Returns new skipped state (true = skipped, false = active)
    pub fn toggle_skip(&mut self, identity: &SourceIdentity) -> bool {
        if self.skipped_sources.contains(identity) {
            debug!(identity = ?identity, "Unskipping source");
            self.skipped_sources.remove(identity);
            false
        } else {
            debug!(identity = ?identity, "Skipping source");
            self.skipped_sources.insert(identity.clone());
            true
        }
    }

    pub fn skipped(&self) -> &HashSet<SourceIdentity> {
        &self.skipped_sources
    }

    /// Keep skipping what the previous daemon skipped.
    pub fn restore_skipped(&mut self, skipped: HashSet<SourceIdentity>) {
        self.skipped_sources = skipped;
    }

    /// Check if a source is currently skipped.
    pub fn is_skipped(&self, identity: Option<&SourceIdentity>) -> bool {
        identity.is_some_and(|identity| self.skipped_sources.contains(identity))
    }

    /// Move to the next entry of a group that is running and not skipped.
    pub fn cycle_group(
        &mut self,
        sources: &SourceRegistry<K>,
        group_name: &str,
        direction: CycleDirection,
    ) -> Option<CycleActivation<K>> {
        let Some(group) = self.groups.get_mut(group_name) else {
            warn!("Nothing to switch to: there is no cycle group {group_name}");
            return None;
        };
        let appended = if self.options.append_unidentified {
            sources.unidentified_logged_out()
        } else {
            Vec::new()
        };
        let len = group.order.len() + appended.len();
        if len == 0 {
            warn!("Nothing to switch to: the cycle group {group_name} is empty");
            return None;
        }
        if sources.is_empty() && !self.options.include_logged_out {
            warn!("Nothing to switch to: no client or custom source is open");
            return None;
        }

        // The focus handler only knows the group's own entries, so find an appended client here.
        if let Some(position) = appended
            .iter()
            .position(|window| Some(*window) == self.current_window)
        {
            group.current_index = group.order.len() + position;
        } else if group.current_index >= len {
            group.current_index = 0;
        }
        let group_changed = self.last_active_group.as_deref() != Some(group_name);
        if group_changed && self.options.restart_groups {
            debug!(group = group_name, "Starting the cycle group again");
            group.current_index = direction.before_first(len);
        }
        self.last_active_group = Some(group_name.to_string());

        for _ in 0..len {
            let index = direction.step(group.current_index, len);
            group.current_index = index;
            let Some(identity) = group.order.get(index) else {
                let window = appended[index - group.order.len()];
                debug!(
                    group = group_name,
                    ?window,
                    index,
                    ?direction,
                    "Cycling to unidentified logged-out client"
                );
                return Some((window, None));
            };
            if self.skipped_sources.contains(identity) {
                debug!(
                    group = group_name,
                    ?identity,
                    "Passing over a skipped source"
                );
                continue;
            }
            if let Some(window) = self.options.window_of(sources, identity) {
                debug!(
                    group = group_name,
                    ?identity,
                    ?window,
                    index,
                    ?direction,
                    "Cycling to source"
                );
                return Some((window, Some(identity.clone())));
            }
            debug!(
                group = group_name,
                ?identity,
                "Passing over a source that is not available"
            );
        }
        warn!(
            "Nothing to switch to: everything in the cycle group {group_name} is closed, logged out or skipped"
        );
        None
    }

    /// Move to the next client that never had a character.
    pub fn cycle_unidentified(
        &self,
        sources: &SourceRegistry<K>,
        direction: CycleDirection,
    ) -> Option<CycleActivation<K>> {
        let candidates = sources.unidentified_logged_out();
        if candidates.is_empty() {
            warn!("Nothing to switch to: every login screen belongs to a known character");
            return None;
        }
        let start = candidates
            .iter()
            .position(|window| Some(*window) == self.current_window)
            .unwrap_or_else(|| direction.before_first(candidates.len()));
        let window = candidates[direction.step(start, candidates.len())];
        debug!(
            ?window,
            ?direction,
            "Cycling to unidentified logged-out client"
        );
        Some((window, None))
    }

    /// The window of `identity` if it is running. Every group with it goes on from there.
    fn activate_identity(
        &mut self,
        sources: &SourceRegistry<K>,
        identity: &SourceIdentity,
    ) -> Option<CycleActivation<K>> {
        let window = self.options.window_of(sources, identity)?;
        self.set_current_group_index(identity);
        Some((window, Some(identity.clone())))
    }

    /// Make every group with `identity` go on from there, and tell whether there is one.
    fn set_current_group_index(&mut self, identity: &SourceIdentity) -> bool {
        let mut found = false;
        for group in self.groups.values_mut() {
            if let Some(index) = group.order.iter().position(|entry| entry == identity) {
                group.current_index = index;
                found = true;
            }
        }
        found
    }

    /// Set current cycle position by exact window ID, with an optional typed identity for
    /// logged-out EVE windows whose live thumbnail name is empty.
    pub fn set_current_by_window_with_identity(
        &mut self,
        sources: &SourceRegistry<K>,
        window: K,
        identity: Option<&SourceIdentity>,
    ) -> bool {
        self.current_window = Some(window);

        if let Some(source) = sources.get(window) {
            if let Some(active_identity) = source.live_identity() {
                self.set_current_group_index(&active_identity);
            } else if let Some(identity) = identity {
                self.set_current_group_index(identity);
            }
            return true;
        }

        identity
            .map(|identity| self.set_current_group_index(identity))
            .unwrap_or(false)
    }

    /// Clamp index to valid range in all groups after removing sources.
    fn clamp_indices(&mut self) {
        for group in self.groups.values_mut() {
            if !group.order.is_empty() && group.current_index >= group.order.len() {
                group.current_index = 0;
            }
        }
    }

    /// Move to the next of the sources that share a shortcut. They take turns in the order of the
    /// Default group; the ones that are not in it follow by name. Skipped ones are left out, but a
    /// shortcut that belongs to a single source always goes to it.
    pub fn activate_next_of(
        &mut self,
        sources: &SourceRegistry<K>,
        sharing: &[SourceIdentity],
    ) -> Option<CycleActivation<K>> {
        let default_group = self.groups.get("Default");
        let default_position = |identity: &SourceIdentity| {
            let order = &default_group?.order;
            order.iter().position(|entry| entry == identity)
        };
        let mut candidates: Vec<&SourceIdentity> = sharing.iter().collect();
        candidates.sort_by_key(|identity| {
            (
                default_position(identity).unwrap_or(usize::MAX),
                &identity.name,
                identity.kind as u8,
            )
        });

        // Go on from the current window, or else from the Default group's position.
        let position = |identity: &SourceIdentity| {
            candidates
                .iter()
                .position(|candidate| *candidate == identity)
        };
        let start = self
            .current_window
            .and_then(|window| self.options.identity_of(sources, window))
            .and_then(|identity| position(&identity))
            .or_else(|| {
                default_group.and_then(|group| position(group.order.get(group.current_index)?))
            })
            .unwrap_or(candidates.len().saturating_sub(1));

        for step in 1..=candidates.len() {
            let identity = candidates[(start + step) % candidates.len()];
            if candidates.len() > 1 && self.skipped_sources.contains(identity) {
                debug!(?identity, "Passing over a skipped source");
                continue;
            }
            if let Some(activation) = self.activate_identity(sources, identity) {
                debug!(?activation, "Activating source via its own shortcut");
                return Some(activation);
            }
        }
        let names: Vec<_> = sharing.iter().map(|source| source.name.as_str()).collect();
        let names = names.join(", ");
        let verb = if sharing.len() == 1 { "is" } else { "are" };
        warn!("Nothing to switch to: {names} {verb} closed, logged out or skipped");
        None
    }

    /// Forget the focus/cycle cursor without losing per-group cycle positions.
    pub(super) fn clear_current_window(&mut self) {
        self.current_window = None;
    }

    /// Get the requested or observed source cursor (if known)
    pub fn get_current_window(&self) -> Option<K> {
        self.current_window
    }
}

#[cfg(test)]
mod tests {
    use super::CycleDirection::{Backward, Forward};
    use super::*;
    use crate::config::profile::CycleGroup;
    use crate::daemon::source_registry::TrackedSource;

    fn test_group(name: &str, characters: &[&str]) -> crate::config::profile::CycleGroup {
        CycleGroup {
            name: name.to_string(),
            cycle_list: characters
                .iter()
                .map(|character| CycleSlot::Eve((*character).to_string()))
                .collect(),
            hotkey_forward: None,
            hotkey_backward: None,
        }
    }

    fn cycle_state(cycle_groups: Vec<CycleGroup>) -> CycleState {
        CycleState::new(&Profile {
            cycle_groups,
            ..Profile::default()
        })
        .unwrap()
    }

    fn mixed_group(name: &str, slots: Vec<CycleSlot>) -> CycleGroup {
        CycleGroup {
            name: name.to_string(),
            cycle_list: slots,
            hotkey_forward: None,
            hotkey_backward: None,
        }
    }

    fn add_eve(sources: &mut SourceRegistry, name: &str, window: Window) {
        sources.register(window, TrackedSource::eve(name));
    }

    fn add_source(sources: &mut SourceRegistry, name: &str, window: Window) {
        sources.register(window, TrackedSource::custom(name));
    }

    fn add_logged_out(sources: &mut SourceRegistry, window: Window) {
        sources.register(window, TrackedSource::eve(""));
    }

    /// Seed history the way a real client gets it: log in, then back out.
    fn remember(sources: &mut SourceRegistry, window: Window, name: &str) {
        sources.update_character(window, name.into());
        sources.update_character(window, String::new());
    }

    /// Mirror forget_source: cycle cleanup runs only for an actual registry removal.
    fn remove(state: &mut CycleState, sources: &mut SourceRegistry, window: Window) {
        if sources.remove(window).is_some() {
            state.source_removed(window);
        }
    }

    fn eve_activation(window: Window, name: &str) -> Option<CycleActivation> {
        Some((window, Some(SourceIdentity::eve(name.to_string()))))
    }

    fn source_activation(window: Window, name: &str) -> Option<CycleActivation> {
        Some((window, Some(SourceIdentity::custom(name.to_string()))))
    }

    fn unidentified_activation(window: Window) -> Option<CycleActivation> {
        Some((window, None))
    }

    #[test]
    fn test_cycle_forward_multi_group() {
        let group1 = test_group("G1", &["A", "B"]);
        let mut state = cycle_state(vec![group1]);
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "A", 100);
        add_eve(&mut sources, "B", 200);

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(200, "B")
        );
    }

    #[test]
    fn test_cycle_reset_on_group_switch() {
        let group1 = test_group("G1", &["A", "B", "C"]);
        let group2 = test_group("G2", &["D", "E"]);

        let mut state = cycle_state(vec![group1, group2]);

        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "A", 100);
        add_eve(&mut sources, "B", 200);
        add_eve(&mut sources, "C", 300);
        add_eve(&mut sources, "D", 400);
        add_eve(&mut sources, "E", 500);

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(200, "B")
        );
        assert_eq!(
            state.cycle_group(&sources, "G2", Forward),
            eve_activation(500, "E")
        );
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(300, "C")
        );
        assert_eq!(
            state.cycle_group(&sources, "G2", Forward),
            eve_activation(400, "D")
        );
        state.options.restart_groups = true;
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(100, "A")
        );
    }

    #[test]
    fn test_logged_out_click_preserves_clicked_window() {
        let group = test_group("G1", &["A", "B"]);
        let mut state = cycle_state(vec![group]);
        state.options.include_logged_out = true;
        let mut sources = SourceRegistry::default();

        // Multiple logged-out thumbnails all have an empty live character name,
        // so clicks must anchor current_window to the exact source window.
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        let identity = SourceIdentity::eve("A".to_string());
        assert!(state.set_current_by_window_with_identity(&sources, 111, Some(&identity)));
        assert_eq!(state.get_current_window(), Some(111));
        assert_eq!(state.groups.get("G1").unwrap().current_index, 0);

        remember(&mut sources, 111, "A");
        remember(&mut sources, 222, "B");
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(222, "B")
        );
    }

    #[test]
    fn test_multiple_logged_out_windows_preserve_source_ids() {
        let mut sources = SourceRegistry::default();

        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        assert_eq!(sources.windows().count(), 2);
        assert_eq!(sources.get(111), Some(&TrackedSource::eve("")));
        assert_eq!(sources.get(222), Some(&TrackedSource::eve("")));
    }

    #[test]
    fn test_remove_logged_out_window_removes_exact_source_and_current() {
        let mut state = cycle_state(vec![test_group("G1", &["A", "B"])]);
        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        let identity = SourceIdentity::eve("A".to_string());
        assert!(state.set_current_by_window_with_identity(&sources, 111, Some(&identity)));

        remove(&mut state, &mut sources, 222);
        assert!(sources.contains(111));
        assert!(!sources.contains(222));
        assert_eq!(state.get_current_window(), Some(111));

        remove(&mut state, &mut sources, 111);
        assert_eq!(state.get_current_window(), None);
    }

    #[test]
    fn test_cycle_forward_uses_remembered_logged_out_identity() {
        let mut state = cycle_state(vec![test_group("G1", &["A", "B"])]);
        state.options.include_logged_out = true;

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        remember(&mut sources, 111, "A");
        remember(&mut sources, 222, "B");

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(222, "B")
        );
    }

    #[test]
    fn test_unidentified_logged_out_window_is_not_cycle_candidate() {
        let mut state = cycle_state(vec![test_group("G1", &["A"])]);
        state.options.include_logged_out = true;

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);

        assert!(state.set_current_by_window_with_identity(&sources, 111, None));
        assert_eq!(state.get_current_window(), Some(111));
        assert_eq!(state.cycle_group(&sources, "G1", Forward), None);
    }

    #[test]
    fn test_live_only_cycling_ignores_remembered_logged_out_clients() {
        let mut state = cycle_state(vec![test_group("G1", &["A"])]);
        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        remember(&mut sources, 111, "A");
        let alice = SourceIdentity::eve("A");

        for include in [false, true] {
            state.options.include_logged_out = include;
            let expected = include.then(|| (111, Some(alice.clone())));
            assert_eq!(state.cycle_group(&sources, "G1", Forward), expected);
            assert_eq!(state.activate_identity(&sources, &alice), expected);
        }
    }

    #[test]
    fn test_unidentified_logged_out_cycle_uses_discovery_order() {
        let mut state = cycle_state(vec![test_group("G1", &[])]);

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        assert_eq!(
            state.cycle_unidentified(&sources, Forward),
            unidentified_activation(111)
        );

        assert!(state.set_current_by_window_with_identity(&sources, 111, None));
        assert_eq!(
            state.cycle_unidentified(&sources, Forward),
            unidentified_activation(222)
        );
    }

    #[test]
    fn test_unidentified_logged_out_backward_starts_from_current_source() {
        let mut state = cycle_state(vec![test_group("G1", &[])]);

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        assert!(state.set_current_by_window_with_identity(&sources, 111, None));
        assert_eq!(
            state.cycle_unidentified(&sources, Backward),
            unidentified_activation(222)
        );
    }

    #[test]
    fn test_identified_logged_out_window_is_not_unidentified_candidate() {
        let state = cycle_state(vec![test_group("G1", &[])]);

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        remember(&mut sources, 111, "A");

        assert_eq!(
            state.cycle_unidentified(&sources, Forward),
            unidentified_activation(222)
        );
    }

    #[test]
    fn test_removed_unidentified_window_leaves_discovery_order() {
        let mut state = cycle_state(vec![test_group("G1", &[])]);

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);
        remove(&mut state, &mut sources, 111);

        assert_eq!(
            state.cycle_unidentified(&sources, Forward),
            unidentified_activation(222)
        );
    }

    #[test]
    fn test_append_mode_cycles_group_entries_then_unidentified_clients() {
        let mut state = cycle_state(vec![test_group("G1", &["A", "B"])]);
        state.options.append_unidentified = true;

        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "A", 100);
        add_eve(&mut sources, "B", 200);
        add_logged_out(&mut sources, 333);

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(200, "B")
        );
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            unidentified_activation(333)
        );
    }

    #[test]
    fn test_unidentified_logged_out_cycle_disabled_preserves_group_behavior() {
        let mut state = cycle_state(vec![test_group("G1", &["A", "B"])]);
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "A", 100);
        add_eve(&mut sources, "B", 200);
        add_logged_out(&mut sources, 333);

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(200, "B")
        );
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(100, "A")
        );
    }

    #[test]
    fn test_shared_hotkey_starts_from_remembered_logged_out_current_window() {
        let mut state = cycle_state(vec![test_group("Default", &["A", "B"])]);
        state.options.include_logged_out = true;

        let mut sources = SourceRegistry::default();
        add_logged_out(&mut sources, 111);
        add_logged_out(&mut sources, 222);

        remember(&mut sources, 111, "A");
        remember(&mut sources, 222, "B");
        let identity = SourceIdentity::eve("A".to_string());
        assert!(state.set_current_by_window_with_identity(&sources, 111, Some(&identity)));

        assert_eq!(
            state.activate_next_of(
                &sources,
                &[
                    SourceIdentity::eve("A".to_string()),
                    SourceIdentity::eve("B".to_string())
                ]
            ),
            eve_activation(222, "B")
        );
    }

    #[test]
    fn a_shortcut_of_one_source_works_while_it_is_skipped() {
        let mut state = cycle_state(vec![test_group("Default", &["A", "B"])]);
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "A", 100);
        add_eve(&mut sources, "B", 200);
        let [a, b] = ["A", "B"].map(|name| SourceIdentity::eve(name.to_string()));
        state.skipped_sources.insert(a.clone());

        assert_eq!(
            state.activate_next_of(&sources, std::slice::from_ref(&a)),
            eve_activation(100, "A")
        );
        // A shared shortcut leaves the skipped one out.
        for _ in 0..2 {
            assert_eq!(
                state.activate_next_of(&sources, &[a.clone(), b.clone()]),
                eve_activation(200, "B")
            );
        }
    }

    #[test]
    fn test_same_name_eve_and_custom_source_are_distinct() {
        let mut state = cycle_state(vec![mixed_group(
            "G1",
            vec![
                CycleSlot::Eve("h0ly lag".to_string()),
                CycleSlot::Source("h0ly lag".to_string()),
            ],
        )]);
        let mut sources = SourceRegistry::default();

        add_eve(&mut sources, "h0ly lag", 100);
        add_source(&mut sources, "h0ly lag", 200);

        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            source_activation(200, "h0ly lag")
        );
        assert_eq!(
            state.cycle_group(&sources, "G1", Forward),
            eve_activation(100, "h0ly lag")
        );
    }

    #[test]
    fn test_eve_cycle_slot_does_not_match_same_name_custom_source() {
        let mut state = cycle_state(vec![test_group("G1", &["h0ly lag"])]);
        let mut sources = SourceRegistry::default();
        add_source(&mut sources, "h0ly lag", 200);

        assert_eq!(state.cycle_group(&sources, "G1", Forward), None);
    }

    #[test]
    fn direct_hotkey_after_appended_unidentified_client() {
        let mut state = cycle_state(vec![test_group("Default", &["Pilot"])]);
        state.options.append_unidentified = true;
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "Pilot", 10);
        add_logged_out(&mut sources, 20);
        assert_eq!(
            state.cycle_group(&sources, "Default", Forward),
            unidentified_activation(20)
        );
        state.set_current_by_window_with_identity(&sources, 20, None);

        assert_eq!(
            state.activate_next_of(&sources, &[SourceIdentity::eve("Pilot")]),
            eve_activation(10, "Pilot")
        );
    }

    #[test]
    fn manually_focused_appended_client_sets_forward_and_backward_start() {
        let mut state = cycle_state(vec![test_group("Default", &["Pilot"])]);
        state.options.append_unidentified = true;
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "Pilot", 10);
        add_logged_out(&mut sources, 20);
        add_logged_out(&mut sources, 30);
        state.set_current_by_window_with_identity(&sources, 30, None);

        assert_eq!(
            state.cycle_group(&sources, "Default", Forward),
            eve_activation(10, "Pilot")
        );
        assert_eq!(
            state.cycle_group(&sources, "Default", Backward),
            unidentified_activation(20)
        );

        // Removing an earlier appended client must not leave a stale index.
        remove(&mut state, &mut sources, 20);
        assert_eq!(
            state.cycle_group(&sources, "Default", Backward),
            eve_activation(10, "Pilot")
        );
    }

    #[test]
    fn group_reset_takes_precedence_over_focused_appended_client() {
        let mut state = cycle_state(vec![test_group("Default", &["Pilot"])]);
        state.options.restart_groups = true;
        state.options.append_unidentified = true;
        let mut sources = SourceRegistry::default();
        add_eve(&mut sources, "Pilot", 10);
        add_logged_out(&mut sources, 20);
        add_logged_out(&mut sources, 30);
        state.set_current_by_window_with_identity(&sources, 20, None);

        assert_eq!(
            state.cycle_group(&sources, "Default", Forward),
            eve_activation(10, "Pilot")
        );
    }
    #[test]
    fn clearing_focus_retains_cycle_group_positions() {
        let mut state = cycle_state(vec![crate::config::profile::CycleGroup {
            name: "Default".into(),
            cycle_list: vec![
                CycleSlot::Eve("Alice".into()),
                CycleSlot::Eve("Bob".into()),
                CycleSlot::Eve("Charlie".into()),
            ],
            hotkey_forward: None,
            hotkey_backward: None,
        }]);
        let mut sources = SourceRegistry::default();
        for (window, name) in [(10, "Alice"), (20, "Bob"), (30, "Charlie")] {
            sources.register(window, TrackedSource::eve(name));
        }
        state.set_current_by_window_with_identity(&sources, 20, None);
        let index = state.groups["Default"].current_index;
        state.clear_current_window();
        assert_eq!(state.get_current_window(), None);
        assert_eq!(state.groups["Default"].current_index, index);
        assert_eq!(
            state.cycle_group(&sources, "Default", Forward),
            Some((30, Some(SourceIdentity::eve("Charlie"))))
        );
    }
}
