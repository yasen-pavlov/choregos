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
    pressed: Option<PressSend>,
    release: Release,
    result: PressResult,
    reply: Reply,
}

enum Release {
    Initial(PressSend),
    // A non-ACK result from the first release. Only a NACK or rejection
    // needs the press result to decide whether to retry.
    RetryIfNeeded,
    RetryAt(Deadline),
    Retrying(PressSend),
    Done,
}

impl Release {
    fn pending(&self) -> Option<&PressSend> {
        match self {
            Self::Initial(send) | Self::Retrying(send) => Some(send),
            _ => None,
        }
    }
}

impl InFlight {
    pub(super) fn deadline(&self) -> Deadline {
        let released = if let Release::RetryAt(at) = self.release {
            Some(at)
        } else {
            self.release.pending().map(|send| send.deadline)
        };
        self.pressed
            .iter()
            .map(|send| send.deadline)
            .chain(released)
            .min()
            .expect("an in-flight press has a pending result or retry")
    }

    fn finish_pressed(&mut self, status: Status) {
        self.pressed = None;
        self.result.pressed = status;
    }

    fn finish_released(&mut self, status: Status) {
        self.result.released = status;
        self.release = if matches!(self.release, Release::Initial(_)) && status != Status::Ack {
            Release::RetryIfNeeded
        } else {
            Release::Done
        };
    }

    fn record_result(&mut self, id: &str, status: Status) -> bool {
        if self.pressed.as_ref().is_some_and(|send| send.id == id) {
            self.finish_pressed(status);
        } else if self.release.pending().is_some_and(|send| send.id == id) {
            self.finish_released(status);
        } else {
            return false;
        }
        true
    }

    fn expire_results(&mut self, now: Deadline) {
        if self
            .pressed
            .as_ref()
            .is_some_and(|send| send.deadline <= now)
        {
            self.finish_pressed(Status::Timeout);
        }
        if self
            .release
            .pending()
            .is_some_and(|send| send.deadline <= now)
        {
            self.finish_released(Status::Timeout);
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

fn refused_by_bridge(status: Status) -> bool {
    matches!(status, Status::Nack | Status::Rejected)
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
        match self
            .adapters()
            .executor
            .press_pair(&self.engine.config, to, key)
        {
            Ok(Some(pair)) => {
                self.record_press_frame(
                    &pair.pressed,
                    to,
                    opcode::USER_CONTROL_PRESSED,
                    &[key.code()],
                    wall,
                    ui_events,
                );
                let release = if let Some(sent) = pair.released {
                    self.record_press_frame(
                        &sent,
                        to,
                        opcode::USER_CONTROL_RELEASED,
                        &[],
                        wall,
                        ui_events,
                    );
                    Release::Initial(sent)
                } else {
                    Release::RetryAt(Deadline::now() + AETHER_SEND_WINDOW)
                };
                self.press = Some(InFlight {
                    to,
                    config: self.engine.config.clone(),
                    pressed: Some(pair.pressed),
                    release,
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
        id: &str,
        status: Status,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        if self
            .press
            .as_mut()
            .is_some_and(|press| press.record_result(id, status))
        {
            self.advance_press(Deadline::now(), wall, ui_events);
        }
    }

    pub(super) fn finish_press_window(
        &mut self,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        let now = Deadline::now();
        if let Some(press) = &mut self.press {
            press.expire_results(now);
            self.advance_press(now, wall, ui_events);
        }
    }

    pub(super) fn interrupt_press(&mut self, wall: DateTime<Utc>, ui_events: &mut Vec<UiEvent>) {
        let Some(mut press) = self.press.take() else {
            return;
        };
        if press.pressed.is_some() {
            press.finish_pressed(Status::Timeout);
        }
        match press.release {
            Release::Initial(_) | Release::Retrying(_) => press.result.released = Status::Timeout,
            Release::RetryAt(_) => {
                if self.send_release(&press, wall, ui_events).is_some() {
                    press.result.released = Status::Timeout;
                }
            }
            Release::RetryIfNeeded | Release::Done => {}
        }
        let _ = press.reply.send(Err(PressError::SendFailed(press.result)));
    }

    fn advance_press(&mut self, now: Deadline, wall: DateTime<Utc>, ui_events: &mut Vec<UiEvent>) {
        let mut press = self.press.take().expect("advancing an in-flight press");
        let retry = match press.release {
            Release::RetryIfNeeded
                if press.pressed.is_none() || !refused_by_bridge(press.result.released) =>
            {
                if refused_by_bridge(press.result.pressed)
                    && refused_by_bridge(press.result.released)
                {
                    press.release = Release::Done;
                    false
                } else {
                    true
                }
            }
            Release::RetryAt(at) => at <= now,
            _ => false,
        };
        if retry {
            if let Some(send) = self.send_release(&press, wall, ui_events) {
                press.release = Release::Retrying(send);
            } else {
                press.result.released = Status::NotSent;
                press.release = Release::Done;
            }
        }
        if press.pressed.is_none() && matches!(press.release, Release::Done) {
            press.reply();
        } else {
            self.press = Some(press);
        }
    }

    fn send_release(
        &mut self,
        press: &InFlight,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) -> Option<PressSend> {
        let sent = self.adapters().executor.press_release(
            &self.engine.config,
            &press.config.bridge,
            press.to,
        )?;
        self.record_press_frame(
            &sent,
            press.to,
            opcode::USER_CONTROL_RELEASED,
            &[],
            wall,
            ui_events,
        );
        Some(sent)
    }

    fn record_press_frame(
        &mut self,
        sent: &PressSend,
        to: u8,
        opcode: u8,
        params: &[u8],
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        let frame = Frame {
            from: self.engine.bus.bridge,
            to,
            opcode: Some(opcode),
            params: params.to_vec(),
            ack: None,
            t_us: None,
        };
        self.record_sent_frame(&frame, Some(sent.id.clone()), wall, ui_events);
    }
}

#[cfg(test)]
#[path = "press_tests.rs"]
mod tests;
