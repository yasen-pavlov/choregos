//! A machine press is owned by the runtime, not by the HTTP request or engine policy.

use super::{Runtime, bridge::AETHER_SEND_WINDOW, mqtt::PressSend};
use crate::{
    cec::{Frame, keys::RemoteKey, opcode},
    config::{BridgeConfig, Config},
    state::{Mode, PressError, PressFrameStatus as Status, PressResult, UiEvent},
};
use chrono::{DateTime, Utc};
use std::{sync::Arc, time::Instant};
use tokio::{sync::oneshot, time::Instant as Deadline};

type Reply = oneshot::Sender<Result<PressResult, PressError>>;

pub(super) struct InFlight {
    to: u8,
    config: Arc<Config>,
    step: Step,
    result: PressResult,
    reply: Reply,
}

enum Step {
    Press(PressSend),
    Release(PressSend),
    RetryAt(Deadline),
    RetryRelease(PressSend),
}

impl InFlight {
    pub(super) fn deadline(&self) -> Deadline {
        match &self.step {
            Step::Press(send) | Step::Release(send) | Step::RetryRelease(send) => send.deadline,
            Step::RetryAt(at) => *at,
        }
    }

    pub(super) fn awaits(&self, id: &str) -> bool {
        match &self.step {
            Step::Press(send) | Step::Release(send) | Step::RetryRelease(send) => send.id == id,
            Step::RetryAt(_) => false,
        }
    }

    fn reply(self) {
        let answer = if self.result.pressed == Status::Ack && self.result.released == Status::Ack {
            Ok(self.result)
        } else {
            Err(PressError::SendFailed(self.result))
        };
        let _ = self.reply.send(answer);
    }
}

enum ReleaseSend {
    Pending(PressSend),
    TransportUnavailable,
    Blocked,
}

impl Runtime {
    fn press_target(
        &self,
        requested: Option<&str>,
        now: Instant,
    ) -> Result<(&str, u8), PressError> {
        let engine = &self.engine;
        if !engine.bridge_online || self.adapters.is_none() {
            return Err(PressError::Unavailable);
        }
        // Tasmota replies are FIFO and can be just "Done" instead of a frame result.
        if !matches!(engine.config.bridge, BridgeConfig::Aether { .. }) {
            return Err(PressError::Unsupported);
        }
        if self.adapters().executor.mode(&engine.config) == Mode::Shadow {
            return Err(PressError::Shadow);
        }
        if engine.warming || engine.resync_running(now) {
            return Err(PressError::NotReady);
        }
        let role = engine
            .intent
            .active_role
            .as_deref()
            .ok_or(PressError::NoActiveSource)?;
        let to = engine
            .identity
            .roles
            .get(role)
            .copied()
            .filter(|to| {
                engine
                    .bus
                    .entries
                    .get(to)
                    .is_some_and(|entry| entry.verified)
            })
            .ok_or(PressError::NotReady)?;
        if requested.is_some_and(|requested| requested != role) {
            return Err(PressError::NotActive {
                active_role: role.into(),
            });
        }
        if self.press.is_some() {
            return Err(PressError::Busy);
        }
        Ok((role, to))
    }

