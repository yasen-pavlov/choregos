use super::{Rig, configuration, take_frame};
use crate::{
    cec::Frame,
    config::{Config, ProbeConfig, StartWake},
    engine::Event,
    runtime::{Input, observe::Observer, trace},
    state::{
        AppState, Command, ConsoleState, Mode, ProbeReading, RolePower, ShowError, ShowOutcome,
        ShowResult,
    },
};
use futures_util::poll;
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

fn configuration_with_probe(idle_poll_s: u64) -> Config {
    let mut config = configuration();
    config.device[2].probe = Some(ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s,
        start_wake: StartWake::Off,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 60,
    });
    config
}

async fn show_rig(config: Config) -> (Rig, Instant) {
    let mut rig = Rig::new(config).await;
    // The test observes the fake bus queue, and never starts a real power probe.
    let tx = rig.runtime.tx.clone();
    rig.runtime.adapters.as_mut().unwrap().observer =
        Arc::new(Observer::new(tx, Arc::new(AtomicBool::new(false))));
    let now = Instant::now();
    for (from, data) in [(8, "84240004"), (8, "87080046")] {
        rig.runtime.engine.handle(
            Event::Frame(Frame::from_hex(from, 15, data).unwrap()),
            now,
            rig.wall,
        );
    }
    (rig, now)
}

fn sample(rig: &mut Rig, role: &str, state: ConsoleState, now: Instant, age_ms: i64) {
    rig.runtime.engine.handle(
        Event::ConsolePower {
            role: role.into(),
            state,
            at: rig.wall - chrono::Duration::milliseconds(age_ms),
        },
        now,
        rig.wall,
    );
}

async fn request(rig: &mut Rig, role: &str, now: Instant) -> Result<ShowResult, ShowError> {
    let state = rig.runtime.state.clone();
    let mut answer = Box::pin(state.show(role));
    assert!(poll!(&mut answer).is_pending());
    let input = rig.rx.try_recv().unwrap();
    rig.runtime
        .handle_input(input, now, rig.wall)
        .await
        .unwrap();
    answer.await
}

async fn refuse(rig: &mut Rig, role: &str, now: Instant, error: ShowError) {
    let next = rig.runtime.engine.next_decision_id;
    let intent = rig.runtime.engine.intent.clone();
    let deadline = rig.runtime.engine.next_deadline();
    assert_eq!(request(rig, role, now).await, Err(error));
    assert_eq!(rig.runtime.engine.next_decision_id, next);
    assert_eq!(rig.runtime.engine.intent, intent);
    assert_eq!(rig.runtime.engine.next_deadline(), deadline);
    rig.assert_no_frame();
}

