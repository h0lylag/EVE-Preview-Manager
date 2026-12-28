use super::*;

fn observation(owner: FocusOwner) -> FocusObservation {
    FocusObservation {
        raw_focus: 100,
        owner,
        pointer_root: false,
    }
}

fn request(state: &mut FocusRuntime, target: Window, origin: FocusOwner, now: Instant) {
    state.request(
        target,
        Some(observation(origin)),
        true,
        ActivationOrigin::Hotkey,
        now,
    );
}

#[test]
fn only_latest_explicit_target_can_confirm_once() {
    let start = Instant::now();
    let mut state = FocusRuntime::default();
    request(&mut state, 20, FocusOwner::Source(10), start);
    for owner in [
        FocusOwner::Source(10),
        FocusOwner::Frame(20),
        FocusOwner::Preview(20),
        FocusOwner::Root,
        FocusOwner::None,
    ] {
        assert_eq!(state.outcome(Some(observation(owner)), true, start), None);
    }
    let pointer = FocusObservation {
        pointer_root: true,
        ..observation(FocusOwner::Source(20))
    };
    assert_eq!(state.outcome(Some(pointer), true, start), None);
    assert_eq!(
        state.outcome(None, true, start),
        None,
        "query failure cannot confirm"
    );
    let generation = state.pending.as_ref().unwrap().generation;
    request(
        &mut state,
        30,
        FocusOwner::Source(10),
        start + PROBE_INTERVAL,
    );
    assert!(state.pending.as_ref().unwrap().generation > generation);
    assert_eq!(
        state.outcome(
            Some(observation(FocusOwner::Source(20))),
            true,
            start + PROBE_INTERVAL
        ),
        None,
        "late old focus cannot confirm latest request"
    );
    assert_eq!(state.pending.as_ref().unwrap().target, 30);
    assert_eq!(
        state.outcome(
            Some(observation(FocusOwner::Source(30))),
            true,
            start + PROBE_INTERVAL
        ),
        Some(ActivationOutcome::Confirmed)
    );
    state.pending.take();
    assert_eq!(
        state.outcome(
            Some(observation(FocusOwner::Source(30))),
            true,
            start + PROBE_INTERVAL
        ),
        None
    );
}

#[test]
fn already_focused_and_delayed_activation_confirm_before_deadline_only() {
    let start = Instant::now();
    for delay in [0, 50, 999, 1000, 1200] {
        let mut state = FocusRuntime::default();
        request(&mut state, 20, FocusOwner::Source(20), start);
        assert_eq!(
            state.outcome(
                Some(observation(FocusOwner::Source(20))),
                true,
                start + Duration::from_millis(delay)
            ),
            Some(if delay < 1000 {
                ActivationOutcome::Confirmed
            } else {
                ActivationOutcome::Cancelled("timeout")
            })
        );
    }
}

#[test]
fn failed_observations_refusal_and_destroyed_targets_never_confirm() {
    let start = Instant::now();
    let mut state = FocusRuntime::default();
    request(&mut state, 20, FocusOwner::Source(10), start);
    assert_eq!(
        state.outcome(None, true, start + ACTIVATION_TIMEOUT),
        Some(ActivationOutcome::Cancelled("timeout"))
    );
    assert_eq!(
        state.outcome(
            Some(observation(FocusOwner::Source(10))),
            true,
            start + ACTIVATION_TIMEOUT
        ),
        Some(ActivationOutcome::Cancelled("timeout"))
    );
    assert_eq!(
        state.outcome(Some(observation(FocusOwner::Source(20))), false, start),
        Some(ActivationOutcome::Cancelled("target removed"))
    );
}