    pub(super) fn start_press(
        &mut self,
        key: RemoteKey,
        role: Option<&str>,
        reply: Reply,
        now: Instant,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        // Validation, target selection and publication happen on the engine task
        // without yielding. The captured target never follows later takeovers.
        let (role, to) = match self.press_target(role, now) {
            Ok(target) => target,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let result = PressResult {
            role: role.into(),
            key: key.name(),
            pressed: Status::NotSent,
            released: Status::NotSent,
        };
        let data = [opcode::USER_CONTROL_PRESSED, key.code()];
        match self.send_press_frame(to, &data, wall, ui_events) {
            Ok(Some(send)) => {
                self.press = Some(InFlight {
                    to,
                    config: self.engine.config.clone(),
                    step: Step::Press(send),
                    result,
                    reply,
                });
            }
            Ok(None) => {
                let _ = reply.send(Err(PressError::SendFailed(result)));
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    pub(super) fn complete_press_frame(
        &mut self,
        status: Status,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        let mut press = self.press.take().expect("only a pending frame completes");
        match press.step {
            Step::Press(_) => {
                press.result.pressed = status;
                if matches!(status, Status::Nack | Status::Rejected) {
                    press.reply();
                } else {
                    self.release(press, false, wall, ui_events);
                }
            }
            Step::Release(_) if status != Status::Ack => self.release(press, true, wall, ui_events),
            Step::Release(_) | Step::RetryRelease(_) => {
                press.result.released = status;
                press.reply();
            }
            Step::RetryAt(_) => unreachable!("a pending retry has not sent a frame"),
        }
    }

    pub(super) fn finish_press_window(
        &mut self,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        if self
            .press
            .as_ref()
            .is_some_and(|press| matches!(press.step, Step::RetryAt(_)))
        {
            let press = self.press.take().expect("pending release retry");
            self.release(press, true, wall, ui_events);
        } else {
            self.complete_press_frame(Status::Timeout, wall, ui_events);
        }
    }

    pub(super) fn interrupt_press(&mut self, wall: DateTime<Utc>, ui_events: &mut Vec<UiEvent>) {
        let Some(mut press) = self.press.take() else {
            return;
        };
        if matches!(press.step, Step::Press(_)) {
            press.result.pressed = Status::Timeout;
        }
        press.result.released = match press.step {
            Step::Release(_) | Step::RetryRelease(_) => Status::Timeout,
            Step::Press(_) | Step::RetryAt(_) => match self.send_release(&press, wall, ui_events) {
                ReleaseSend::Pending(_) => Status::Timeout,
                ReleaseSend::TransportUnavailable | ReleaseSend::Blocked => Status::NotSent,
            },
        };
        press.reply();
    }

    fn release(
        &mut self,
        mut press: InFlight,
        retry: bool,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        press.step = match self.send_release(&press, wall, ui_events) {
            ReleaseSend::Pending(send) if retry => Step::RetryRelease(send),
            ReleaseSend::Pending(send) => Step::Release(send),
            ReleaseSend::TransportUnavailable if !retry => {
                Step::RetryAt(Deadline::now() + AETHER_SEND_WINDOW)
            }
            ReleaseSend::TransportUnavailable | ReleaseSend::Blocked => {
                press.result.released = Status::NotSent;
                press.reply();
                return;
            }
        };
        self.press = Some(press);
    }

    fn send_release(
        &mut self,
        press: &InFlight,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) -> ReleaseSend {
        // A reconfiguration must not reroute the release to a different
        // physical bridge. The executor also rechecks shadow on every attempt.
        if self.engine.config.bridge != press.config.bridge {
            return ReleaseSend::Blocked;
        }
        match self.send_press_frame(press.to, &[opcode::USER_CONTROL_RELEASED], wall, ui_events) {
            Ok(Some(send)) => ReleaseSend::Pending(send),
            Ok(None) => ReleaseSend::TransportUnavailable,
            Err(_) => ReleaseSend::Blocked,
        }
    }

    fn send_press_frame(
        &mut self,
        to: u8,
        data: &[u8],
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) -> Result<Option<PressSend>, PressError> {
        let send = self
            .adapters()
            .executor
            .press_frame(&self.engine.config, to, data)?;
        if let Some(send) = &send {
            let frame = Frame {
                from: self.engine.bus.bridge,
                to,
                opcode: data.first().copied(),
                params: data[1..].to_vec(),
                ack: None,
                t_us: None,
            };
            self.record_sent_frame(&frame, Some(send.id.clone()), wall, ui_events);
        }
        Ok(send)
    }
}

#[cfg(test)]
#[path = "press_tests.rs"]
mod tests;
