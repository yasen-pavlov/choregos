//! A machine show can name an awake role before it announces on the bus.
use super::{
    Action, DateTime, DecisionTrigger, DirectPower, Duration, Engine, Frame, Instant, PowerEvent,
    RolePower, TimerKind, Utc, Via,
};
use crate::cec::opcode::SET_STREAM_PATH;

const STREAM_PATH_QUIET: Duration = Duration::from_millis(1500);
const STREAM_PATH_TV_STABLE: Duration = Duration::from_secs(5);
const STREAM_PATH_WINDOW: Duration = Duration::from_secs(60);
const STREAM_PATH_SENDS: u8 = 3;

struct TvOnAnswers {
    first_query: DateTime<Utc>,
    first_arrival: Instant,
    last_arrival: Instant,
}

#[derive(Default)]
pub(super) struct StreamPathTv {
    direct: Option<TvOnAnswers>,
    ha: Option<(DateTime<Utc>, Instant)>,
}

impl StreamPathTv {
    pub(super) fn observe_direct(
        &mut self,
        state: DirectPower,
        query: DateTime<Utc>,
        now: Instant,
    ) {
        if state != DirectPower::On {
            self.clear_direct();
            return;
        }
        let run = self.direct.get_or_insert(TvOnAnswers {
            first_query: query,
            first_arrival: now,
            last_arrival: now,
        });
        run.last_arrival = now;
    }

    pub(super) fn observe_ha(
        &mut self,
        changed: Option<DateTime<Utc>>,
        wall: DateTime<Utc>,
        now: Instant,
    ) {
        let Some(changed) = changed else {
            self.clear_ha();
            return;
        };
        if self.ha.is_none_or(|(previous, _)| changed != previous) {
            // Anchor the remaining time on receipt. An HA clock ahead of ours
            // counts as zero age once, not as a moving deadline.
            let age = (wall - changed).to_std().unwrap_or_default();
            self.ha = Some((changed, now + STREAM_PATH_TV_STABLE.saturating_sub(age)));
        }
    }

    pub(super) fn clear_direct(&mut self) {
        self.direct = None;
    }

    pub(super) fn clear_ha(&mut self) {
        self.ha = None;
    }
}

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

enum StreamPathPhase {
    Settling,
    WaitingForTv,
    Ready,
}

pub(super) struct StreamPathClaim {
    role: String,
    target: StreamPathTarget,
    parent: u64,
    sends: u8,
    phase: StreamPathPhase,
    at: Option<Instant>,
    last_send: Option<Instant>,
    show: DateTime<Utc>,
    until: Instant,
}

impl StreamPathClaim {
    fn deadline(&self, tv_ready_at: Instant) -> Option<Instant> {
        let at = self.at.or_else(|| {
            matches!(self.phase, StreamPathPhase::WaitingForTv).then_some(tv_ready_at)
        })?;
        let mut due = at.max(tv_ready_at);
        if let Some(last) = self.last_send {
            due = due.max(last + STREAM_PATH_QUIET);
        }
        (due < self.until).then_some(due)
    }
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
        self.stream_path = self.stream_path_target(role).map(|target| StreamPathClaim {
            role: role.into(),
            target,
            parent,
            sends: 0,
            phase: StreamPathPhase::Settling,
            at: None,
            last_send: None,
            show: self.wall,
            until: now + STREAM_PATH_WINDOW,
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
            .as_ref()
            .filter(|claim| frame.from == claim.target.la)
        else {
            return;
        };
        match signal {
            Some(PowerEvent::ReportPhysicalAddress) if frame.physical() == claim.target.pa => {
                self.stream_path.as_mut().expect("matching claim").at =
                    Some(now + STREAM_PATH_QUIET);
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

    fn stream_path_tv_ready_at(&self, claim: &StreamPathClaim) -> Option<Instant> {
        let (via, at) = self.tv_observed_on_sample()?;
        match via {
            Via::TvDirect if at > claim.show => {
                let run = self.stream_path_tv.direct.as_ref()?;
                (self.power_run_after_room_off(Some(run.first_query))
                    && run.last_arrival.duration_since(run.first_arrival) >= STREAM_PATH_TV_STABLE)
                    .then_some(self.now)
            }
            Via::Ha if self.power_run_after_room_off(Some(at)) => {
                let (changed, due) = self.stream_path_tv.ha?;
                (changed == at).then_some(due)
            }
            _ => None,
        }
    }

    pub(super) fn stream_path_deadline(&self) -> Option<Instant> {
        let claim = self
            .stream_path
            .as_ref()
            .filter(|claim| !matches!(claim.phase, StreamPathPhase::Settling))?;
        match self.stream_path_tv_ready_at(claim) {
            Some(ready_at) => claim.deadline(ready_at),
            // Let an address-report timer reach its quiet deadline once.
            // If the TV is still not ready, the arm then waits for an answer.
            None => claim.at.filter(|at| *at > self.now && *at < claim.until),
        }
    }

    pub(super) fn settle_stream_path(&mut self, now: Instant) -> Option<Action> {
        let claim = self.stream_path.as_ref()?;
        if claim.target.pa.is_none() {
            self.stream_path = None;
            return None;
        }
        let tv_ready = self
            .stream_path_tv_ready_at(claim)
            .is_some_and(|at| at <= now);
        let claim = self.stream_path.as_mut().expect("matching claim");
        if !tv_ready {
            claim.phase = StreamPathPhase::WaitingForTv;
            return None;
        }
        claim.phase = StreamPathPhase::Ready;
        claim.sends = 1;
        claim.last_send = Some(now);
        // A settle send serves an already-due arm. Later arms still obey
        // the quiet interval from both the report and this send.
        claim.at = claim.at.filter(|at| *at > now);
        claim.target.action()
    }

    pub(super) fn retry_stream_path(&mut self, now: Instant, actions: &mut Vec<Action>) {
        // Presence can take the role Off inside this timer pass, even when
        // the retry is not due yet.
        self.discard_invalid_stream_path(now);
        let Some(claim) = self
            .stream_path
            .as_ref()
            .filter(|claim| !matches!(claim.phase, StreamPathPhase::Settling))
        else {
            return;
        };
        let Some(tv_ready_at) = self.stream_path_tv_ready_at(claim).filter(|at| *at <= now) else {
            self.stream_path.as_mut().expect("settled claim").phase = StreamPathPhase::WaitingForTv;
            return;
        };
        if claim.deadline(tv_ready_at).is_none_or(|at| at > now) {
            return;
        }
        let mut claim = self.stream_path.take().expect("armed stream path");
        let action = claim
            .target
            .action()
            .expect("a settled claim has a physical address");
        claim.phase = StreamPathPhase::Ready;
        claim.at = None;
        claim.last_send = Some(now);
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