#[test]
fn original_outside_owner_is_allowed_but_departure_cancels() {
    let start = Instant::now();
    let mut state = FocusRuntime::default();
    request(&mut state, 20, FocusOwner::Outside(40), start);
    assert_eq!(
        state.outcome(Some(observation(FocusOwner::Outside(40))), true, start),
        None
    );
    assert_eq!(
        state.outcome(Some(observation(FocusOwner::Outside(50))), true, start),
        Some(ActivationOutcome::Cancelled("outside focus departure"))
    );
    let pointer = FocusObservation {
        pointer_root: true,
        ..observation(FocusOwner::Outside(50))
    };
    assert_eq!(state.outcome(Some(pointer), true, start), None);
    request(&mut state, 20, FocusOwner::Source(10), start);
    assert_eq!(
        state.outcome(Some(observation(FocusOwner::Outside(40))), true, start),
        Some(ActivationOutcome::Cancelled("outside focus departure"))
    );
}

#[test]
fn outside_hysteresis_does_not_restart_and_eligible_focus_restores() {
    let start = Instant::now();
    let mut session = SessionState::default();
    let outside = observation(FocusOwner::Outside(40));
    for delay in [0, 30, 70, 99] {
        assert_eq!(
            visibility_action(
                &mut session,
                true,
                outside,
                start + Duration::from_millis(delay)
            ),
            VisibilityAction::Keep
        );
        assert_eq!(session.focus_loss_deadline, Some(start + HIDE_DELAY));
    }
    assert_eq!(
        visibility_action(&mut session, true, outside, start + HIDE_DELAY),
        VisibilityAction::Hide
    );
    session.focus_hidden = true;
    session.focus_loss_deadline = None;
    for owner in [
        FocusOwner::Source(20),
        FocusOwner::Frame(20),
        FocusOwner::Preview(20),
    ] {
        assert_eq!(
            visibility_action(&mut session, true, observation(owner), start + HIDE_DELAY),
            VisibilityAction::Restore
        );
    }
    assert_eq!(
        visibility_action(
            &mut SessionState::default(),
            false,
            outside,
            start + HIDE_DELAY
        ),
        VisibilityAction::Keep
    );
}

#[test]
fn repeated_requests_cannot_extend_continuous_transition_grace() {
    let start = Instant::now();
    let mut session = SessionState::default();
    request(&mut session.focus, 20, FocusOwner::Source(10), start);
    let unresolved = observation(FocusOwner::Root);
    assert_eq!(
        visibility_action(&mut session, true, unresolved, start),
        VisibilityAction::Keep
    );
    for delay in [50, 250, 500, 999] {
        let now = start + Duration::from_millis(delay);
        request(&mut session.focus, 30, FocusOwner::Root, now);
        assert_eq!(
            visibility_action(&mut session, true, unresolved, now),
            VisibilityAction::Keep
        );
        assert_eq!(hide_deadline(&session), Some(start + ACTIVATION_TIMEOUT));
    }
    assert_eq!(
        visibility_action(&mut session, true, unresolved, start + ACTIVATION_TIMEOUT),
        VisibilityAction::Hide
    );
    assert_eq!(session.focus_loss_deadline, Some(start + HIDE_DELAY));
    // Cancelling the transaction resumes the existing deadline; no second hysteresis.
    session.focus.pending = None;
    assert_eq!(hide_deadline(&session), Some(start + HIDE_DELAY));
}

#[test]
fn unknown_query_defers_hide_without_proving_activation_or_resetting_deadline() {
    let start = Instant::now();
    let mut session = SessionState::default();
    visibility_action(&mut session, true, observation(FocusOwner::Root), start);
    session.focus.observation_failed = true;
    session.focus.next_probe = Some(start + PROBE_INTERVAL);
    assert_eq!(hide_deadline(&session), None);
    assert_eq!(next_deadline(&session), Some(start + PROBE_INTERVAL));
    session.focus.observation_failed = false;
    assert_eq!(
        visibility_action(
            &mut session,
            true,
            observation(FocusOwner::Root),
            start + HIDE_DELAY
        ),
        VisibilityAction::Hide
    );
    assert_eq!(session.focus_loss_deadline, Some(start + HIDE_DELAY));
}