#[tokio::test]
async fn show_taken_publishes_the_decision_busy_is_global_and_already_is_inert() {
    let mut config = configuration_with_probe(2);
    config.device[0].probe = config.device[2].probe.clone();
    let (mut rig, now) = show_rig(config).await;
    sample(&mut rig, "console_b", ConsoleState::Awake, now, 0);
    sample(&mut rig, "streamer", ConsoleState::Awake, now, 0);

    let answer = request(&mut rig, "console_b", now).await.unwrap();
    assert_eq!(answer.role, "console_b");
    assert_eq!(answer.result, ShowOutcome::Taken);
    let snapshot = rig.runtime.state.snapshot();
    assert_eq!(snapshot.active_role.as_deref(), Some("console_b"));
    assert_eq!(
        snapshot
            .roles
            .iter()
            .find(|r| r.role == "console_b")
            .unwrap()
            .power,
        RolePower::On
    );
    let decision = snapshot.decisions.back().unwrap();
    assert_eq!(decision.reason, "api_show");
    assert_eq!(answer.decision, Some(decision.id));
    let standby = take_frame(&mut rig.bus);
    let verify = take_frame(&mut rig.bus);
    assert_eq!((standby.to, standby.data.as_str()), (4, "36"));
    assert_eq!((verify.to, verify.data.as_str()), (4, "8F"));

    let settle = now + Duration::from_millis(rig.runtime.engine.config.timing.takeover_settle_ms);
    let still_busy = settle - Duration::from_millis(1);
    sample(&mut rig, "streamer", ConsoleState::Standby, still_busy, 0);
    refuse(
        &mut rig,
        "streamer",
        still_busy,
        ShowError::Asleep {
            probe: ProbeReading::Standby,
        },
    )
    .await;
    sample(&mut rig, "streamer", ConsoleState::Awake, still_busy, 0);
    refuse(&mut rig, "streamer", still_busy, ShowError::Busy).await;
    let count = snapshot.decisions.len();
    let answer = request(&mut rig, "console_b", settle).await.unwrap();
    assert_eq!(answer.result, ShowOutcome::Already);
    assert_eq!(answer.decision, None);
    assert_eq!(rig.runtime.state.snapshot().decisions.len(), count);
    rig.assert_no_frame();
    rig.runtime.trace.take().unwrap().flush().await;
    let commands = rig
        .trace_text()
        .lines()
        .filter_map(trace::parse)
        .filter_map(|(_, entry)| match entry {
            trace::TraceEntry::Command(command) => Some(command),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(commands, [Command::Show("console_b".into())]);
}

#[tokio::test]
async fn show_refuses_in_order_and_reports_the_latest_probe() {
    let config = configuration_with_probe(2);
    let state = AppState::new(config.clone(), String::new());
    assert_eq!(state.show("missing").await, Err(ShowError::UnknownRole));
    assert_eq!(state.show("console_b").await, Err(ShowError::Unavailable));
    let (mut rig, now) = show_rig(config).await;
    rig.runtime.engine.bridge_online = false;
    rig.runtime.engine.warming = true;
    Arc::make_mut(&mut rig.runtime.engine.config).mode = Mode::Shadow;
    refuse(&mut rig, "missing", now, ShowError::UnknownRole).await;
    refuse(&mut rig, "streamer", now, ShowError::Unavailable).await;
    rig.runtime.engine.bridge_online = true;
    refuse(&mut rig, "streamer", now, ShowError::Unsupported).await;
    refuse(&mut rig, "console_b", now, ShowError::Shadow).await;
    Arc::make_mut(&mut rig.runtime.engine.config).mode = Mode::Active;
    refuse(&mut rig, "console_b", now, ShowError::NotReady).await;
    rig.runtime.engine.warming = false;
    rig.runtime
        .engine
        .identity
        .blocked
        .insert("console_b".into());
    refuse(&mut rig, "console_b", now, ShowError::NotReady).await;
    rig.runtime.engine.identity.blocked.clear();
    rig.runtime.engine.bus.entries.get_mut(&8).unwrap().verified = false;
    refuse(&mut rig, "console_b", now, ShowError::NotReady).await;
    rig.runtime.engine.bus.entries.get_mut(&8).unwrap().verified = true;

    refuse(
        &mut rig,
        "console_b",
        now,
        ShowError::Asleep {
            probe: ProbeReading::Unknown,
        },
    )
    .await;
    for (reading, probe) in [
        (ConsoleState::Standby, ProbeReading::Standby),
        (ConsoleState::Unreachable, ProbeReading::Unreachable),
    ] {
        sample(&mut rig, "console_b", reading, now, 0);
        refuse(&mut rig, "console_b", now, ShowError::Asleep { probe }).await;
    }
    rig.runtime.trace.take().unwrap().flush().await;
    assert!(!rig.trace_text().contains("choregos/command"));
}

#[tokio::test]
async fn show_freshness_uses_query_send_time_and_accepts_the_exact_boundary() {
    for (idle, max_age_ms) in [(2, 10_000), (5, 15_000)] {
        let (mut rig, now) = show_rig(configuration_with_probe(idle)).await;
        sample(
            &mut rig,
            "console_b",
            ConsoleState::Awake,
            now,
            max_age_ms + 1,
        );
        refuse(
            &mut rig,
            "console_b",
            now,
            ShowError::Asleep {
                probe: ProbeReading::Unknown,
            },
        )
        .await;
        let later = now + Duration::from_millis(2);
        sample(
            &mut rig,
            "console_b",
            ConsoleState::Awake,
            later,
            max_age_ms,
        );
        assert_eq!(
            request(&mut rig, "console_b", later).await.unwrap().result,
            ShowOutcome::Taken
        );
    }
}

#[tokio::test]
async fn show_needs_a_post_reload_sample_even_when_the_old_one_was_fresh() {
    let (mut rig, now) = show_rig(configuration_with_probe(2)).await;
    sample(&mut rig, "console_b", ConsoleState::Awake, now, 0);
    let reload = now + Duration::from_secs(1);
    let config = Arc::clone(&rig.runtime.engine.config);
    for event in [
        Event::BridgeOffline,
        Event::ConfigReloaded(config),
        Event::BridgeOnline,
    ] {
        rig.runtime.engine.handle(event, reload, rig.wall);
    }
    let ready = reload + Duration::from_secs(5);
    rig.runtime.engine.handle(Event::Tick, ready, rig.wall);
    refuse(
        &mut rig,
        "console_b",
        ready,
        ShowError::Asleep {
            probe: ProbeReading::Unknown,
        },
    )
    .await;

    sample(&mut rig, "console_b", ConsoleState::Awake, ready, 0);
    assert_eq!(
        request(&mut rig, "console_b", ready).await.unwrap().result,
        ShowOutcome::Taken
    );
}

#[tokio::test]
async fn show_dropped_before_admission_does_not_take_over() {
    tokio::time::pause();
    let (mut rig, now) = show_rig(configuration_with_probe(2)).await;
    sample(&mut rig, "console_b", ConsoleState::Awake, now, 0);
    let state = rig.runtime.state.clone();
    let mut answer = Box::pin(state.show("console_b"));
    assert!(poll!(&mut answer).is_pending());
    drop(answer);

    let next = rig.runtime.engine.next_decision_id;
    let input = rig
        .rx
        .try_recv()
        .expect("show was queued before disconnect");
    rig.runtime
        .handle_input(input, now, rig.wall)
        .await
        .unwrap();
    assert_eq!(rig.runtime.engine.next_decision_id, next);
    assert_eq!(rig.runtime.engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(
        rig.runtime.engine.intent.active_role.as_deref(),
        Some("streamer")
    );
    rig.assert_no_frame();
    rig.runtime.trace.take().unwrap().flush().await;
    assert!(!rig.trace_text().contains("choregos/command"));
}

#[tokio::test]
async fn queued_show_expires_without_a_trace_or_effect() {
    tokio::time::pause();
    let (mut rig, now) = show_rig(configuration_with_probe(2)).await;
    sample(&mut rig, "console_b", ConsoleState::Awake, now, 0);
    let state = rig.runtime.state.clone();
    for caller_first in [true, false] {
        let mut answer = Box::pin(state.show("console_b"));
        assert!(poll!(&mut answer).is_pending());
        tokio::time::advance(Duration::from_secs(5)).await;
        if caller_first {
            assert_eq!(answer.as_mut().await, Err(ShowError::Unavailable));
        }
        let input = rig.rx.try_recv().unwrap();
        rig.runtime
            .handle_input(input, now, rig.wall)
            .await
            .unwrap();
        if !caller_first {
            assert_eq!(answer.await, Err(ShowError::Unavailable));
        }
        assert_eq!(rig.runtime.engine.roles["console_b"].power, RolePower::Off);
        rig.assert_no_frame();
    }
    rig.runtime.trace.take().unwrap().flush().await;
    assert!(!rig.trace_text().contains("choregos/command"));
}

#[tokio::test]
async fn show_ceiling_also_covers_waiting_for_queue_capacity() {
    tokio::time::pause();
    let state = AppState::new(configuration_with_probe(2), String::new());
    let (sender, mut receiver) = mpsc::channel(1);
    sender.try_send(Input::Event(Event::Tick)).ok().unwrap();
    state.attach(sender);
    let mut answer = Box::pin(state.show("console_b"));
    assert!(poll!(&mut answer).is_pending());
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(answer.await, Err(ShowError::Unavailable));
    assert!(matches!(receiver.try_recv(), Ok(Input::Event(Event::Tick))));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
