//! A machine show can name an awake role before it announces on the bus.
use super::{
    Action, DecisionTrigger, Duration, Engine, Frame, Instant, PowerEvent, RolePower, TimerKind,
};
use crate::cec::opcode::SET_STREAM_PATH;

const STREAM_PATH_QUIET: Duration = Duration::from_millis(1500);
const STREAM_PATH_SENDS: u8 = 3;

#[derive(PartialEq, Eq)]
struct StreamPathTarget {
    la: u8,
    pa: Option<u16>,
}

impl StreamPathTarget {
    fn action(&self) -> Option<Action> {
        let [hi, lo] = self.pa?.to_be_bytes();
        Some(Action::CecSend {
            to: 15,
            data: vec![SET_STREAM_PATH, hi, lo],
        })
    }
}

pub(super) struct StreamPathClaim {
    role: String,
    target: StreamPathTarget,
    parent: u64,
    sends: u8,
    at: Option<Instant>,
    until: Instant,
}

impl Engine {
    fn stream_path_target(&self, role: &str) -> Option<StreamPathTarget> {
        let &la = self.identity.roles.get(role)?;
        let entry = self.bus.entries.get(&la).filter(|entry| entry.verified)?;
        Some(StreamPathTarget {
            la,
            pa: entry.physical,
        })
    }

    pub(super) fn stream_path_action(&self, role: &str) -> Option<Action> {
        self.stream_path_target(role)?.action()
    }

    pub(super) fn open_stream_path_claim(&mut self, role: &str, parent: u64, now: Instant) {
        let (_, boot) = self.probe_policy(role).expect("show requires a probe");
        self.stream_path = self.stream_path_target(role).map(|target| StreamPathClaim {
            role: role.into(),
            target,
            parent,
            sends: 0,
            at: None,
            until: now + boot,
        });
    }

    pub(super) fn discard_invalid_stream_path(&mut self, now: Instant) {
        if self.stream_path.as_ref().is_some_and(|claim| {
            now >= claim.until
                || self.intent.active_role.as_deref() != Some(claim.role.as_str())
                || !self
                    .roles
                    .get(&claim.role)
                    .is_some_and(|state| state.power == RolePower::On)
                || self.stream_path_target(&claim.role).as_ref() != Some(&claim.target)
        }) {
            self.stream_path = None;
        }
    }

    pub(super) fn close_stream_path_for(&mut self, role: &str) {
        if self
            .stream_path
            .as_ref()
            .is_some_and(|claim| claim.role == role)
        {
            self.stream_path = None;
        }
    }

    pub(super) fn observe_stream_path_frame(
        &mut self,
        frame: &Frame,
        signal: Option<PowerEvent>,
        now: Instant,
    ) {
        let Some(claim) = self
            .stream_path
            .as_mut()
            .filter(|claim| frame.from == claim.target.la)
        else {
            return;
        };
        match signal {
            Some(PowerEvent::ReportPhysicalAddress) if frame.physical() == claim.target.pa => {
                claim.at = Some(now + STREAM_PATH_QUIET);
            }
            Some(PowerEvent::ActiveSource) if frame.physical() == claim.target.pa => {
                self.stream_path = None;
            }
            Some(PowerEvent::ImageViewOn | PowerEvent::TextViewOn) => {
                self.stream_path = None;
            }
            _ => {}
        }
    }

    pub(super) fn stream_path_deadline(&self) -> Option<Instant> {
        self.stream_path
            .as_ref()
            .filter(|claim| claim.sends > 0)
            .and_then(|claim| claim.at)
    }

    pub(super) fn settle_stream_path(&mut self, now: Instant) -> Option<Action> {
        let claim = self.stream_path.as_mut()?;
        let Some(action) = claim.target.action() else {
            self.stream_path = None;
            return None;
        };
        claim.sends = 1;
        // The settle serves an already-due arm; a remaining retry waits out
        // the quiet time from this send as well as from the address report.
        claim.at = claim
            .at
            .filter(|at| *at > now)
            .map(|at| at.max(now + STREAM_PATH_QUIET));
        Some(action)
    }

    pub(super) fn retry_stream_path(&mut self, now: Instant, actions: &mut Vec<Action>) {
        // Presence can take the role Off inside this timer pass, even when
        // the retry is not due yet.
        self.discard_invalid_stream_path(now);
        if self.stream_path_deadline().is_none_or(|at| at > now) {
            return;
        }
        let mut claim = self.stream_path.take().expect("armed stream path");
        let action = claim
            .target
            .action()
            .expect("a settled claim has a physical address");
        claim.at = None;
        claim.sends += 1;
        let parent = claim.parent;
        let role = if claim.sends == STREAM_PATH_SENDS {
            claim.role
        } else {
            let role = claim.role.clone();
            self.stream_path = Some(claim);
            role
        };
        self.trigger = Some(DecisionTrigger::Timer(TimerKind::StreamPath));
        self.record(
            Some(role),
            None,
            None,
            "show_stream_path",
            vec![action.clone()],
            Some(parent),
        );
        actions.push(action);
    }
}
