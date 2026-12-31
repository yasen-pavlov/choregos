use choregos::{
    action::{Action, Expectation, IdentifyQueries, Outcome, TimerKind, Trigger, Verdict, Via},
    cec::Frame,
    config::{Config, Takeover},
    engine::{Engine, Event},
    state::{BusPower, Command, DirectPower, Mode, RolePower, RoomIntent, RoomPower},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

fn wall() -> DateTime<Utc> {
    "2026-10-25T12:34:18Z".parse().unwrap()
}
fn setup() -> (Engine, Instant) {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    (setup_at(config, now), now)
}
fn setup_at(config: Config, now: Instant) -> Engine {
    let start = now - Duration::from_secs(5);
    let mut engine = Engine::new(config, start, vec![], 1);
    // Ordinary behavior tests begin outside the startup resync guard.
    engine.handle(Event::BridgeOnline, start, wall());
    engine
}
fn frame(engine: &mut Engine, now: Instant, from: u8, to: u8, data: &str) -> Vec<Action> {
    engine.handle(
        Event::Frame(Frame::from_hex(from, to, data).unwrap()),
        now,
        wall(),
    )
}
fn identify_atv(engine: &mut Engine, now: Instant) {
    frame(engine, now, 4, 15, "84210004");
    frame(engine, now, 4, 15, "870010FA");
    frame(engine, now, 4, 0, "474170706C65205456");
}
#[test]
fn machine_key_echoes_match_a_tick_with_and_without_due_decisions() {
    use choregos::cec::keys::key_by_name;

    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let due = now + Duration::from_millis(config.timing.takeover_settle_ms);
    let ready = || {
        let mut engine = setup_at(config.clone(), now);
        identify_atv(&mut engine, now);
        frame(&mut engine, now, 4, 15, "822100");
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
        engine
    };
    for (name, code) in [
        ("select", 0x00),
        ("up", 0x01),
        ("down", 0x02),
        ("left", 0x03),
        ("right", 0x04),
        ("root_menu", 0x09),
        ("setup_menu", 0x0a),
        ("contents_menu", 0x0b),
        ("favorite_menu", 0x0c),
        ("exit", 0x0d),
        ("number_0", 0x20),
        ("number_1", 0x21),
        ("number_2", 0x22),
        ("number_3", 0x23),
        ("number_4", 0x24),
        ("number_5", 0x25),
        ("number_6", 0x26),
        ("number_7", 0x27),
        ("number_8", 0x28),
        ("number_9", 0x29),
        ("enter", 0x2b),
        ("clear", 0x2c),
        ("channel_up", 0x30),
        ("channel_down", 0x31),
        ("display_information", 0x35),
        ("play", 0x44),
        ("stop", 0x45),
        ("pause", 0x46),
        ("rewind", 0x48),
        ("fast_forward", 0x49),
        ("forward", 0x4b),
        ("backward", 0x4c),
        ("f1_blue", 0x71),
        ("f2_red", 0x72),
        ("f3_green", 0x73),
        ("f4_yellow", 0x74),
    ] {
        let key = key_by_name(name).unwrap();
        assert_eq!((key.name(), key.code()), (name, code));
        for data in [format!("44{:02X}", key.code()), "45".into()] {
            let (mut echoed, mut ticked) = (ready(), ready());
            let bridge = echoed.bus.bridge;
            for (at, is_due) in [(now, false), (due, true)] {
                let actions = ticked.handle(Event::Tick, at, wall());
                if is_due {
                    assert!(
                        ticked
                            .decisions
                            .iter()
                            .any(|row| row.reason == "takeover_settled")
                    );
                } else {
                    assert!(ticked.decisions.is_empty());
                }

                assert_eq!(frame(&mut echoed, at, bridge, 4, &data), actions, "{data}");
                assert_eq!(echoed.roles.len(), ticked.roles.len(), "{data}");
                for (role, expected) in &ticked.roles {
                    let actual = &echoed.roles[role];
                    assert_eq!(actual.power, expected.power, "{data}: {role}");
                    assert_eq!(actual.last_event, expected.last_event, "{data}: {role}");
                    assert_eq!(actual.direct, expected.direct, "{data}: {role}");
                    assert_eq!(actual.on_since, expected.on_since, "{data}: {role}");
                }
                assert_eq!(echoed.identity.roles, ticked.identity.roles, "{data}");
                assert!(!echoed.bus.entries.contains_key(&bridge), "{data}");
                assert_eq!(echoed.intent, ticked.intent, "{data}");
                assert_eq!(
                    serde_json::to_value(&echoed.decisions).unwrap(),
                    serde_json::to_value(&ticked.decisions).unwrap(),
                    "{data}"
                );
                assert_eq!(
                    serde_json::to_value(&echoed.verdicts).unwrap(),
                    serde_json::to_value(&ticked.verdicts).unwrap(),
                    "{data}"
                );
                assert_eq!(echoed.next_decision_id, ticked.next_decision_id, "{data}");
                assert_eq!(echoed.next_deadline(), ticked.next_deadline(), "{data}");
            }
        }
    }
}

fn service(action: &Action, wanted: &str) -> bool {
    matches!(action, Action::HaCall { service, .. } if service == wanted)
}
fn ha(
    engine: &mut Engine,
    now: Instant,
    entity: String,
    state: &str,
    changed: Option<DateTime<Utc>>,
) {
    engine.handle(
        Event::HaState {
            entity,
            state: state.into(),
            attrs: BTreeMap::new(),
            changed,
            updated: None,
        },
        now,
        wall(),
    );
}

#[test]
fn capture_replays_power_release_and_both_volume_branches() {
    for sonos_playing in [false, true] {
        let (mut engine, start) = setup();
        // Capture starts with Kodi going off before its identifying replies. Seed the
        // pre-capture identity/on state explicitly; do not rewrite the real fixture.
        frame(&mut engine, start, 1, 15, "84220001");
        frame(&mut engine, start, 1, 0, "474B6F6469");
        frame(&mut engine, start, 1, 15, "822200");
        // Finish pre-capture takeover before collecting capture decisions.
        engine.handle(Event::Tick, start + Duration::from_secs(2), wall());
        let start = start + Duration::from_secs(3);
        let sonos = engine.config.sonos.entity.clone();
        ha(
            &mut engine,
            start,
            sonos,
            if sonos_playing { "playing" } else { "paused" },
            None,
        );
        let mut transitions = vec![];
        let mut effects = vec![];
        let mut reasons = vec![];
        let epoch: DateTime<Utc> = "2026-10-25T12:34:18Z".parse().unwrap();
        let mut last = start;
        let mut presses = 0;
        for line in include_str!("../fixtures/capture-streamer-wake.jsonl").lines() {
            let value: Value = serde_json::from_str(line).unwrap();
            let wall: DateTime<Utc> = value["ts"].as_str().unwrap().parse().unwrap();
            let now = start + (wall - epoch).to_std().unwrap();
            last = now;
            while let Some(deadline) = engine.next_deadline().filter(|d| *d < now) {
                effects.extend(engine.handle(
                    Event::Tick,
                    deadline,
                    epoch + chrono::Duration::from_std(deadline.duration_since(start)).unwrap(),
                ));
                reasons.extend(engine.decisions.iter().map(|d| d.reason.clone()));
            }
            let event = if value["topic"].as_str().unwrap().ends_with("/LWT") {
                Some(Event::BridgeOnline)
            } else {
                Frame::parse(&serde_json::to_vec(&value["payload"]).unwrap())
                    .ok()
                    .map(Event::Frame)
            };
            if let Some(event) = event {
                if matches!(
                    &event,
                    Event::Frame(Frame {
                        opcode: Some(0x44),
                        ..
                    })
                ) {
                    presses += 1;
                }
                effects.extend(engine.handle(event, now, wall));
                transitions.extend(
                    engine
                        .decisions
                        .iter()
                        .filter_map(|d| d.to.map(|to| (d.role.clone().unwrap(), to))),
                );
                reasons.extend(engine.decisions.iter().map(|d| d.reason.clone()));
            }
        }
        assert_eq!(
            transitions,
            [
                ("kodi".into(), RolePower::Off),
                ("streamer".into(), RolePower::On),
                ("streamer".into(), RolePower::Off)
            ]
        );
        assert!(reasons.iter().any(|r| r == "off_timer_expired"));
        let wake = effects.iter().position(|a| *a == Action::WakeTv).unwrap();
        let receiver_on = effects
            .iter()
            .position(|a| {
                service(a, "turn_on")
                    && matches!(a, Action::HaCall { domain, .. } if domain == "media_player")
            })
            .unwrap();
        let select = effects
            .iter()
            .position(|a| service(a, "select_source"))
            .unwrap();
        let preset = effects
            .iter()
            .position(|a| matches!(a, Action::HaCall { domain, .. } if domain == "script"))
            .unwrap();
        let off = effects
            .iter()
            .enumerate()
            .find(|(index, action)| *index > preset && **action == Action::TvOff)
            .map(|(index, _)| index)
            .unwrap();
        assert!(effects[..wake].contains(&Action::TvOff));
        assert!(wake < receiver_on && receiver_on < select && select < preset && preset < off);
        assert_eq!(effects.iter().filter(|a| **a == Action::TvOff).count(), 2);
        assert_eq!(effects.iter().filter(|a| service(a, "turn_off")).count(), 2); // Each release powers off the TV natively and the receiver through HA.
        assert!(effects.iter().filter(|a| service(a, "turn_off")).all(
            |a| matches!(a, Action::HaCall { entity, .. } if entity == &engine.config.receiver.entity)
        ));
        let volume_count = effects
            .iter()
            .filter(|a| service(a, "volume_up") || service(a, "volume_down"))
            .count();
        assert_eq!(volume_count, if sonos_playing { presses } else { 0 });
        // This capture ends with volume frames, not a second wake. Exercise the
        // wake-again transition with an explicit additional bus event.
        let wake_again = frame(&mut engine, last + Duration::from_secs(1), 4, 0, "04");
        assert!(wake_again.contains(&Action::WakeTv));
        assert_eq!(engine.roles["streamer"].power, RolePower::On);
    }
}

#[test]
fn takeover_is_ordered_idempotent_and_settled() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 1, 0, "474B6F6469");
    frame(&mut engine, now, 1, 15, "822200");
    let sonos = engine.config.sonos.entity.clone();
    ha(&mut engine, now, sonos, "playing", None);
    let actions = frame(&mut engine, now, 4, 0, "04");
    assert!(matches!(actions[0], Action::WakeTv));
    assert!(service(&actions[1], "media_stop")); // Kodi first
    assert!(service(&actions[2], "media_stop")); // Sonos next
    assert!(service(&actions[3], "turn_on"));
    assert!(frame(&mut engine, now, 4, 15, "822100").is_empty());
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_millis(1999), wall())
            .iter()
            .all(|action| matches!(action, Action::Identify { .. }))
    );
    let settled = engine.handle(Event::Tick, now + Duration::from_millis(2000), wall());
    assert!(service(&settled[0], "select_source"));
    assert!(service(&settled[1], "turn_on"));
}

fn takeover_from_streamer() -> (Engine, Instant, Duration) {
    takeover_from_streamer_in_mode(Mode::Active)
}

fn takeover_from_streamer_in_mode(mode: Mode) -> (Engine, Instant, Duration) {
    takeover_from_streamer_with_policy(mode, Takeover::CecStandby)
}

fn streamer_stop_actions(policy: Takeover) -> Vec<Action> {
    let data = if policy == Takeover::CecPauseStandby {
        vec![vec![0x41, 0x25], vec![0x36], vec![0x8f]]
    } else {
        vec![vec![0x36], vec![0x8f]]
    };
    data.into_iter()
        .map(|data| Action::CecSend { to: 4, data })
        .collect()
}

fn takeover_from_streamer_with_policy(mode: Mode, policy: Takeover) -> (Engine, Instant, Duration) {
    let (mut engine, now) = setup();
    std::sync::Arc::make_mut(&mut engine.config).device[0].takeover = policy;
    engine.handle(Event::Command(Command::SetMode(mode)), now, wall());
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    let takeover = now + Duration::from_secs(1);
    let actions = frame(&mut engine, takeover, 8, 15, "84230004");
    let sent: Vec<_> = actions
        .into_iter()
        .filter(|action| matches!(action, Action::CecSend { .. }))
        .collect();
    assert_eq!(sent, streamer_stop_actions(policy));
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    (engine, takeover, settle)
}

fn assert_no_standby_decision(engine: &Engine, role: &str) {
    assert!(!engine.decisions.iter().any(|decision| {
        decision.role.as_deref() == Some(role) && decision.reason.starts_with("standby_")
    }));
}

fn standby_expectation<'a>(engine: &'a Engine, role: &str) -> &'a Expectation {
    (1..engine.next_decision_id)
        .rev()
        .filter_map(|id| engine.expectations(id))
        .flat_map(|expectations| expectations.iter())
        .find(|expectation| expectation.subject.strip_prefix("role:") == Some(role))
        .expect("standby expectation")
}

fn assert_standby_unknown(engine: &Engine, role: &str, absent: bool) {
    assert_eq!(
        standby_expectation(engine, role).outcome,
        Outcome::Unknown {
            observed: absent.then(|| "absent".into()),
        }
    );
}

#[test]
fn takeover_retries_unconfirmed_standby_in_order_then_expires() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    assert_eq!(engine.next_deadline(), Some(takeover + settle));
    let before = takeover + settle - Duration::from_millis(1);
    engine.handle(Event::Tick, before, wall());
    assert_no_standby_decision(&engine, "streamer");
    let expected = vec![
        Action::CecSend {
            to: 4,
            data: vec![0x36],
        },
        Action::CecSend {
            to: 4,
            data: vec![0x8f],
        },
    ];
    let retries = engine.config.timing.standby_retries;
    for attempt in 1..=retries {
        let now = takeover + settle * u32::from(attempt);
        let actions = engine.handle(Event::Tick, now, wall());
        assert_eq!(standby_expectation(&engine, "streamer").attempts, attempt);
        assert!(actions.windows(2).any(|pair| pair == expected));
        if attempt == 1 {
            assert_eq!(engine.next_deadline(), Some(now + settle));
        }
    }
    let exhausted = takeover + settle * (u32::from(retries) + 1);
    engine.handle(Event::Tick, exhausted, wall());
    assert_standby_unknown(&engine, "streamer", false);
    engine.handle(Event::Tick, exhausted + settle, wall());
    assert_no_standby_decision(&engine, "streamer");
}

fn stop_non_verifying_console(policy: Takeover, all_off: bool) -> (Engine, Instant, Duration) {
    let (mut engine, now) = setup();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    let console = config
        .device
        .iter_mut()
        .find(|device| device.role == "console_a")
        .unwrap();
    console.takeover = policy;
    assert!(!console.verify_standby);
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 8, 15, "84230004");
    frame(&mut engine, now, 8, 15, "822300");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    let takeover = now + Duration::from_secs(1);
    let (actions, reason) = if all_off {
        (
            engine.handle(Event::Command(Command::AllOff), takeover, wall()),
            "all_off",
        )
    } else {
        (frame(&mut engine, takeover, 4, 0, "04"), "taken_over")
    };
    let sent: Vec<_> = actions
        .into_iter()
        .filter(|action| matches!(action, Action::CecSend { to: 8, .. }))
        .collect();
    let mut expected = vec![];
    if policy == Takeover::CecPauseStandby {
        expected.push(Action::CecSend {
            to: 8,
            data: vec![0x41, 0x25],
        });
    }
    expected.extend([
        Action::CecSend {
            to: 8,
            data: vec![0x36],
        },
        Action::CecSend {
            to: 8,
            data: vec![0x8f],
        },
    ]);
    assert_eq!(sent, expected);
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    assert!(engine.decisions.iter().any(|decision| {
        decision.role.as_deref() == Some("console_a") && decision.reason == reason
    }));
    assert_no_standby_decision(&engine, "console_a");
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    (engine, takeover, settle)
}

#[test]
fn disabled_standby_verification_sends_each_sequence_once_without_retry_or_expiry() {
    for policy in [Takeover::CecStandby, Takeover::CecPauseStandby] {
        let (mut engine, takeover, settle) = stop_non_verifying_console(policy, false);
        for data in [vec![0x41, 0x25], vec![0x36], vec![0x8f]] {
            engine.handle(
                Event::SendResult {
                    to: 8,
                    data,
                    status: choregos::engine::SendStatus::Nack,
                    attempts: None,
                },
                takeover + Duration::from_millis(1),
                wall(),
            );
            assert_no_standby_decision(&engine, "console_a");
        }
        for attempt in 1..=u32::from(engine.config.timing.standby_retries) + 2 {
            let actions = engine.handle(Event::Tick, takeover + settle * attempt, wall());
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::CecSend { to: 8, .. }))
            );
            assert_no_standby_decision(&engine, "console_a");
            assert_eq!(engine.roles["console_a"].power, RolePower::Off);
        }
    }
}

#[test]
fn all_off_sends_non_verifying_console_sequence_once_without_retries() {
    for policy in [Takeover::CecStandby, Takeover::CecPauseStandby] {
        let (mut engine, stopped, settle) = stop_non_verifying_console(policy, true);
        for attempt in 1..=u32::from(engine.config.timing.standby_retries) + 2 {
            let actions = engine.handle(Event::Tick, stopped + settle * attempt, wall());
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::CecSend { to: 8, .. }))
            );
            assert_no_standby_decision(&engine, "console_a");
            assert_eq!(engine.roles["console_a"].power, RolePower::Off);
        }
    }
}

fn exhaust_standby_with_results(results: &[(u8, u8, bool)]) -> Engine {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    for attempt in 0..=engine.config.timing.standby_retries {
        let sent_at = takeover + settle * u32::from(attempt) + Duration::from_millis(1);
        for &(to, opcode, ack) in results {
            engine.handle(
                Event::SendResult {
                    to,
                    data: vec![opcode],
                    status: if ack {
                        choregos::engine::SendStatus::Ack
                    } else {
                        choregos::engine::SendStatus::Nack
                    },
                    attempts: None,
                },
                sent_at,
                wall(),
            );
            assert_no_standby_decision(&engine, "streamer");
        }
        engine.handle(
            Event::Tick,
            takeover + settle * (u32::from(attempt) + 1),
            wall(),
        );
        if attempt < engine.config.timing.standby_retries {
            assert_eq!(
                standby_expectation(&engine, "streamer").attempts,
                attempt + 1
            );
        }
    }
    engine
}

#[test]
fn all_nacked_standby_frames_record_target_absent_after_bounded_retries() {
    let engine = exhaust_standby_with_results(&[(4, 0x36, false), (4, 0x8f, false)]);
    assert_standby_unknown(&engine, "streamer", true);
    assert_eq!(engine.bus.entries[&4].power, BusPower::On);
}

#[test]
fn mixed_ack_standby_frames_without_power_report_remain_unconfirmed() {
    let engine = exhaust_standby_with_results(&[(4, 0x36, false), (4, 0x8f, true)]);
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn send_results_for_other_las_and_opcodes_do_not_count_as_standby_nacks() {
    let engine =
        exhaust_standby_with_results(&[(8, 0x36, false), (8, 0x8f, false), (4, 0x83, false)]);
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn missing_standby_send_results_do_not_imply_absence() {
    let engine = exhaust_standby_with_results(&[(4, 0x36, false)]);
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn repeated_standby_with_stale_nacks_still_records_target_absent() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    std::sync::Arc::make_mut(&mut engine.config)
        .timing
        .standby_retries = 0;
    let stopped = takeover + Duration::from_millis(1);
    engine.handle(
        Event::Command(Command::Standby("streamer".into())),
        stopped,
        wall(),
    );
    // Both the replaced verification's pair and the new pair finish after replacement.
    for opcode in [0x36, 0x8f, 0x36, 0x8f] {
        engine.handle(
            Event::SendResult {
                to: 4,
                data: vec![opcode],
                status: choregos::engine::SendStatus::Nack,
                attempts: None,
            },
            stopped,
            wall(),
        );
    }
    engine.handle(Event::Tick, stopped + settle, wall());
    assert_standby_unknown(&engine, "streamer", true);
}

#[test]
fn resync_nacks_during_verification_never_override_an_observed_ack() {
    // The extra 8F NACK belongs to resync, not to the pending standby pair.
    let engine =
        exhaust_standby_with_results(&[(4, 0x36, true), (4, 0x8f, false), (4, 0x8f, false)]);
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn raw_cec_data_accepts_fourteen_bytes_but_rejects_fifteen() {
    let (mut engine, now) = setup();
    for length in [14, 15] {
        let data = vec![0x44; length];
        let actions = engine.handle(
            Event::Command(Command::SendRaw {
                to: 4,
                data: data.clone(),
            }),
            now,
            wall(),
        );
        assert_eq!(
            actions.contains(&Action::CecSend { to: 4, data }),
            length == 14
        );
    }
}

#[test]
fn standby_and_transition_reports_cancel_takeover_verification() {
    for report in ["9001", "9002", "9003", "9D2100", "36"] {
        let (mut engine, takeover, settle) = takeover_from_streamer();
        frame(
            &mut engine,
            takeover + settle - Duration::from_millis(1),
            4,
            0,
            report,
        );
        assert!(matches!(
            engine.bus.entries[&4].power,
            BusPower::Standby | BusPower::Transition
        ));
        for interval in 1..=4 {
            let actions = engine.handle(Event::Tick, takeover + settle * interval, wall());
            assert!(!actions.contains(&Action::CecSend {
                to: 4,
                data: vec![0x36],
            }));
            assert_no_standby_decision(&engine, "streamer");
        }
    }
}

#[test]
fn rewoken_role_cancels_takeover_standby_verification() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    frame(
        &mut engine,
        takeover + settle - Duration::from_millis(1),
        4,
        0,
        "04",
    );
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    let actions = engine.handle(Event::Tick, takeover + settle, wall());
    assert!(!actions.contains(&Action::CecSend {
        to: 4,
        data: vec![0x36],
    }));
    assert_no_standby_decision(&engine, "streamer");
}

#[test]
fn pause_standby_config_parses() {
    let text = include_str!("../choregos.example.toml").replacen(
        "takeover = \"cec_standby\"",
        "takeover = \"cec_pause_standby\"",
        1,
    );
    let config = Config::parse(&text).unwrap();
    assert_eq!(config.device[0].takeover, Takeover::CecPauseStandby);
}

#[test]
fn pause_standby_takeover_retries_the_entire_directed_sequence() {
    let (mut engine, takeover, settle) =
        takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
    assert_eq!(engine.next_deadline(), Some(takeover + settle));
    let actions = engine.handle(Event::Tick, takeover + settle, wall());
    let sent: Vec<_> = actions
        .into_iter()
        .filter(|action| matches!(action, Action::CecSend { .. }))
        .collect();
    assert_eq!(sent, streamer_stop_actions(Takeover::CecPauseStandby));
    assert_eq!(standby_expectation(&engine, "streamer").attempts, 1);
}

#[test]
fn pause_standby_observed_standby_confirms_despite_nacked_trailing_query() {
    for report in ["9D2100", "9001"] {
        let (mut engine, takeover, settle) =
            takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
        engine.handle(
            Event::SendResult {
                to: 4,
                data: vec![0x36],
                status: choregos::engine::SendStatus::Ack,
                attempts: None,
            },
            takeover + Duration::from_millis(10),
            wall(),
        );
        frame(
            &mut engine,
            takeover + Duration::from_millis(20),
            4,
            0,
            report,
        );
        engine.handle(
            Event::SendResult {
                to: 4,
                data: vec![0x8f],
                status: choregos::engine::SendStatus::Nack,
                attempts: None,
            },
            takeover + Duration::from_millis(30),
            wall(),
        );
        assert_eq!(engine.bus.entries[&4].power, BusPower::Standby);
        for interval in 1..=4 {
            let actions = engine.handle(Event::Tick, takeover + settle * interval, wall());
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::CecSend { to: 4, .. }))
            );
            assert_no_standby_decision(&engine, "streamer");
            assert_eq!(engine.roles["streamer"].power, RolePower::Off);
            assert_eq!(engine.roles["console_a"].power, RolePower::On);
            assert_eq!(engine.intent.active_role.as_deref(), Some("console_a"));
        }
    }
}

#[test]
fn pause_standby_rewake_signals_cancel_verification() {
    for (to, data) in [(0, "04"), (0, "0D"), (15, "822100")] {
        let (mut engine, takeover, settle) =
            takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
        frame(
            &mut engine,
            takeover + Duration::from_millis(100),
            4,
            to,
            data,
        );
        assert_eq!(engine.bus.entries[&4].power, BusPower::On);
        assert_eq!(engine.roles["streamer"].power, RolePower::On);
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
        for interval in 1..=4 {
            let actions = engine.handle(Event::Tick, takeover + settle * interval, wall());
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::CecSend { to: 4, .. }))
            );
            assert_no_standby_decision(&engine, "streamer");
        }
    }
}

#[test]
fn pause_standby_nack_accounting_counts_all_three_frames_per_round() {
    for missing in [None, Some(0x41), Some(0x36), Some(0x8f)] {
        let (mut engine, takeover, settle) =
            takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
        for round in 0..=engine.config.timing.standby_retries {
            let sent_at = takeover + settle * u32::from(round) + Duration::from_millis(1);
            for action in streamer_stop_actions(Takeover::CecPauseStandby) {
                let Action::CecSend { to, data } = action else {
                    unreachable!()
                };
                if Some(data[0]) != missing {
                    engine.handle(
                        Event::SendResult {
                            to,
                            data,
                            status: choregos::engine::SendStatus::Nack,
                            attempts: None,
                        },
                        sent_at,
                        wall(),
                    );
                    assert_no_standby_decision(&engine, "streamer");
                }
            }
            engine.handle(
                Event::Tick,
                takeover + settle * (u32::from(round) + 1),
                wall(),
            );
        }
        assert_standby_unknown(&engine, "streamer", missing.is_none());
    }
}

#[test]
fn pause_standby_acked_standby_without_power_report_remains_unconfirmed() {
    let (mut engine, takeover, settle) =
        takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
    for round in 0..=engine.config.timing.standby_retries {
        let sent_at = takeover + settle * u32::from(round) + Duration::from_millis(1);
        for action in streamer_stop_actions(Takeover::CecPauseStandby) {
            let Action::CecSend { to, data } = action else {
                unreachable!()
            };
            engine.handle(
                Event::SendResult {
                    to,
                    status: if data == [0x36] {
                        choregos::engine::SendStatus::Ack
                    } else {
                        choregos::engine::SendStatus::Nack
                    },
                    attempts: None,
                    data,
                },
                sent_at,
                wall(),
            );
        }
        // Even an extra late query NACK cannot override the Standby ACK.
        engine.handle(
            Event::SendResult {
                to: 4,
                data: vec![0x8f],
                status: choregos::engine::SendStatus::Nack,
                attempts: None,
            },
            sent_at,
            wall(),
        );
        engine.handle(
            Event::Tick,
            takeover + settle * (u32::from(round) + 1),
            wall(),
        );
    }
    assert_eq!(engine.bus.entries[&4].power, BusPower::On);
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn all_off_uses_the_same_standby_verification() {
    let (mut engine, now) = setup();
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    let stopped = now + Duration::from_secs(1);
    engine.handle(Event::Command(Command::AllOff), stopped, wall());
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    assert_eq!(engine.next_deadline(), Some(stopped + settle));
    let actions = engine.handle(Event::Tick, stopped + settle, wall());
    assert_eq!(
        actions,
        [
            Action::CecSend {
                to: 4,
                data: vec![0x36],
            },
            Action::CecSend {
                to: 4,
                data: vec![0x8f],
            },
        ]
    );
    assert_eq!(standby_expectation(&engine, "streamer").attempts, 1);
}

#[test]
fn bridge_offline_clears_pending_standby_verification() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    engine.handle(Event::BridgeOffline, takeover, wall());
    engine.handle(Event::Tick, takeover + settle, wall());
    assert_no_standby_decision(&engine, "streamer");
    engine.handle(Event::BridgeOnline, takeover + settle, wall());
    engine.handle(Event::Tick, takeover + settle * 3, wall());
    assert_no_standby_decision(&engine, "streamer");
}

#[test]
fn silent_role_woken_only_by_physical_address_is_not_assumed_in_standby() {
    let (mut engine, now) = setup();
    std::sync::Arc::make_mut(&mut engine.config)
        .device
        .iter_mut()
        .find(|device| device.role == "console_a")
        .unwrap()
        .verify_standby = true;
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert_eq!(engine.bus.entries[&8].power, BusPower::Unknown);
    let takeover = now + Duration::from_secs(1);
    frame(&mut engine, takeover, 4, 0, "04");
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    let actions = engine.handle(Event::Tick, takeover + settle, wall());
    assert!(actions.windows(2).any(|pair| {
        pair == [
            Action::CecSend {
                to: 8,
                data: vec![0x36],
            },
            Action::CecSend {
                to: 8,
                data: vec![0x8f],
            },
        ]
    }));
    assert_eq!(standby_expectation(&engine, "console_a").attempts, 1);
}

#[test]
fn standby_verification_cancels_blocked_and_remapped_roles() {
    for blocked in [false, true] {
        let (mut engine, takeover, settle) = takeover_from_streamer();
        if blocked {
            frame(&mut engine, takeover, 11, 15, "84240004");
            frame(&mut engine, takeover, 11, 15, "870010FA");
            assert!(engine.identity.blocked.contains("streamer"));
        } else {
            // A differing physical address removes the old vendor match.
            frame(&mut engine, takeover, 4, 15, "84250004");
            assert!(!engine.identity.roles.contains_key("streamer"));
        }
        let actions = engine.handle(Event::Tick, takeover + settle, wall());
        assert!(!actions.contains(&Action::CecSend {
            to: 4,
            data: vec![0x36],
        }));
        assert_no_standby_decision(&engine, "streamer");
    }
}

#[test]
fn zero_standby_retries_records_unconfirmed_without_resending() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.timing.standby_retries = 0;
    engine.handle(
        Event::Command(Command::Standby("streamer".into())),
        takeover,
        wall(),
    );
    let actions = engine.handle(Event::Tick, takeover + settle, wall());
    assert!(!actions.contains(&Action::CecSend {
        to: 4,
        data: vec![0x36],
    }));
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn new_standby_replaces_pending_verification_for_same_address() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    let stopped = takeover + settle - Duration::from_millis(1);
    engine.handle(
        Event::Command(Command::Standby("streamer".into())),
        stopped,
        wall(),
    );
    engine.handle(Event::Tick, takeover + settle, wall());
    assert_no_standby_decision(&engine, "streamer");
    engine.handle(Event::Tick, stopped + settle, wall());
    assert_eq!(standby_expectation(&engine, "streamer").attempts, 1);
}

#[test]
fn verification_power_on_reply_never_takes_back_the_room_or_buffers_a_wake() {
    for resync in [false, true] {
        let (mut engine, takeover, settle) = takeover_from_streamer();
        let first_retry = takeover + settle;
        engine.handle(Event::Tick, first_retry, wall());
        if resync {
            engine.handle(
                Event::BridgeOnline,
                first_retry + Duration::from_millis(1),
                wall(),
            );
            assert!(engine.warming);
        }
        let actions = frame(
            &mut engine,
            first_retry + Duration::from_millis(2),
            4,
            0,
            "9000",
        );
        assert!(!engine.warming);
        assert_eq!(engine.bus.entries[&4].power, BusPower::On);
        assert_eq!(engine.roles["streamer"].power, RolePower::Off);
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_a"));
        assert!(!actions.contains(&Action::CecSend {
            to: 8,
            data: vec![0x36],
        }));
        // Resync defers missing-key identification by a second; drain that
        // read-only query before checking the next verification deadline.
        if resync {
            engine.handle(
                Event::Tick,
                first_retry + Duration::from_millis(1001),
                wall(),
            );
        }
        assert_eq!(engine.next_deadline(), Some(first_retry + settle));
        let actions = engine.handle(Event::Tick, first_retry + settle, wall());
        assert!(actions.contains(&Action::CecSend {
            to: 4,
            data: vec![0x36],
        }));
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
        assert_eq!(standby_expectation(&engine, "streamer").attempts, 2);
    }
}

#[test]
fn shadow_takeover_does_not_register_standby_verification() {
    let (mut engine, takeover, settle) = takeover_from_streamer_in_mode(Mode::Shadow);
    for interval in 1..=4 {
        engine.handle(Event::Tick, takeover + settle * interval, wall());
        assert_no_standby_decision(&engine, "streamer");
    }
    engine.handle(
        Event::Command(Command::SetMode(Mode::Active)),
        takeover + settle * 4,
        wall(),
    );
    engine.handle(Event::Tick, takeover + settle * 5, wall());
    assert_no_standby_decision(&engine, "streamer");
}

#[test]
fn switching_to_shadow_clears_pending_standby_verification() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    engine.handle(
        Event::Command(Command::SetMode(Mode::Shadow)),
        takeover,
        wall(),
    );
    engine.handle(Event::Tick, takeover + settle, wall());
    assert_no_standby_decision(&engine, "streamer");
    engine.handle(
        Event::Command(Command::SetMode(Mode::Active)),
        takeover + settle,
        wall(),
    );
    engine.handle(Event::Tick, takeover + settle * 2, wall());
    assert_no_standby_decision(&engine, "streamer");
}

#[test]
fn config_reload_always_clears_pending_standby_verification() {
    for change in ["none", "policy", "identity", "shadow"] {
        let (mut engine, takeover, _) = takeover_from_streamer();
        let mut config = (*engine.config).clone();
        match change {
            "policy" => config.device[0].takeover = choregos::config::Takeover::None,
            "identity" => config.device[0].matches.vendor = Some("FFFFFF".into()),
            "shadow" => config.mode = Mode::Shadow,
            _ => {}
        }
        engine.handle(
            Event::ConfigReloaded(std::sync::Arc::new(config)),
            takeover,
            wall(),
        );
        engine.handle(Event::Tick, takeover + Duration::from_secs(3), wall());
        assert_no_standby_decision(&engine, "streamer");
    }
}

#[test]
fn off_timer_is_cancelled_by_wake() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now + Duration::from_secs(1), 4, 15, "36");
    frame(&mut engine, now + Duration::from_secs(2), 4, 0, "04");
    assert!(
        !engine
            .handle(Event::Tick, now + Duration::from_secs(5), wall())
            .iter()
            .any(|a| *a == Action::TvOff || service(a, "turn_off"))
    );
}

#[test]
fn warming_blocks_power_until_reply_or_timeout() {
    let (mut engine, now) = setup();
    let startup = engine.handle(Event::BridgeOnline, now, wall());
    assert_eq!(
        startup
            .iter()
            .filter(|a| matches!(a, Action::Resync))
            .count(),
        1
    );
    assert!(
        engine
            .handle(
                Event::Command(Command::Takeover("streamer".into())),
                now,
                wall()
            )
            .is_empty()
    );
    assert!(engine.warming);
    engine.handle(Event::Tick, now + Duration::from_secs(3), wall());
    assert!(!engine.warming);
    assert!(
        engine
            .handle(
                Event::Command(Command::Takeover("streamer".into())),
                now + Duration::from_secs(3),
                wall()
            )
            .contains(&Action::WakeTv)
    );
    engine.handle(Event::BridgeOnline, now + Duration::from_secs(4), wall());
    frame(&mut engine, now + Duration::from_secs(4), 4, 0, "9000");
    assert!(!engine.warming);
}

#[test]
fn presence_misses_require_unanswered_polls_and_any_frame_resets() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    frame(&mut engine, now, 8, 15, "47436F6E736F6C652041");
    frame(&mut engine, now, 8, 15, "822300");
    let identity = engine.bus.entries[&8].clone();
    assert_eq!(identity.power, BusPower::On);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(5), wall())
            .contains(&Action::PresencePoll { la: 8 })
    );
    engine.handle(Event::Tick, now + Duration::from_secs(10), wall());
    frame(&mut engine, now + Duration::from_secs(11), 8, 0, "");
    engine.handle(Event::Tick, now + Duration::from_secs(15), wall());
    engine.handle(Event::Tick, now + Duration::from_secs(20), wall());
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert_eq!(engine.bus.entries[&8].power, BusPower::On);
    engine.handle(Event::Tick, now + Duration::from_secs(25), wall());
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    assert!(
        engine
            .decisions
            .iter()
            .any(|d| d.reason == "presence_timeout")
    );
    let entry = &engine.bus.entries[&8];
    assert_eq!(entry.power, BusPower::Unknown);
    assert_eq!(entry.physical, identity.physical);
    assert_eq!(entry.osd, identity.osd);
    assert_eq!(entry.vendor, identity.vendor);
    assert_eq!(entry.identified, identity.identified);
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert!(
        !engine
            .handle(Event::Tick, now + Duration::from_secs(30), wall())
            .iter()
            .any(|a| matches!(a, Action::PresencePoll { .. }))
    );
    frame(&mut engine, now + Duration::from_secs(31), 8, 15, "822300");
    assert_eq!(engine.bus.entries[&8].power, BusPower::On);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
}

#[test]
fn conflict_blocks_power_and_resolves_after_address_replacement() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 8, 15, "84240004");
    frame(&mut engine, now, 8, 15, "870010FA");
    frame(&mut engine, now, 8, 0, "474170706C65205456");
    assert_eq!(engine.identity.conflicts.len(), 1);
    assert!(!frame(&mut engine, now, 4, 0, "04").contains(&Action::WakeTv));
    let resolved = frame(&mut engine, now, 8, 15, "84250004");
    assert!(engine.identity.conflicts.is_empty());
    assert!(resolved.contains(&Action::WakeTv));
    assert_eq!(
        engine
            .decisions
            .iter()
            .map(|row| row.reason.as_str())
            .collect::<Vec<_>>(),
        ["conflict_resolved", "identity_replaced", "ImageViewOn"]
    );
    assert!(!frame(&mut engine, now, 4, 0, "04").contains(&Action::WakeTv));
}

#[test]
fn fake_tv_and_volume_mute_are_address_scoped() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    assert_eq!(
        frame(&mut engine, now, 4, 0, "8F"),
        vec![Action::CecSend {
            to: 4,
            data: vec![0x90, 0]
        }]
    );
    assert!(frame(&mut engine, now, 4, 5, "8F").is_empty());
    assert_eq!(
        frame(&mut engine, now, 4, 0, "9F"),
        vec![Action::CecSend {
            to: 4,
            data: vec![0x9e, 5]
        }]
    );
    let sonos = engine.config.sonos.entity.clone();
    ha(&mut engine, now, sonos, "playing", None);
    assert!(
        frame(&mut engine, now, 4, 5, "4443")
            .iter()
            .any(|a| service(a, "toggle"))
    );
    assert!(frame(&mut engine, now, 4, 1, "4441").is_empty());
    assert!(frame(&mut engine, now, 4, 0, "45").is_empty());
}

#[test]
fn preset_uses_injected_timezone_and_existing_receiver_source_is_preserved() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    let receiver = engine.config.receiver.entity.clone();
    let mut attrs = BTreeMap::new();
    attrs.insert("source".into(), Value::String("Streamer".into()));
    engine.handle(
        Event::HaState {
            entity: receiver,
            state: "on".into(),
            attrs,
            changed: None,
            updated: None,
        },
        now,
        wall(),
    );
    let tv = engine.config.tv.entity.clone();
    ha(&mut engine, now, tv, "on", None);
    let actions = frame(&mut engine, now, 4, 0, "04");
    assert!(!actions.contains(&Action::WakeTv));
    assert!(!actions.iter().any(|a| service(a, "turn_on")));
    let settled = engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    assert_eq!(settled.len(), 1);
    assert!(matches!(&settled[0], Action::HaCall { domain, entity, .. }
        if domain == "script" && entity == "script.listening_day"));
}

#[test]
fn on_signal_before_identity_is_retained_without_retriggering_on_chatter() {
    let (mut engine, now) = setup();
    assert!(!frame(&mut engine, now, 4, 0, "04").contains(&Action::WakeTv));
    identify_atv(&mut engine, now + Duration::from_millis(10));
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert!(frame(&mut engine, now + Duration::from_secs(1), 4, 0, "").is_empty());
}

#[test]
fn config_reload_reinterrogates_and_discards_removed_roles() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    let mut config = (*engine.config).clone();
    config.device.retain(|d| d.role != "streamer");
    let actions = engine.handle(
        Event::ConfigReloaded(std::sync::Arc::new(config)),
        now,
        wall(),
    );
    assert!(!engine.roles.contains_key("streamer"));
    assert!(engine.warming);
    assert!(actions.is_empty());
}

#[test]
fn room_off_deadline_only_exposes_an_actionable_release() {
    for mode in [Mode::Active, Mode::Shadow] {
        let (mut engine, now) = setup();
        std::sync::Arc::make_mut(&mut engine.config).mode = mode;
        identify_atv(&mut engine, now);
        frame(&mut engine, now, 4, 0, "04");
        assert_eq!(engine.off_deadline(), None);
        let delay = Duration::from_secs(engine.config.timing.off_delay_s);
        frame(&mut engine, now, 4, 0, "36");
        assert_eq!(engine.off_deadline(), Some(now + delay));
        frame(&mut engine, now, 4, 0, "04");
        assert_eq!(engine.off_deadline(), None);
        engine.roles.get_mut("kodi").unwrap().power = RolePower::On;
        frame(&mut engine, now, 4, 0, "36");
        assert_eq!(engine.off_deadline(), None, "another role is still On");
        engine.handle(Event::Command(Command::Standby("kodi".into())), now, wall());
        assert_eq!(engine.off_deadline(), Some(now + delay));
        let actions = engine.handle(Event::Tick, now + delay, wall());
        assert!(actions.contains(&Action::TvOff));
        assert_eq!(engine.off_deadline(), None);
        engine.handle(Event::Command(Command::AllOff), now + delay, wall());
        assert_eq!(engine.off_deadline(), Some(now + delay * 2));
    }
}

#[test]
fn manual_resync_guards_boundaries_and_records_sent_shadow_actions() {
    for mode in [Mode::Active, Mode::Shadow] {
        let (mut engine, now) = setup();
        std::sync::Arc::make_mut(&mut engine.config).mode = mode;
        engine.bus.restore(vec![restored_identity(4, 0x2100)], now);
        let actions = engine.handle(Event::Command(Command::Resync), now, wall());
        assert_eq!(
            actions,
            vec![
                Action::Resync,
                Action::Identify {
                    la: 4,
                    queries: IdentifyQueries {
                        physical: true,
                        vendor: false,
                        osd: false
                    }
                },
            ]
        );
        assert!(engine.warming);
        assert_eq!(engine.decisions.len(), 1);
        let row = &engine.decisions[0];
        assert_eq!(row.reason, "command_resync");
        assert_eq!(
            row.trigger,
            Trigger::Command {
                command: Command::Resync
            }
        );
        assert_eq!(row.actions, actions);
        assert_eq!(row.role, None);
        assert!(!row.would);
        assert_eq!(row.verdict, Verdict::None);
        assert!(row.expectations.is_empty());
        assert!(actions.iter().all(|a| a.allowed_in_shadow()));
        let rejected = engine.handle(
            Event::Command(Command::Resync),
            now + Duration::from_millis(4900),
            wall(),
        );
        assert!(rejected.is_empty());
        assert!(engine.decisions.is_empty());
        let accepted = engine.handle(
            Event::Command(Command::Resync),
            now + Duration::from_secs(5),
            wall(),
        );
        assert_eq!(accepted, actions);
        assert!(engine.warming);
        assert_eq!(engine.decisions[0].reason, "command_resync");
        engine.handle(Event::BridgeOffline, now + Duration::from_secs(6), wall());
        assert!(
            engine
                .handle(
                    Event::Command(Command::Resync),
                    now + Duration::from_secs(10),
                    wall()
                )
                .is_empty()
        );
        assert!(engine.decisions.is_empty());
        assert!(!engine.bridge_online);
    }
}

#[test]
fn manual_resync_records_one_command_after_discarding_prior_holds() {
    let (mut engine, start) = startup_unbound_source(None);
    let actions = verdict_event(&mut engine, start, 5000, Event::Command(Command::Resync));
    assert!(actions.contains(&Action::Resync));
    assert_eq!(
        engine
            .decisions
            .iter()
            .map(|row| row.reason.as_str())
            .collect::<Vec<_>>(),
        ["startup_source_ignored", "command_resync"]
    );
    let command = &engine.decisions[1];
    assert_eq!(
        command.trigger,
        Trigger::Command {
            command: Command::Resync
        }
    );
    assert_eq!(command.actions, actions);
    assert!(engine.warming);
}

fn assert_resync_preserves_command_transition(
    mode: Mode,
    reconnect: bool,
    role: &str,
    command: Command,
) {
    let (mut engine, now) = setup();
    std::sync::Arc::make_mut(&mut engine.config).mode = mode;
    if role == "console_a" {
        for data in ["84230004", "870009BF", "47436F6E736F6C652041"] {
            frame(&mut engine, now, 8, 15, data);
        }
    } else {
        identify_atv(&mut engine, now);
        frame(&mut engine, now, 4, 0, "04");
    }
    engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    assert_eq!(engine.roles[role].power, RolePower::On);
    let takeover = matches!(command, Command::Takeover(_));
    if takeover {
        frame(&mut engine, now + Duration::from_secs(8), 4, 0, "36");
        assert_eq!(engine.roles[role].power, RolePower::Off);
    }
    engine.handle(
        Event::Command(command),
        now + Duration::from_secs(10),
        wall(),
    );
    for seconds in 11..60 {
        engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
    }
    let power = if takeover {
        RolePower::On
    } else {
        RolePower::Off
    };
    assert_eq!(engine.roles[role].power, power);
    let intent = engine.intent.clone();
    let at = now + Duration::from_secs(60);
    let event = if reconnect {
        engine.handle(Event::BridgeOffline, at - Duration::from_secs(1), wall());
        Event::BridgeOnline
    } else {
        Event::Command(Command::Resync)
    };
    assert_eq!(engine.handle(event, at, wall()), [Action::Resync]);
    if role == "console_a" {
        assert!(frame(&mut engine, at + Duration::from_millis(300), 8, 0, "9001").is_empty());
        assert!(engine.decisions.is_empty());
    }
    for seconds in [3, 7] {
        let actions = engine.handle(Event::Tick, at + Duration::from_secs(seconds), wall());
        assert!(
            actions.is_empty(),
            "{mode:?}, reconnect={reconnect}, {role}: {actions:?}"
        );
        assert!(engine.decisions.is_empty(), "{:?}", engine.decisions);
        assert_eq!(engine.roles[role].power, power);
        assert_eq!(engine.intent, intent);
        assert!(!engine.warming);
    }
}

#[test]
fn resync_preserves_command_transitions_without_replaying_consumed_signals() {
    for mode in [Mode::Active, Mode::Shadow] {
        for reconnect in [false, true] {
            for (role, command) in [
                ("console_a", Command::AllOff),
                ("streamer", Command::AllOff),
                ("streamer", Command::Standby("streamer".into())),
                ("streamer", Command::Takeover("streamer".into())),
            ] {
                assert_resync_preserves_command_transition(mode, reconnect, role, command);
            }
        }
    }
}

#[test]
fn a_new_signal_during_resync_warmup_replays_after_the_guard_clears() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    engine.handle(Event::Command(Command::Resync), now, wall());
    assert!(frame(&mut engine, now + Duration::from_millis(100), 4, 0, "04").is_empty());
    assert!(engine.warming);
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(3), wall());
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert!(actions.contains(&Action::WakeTv));
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(engine.decisions[0].reason, "resync_complete");
}

#[test]
fn room_off_deadline_waits_for_warmup_but_uses_off_at_after_an_early_reply() {
    for delay in [1, 10] {
        let (mut engine, now) = setup();
        std::sync::Arc::make_mut(&mut engine.config)
            .timing
            .off_delay_s = delay;
        identify_atv(&mut engine, now);
        engine.handle(Event::Command(Command::AllOff), now, wall());
        let deadline = now + Duration::from_secs(delay);
        assert_eq!(engine.off_deadline(), Some(deadline));
        engine.handle(Event::ConfigReloaded(engine.config.clone()), now, wall());
        assert!(engine.warming);
        assert_eq!(
            engine.off_deadline(),
            Some(deadline.max(now + Duration::from_secs(3)))
        );
        frame(&mut engine, now + Duration::from_millis(500), 4, 0, "9001");
        assert!(!engine.warming);
        assert_eq!(engine.off_deadline(), Some(deadline));
    }
}

#[test]
fn unchanged_reload_preserves_buffered_wake() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    engine.handle(Event::ConfigReloaded(engine.config.clone()), now, wall());
    frame(&mut engine, now, 4, 0, "04");
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    engine.handle(
        Event::ConfigReloaded(engine.config.clone()),
        now + Duration::from_secs(1),
        wall(),
    );
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert!(actions.contains(&Action::WakeTv));
    assert_eq!(engine.decisions[0].reason, "resync_complete");
}

#[test]
fn reload_drops_previous_signals_even_when_another_role_binds_that_address() {
    let (mut engine, now) = setup();
    let mut config = (*engine.config).clone();
    config
        .device
        .retain(|d| ["console_a", "console_b"].contains(&d.role.as_str()));
    let other = config
        .device
        .iter_mut()
        .find(|d| d.role == "console_b")
        .unwrap();
    other.matches.vendor = None;
    other.matches.osd = None;
    other.matches.physical = Some("2.5.0.0".into());
    engine.handle(Event::ConfigReloaded(config.clone().into()), now, wall());
    frame(&mut engine, now, 8, 15, "84230004");
    frame(&mut engine, now, 11, 15, "84250004");
    frame(&mut engine, now, 11, 0, "36");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    for device in &mut config.device {
        device.matches.physical = Some(
            if device.role == "console_a" {
                "2.5.0.0"
            } else {
                "2.3.0.0"
            }
            .into(),
        );
    }
    engine.handle(
        Event::ConfigReloaded(config.into()),
        now + Duration::from_secs(1),
        wall(),
    );
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(engine.identity.roles["console_b"], 8);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert!(!actions.contains(&Action::WakeTv));
}

fn reload_binding_does_not_replay_previous_address(with_cec_off: bool) {
    let (mut engine, now) = setup();
    let mut config = (*engine.config).clone();
    config.device.retain(|d| d.role == "console_a");
    engine.handle(Event::ConfigReloaded(config.clone().into()), now, wall());
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert!(frame(&mut engine, now, 8, 0, "04").is_empty());
    assert!(engine.decisions.is_empty());
    frame(&mut engine, now, 11, 15, "84250004");
    frame(&mut engine, now, 11, 0, "36");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    config.device[0].matches.physical = Some("2.5.0.0".into());
    engine.handle(
        Event::ConfigReloaded(config.clone().into()),
        now + Duration::from_secs(1),
        wall(),
    );
    engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    if with_cec_off {
        frame(&mut engine, now + Duration::from_secs(5), 11, 0, "36");
    }
    engine.handle(Event::Tick, now + Duration::from_secs(7), wall());
    config.device[0].matches.physical = Some("2.3.0.0".into());
    engine.handle(
        Event::ConfigReloaded(config.into()),
        now + Duration::from_secs(8),
        wall(),
    );
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(11), wall());
    assert_eq!(
        engine.roles["console_a"].power,
        RolePower::Off,
        "stale buffered On replayed: {:?}; actions: {actions:?}",
        engine.decisions
    );
    assert!(!actions.contains(&Action::WakeTv));
    assert!(engine.decisions.is_empty());
}

#[test]
fn reload_binding_discards_old_on_after_unbinding() {
    let (mut engine, now) = setup();
    let mut config = (*engine.config).clone();
    config.device.retain(|d| d.role == "console_a");
    engine.handle(Event::ConfigReloaded(config.clone().into()), now, wall());
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert!(frame(&mut engine, now, 8, 0, "04").is_empty());
    assert!(engine.decisions.is_empty());
    config.device[0].matches.physical = Some("6.0.0.0".into());
    engine.handle(
        Event::ConfigReloaded(config.clone().into()),
        now + Duration::from_secs(1),
        wall(),
    );
    engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert!(!engine.warming);
    assert!(!engine.identity.roles.contains_key("console_a"));
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    engine.handle(
        Event::Command(Command::AllOff),
        now + Duration::from_secs(5),
        wall(),
    );
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    engine.handle(Event::Tick, now + Duration::from_secs(8), wall());
    config.device[0].matches.physical = Some("2.3.0.0".into());
    engine.handle(
        Event::ConfigReloaded(config.into()),
        now + Duration::from_secs(9),
        wall(),
    );
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(12), wall());
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert_eq!(
        engine.roles["console_a"].power,
        RolePower::Off,
        "stale buffered On replayed: {:?}; actions: {actions:?}",
        engine.decisions
    );
    assert!(!actions.contains(&Action::WakeTv));
    assert!(engine.decisions.is_empty());
}

#[test]
fn reload_binding_discards_old_on_without_cec_off() {
    reload_binding_does_not_replay_previous_address(false);
}

#[test]
fn reload_binding_discards_old_on_with_cec_off() {
    reload_binding_does_not_replay_previous_address(true);
}

#[test]
fn replacing_a_logical_address_releases_its_previous_physical_role() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84240004");
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    assert!(engine.decisions.iter().any(|d| d.reason == "identity_lost"));
}

#[test]
fn bridge_resync_defers_due_polls_without_spinning_or_losing_roles() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    engine.handle(Event::BridgeOffline, now + Duration::from_secs(3), wall());
    assert!(!engine.bridge_online);
    engine.handle(Event::BridgeOnline, now + Duration::from_secs(4), wall());
    assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(5)));
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(4), wall())
            .is_empty()
    );
    let identification = engine.handle(Event::Tick, now + Duration::from_secs(5), wall());
    assert!(
        identification
            .iter()
            .all(|action| matches!(action, Action::Identify { .. }))
    );
    assert!(!identification.is_empty());
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(5), wall())
            .is_empty()
    );
    assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(7)));
    engine.handle(Event::Tick, now + Duration::from_secs(7), wall());
    assert!(!engine.warming);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert!(
        engine
            .next_deadline()
            .is_some_and(|d| d > now + Duration::from_secs(7))
    );
}

#[test]
fn switching_to_shadow_keeps_pending_timer_but_suppresses_its_effects() {
    use choregos::{runtime::executor::suppressed, state::Mode};
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now + Duration::from_secs(1), 4, 15, "36");
    engine.handle(
        Event::Command(Command::SetMode(Mode::Shadow)),
        now + Duration::from_secs(2),
        wall(),
    );
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().all(|a| suppressed(engine.mode(), a)));
    assert_eq!(
        actions,
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn taken_over_sources_cannot_hold_the_room_on_without_standby_reports() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 1, 0, "474B6F6469");
    frame(&mut engine, now, 1, 15, "822200");
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    assert_eq!(engine.roles["kodi"].power, RolePower::Off);
    assert!(engine.decisions.iter().any(|d| d.reason == "taken_over"));
    frame(&mut engine, now + Duration::from_secs(1), 4, 0, "36");
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(
        actions,
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn bridge_offline_pauses_presence_and_resync_resets_outstanding_misses() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    engine.handle(Event::Tick, now + Duration::from_secs(5), wall());
    engine.handle(Event::BridgeOffline, now + Duration::from_secs(6), wall());
    for second in [10, 15, 20, 25, 30] {
        assert!(
            engine
                .handle(Event::Tick, now + Duration::from_secs(second), wall())
                .iter()
                .all(|action| matches!(action, Action::Identify { .. }))
        );
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
    }
    engine.handle(Event::BridgeOnline, now + Duration::from_secs(31), wall());
    frame(&mut engine, now + Duration::from_secs(31), 8, 0, "9000");
    engine.handle(Event::Tick, now + Duration::from_secs(35), wall());
    engine.handle(Event::Tick, now + Duration::from_secs(40), wall());
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
}

#[test]
fn a_physical_device_reclaiming_another_la_evicts_the_old_identity() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84210004");
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "870010FA");
    frame(
        &mut engine,
        now + Duration::from_secs(1),
        8,
        0,
        "474170706C65205456",
    );
    assert!(!engine.bus.entries.contains_key(&4));
    assert!(engine.identity.conflicts.is_empty());
    assert_eq!(engine.identity.roles["streamer"], 8);
    frame(&mut engine, now + Duration::from_secs(2), 8, 0, "04");
    frame(&mut engine, now + Duration::from_secs(3), 8, 0, "36");
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(6), wall()),
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn unrelated_conflicts_do_not_cancel_takeover_settle_or_release() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    for (la, physical) in [(8, "84240004"), (11, "84250004")] {
        frame(&mut engine, now, la, 15, physical);
        frame(&mut engine, now, la, 15, "87080046");
    }
    assert!(engine.identity.blocked.contains("console_b"));
    let settled = engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    assert!(settled.iter().any(|a| service(a, "select_source")));
    frame(&mut engine, now + Duration::from_secs(3), 4, 0, "36");
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(6), wall()),
        [
            Action::Identify {
                la: 11,
                queries: IdentifyQueries {
                    physical: false,
                    vendor: false,
                    osd: true
                },
            },
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn retained_online_defers_but_preserves_both_pending_timer_classes() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    engine.handle(Event::BridgeOnline, now + Duration::from_secs(1), wall());
    let settle = engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert!(settle.iter().any(|a| service(a, "select_source")));
    assert!(
        settle
            .iter()
            .any(|a| matches!(a, Action::HaCall { domain, .. } if domain == "script"))
    );
    frame(&mut engine, now + Duration::from_secs(5), 4, 0, "36");
    engine.handle(Event::BridgeOnline, now + Duration::from_secs(6), wall());
    let off = engine.handle(Event::Tick, now + Duration::from_secs(9), wall());
    assert_eq!(
        off,
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn quick_rewake_ignores_ha_on_values_stale_from_before_our_off_actions() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    for entity in [
        engine.config.tv.entity.clone(),
        engine.config.receiver.entity.clone(),
    ] {
        ha(&mut engine, now, entity, "on", None);
    }
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now + Duration::from_secs(1), 4, 0, "36");
    engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(engine.intent.power, RoomPower::Off);
    assert_eq!(engine.ha[&engine.config.tv.entity].state, "on");
    assert_eq!(engine.ha[&engine.config.receiver.entity].state, "on");
    let wake = frame(&mut engine, now + Duration::from_millis(4001), 4, 0, "04");
    assert!(wake.contains(&Action::WakeTv));
    assert!(wake.iter().any(|a| service(a, "turn_on")));
}

#[test]
fn restart_with_room_on_uses_ha_cache_until_intent_is_known() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    for entity in [
        engine.config.tv.entity.clone(),
        engine.config.receiver.entity.clone(),
    ] {
        ha(&mut engine, now, entity, "on", None);
    }
    assert_eq!(engine.intent.power, RoomPower::Unknown);
    let actions = frame(&mut engine, now, 4, 0, "04");
    assert!(!actions.contains(&Action::WakeTv));
    assert!(!actions.iter().any(|action| service(action, "turn_on")));
    assert_eq!(engine.intent.power, RoomPower::On);
}

#[test]
fn fake_tv_never_answers_unregistered_senders_and_can_delegate_directed_replies() {
    let (mut engine, now) = setup();
    for query in ["8F", "9F", "46", "91"] {
        assert!(frame(&mut engine, now, 15, 0, query).is_empty());
    }
    identify_atv(&mut engine, now);
    std::sync::Arc::make_mut(&mut engine.config).fake_tv.replies = false;
    for query in ["8F", "9F", "46", "91"] {
        assert!(frame(&mut engine, now, 4, 0, query).is_empty());
    }
}

#[test]
fn fake_tv_never_answers_request_active_source_even_with_known_source() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 15, "822100");
    assert_eq!(engine.bus.active_source, Some(0x2100));
    for replies in [true, false] {
        std::sync::Arc::make_mut(&mut engine.config).fake_tv.replies = replies;
        let actions = frame(&mut engine, now, 1, 15, "85");
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::CecSend { .. }))
        );
        assert_eq!(engine.bus.active_source, Some(0x2100));
        assert_eq!(engine.roles["streamer"].power, RolePower::On);
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    }
}

#[test]
fn preset_observes_wall_clock_steps_independently_of_monotonic_time() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    let stepped_wall = "2026-10-25T21:30:00Z".parse().unwrap();
    let actions = engine.handle(Event::Tick, now + Duration::from_secs(2), stepped_wall);
    assert!(actions.iter().any(
        |a| matches!(a, Action::HaCall { entity, .. } if entity == "script.listening_evening")
    ));
}

#[test]
fn manual_takeover_actions_are_recorded_once_not_as_a_duplicate_command_decision() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    engine.handle(
        Event::Command(Command::Takeover("streamer".into())),
        now,
        wall(),
    );
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(engine.decisions[0].reason, "manual_takeover");
}

#[test]
fn ha_changed_prefers_ha_then_stamps_transitions_but_not_attribute_updates() {
    let (mut engine, now) = setup();
    let entity = engine.config.tv.entity.clone();
    let provided = wall() - chrono::Duration::minutes(5);
    ha(&mut engine, now, entity.clone(), "on", Some(provided));
    assert_eq!(engine.ha[&entity].changed, Some(provided));

    ha(&mut engine, now, entity.clone(), "off", None);
    assert_eq!(engine.ha[&entity].changed, Some(wall()));

    let attrs = BTreeMap::from([("volume_level".into(), serde_json::json!(0.5))]);
    engine.handle(
        Event::HaState {
            entity: entity.clone(),
            state: "off".into(),
            attrs: attrs.clone(),
            changed: None,
            updated: None,
        },
        now,
        wall() + chrono::Duration::seconds(1),
    );
    assert_eq!(engine.ha[&entity].changed, Some(wall()));
    assert_eq!(engine.ha[&entity].attrs, attrs);

    ha(&mut engine, now, entity.clone(), "off", Some(provided));
    assert_eq!(engine.ha[&entity].changed, Some(provided));
}

#[test]
fn room_off_preserves_observed_ha_states_and_timestamps() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    let observed = wall() - chrono::Duration::minutes(5);
    for (entity, state) in [
        (engine.config.tv.entity.clone(), "on"),
        (engine.config.receiver.entity.clone(), "off"),
    ] {
        ha(&mut engine, now, entity, state, Some(observed));
    }
    frame(&mut engine, now, 8, 15, "36");
    let delay = Duration::from_secs(engine.config.timing.off_delay_s);
    let expired = wall() + chrono::Duration::from_std(delay).unwrap();
    engine.handle(Event::Tick, now + delay, expired);
    for (entity, state) in [
        (&engine.config.tv.entity, "on"),
        (&engine.config.receiver.entity, "off"),
    ] {
        assert_eq!(engine.ha[entity].state, state);
        assert_eq!(engine.ha[entity].changed, Some(observed));
    }
}

#[test]
fn missing_vendor_retries_on_ticks_and_releases_buffered_active_source() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(1);
    frame(&mut engine, now, 4, 15, "84210004");
    frame(&mut engine, now, 4, 0, "4753747265616D6572");
    frame(&mut engine, now, 4, 15, "822100");
    assert!(!engine.bus.entries[&4].identified);
    assert!(!engine.identity.roles.contains_key("streamer"));
    let retry = Duration::from_secs(engine.config.timing.identify_retry_s);
    let vendor_only = Action::Identify {
        la: 4,
        queries: IdentifyQueries {
            vendor: true,
            ..IdentifyQueries::default()
        },
    };
    for interval in 1..=3 {
        let due = now + retry * ((1 << interval) - 1);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(
            engine
                .handle(Event::Tick, due - Duration::from_millis(1), wall())
                .is_empty()
        );
        assert_eq!(
            engine.handle(Event::Tick, due, wall()).as_slice(),
            std::slice::from_ref(&vendor_only)
        );
    }
    let actions = frame(&mut engine, now + retry * 7, 4, 15, "870010FA");
    assert!(engine.bus.entries[&4].identified);
    assert_eq!(engine.identity.roles["streamer"], 4);
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert!(actions.contains(&Action::WakeTv));
    assert_eq!(engine.decisions[0].reason, "ActiveSource");
    assert!(
        !engine
            .handle(Event::Tick, now + retry * 8, wall())
            .iter()
            .any(|action| matches!(action, Action::Identify { .. }))
    );
}

#[test]
fn identification_requirements_follow_config_reload_without_optional_vendor_queries() {
    let now = Instant::now();
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config
        .device
        .retain(|device| device.matches.vendor.is_none());
    let mut engine = Engine::new(config.clone(), now, vec![], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    frame(&mut engine, now, 1, 15, "84220001");
    frame(&mut engine, now, 1, 0, "474B6F6469");
    assert!(engine.bus.entries[&1].identified);
    let retry = Duration::from_secs(config.timing.identify_retry_s);
    assert!(engine.handle(Event::Tick, now + retry, wall()).is_empty());
    let with_vendor = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    engine.handle(
        Event::ConfigReloaded(std::sync::Arc::new(with_vendor)),
        now + retry,
        wall(),
    );
    assert!(!engine.bus.entries[&1].identified);
    assert_eq!(
        engine.handle(Event::Tick, now + retry, wall()),
        [Action::Identify {
            la: 1,
            queries: IdentifyQueries {
                vendor: true,
                ..IdentifyQueries::default()
            },
        }]
    );
    engine.handle(
        Event::ConfigReloaded(std::sync::Arc::new(config)),
        now + retry,
        wall(),
    );
    assert!(engine.bus.entries[&1].identified);
    assert!(
        !engine
            .handle(Event::Tick, now + retry * 2, wall())
            .iter()
            .any(|action| matches!(action, Action::Identify { .. }))
    );
}

#[test]
fn identify_queries_only_missing_keys_but_manual_identify_requests_all() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(1);
    assert_eq!(
        frame(&mut engine, now, 4, 15, "870010FA"),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                vendor: false,
                osd: true
            },
        }]
    );
    frame(&mut engine, now, 4, 0, "4753747265616D6572");
    let retry = Duration::from_secs(engine.config.timing.identify_retry_s);
    assert_eq!(
        engine.handle(Event::Tick, now + retry, wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                ..IdentifyQueries::default()
            },
        }]
    );
    assert_eq!(
        engine.handle(
            Event::Command(Command::Identify(4)),
            now + retry + Duration::from_secs(1),
            wall(),
        ),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries::ALL
        },]
    );
    for la in [0, 15] {
        assert!(
            engine
                .handle(
                    Event::Command(Command::Identify(la)),
                    now + retry + Duration::from_secs(1),
                    wall(),
                )
                .is_empty()
        );
        frame(
            &mut engine,
            now + retry + Duration::from_secs(1),
            la,
            15,
            "870010FA",
        );
    }
    let actions = engine.handle(Event::Tick, now + retry * 2, wall());
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Identify { la: 0 | 15, .. }))
    );
}

fn restored_identity(la: u8, physical: u16) -> choregos::cec::bus::LearnedIdentity {
    choregos::cec::bus::LearnedIdentity {
        la,
        physical: Some(physical),
        vendor: Some(0x0010fa),
        osd: Some("Streamer".into()),
        device_type: Some(4),
        confirmed_at: wall(),
    }
}

#[test]
fn forgetting_a_restored_entry_removes_its_identification_retries_in_both_modes() {
    for mode in [Mode::Shadow, Mode::Active] {
        let now = Instant::now();
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        config.mode = mode;
        let mut engine = Engine::new(config, now, vec![restored_identity(3, 0x2500)], 1);
        engine.handle(Event::BridgeOnline, now, wall());
        // Leave a full manual identify queued behind the resync send slot.
        assert!(
            engine
                .handle(Event::Command(Command::Identify(3)), now, wall())
                .is_empty()
        );
        assert!(!engine.bus.entries[&3].identified);
        let actions = engine.handle(Event::Command(Command::Forget(3)), now, wall());
        assert!(actions.is_empty());
        assert!(!engine.bus.entries.contains_key(&3));
        assert_eq!(engine.decisions.len(), 1);
        let decision = &engine.decisions[0];
        assert_eq!(decision.reason, "command_forget");
        assert_eq!(
            (decision.role.as_ref(), decision.from, decision.to),
            (None, None, None)
        );
        assert!(decision.actions.is_empty());
        for seconds in [1, 10, 30, 3600] {
            assert!(
                engine
                    .handle(Event::Tick, now + Duration::from_secs(seconds), wall())
                    .is_empty()
            );
        }
    }
}

#[test]
fn forgetting_an_on_role_unbinds_it_and_uses_identity_lost_release_semantics() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_a"));
    let forgotten = now + Duration::from_secs(1);
    let actions = engine.handle(Event::Command(Command::Forget(8)), forgotten, wall());
    assert!(actions.is_empty());
    assert!(!engine.bus.entries.contains_key(&8));
    assert!(!engine.identity.roles.contains_key("console_a"));
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    assert_eq!(
        engine.roles["console_a"].last_event.as_deref(),
        Some("identity_lost")
    );
    assert_eq!(engine.intent.active_role, None);
    assert_eq!(
        engine
            .decisions
            .iter()
            .map(|decision| (
                decision.role.as_deref(),
                decision.from,
                decision.to,
                decision.reason.as_str(),
                decision.actions.as_slice(),
            ))
            .collect::<Vec<_>>(),
        [
            (
                Some("console_a"),
                Some(RolePower::On),
                Some(RolePower::Off),
                "identity_lost",
                &[][..]
            ),
            (None, None, None, "command_forget", &[][..]),
        ]
    );
    let released = engine.handle(
        Event::Tick,
        forgotten + Duration::from_secs(engine.config.timing.off_delay_s),
        wall(),
    );
    assert!(released.contains(&Action::TvOff));
    assert!(released.iter().any(|action| service(action, "turn_off")));
}

#[test]
fn forgetting_a_conflicting_address_replays_the_new_bindings_latest_buffered_signal() {
    for (latest, expected) in [("04", RolePower::On), ("36", RolePower::Off)] {
        let (mut engine, now) = setup();
        identify_atv(&mut engine, now);
        frame(&mut engine, now, 11, 15, "84250004");
        frame(&mut engine, now, 11, 15, "870010FA");
        assert!(engine.identity.blocked.contains("streamer"));
        assert!(!engine.identity.roles.contains_key("streamer"));
        assert!(frame(&mut engine, now, 11, 0, "04").is_empty());
        assert!(frame(&mut engine, now, 11, 0, latest).is_empty());
        assert_eq!(engine.roles["streamer"].power, RolePower::Off);

        let actions = engine.handle(Event::Command(Command::Forget(4)), now, wall());
        assert!(!engine.identity.blocked.contains("streamer"));
        assert_eq!(engine.identity.roles["streamer"], 11);
        assert_eq!(engine.roles["streamer"].power, expected);
        assert_eq!(actions.contains(&Action::WakeTv), expected == RolePower::On);
        if expected == RolePower::On {
            assert_eq!(
                engine.roles["streamer"].last_event.as_deref(),
                Some("ImageViewOn")
            );
        }
        assert!(
            engine
                .decisions
                .iter()
                .any(|decision| decision.reason == "conflict_resolved")
        );
        let forgotten = engine.decisions.last().unwrap();
        assert_eq!(forgotten.reason, "command_forget");
        assert!(forgotten.actions.is_empty());
    }
}

#[test]
fn a_forgotten_address_is_learned_afresh_without_cached_keys_backoff_or_wake_signals() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    // Buffer a wake under the unverified identity and build up retry backoff.
    frame(&mut engine, now, 4, 0, "04");
    for seconds in [10, 30] {
        engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
    }
    let forgotten = now + Duration::from_secs(31);
    assert!(
        engine
            .handle(Event::Command(Command::Forget(4)), forgotten, wall())
            .is_empty()
    );
    // An ordinary poll is enough to rediscover the LA: no wake special case.
    assert_eq!(
        frame(&mut engine, forgotten, 4, 0, ""),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries::ALL
        }]
    );
    let entry = &engine.bus.entries[&4];
    assert_eq!(
        (entry.physical, entry.vendor, entry.osd.as_ref()),
        (None, None, None)
    );
    assert_eq!(entry.confirmed_at, None);
    assert_eq!(entry.power, BusPower::Unknown);
    assert_eq!(entry.last_seen, Some(forgotten));
    identify_atv(&mut engine, forgotten);
    assert_eq!(engine.identity.roles["streamer"], 4);
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    assert_eq!(engine.bus.entries[&4].power, BusPower::Unknown);
    assert!(frame(&mut engine, forgotten, 4, 0, "04").contains(&Action::WakeTv));
}

#[test]
fn forgetting_an_address_cancels_its_pending_standby_verification() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    assert_eq!(engine.roles["streamer"].power, RolePower::Off);
    assert!(
        engine
            .handle(Event::Command(Command::Forget(4)), takeover, wall())
            .is_empty()
    );
    // Rebinding the same role at the same LA must not revive the old verification.
    identify_atv(&mut engine, takeover);
    assert_eq!(engine.identity.roles["streamer"], 4);
    for interval in 1..=4 {
        let actions = engine.handle(Event::Tick, takeover + settle * interval, wall());
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::CecSend { to: 4, .. }))
        );
        assert!(
            !engine
                .decisions
                .iter()
                .any(|decision| decision.reason.starts_with("standby_"))
        );
    }
}

#[test]
fn restored_identity_buffers_power_until_confirming_physical_report() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    assert!(!engine.identity.roles.contains_key("streamer"));
    assert!(!engine.bus.entries[&4].identified);
    assert!(!engine.bus.entries[&4].verified);
    assert_eq!(engine.bus.entries[&4].last_seen, None);
    assert_eq!(engine.bus.entries[&4].power, BusPower::Unknown);
    engine.handle(
        Event::ReceiverPower {
            state: DirectPower::On,
            at: wall(),
            source_code: None,
        },
        now,
        wall(),
    );
    let resync = engine.handle(Event::BridgeOnline, now, wall());
    assert!(resync.contains(&Action::Identify {
        la: 4,
        queries: IdentifyQueries {
            physical: true,
            ..IdentifyQueries::default()
        },
    }));
    assert!(!frame(&mut engine, now, 4, 15, "822100").contains(&Action::WakeTv));
    assert!(!engine.identity.roles.contains_key("streamer"));
    let actions = frame(&mut engine, now, 4, 15, "84210004");
    assert!(actions.contains(&Action::WakeTv));
    assert_eq!(engine.identity.roles["streamer"], 4);
    assert!(engine.bus.entries[&4].verified);
    assert!(engine.bus.entries[&4].identified);
    assert_eq!(engine.bus.entries[&4].last_seen, Some(now));
    assert_eq!(engine.bus.entries[&4].confirmed_at, Some(wall()));
}

#[test]
fn mismatching_active_source_replaces_restored_identity_and_old_signals() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    frame(&mut engine, now, 4, 15, "822300");
    assert_eq!(engine.bus.entries[&4].physical, Some(0x2300));
    assert_eq!(engine.bus.entries[&4].vendor, None);
    assert_eq!(engine.bus.entries[&4].osd, None);
    assert!(!engine.identity.roles.contains_key("streamer"));
    assert_eq!(engine.identity.roles["console_a"], 4);
}

#[test]
fn restored_conflicts_wait_for_verification_and_duplicate_physical_is_skipped() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(
        config,
        now,
        vec![
            restored_identity(4, 0x2100),
            restored_identity(8, 0x2500),
            restored_identity(11, 0x2100),
        ],
        1,
    );
    assert_eq!(engine.bus.entries.len(), 2);
    assert!(engine.identity.conflicts.is_empty());
    engine.handle(Event::BridgeOnline, now, wall());
    frame(&mut engine, now, 4, 15, "84210004");
    frame(&mut engine, now, 8, 15, "84250004");
    assert!(engine.identity.blocked.contains("streamer"));
    assert_eq!(engine.identity.conflicts.len(), 1);
    assert!(!frame(&mut engine, now, 4, 15, "822100").contains(&Action::WakeTv));
}

#[test]
fn vendor_change_discards_other_keys_and_requires_fresh_physical_confirmation() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 15, "822100");
    frame(&mut engine, now, 4, 15, "87080046");
    let entry = &engine.bus.entries[&4];
    assert_eq!(entry.physical, Some(0x2100));
    assert_eq!(entry.osd, None);
    assert_eq!(entry.device_type, None);
    assert!(!entry.verified);
    assert!(!entry.identified);
    assert!(!engine.identity.roles.contains_key("console_b"));
    let actions = frame(&mut engine, now, 4, 15, "84210004");
    assert_eq!(engine.identity.roles["console_b"], 4);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert!(!actions.contains(&Action::WakeTv));
}

#[test]
fn identification_backoff_caps_at_an_hour_resets_on_progress_and_pauses_offline() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(3);
    frame(&mut engine, now, 4, 15, "84210004");
    let mut due = now;
    for delay in [10, 20, 40, 80, 160, 320, 640, 1280, 2560, 3600, 3600] {
        due += Duration::from_secs(delay);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(
            engine
                .handle(Event::Tick, due - Duration::from_millis(1), wall())
                .is_empty()
        );
        assert_eq!(engine.handle(Event::Tick, due, wall()).len(), 1);
    }
    frame(&mut engine, due, 4, 0, "");
    assert_eq!(
        engine.next_deadline(),
        Some(due + Duration::from_secs(3600))
    );
    frame(&mut engine, due, 4, 0, "4753747265616D6572");
    assert_eq!(engine.next_deadline(), Some(due + Duration::from_secs(10)));
    engine.handle(Event::BridgeOffline, due, wall());
    assert_eq!(engine.next_deadline(), None);
    assert!(
        engine
            .handle(Event::Tick, due + Duration::from_secs(20), wall())
            .is_empty()
    );
    let online = due + Duration::from_secs(20);
    engine.handle(Event::BridgeOnline, online, wall());
    assert!(frame(&mut engine, online, 4, 0, "").is_empty());
    assert_eq!(
        engine.next_deadline(),
        Some(online + Duration::from_secs(1))
    );
    assert!(matches!(
        engine
            .handle(Event::Tick, online + Duration::from_secs(1), wall())
            .as_slice(),
        [Action::Identify { .. }]
    ));
}

#[test]
fn osd_change_clears_vendor_and_does_not_replay_previous_occupants_power_signal() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 15, "822100");
    frame(&mut engine, now, 4, 0, "474B6F6469");
    assert_eq!(engine.bus.entries[&4].vendor, None);
    assert!(!engine.bus.entries[&4].verified);
    assert!(!engine.identity.roles.contains_key("kodi"));
    frame(&mut engine, now, 4, 15, "84210004");
    assert_eq!(engine.identity.roles["kodi"], 4);
    assert_eq!(engine.roles["kodi"].power, RolePower::Off);
}

#[test]
fn manual_identification_defers_automatic_retry_from_the_manual_query_instant() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 4, 15, "84210004");
    engine.handle(
        Event::Command(Command::Identify(4)),
        now + Duration::from_secs(9),
        wall(),
    );
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(10), wall())
            .is_empty()
    );
    assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(19)));
    assert!(matches!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(19), wall())
            .as_slice(),
        [Action::Identify { la: 4, .. }]
    ));
}

#[test]
fn restored_osd_replies_do_not_restart_backoff_or_request_known_keys() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    let pa_only = Action::Identify {
        la: 4,
        queries: IdentifyQueries {
            physical: true,
            ..IdentifyQueries::default()
        },
    };
    assert!(
        engine
            .handle(Event::BridgeOnline, now, wall())
            .contains(&pa_only)
    );
    assert!(engine.handle(Event::Tick, now, wall()).is_empty());
    let mut due = now;
    for delay in [10, 20, 40, 80, 160, 320, 640, 1280, 2560, 3600, 3600] {
        assert!(
            frame(
                &mut engine,
                due + Duration::from_millis(100),
                4,
                0,
                "4753747265616D6572",
            )
            .is_empty()
        );
        due += Duration::from_secs(delay);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(
            engine
                .handle(Event::Tick, due - Duration::from_millis(1), wall())
                .is_empty()
        );
        assert_eq!(
            engine.handle(Event::Tick, due, wall()).as_slice(),
            std::slice::from_ref(&pa_only)
        );
        assert!(!engine.bus.entries[&4].verified);
    }
}

#[test]
fn matching_restored_vendor_and_osd_verify_in_either_order_without_new_confirmation_time() {
    for replies in [
        [(15, "870010FA"), (0, "4753747265616D6572")],
        [(0, "4753747265616D6572"), (0, "870010FA")],
        [(5, "870010FA"), (5, "4753747265616D6572")],
        [(5, "4753747265616D6572"), (5, "870010FA")],
    ] {
        let now = Instant::now();
        let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        let mut identity = restored_identity(4, 0x2100);
        identity.confirmed_at = wall() - chrono::Duration::days(1);
        let confirmed_at = identity.confirmed_at;
        let mut engine = Engine::new(config, now, vec![identity], 1);
        engine.handle(Event::BridgeOnline, now, wall());
        frame(&mut engine, now, 4, 0, "04");
        for (index, (to, data)) in replies.into_iter().enumerate() {
            let actions = frame(&mut engine, now, 4, to, data);
            if index == 0 {
                assert!(!engine.bus.entries[&4].verified);
                assert!(!engine.identity.roles.contains_key("streamer"));
                assert!(!actions.contains(&Action::WakeTv));
            } else {
                assert!(engine.bus.entries[&4].verified);
                assert!(engine.bus.entries[&4].identified);
                assert_eq!(engine.identity.roles["streamer"], 4);
                assert_eq!(engine.roles["streamer"].power, RolePower::On);
                assert!(actions.contains(&Action::WakeTv));
            }
        }
        assert_eq!(engine.bus.entries[&4].confirmed_at, Some(confirmed_at));
        for seconds in [1, 10, 3600] {
            assert!(
                !engine
                    .handle(Event::Tick, now + Duration::from_secs(seconds), wall())
                    .iter()
                    .any(|action| matches!(action, Action::Identify { .. }))
            );
        }
    }
}

#[test]
fn restored_vendor_change_clears_reconfirmation_and_requires_physical_report() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    frame(&mut engine, now, 4, 0, "4753747265616D6572");
    frame(&mut engine, now, 4, 15, "87080046");
    let entry = &engine.bus.entries[&4];
    assert_eq!(entry.vendor, Some(0x080046));
    assert_eq!(entry.osd, None);
    assert_eq!(entry.physical, Some(0x2100));
    assert!(!entry.verified);
    assert!(!entry.identified);
    frame(&mut engine, now, 4, 15, "87080046");
    frame(&mut engine, now, 4, 0, "4753747265616D6572");
    assert!(!engine.bus.entries[&4].verified);
    assert!(!engine.identity.roles.contains_key("console_b"));
    frame(&mut engine, now, 4, 15, "84210004");
    assert!(engine.bus.entries[&4].verified);
    assert_eq!(engine.identity.roles["console_b"], 4);
}

#[test]
fn physical_verification_resets_backoff_for_still_missing_keys() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(3);
    frame(&mut engine, now, 4, 15, "870010FA");
    for seconds in [10, 30, 70] {
        engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
    }
    let verified = now + Duration::from_secs(71);
    frame(&mut engine, verified, 4, 15, "84210004");
    assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(80)));
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(80), wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                osd: true,
                ..IdentifyQueries::default()
            },
        }]
    );
}

#[test]
fn simultaneous_identification_is_spread_one_address_per_second() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(3);
    for (index, la) in [1, 4, 8, 11].into_iter().enumerate() {
        let actions = frame(&mut engine, now, la, 0, "");
        if index == 0 {
            assert_eq!(
                actions,
                [Action::Identify {
                    la,
                    queries: IdentifyQueries::ALL,
                }]
            );
        } else {
            assert!(actions.is_empty());
        }
    }
    for (seconds, la) in [(1, 4), (2, 8), (3, 11)] {
        let due = now + Duration::from_secs(seconds);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(
            engine
                .handle(Event::Tick, due - Duration::from_millis(1), wall())
                .is_empty()
        );
        assert_eq!(
            engine.handle(Event::Tick, due, wall()),
            [Action::Identify {
                la,
                queries: IdentifyQueries::ALL,
            }]
        );
        assert!(frame(&mut engine, due, 11, 0, "").is_empty());
        assert!(engine.handle(Event::Tick, due, wall()).is_empty());
    }
    assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(10)));
    // The next retry wave retains the same spacing.
    for (seconds, la) in [(10, 1), (11, 4), (12, 8), (13, 11)] {
        let due = now + Duration::from_secs(seconds);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(matches!(
            engine.handle(Event::Tick, due, wall()).as_slice(),
            [Action::Identify { la: target, .. }] if *target == la
        ));
    }
}

#[test]
fn manual_identification_waits_for_the_shared_send_slot() {
    let (mut engine, now) = setup();
    let now = now + Duration::from_secs(3);
    frame(&mut engine, now, 1, 0, "");
    assert!(
        engine
            .handle(Event::Command(Command::Identify(4)), now, wall())
            .is_empty()
    );
    assert_eq!(engine.decisions.last().unwrap().reason, "command_identify");
    let due = now + Duration::from_secs(1);
    assert_eq!(engine.next_deadline(), Some(due));
    assert_eq!(
        engine.handle(Event::Tick, due, wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries::ALL,
        }]
    );
    assert!(engine.handle(Event::Tick, due, wall()).is_empty());
}

#[test]
fn four_restored_addresses_due_together_wait_for_separate_ticks_after_resync() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let identities = [(1, 0x2200), (4, 0x2100), (8, 0x2300), (11, 0x2400)]
        .into_iter()
        .map(|(la, physical)| restored_identity(la, physical))
        .collect();
    let mut engine = Engine::new(config, now, identities, 1);
    engine.handle(Event::BridgeOnline, now, wall());
    assert!(engine.handle(Event::Tick, now, wall()).is_empty());
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(1), wall())
            .is_empty()
    );
    engine.handle(Event::Tick, now + Duration::from_secs(3), wall());
    for (seconds, la) in [(10, 1), (11, 4), (12, 8), (13, 11)] {
        let due = now + Duration::from_secs(seconds);
        assert_eq!(engine.next_deadline(), Some(due));
        assert!(
            engine
                .handle(Event::Tick, due - Duration::from_millis(1), wall())
                .is_empty()
        );
        assert_eq!(
            engine.handle(Event::Tick, due, wall()),
            [Action::Identify {
                la,
                queries: IdentifyQueries {
                    physical: true,
                    ..IdentifyQueries::default()
                },
            }]
        );
        assert!(engine.handle(Event::Tick, due, wall()).is_empty());
    }
}

#[test]
fn incomplete_restore_queries_only_missing_required_keys_and_still_needs_physical_verification() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut identity = restored_identity(4, 0x2100);
    identity.osd = None;
    let mut engine = Engine::new(config, now, vec![identity], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(10), wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                vendor: false,
                osd: true,
            },
        }]
    );
    for seconds in [11, 12] {
        let time = now + Duration::from_secs(seconds);
        frame(&mut engine, time, 4, 0, "4753747265616D6572");
        frame(&mut engine, time, 4, 15, "870010FA");
    }
    assert!(!engine.bus.entries[&4].verified);
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(20), wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                ..IdentifyQueries::default()
            },
        }]
    );
}

#[test]
fn flapping_identity_keys_preserve_exponential_backoff_even_with_physical_reconfirmation() {
    for (first, second) in [
        ("474E616D652041", "474E616D652042"),
        ("870010FA", "87080046"),
        ("84210004", "84220004"),
    ] {
        for reconfirm_physical in [false, true] {
            let (mut engine, now) = setup();
            let now = now + Duration::from_secs(3);
            frame(&mut engine, now, 4, 15, "84210004");
            frame(&mut engine, now, 4, 0, first);
            let mut query_times = Vec::new();
            for seconds in 1..=150 {
                let time = now + Duration::from_secs(seconds);
                let data = if seconds % 2 == 0 { first } else { second };
                let mut actions = frame(&mut engine, time, 4, 0, data);
                if reconfirm_physical {
                    let physical = engine.bus.entries[&4].physical.unwrap();
                    actions.extend(frame(
                        &mut engine,
                        time,
                        4,
                        15,
                        &format!("84{physical:04X}04"),
                    ));
                }
                if !actions.is_empty() {
                    assert!(matches!(
                        actions.as_slice(),
                        [Action::Identify { la: 4, .. }]
                    ));
                    query_times.push(seconds);
                }
            }
            assert_eq!(query_times, [10, 30, 70, 150]);
            assert_eq!(engine.next_deadline(), Some(now + Duration::from_secs(310)));
        }
    }
}

#[test]
fn wake_frame_from_restored_identity_requeries_immediately() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let retry = Duration::from_secs(config.timing.identify_retry_s);
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    let pa_only = Action::Identify {
        la: 4,
        queries: IdentifyQueries {
            physical: true,
            ..IdentifyQueries::default()
        },
    };
    assert!(
        engine
            .handle(Event::BridgeOnline, now, wall())
            .contains(&pa_only)
    );
    let last = now + retry * 3;
    for time in [now + retry, last] {
        assert_eq!(
            engine.handle(Event::Tick, time, wall()).as_slice(),
            std::slice::from_ref(&pa_only)
        );
    }
    assert_eq!(engine.next_deadline(), Some(last + retry * 4));
    let wake = last + retry + Duration::from_secs(5);
    assert_eq!(frame(&mut engine, wake, 4, 0, "04"), [pa_only]);
    assert_eq!(engine.next_deadline(), Some(wake + retry));
    assert!(
        frame(
            &mut engine,
            wake + Duration::from_millis(300),
            4,
            15,
            "822100",
        )
        .is_empty()
    );
    frame(
        &mut engine,
        wake + Duration::from_secs(1),
        4,
        15,
        "84210004",
    );
    assert!(engine.bus.entries[&4].verified);
    assert!(engine.bus.entries[&4].identified);
    assert!(
        engine
            .handle(Event::Tick, wake + retry, wall())
            .iter()
            .all(|action| !matches!(action, Action::Identify { .. }))
    );
}

#[test]
fn wake_frame_within_base_interval_does_not_rearm() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let retry = Duration::from_secs(config.timing.identify_retry_s);
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    assert!(frame(&mut engine, now + Duration::from_secs(2), 4, 0, "04").is_empty());
    assert!(
        engine
            .handle(Event::Tick, now + Duration::from_secs(3), wall())
            .is_empty()
    );
    assert_eq!(engine.next_deadline(), Some(now + retry));
    assert_eq!(
        engine.handle(Event::Tick, now + retry, wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                ..IdentifyQueries::default()
            },
        }]
    );
    assert_eq!(engine.next_deadline(), Some(now + retry * 3));
}

#[test]
fn wake_frames_from_identified_devices_never_query() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 4, 15, "84210004");
    frame(&mut engine, now, 4, 15, "870010FA");
    frame(&mut engine, now, 4, 0, "4753747265616D6572");
    assert!(engine.bus.entries[&4].identified);
    for (index, (to, data)) in [(0, "04"), (15, "822100"), (15, "85")]
        .into_iter()
        .enumerate()
    {
        let time = now + Duration::from_secs(20 * (index as u64 + 1));
        assert!(
            frame(&mut engine, time, 4, to, data)
                .iter()
                .all(|action| !matches!(action, Action::Identify { .. }))
        );
        assert!(
            engine
                .handle(Event::Tick, time + Duration::from_secs(10), wall())
                .iter()
                .all(|action| !matches!(action, Action::Identify { .. }))
        );
    }
}

#[test]
fn wake_rearming_respects_opcode_destination_and_active_source_length() {
    for (to, data, wakes) in [
        (0, "04", true),
        (0, "0D", true),
        (15, "822100", true),
        (15, "85", true),
        (15, "04", false),
        (5, "0D", false),
        (0, "822100", false),
        (15, "82210004", false),
        (0, "85", false),
        (15, "870010FA", false),
        (0, "4753747265616D6572", false),
        (0, "9000", false),
        (15, "36", false),
        (0, "9D2100", false),
    ] {
        let now = Instant::now();
        let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
        engine.handle(Event::BridgeOnline, now, wall());
        for seconds in [10, 30] {
            engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
        }
        let actions = frame(&mut engine, now + Duration::from_secs(45), 4, to, data);
        assert_eq!(
            actions
                .iter()
                .any(|action| matches!(action, Action::Identify { la: 4, .. })),
            wakes,
            "to={to}, data={data}",
        );
    }
}

#[test]
fn wake_rearming_after_physical_replacement_queries_missing_keys() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    for seconds in [10, 30] {
        engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
    }
    assert_eq!(
        frame(&mut engine, now + Duration::from_secs(45), 4, 15, "822500"),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: false,
                vendor: true,
                osd: true,
            },
        }]
    );
    assert_eq!(engine.bus.entries[&4].physical, Some(0x2500));
    assert!(!engine.bus.entries[&4].identified);
}

#[test]
fn wake_rearming_waits_for_shared_identification_gate() {
    let now = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, now, vec![restored_identity(4, 0x2100)], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    for seconds in [10, 30] {
        engine.handle(Event::Tick, now + Duration::from_secs(seconds), wall());
    }
    let other_query = now + Duration::from_millis(44_500);
    assert_eq!(
        engine.handle(Event::Command(Command::Identify(8)), other_query, wall()),
        [Action::Identify {
            la: 8,
            queries: IdentifyQueries::ALL,
        }]
    );
    assert!(frame(&mut engine, now + Duration::from_secs(45), 4, 0, "04").is_empty());
    let due = other_query + Duration::from_secs(1);
    assert_eq!(engine.next_deadline(), Some(due));
    assert_eq!(
        engine.handle(Event::Tick, due, wall()),
        [Action::Identify {
            la: 4,
            queries: IdentifyQueries {
                physical: true,
                ..IdentifyQueries::default()
            },
        }]
    );
}

#[test]
fn active_source_flapping_rearms_at_most_once_per_base_interval() {
    let (mut engine, now) = setup();
    let retry = Duration::from_secs(engine.config.timing.identify_retry_s);
    let start = now + Duration::from_secs(3);
    let mut query_times: Vec<_> = frame(&mut engine, start, 4, 15, "84210004")
        .into_iter()
        .filter(|action| matches!(action, Action::Identify { la: 4, .. }))
        .map(|_| start)
        .collect();
    for seconds in (3..=600).step_by(3) {
        let time = start + Duration::from_secs(seconds);
        while let Some(due) = engine.next_deadline().filter(|due| *due <= time) {
            query_times.extend(
                engine
                    .handle(Event::Tick, due, wall())
                    .into_iter()
                    .filter(|action| matches!(action, Action::Identify { la: 4, .. }))
                    .map(|_| due),
            );
        }
        let data = if seconds % 6 == 3 { "822500" } else { "822100" };
        query_times.extend(
            frame(&mut engine, time, 4, 15, data)
                .into_iter()
                .filter(|action| matches!(action, Action::Identify { la: 4, .. }))
                .map(|_| time),
        );
        assert!(!engine.bus.entries[&4].identified);
    }
    assert!(!query_times.is_empty());
    assert!(
        query_times
            .windows(2)
            .all(|pair| pair[1].duration_since(pair[0]) >= retry),
        "identification queries exceeded the base-interval bound: {query_times:?}",
    );
}

fn console_before_address_move() -> (Engine, Instant) {
    let (mut engine, now) = setup();
    let console = std::sync::Arc::make_mut(&mut engine.config)
        .device
        .iter_mut()
        .find(|device| device.role == "console_b")
        .unwrap();
    console.matches.osd = Some("Console B".into());
    let mut restored = restored_identity(11, 0x2300);
    restored.vendor = Some(0x0009bf);
    restored.osd = Some("Console A".into());
    engine.bus.restore(vec![restored], now);
    // A signal buffered for the previous destination occupant must not follow it.
    frame(&mut engine, now, 11, 0, "36");
    frame(&mut engine, now, 8, 15, "84240004");
    frame(&mut engine, now, 8, 15, "87080046");
    frame(&mut engine, now, 8, 0, "47436F6E736F6C652042");
    frame(&mut engine, now, 8, 0, "0D");
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    (engine, now + Duration::from_secs(3))
}

fn identity_row(engine: &Engine, reason: &str) -> serde_json::Value {
    let row = engine
        .decisions
        .iter()
        .find(|row| row.reason == reason)
        .unwrap();
    assert!(row.actions.is_empty());
    assert!(row.expectations.is_empty());
    assert_eq!(row.verdict, Verdict::None);
    assert!(!row.would);
    assert_eq!(row.from, None);
    assert_eq!(row.to, None);
    assert_eq!(row.parent, None);
    serde_json::to_value(row).unwrap()
}

#[test]
fn identity_move_onto_occupied_address_records_replacement_before_move() {
    let (mut engine, now) = console_before_address_move();
    frame(&mut engine, now, 11, 15, "84240004");
    let replaced = identity_row(&engine, "identity_replaced");
    let moved = identity_row(&engine, "identity_moved");
    assert_eq!(
        engine
            .decisions
            .iter()
            .map(|r| r.reason.as_str())
            .collect::<Vec<_>>(),
        ["identity_replaced", "identity_moved"]
    );
    assert_eq!(replaced["role"], Value::Null);
    assert_eq!(
        replaced["identity"],
        serde_json::json!({
            "kind":"replaced", "la":{"from":11,"to":11},
            "pa":{"from":"2.3.0.0","to":"2.4.0.0"}
        })
    );
    assert_eq!(moved["role"], "console_b");
    assert_eq!(
        moved["trigger"],
        serde_json::json!({"kind":"frame","from":11,"to":15,"data":"84240004"})
    );
    assert_eq!(
        moved["identity"],
        serde_json::json!({
            "kind":"la_move", "la":{"from":8,"to":11},
            "pa":{"from":"2.4.0.0","to":"2.4.0.0"}
        })
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.off_deadline(), None);
}

#[test]
fn identity_move_to_empty_address_is_one_row_and_keeps_running_role() {
    let (mut engine, now) = console_before_address_move();
    frame(&mut engine, now, 12, 15, "84240004");
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(
        identity_row(&engine, "identity_moved")["identity"]["la"],
        serde_json::json!({"from":8,"to":12})
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.identity.roles["console_b"], 12);
}

#[test]
fn identity_pa_change_and_off_role_replacement_report_old_binding() {
    for mode in [Mode::Active, Mode::Shadow] {
        let (mut engine, now) = console_before_physical_change(mode);
        frame(&mut engine, now, 8, 15, "84100004");
        let changed = identity_row(&engine, "identity_moved");
        assert_eq!(changed["role"], "console_a");
        assert_eq!(
            changed["identity"],
            serde_json::json!({
                "kind":"pa_change", "la":{"from":8,"to":8},
                "pa":{"from":"2.3.0.0","to":"1.0.0.0"}
            })
        );
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
        frame(&mut engine, now, 8, 0, "36");
        frame(&mut engine, now, 8, 15, "84110004");
        let replaced = identity_row(&engine, "identity_replaced");
        assert_eq!(replaced["role"], "console_a");
        assert_eq!(
            replaced["identity"]["pa"],
            serde_json::json!({"from":"1.0.0.0","to":"1.1.0.0"})
        );
        assert_eq!(engine.roles["console_a"].power, RolePower::Off);
        assert!(engine.decisions.iter().all(|r| r.to.is_none()));
    }
}

#[test]
fn identity_vendor_and_osd_replacements_precede_identity_lost() {
    for (data, key, old, new) in [
        ("87000001", "vendor", "080046", "000001"),
        ("474F74686572", "osd", "Console B", "Other"),
    ] {
        let (mut engine, now) = console_before_address_move();
        frame(&mut engine, now, 8, 15, data);
        let row = identity_row(&engine, "identity_replaced");
        assert_eq!(row["role"], "console_b");
        assert_eq!(
            row["identity"]["pa"],
            serde_json::json!({"from":"2.4.0.0","to":"2.4.0.0"})
        );
        assert_eq!(
            row["identity"][key],
            serde_json::json!({"from":old,"to":new})
        );
        let other = if key == "vendor" { "osd" } else { "vendor" };
        assert!(row["identity"].get(other).is_none());
        assert_eq!(engine.decisions[0].reason, "identity_replaced");
        assert_eq!(engine.decisions[1].reason, "identity_lost");
    }
}

#[test]
fn unbound_identity_changes_are_recorded_during_warmup_but_reannouncements_are_not() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 12, 15, "84600004");
    frame(&mut engine, now, 12, 15, "87000001");
    engine.handle(Event::BridgeOnline, now, wall());
    assert!(engine.warming);
    frame(&mut engine, now, 12, 0, "4741");
    engine.handle(Event::BridgeOnline, now, wall());
    frame(&mut engine, now, 12, 0, "4742");
    assert_eq!(
        identity_row(&engine, "identity_replaced")["role"],
        Value::Null
    );
    assert_eq!(engine.decisions.len(), 1);
    for data in ["84600004", "87000001", "4742"] {
        frame(&mut engine, now, 12, 15, data);
        assert!(engine.decisions.is_empty());
    }
}

fn assert_console_move_retained(engine: &Engine) {
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.identity.roles["console_b"], 11);
    assert!(!engine.bus.entries.contains_key(&8));
    assert!(engine.bus.entries[&11].verified);
    assert!(
        engine
            .decisions
            .iter()
            .all(|decision| { decision.reason != "identity_lost" && decision.to.is_none() }),
        "{:?}",
        engine.decisions
    );
}

#[test]
fn logical_address_move_keeps_role_on_without_off_timer() {
    let (mut engine, now) = console_before_address_move();
    assert_eq!(
        frame(&mut engine, now, 11, 15, "84240004"),
        vec![Action::Identify {
            la: 11,
            queries: IdentifyQueries::ALL
        }]
    );
    assert_console_move_retained(&engine);
    let entry = &engine.bus.entries[&11];
    assert_eq!(entry.vendor, Some(0x080046));
    assert_eq!(entry.osd.as_deref(), Some("Console B"));
    assert_eq!(entry.device_type, Some(4));
    assert_eq!(entry.power, BusPower::On);
    assert_eq!(entry.last_seen, Some(now));
    assert_eq!(entry.confirmed_at, Some(wall()));
    assert!(entry.identified);
    for data in ["87080046", "47436F6E736F6C652042"] {
        assert!(frame(&mut engine, now + Duration::from_secs(1), 11, 0, data).is_empty());
        assert_console_move_retained(&engine);
    }
    let after_delay = now + Duration::from_secs(engine.config.timing.off_delay_s + 1);
    assert!(engine.handle(Event::Tick, after_delay, wall()).is_empty());
    assert_console_move_retained(&engine);
    frame(&mut engine, after_delay, 11, 0, "36");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let off = engine.handle(
        Event::Tick,
        after_delay + Duration::from_secs(engine.config.timing.off_delay_s),
        wall(),
    );
    assert_eq!(
        off,
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
}

#[test]
fn logical_address_move_via_active_source_keeps_role() {
    let (mut engine, now) = console_before_address_move();
    // Active Source inherits existing verification without inventing a confirmation.
    let confirmed = engine.bus.entries[&8].confirmed_at;
    assert_eq!(
        frame(&mut engine, now, 11, 15, "822400"),
        vec![Action::Identify {
            la: 11,
            queries: IdentifyQueries::ALL
        }]
    );
    assert_console_move_retained(&engine);
    assert_eq!(engine.bus.entries[&11].confirmed_at, confirmed);
    assert_eq!(engine.bus.active_source, Some(0x2400));
    engine.handle(Event::Tick, now + Duration::from_millis(500), wall());
    assert_console_move_retained(&engine);
    frame(
        &mut engine,
        now + Duration::from_secs(1),
        11,
        15,
        "84240004",
    );
    assert_console_move_retained(&engine);
    let after_delay = now + Duration::from_secs(engine.config.timing.off_delay_s + 1);
    assert!(engine.handle(Event::Tick, after_delay, wall()).is_empty());
    assert_console_move_retained(&engine);
}

#[test]
fn same_physical_address_from_a_different_device_still_replaces() {
    for changed_key in ["870009BF", "47436F6E736F6C652041"] {
        let (mut engine, now) = console_before_address_move();
        frame(&mut engine, now, 11, 15, "84240004");
        frame(
            &mut engine,
            now + Duration::from_secs(1),
            11,
            0,
            changed_key,
        );
        let entry = &engine.bus.entries[&11];
        assert_eq!(entry.physical, Some(0x2400));
        assert!(!entry.verified);
        assert_eq!(entry.power, BusPower::Unknown);
        assert_eq!(entry.confirmed_at, None);
        assert!(entry.vendor.is_none() || entry.osd.is_none());
        assert!(!engine.identity.roles.contains_key("console_b"));
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(
            engine
                .decisions
                .iter()
                .any(|decision| decision.reason == "identity_lost")
        );
    }
}

#[test]
fn logical_address_move_preserves_unmatched_buffered_wake() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84220001");
    frame(&mut engine, now, 8, 0, "04");
    assert!(!engine.identity.roles.contains_key("kodi"));
    frame(
        &mut engine,
        now + Duration::from_secs(1),
        11,
        15,
        "84220001",
    );
    assert_eq!(engine.bus.entries[&11].power, BusPower::On);
    frame(
        &mut engine,
        now + Duration::from_secs(2),
        11,
        0,
        "474B6F6469",
    );
    assert_eq!(engine.identity.roles["kodi"], 11);
    assert_eq!(engine.roles["kodi"].power, RolePower::On);
}

#[test]
fn logical_address_move_from_restored_identity_waits_for_physical_verification() {
    for move_frame in ["84210004", "822100"] {
        let (mut engine, now) = setup();
        engine.bus.restore(vec![restored_identity(8, 0x2100)], now);
        frame(&mut engine, now, 8, 0, "04");
        frame(
            &mut engine,
            now + Duration::from_secs(1),
            11,
            15,
            move_frame,
        );
        assert!(!engine.bus.entries.contains_key(&8));
        assert_eq!(engine.bus.entries[&11].vendor, Some(0x0010fa));
        assert_eq!(engine.bus.entries[&11].osd.as_deref(), Some("Streamer"));
        if move_frame == "822100" {
            assert!(!engine.bus.entries[&11].verified);
            assert!(!engine.identity.roles.contains_key("streamer"));
            assert_eq!(engine.roles["streamer"].power, RolePower::Off);
            frame(
                &mut engine,
                now + Duration::from_secs(2),
                11,
                15,
                "84210004",
            );
        }
        assert!(engine.bus.entries[&11].verified);
        assert_eq!(engine.identity.roles["streamer"], 11);
        assert_eq!(engine.roles["streamer"].power, RolePower::On);
    }
}

#[test]
fn logical_address_move_retargets_pending_standby_without_replaying_wake() {
    let (mut engine, now) = console_before_address_move();
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    engine.handle(
        Event::Command(Command::Standby("console_b".into())),
        now,
        wall(),
    );
    let stopping_id = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "manual_standby")
        .unwrap()
        .id;
    assert_eq!(engine.decisions.last().unwrap().parent, None);
    assert_eq!(
        engine.decisions.last().unwrap().trigger,
        Trigger::Command {
            command: Command::Standby("console_b".into()),
        }
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    frame(
        &mut engine,
        now + Duration::from_secs(1),
        11,
        15,
        "84240004",
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert!(
        engine
            .decisions
            .iter()
            .all(|decision| decision.to.is_none())
    );
    // Late replies to the old address must not count against the new target.
    engine.handle(
        Event::SendResult {
            to: 8,
            data: vec![0x36],
            status: choregos::engine::SendStatus::Nack,
            attempts: None,
        },
        now + Duration::from_secs(1),
        wall(),
    );
    let retry_at = now + Duration::from_millis(engine.config.timing.takeover_settle_ms);
    let retry = engine.handle(Event::Tick, retry_at, wall());
    assert_eq!(
        retry,
        vec![
            Action::CecSend {
                to: 11,
                data: vec![0x36]
            },
            Action::CecSend {
                to: 11,
                data: vec![0x8f]
            },
        ]
    );
    assert_eq!(engine.expectations(stopping_id).unwrap()[0].attempts, 1);
    frame(&mut engine, retry_at, 11, 0, "9000");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    frame(&mut engine, retry_at, 11, 0, "9001");
    let after = retry_at + Duration::from_millis(engine.config.timing.takeover_settle_ms);
    let actions = engine.handle(Event::Tick, after, wall());
    assert_eq!(engine.verdicts[0].id, stopping_id);
    assert_eq!(engine.verdicts[0].verdict, Verdict::Achieved);
    assert!(matches!(
        engine.verdicts[0].expectations[0].outcome,
        Outcome::CecOnly { .. }
    ));
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, Action::CecSend { .. }))
    );
    assert_no_standby_decision(&engine, "console_b");
    assert!(engine.next_decision_id > stopping_id);
}

#[test]
fn logical_address_move_keeps_presence_polling_on_the_new_address() {
    let (mut engine, now) = setup();
    frame(&mut engine, now, 8, 15, "84230004");
    let interval = Duration::from_secs(engine.config.timing.presence_poll_s);
    engine.handle(Event::Tick, now + interval, wall());
    // The move is also a presence reply, clearing the old outstanding probe.
    frame(
        &mut engine,
        now + interval + Duration::from_secs(1),
        11,
        15,
        "84230004",
    );
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    let actions = engine.handle(Event::Tick, now + interval * 2, wall());
    assert!(actions.contains(&Action::PresencePoll { la: 11 }));
    assert!(!actions.contains(&Action::PresencePoll { la: 8 }));
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
}

#[test]
fn moved_identity_is_corrected_when_the_new_address_reports_a_different_vendor() {
    let (mut engine, now) = console_before_address_move();
    // The new LA has not supplied any keys yet: keep the room on provisionally.
    let actions = frame(&mut engine, now, 4, 15, "84240004");
    assert_eq!(engine.identity.roles["console_b"], 4);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(
        actions,
        vec![Action::Identify {
            la: 4,
            queries: IdentifyQueries::ALL
        }]
    );
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(identity_row(&engine, "identity_moved")["role"], "console_b");
    let actions = frame(&mut engine, now + Duration::from_secs(1), 4, 15, "870010FA");
    assert!(actions.is_empty());
    assert!(!engine.identity.roles.contains_key("console_b"));
    assert!(!engine.identity.roles.contains_key("streamer"));
    assert!(!engine.bus.entries[&4].verified);
    assert_eq!(
        engine
            .decisions
            .iter()
            .map(|decision| (
                decision.role.as_deref(),
                decision.from,
                decision.to,
                decision.reason.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            (Some("console_b"), None, None, "identity_replaced"),
            (
                Some("console_b"),
                Some(RolePower::On),
                Some(RolePower::Off),
                "identity_lost"
            ),
        ]
    );
    frame(&mut engine, now + Duration::from_secs(2), 4, 15, "84240004");
    assert_eq!(engine.identity.roles["streamer"], 4);
    assert!(!engine.identity.roles.contains_key("console_b"));
    assert!(engine.decisions.is_empty());
}

#[test]
fn destination_identity_keys_prevent_inheritance_without_physical_replacement() {
    for key in ["870010FA", "4753747265616D6572"] {
        let (mut engine, now) = console_before_address_move();
        frame(&mut engine, now, 4, 15, key);
        frame(&mut engine, now + Duration::from_secs(1), 4, 15, "84240004");
        assert!(!engine.bus.entries.contains_key(&8));
        assert!(!engine.identity.roles.contains_key("console_b"));
        let entry = &engine.bus.entries[&4];
        assert!(entry.verified);
        assert_eq!(entry.power, BusPower::Unknown);
        if key == "870010FA" {
            assert_eq!(entry.vendor, Some(0x0010fa));
            assert_eq!(entry.osd, None);
            assert_eq!(engine.identity.roles["streamer"], 4);
        } else {
            assert_eq!(entry.osd.as_deref(), Some("Streamer"));
            assert_eq!(entry.vendor, None);
        }
        assert_eq!(
            engine
                .decisions
                .iter()
                .map(|decision| decision.reason.as_str())
                .collect::<Vec<_>>(),
            vec!["identity_lost"]
        );
    }
}

#[test]
fn retarget_after_last_standby_retry_clears_old_address_send_accounting() {
    for acked in [false, true] {
        let (mut engine, now) = console_before_address_move();
        engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
        let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
        let retries = engine.config.timing.standby_retries;
        engine.handle(
            Event::Command(Command::Standby("console_b".into())),
            now,
            wall(),
        );
        for round in 0..=retries {
            let sent_at = now + settle * u32::from(round);
            if round > 0 {
                engine.handle(Event::Tick, sent_at, wall());
            }
            for opcode in [0x36, 0x8f] {
                engine.handle(
                    Event::SendResult {
                        to: 8,
                        data: vec![opcode],
                        status: if acked {
                            choregos::engine::SendStatus::Ack
                        } else {
                            choregos::engine::SendStatus::Nack
                        },
                        attempts: None,
                    },
                    sent_at,
                    wall(),
                );
            }
        }
        let last_retry = now + settle * u32::from(retries);
        frame(
            &mut engine,
            last_retry + Duration::from_millis(1),
            11,
            15,
            "84240004",
        );
        engine.handle(Event::Tick, last_retry + settle, wall());
        assert_standby_unknown(&engine, "console_b", false);
    }
}

#[test]
fn console_address_hop_during_receiver_power_up_keeps_room_on() {
    let now = Instant::now();
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config
        .device
        .iter_mut()
        .find(|device| device.role == "console_b")
        .unwrap()
        .matches
        .osd = Some("Console B".into());
    let mut restored = restored_identity(11, 0x2300);
    restored.vendor = Some(0x0009bf);
    restored.osd = Some("Console A".into());
    let mut engine = Engine::new(config, now, vec![restored], 1);
    engine.handle(Event::BridgeOnline, now, wall());
    let mut reasons = Vec::new();
    for data in ["84240004", "87080046", "47436F6E736F6C652042"] {
        frame(&mut engine, now, 8, 15, data);
        reasons.extend(
            engine
                .decisions
                .iter()
                .map(|decision| decision.reason.clone()),
        );
    }
    let actions = frame(&mut engine, now, 8, 0, "0D");
    assert!(actions.contains(&Action::WakeTv));
    assert!(actions.iter().any(|action| service(action, "turn_on")));
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    reasons.extend(
        engine
            .decisions
            .iter()
            .map(|decision| decision.reason.clone()),
    );
    let settled_at = now + Duration::from_millis(engine.config.timing.takeover_settle_ms);
    engine.handle(Event::Tick, settled_at, wall());
    reasons.extend(
        engine
            .decisions
            .iter()
            .map(|decision| decision.reason.clone()),
    );
    let moved_at = settled_at + Duration::from_secs(1);
    frame(&mut engine, moved_at, 11, 15, "84240004");
    assert_console_move_retained(&engine);
    reasons.extend(
        engine
            .decisions
            .iter()
            .map(|decision| decision.reason.clone()),
    );
    let after_delay = moved_at + Duration::from_secs(engine.config.timing.off_delay_s + 1);
    let actions = engine.handle(Event::Tick, after_delay, wall());
    assert!(
        actions
            .iter()
            .all(|action| *action != Action::TvOff && !service(action, "turn_off"))
    );
    assert_console_move_retained(&engine);
    reasons.extend(
        engine
            .decisions
            .iter()
            .map(|decision| decision.reason.clone()),
    );
    for data in ["87080046", "47436F6E736F6C652042", "822400"] {
        frame(&mut engine, after_delay, 11, 15, data);
        assert_console_move_retained(&engine);
        reasons.extend(
            engine
                .decisions
                .iter()
                .map(|decision| decision.reason.clone()),
        );
    }
    assert_eq!(
        reasons,
        vec![
            "TextViewOn",
            "takeover_settled",
            "identity_replaced",
            "identity_moved"
        ]
    );
}

#[test]
fn retargeted_standby_does_not_keep_old_address_acknowledgements() {
    let (mut engine, now) = console_before_address_move();
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    engine.handle(
        Event::Command(Command::Standby("console_b".into())),
        now,
        wall(),
    );
    engine.handle(
        Event::SendResult {
            to: 8,
            data: vec![0x36],
            status: choregos::engine::SendStatus::Ack,
            attempts: None,
        },
        now,
        wall(),
    );
    frame(
        &mut engine,
        now + Duration::from_secs(1),
        11,
        15,
        "84240004",
    );
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    let retries = engine.config.timing.standby_retries;
    for round in 1..=retries {
        let sent_at = now + settle * u32::from(round);
        engine.handle(Event::Tick, sent_at, wall());
        for opcode in [0x36, 0x8f] {
            engine.handle(
                Event::SendResult {
                    to: 11,
                    data: vec![opcode],
                    status: choregos::engine::SendStatus::Nack,
                    attempts: None,
                },
                sent_at,
                wall(),
            );
        }
    }
    engine.handle(Event::Tick, now + settle * (u32::from(retries) + 1), wall());
    assert_standby_unknown(&engine, "console_b", true);
}

fn console_physical_change_config() -> Config {
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let console = config
        .device
        .iter_mut()
        .find(|device| device.role == "console_a")
        .unwrap();
    console.matches.physical = None;
    console.matches.vendor = Some("0009BF".into());
    console.matches.osd = Some("Console A".into());
    config
}

fn console_before_physical_change(mode: Mode) -> (Engine, Instant) {
    let now = Instant::now();
    let mut config = console_physical_change_config();
    config.mode = mode;
    let mut engine = Engine::new(config, now, vec![], 1);
    engine.handle(
        Event::ReceiverPower {
            state: DirectPower::On,
            at: wall(),
            source_code: None,
        },
        now,
        wall(),
    );
    engine.handle(Event::BridgeOnline, now, wall());
    for data in ["84230004", "870009BF", "47436F6E736F6C652041", "822300"] {
        frame(&mut engine, now, 8, 15, data);
    }
    engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
    (engine, now + Duration::from_secs(3))
}

#[test]
fn physical_address_flap_during_receiver_power_up_keeps_role_on() {
    let now = Instant::now();
    let mut identity = restored_identity(8, 0x2300);
    identity.vendor = Some(0x0009bf);
    identity.osd = Some("Console A".into());
    let mut engine = Engine::new(console_physical_change_config(), now, vec![identity], 1);
    engine.handle(
        Event::ReceiverPower {
            state: DirectPower::On,
            at: wall(),
            source_code: None,
        },
        now,
        wall(),
    );
    engine.handle(Event::BridgeOnline, now, wall());
    assert!(
        engine
            .roles
            .values()
            .all(|role| role.power == RolePower::Off)
    );
    let mut reasons = Vec::new();
    let mut actions = Vec::new();
    let mut collect = |engine: &mut Engine, effects: Vec<Action>| {
        assert!(
            effects
                .iter()
                .all(|action| *action != Action::TvOff && !service(action, "turn_off"))
        );
        actions.extend(effects);
        reasons.extend(
            engine
                .decisions
                .drain(..)
                .filter(|decision| decision.role.as_deref() == Some("console_a"))
                .map(|decision| decision.reason),
        );
        assert_eq!(engine.identity.roles["console_a"], 8);
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
    };
    for (ms, data, to) in [
        (0, Some("84230004"), 15),
        (800, Some("47436F6E736F6C652041"), 5),
        (2_000, None, 0),
        (2_100, Some("870009BF"), 15),
        (2_700, Some("84100004"), 15),
        (3_050, Some("870009BF"), 15),
        (3_400, Some("47436F6E736F6C652041"), 0),
        (5_100, Some("84100004"), 15),
        (6_100, Some("84230004"), 15),
        (10_300, Some("870009BF"), 15),
        (10_400, Some("822300"), 15),
    ] {
        let at = now + Duration::from_millis(ms);
        while let Some(deadline) = engine.next_deadline().filter(|deadline| *deadline < at) {
            let effects = engine.handle(Event::Tick, deadline, wall());
            collect(&mut engine, effects);
        }
        let effects = if let Some(data) = data {
            frame(&mut engine, at, 8, to, data)
        } else {
            engine.handle(Event::Tick, at, wall())
        };
        collect(&mut engine, effects);
    }
    assert_eq!(
        reasons,
        [
            "ReportPhysicalAddress",
            "takeover_settled",
            "identity_moved",
            "identity_moved"
        ]
    );
    assert_eq!(actions.iter().filter(|a| **a == Action::WakeTv).count(), 1);
    assert!(actions.iter().any(|action| service(action, "turn_on")));
    assert_eq!(engine.bus.entries[&8].physical, Some(0x2300));
    assert_eq!(engine.bus.active_source, Some(0x2300));
}

#[test]
fn physical_address_change_requeries_and_a_different_device_is_corrected() {
    for mode in [Mode::Shadow, Mode::Active] {
        for changed_key in ["870010FA", "4753747265616D6572"] {
            let (mut engine, now) = console_before_physical_change(mode);
            let actions = frame(&mut engine, now, 8, 15, "84100004");
            assert_eq!(engine.identity.roles["console_a"], 8);
            assert_eq!(engine.roles["console_a"].power, RolePower::On);
            assert_eq!(
                actions,
                vec![Action::Identify {
                    la: 8,
                    queries: IdentifyQueries::ALL
                }]
            );
            assert_eq!(engine.decisions.len(), 1);
            assert_eq!(
                identity_row(&engine, "identity_moved")["identity"]["kind"],
                "pa_change"
            );
            frame(
                &mut engine,
                now + Duration::from_secs(1),
                8,
                15,
                changed_key,
            );
            assert!(!engine.identity.roles.contains_key("console_a"));
            assert_eq!(engine.roles["console_a"].power, RolePower::Off);
            assert!(!engine.bus.entries[&8].verified);
            assert!(
                engine
                    .decisions
                    .iter()
                    .any(|decision| decision.reason == "identity_lost")
            );
        }
    }
}

#[test]
fn physical_address_change_unbinds_roles_matched_by_physical() {
    let (mut engine, now) = setup();
    for data in ["84230004", "870009BF", "47436F6E736F6C652041", "04"] {
        frame(&mut engine, now, 8, 0, data);
    }
    assert_eq!(engine.identity.roles["console_a"], 8);
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84100004");
    assert!(!engine.identity.roles.contains_key("console_a"));
    assert_eq!(engine.roles["console_a"].power, RolePower::Off);
    assert_eq!(engine.bus.entries[&8].vendor, Some(0x0009bf));
    assert!(
        engine
            .decisions
            .iter()
            .any(|decision| decision.reason == "identity_lost")
    );
    frame(&mut engine, now + Duration::from_secs(2), 8, 15, "84230004");
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert_eq!(engine.roles["console_a"].power, RolePower::On);
}

#[test]
fn physical_address_change_with_unknown_keys_still_replaces() {
    for (case, keys, verified) in [
        ("no keys", &[][..], true),
        ("vendor only", &["870009BF"][..], true),
        ("OSD only", &["47436F6E736F6C652041"][..], true),
        (
            "both keys, unverified",
            &["870009BF", "47436F6E736F6C652041"][..],
            false,
        ),
    ] {
        let (mut engine, now) = setup();
        frame(&mut engine, now, 8, 15, "84230004");
        for key in keys {
            frame(&mut engine, now, 8, 15, key);
        }
        engine.bus.entries.get_mut(&8).unwrap().verified = verified;
        frame(&mut engine, now, 8, 15, "822300");
        frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84100001");
        let entry = &engine.bus.entries[&8];
        assert_eq!(entry.vendor, None, "{case}");
        assert_eq!(entry.osd, None, "{case}");
        assert_eq!(entry.physical, Some(0x1000));
        assert_eq!(entry.device_type, Some(1));
        assert_eq!(entry.power, BusPower::Unknown);
        assert_eq!(engine.bus.active_source, None);
        assert!(!engine.identity.roles.contains_key("console_a"));
    }
}

#[test]
fn physical_address_change_via_active_source_preserves_confirmation_and_keys() {
    let (mut engine, now) = console_before_physical_change(Mode::Shadow);
    let before = engine.bus.entries[&8].clone();
    let actions = engine.handle(
        Event::Frame(Frame::from_hex(8, 15, "821000").unwrap()),
        now,
        wall() + chrono::Duration::seconds(10),
    );
    let after = &engine.bus.entries[&8];
    assert_eq!(after.physical, Some(0x1000));
    assert_eq!(after.vendor, before.vendor);
    assert_eq!(after.osd, before.osd);
    assert_eq!(after.device_type, before.device_type);
    assert_eq!(after.confirmed_at, before.confirmed_at);
    assert_eq!(after.verified, before.verified);
    assert_eq!(after.power, BusPower::On);
    assert_eq!(after.last_seen, Some(now));
    assert_eq!(engine.bus.active_source, Some(0x1000));
    assert_eq!(engine.identity.roles["console_a"], 8);
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(
        identity_row(&engine, "identity_moved")["identity"]["kind"],
        "pa_change"
    );
    assert_eq!(
        actions,
        vec![Action::Identify {
            la: 8,
            queries: IdentifyQueries::ALL
        }]
    );
}

#[test]
fn physical_address_change_queues_full_query_behind_shared_slot() {
    let (mut engine, now) = console_before_physical_change(Mode::Shadow);
    engine.handle(Event::Command(Command::Identify(8)), now, wall());
    let changed_at = now + Duration::from_millis(100);
    let confirmed = wall() + chrono::Duration::seconds(10);
    let actions = engine.handle(
        Event::Frame(Frame::from_hex(8, 15, "84100001").unwrap()),
        changed_at,
        confirmed,
    );
    assert!(actions.is_empty());
    let entry = &engine.bus.entries[&8];
    assert_eq!(entry.power, BusPower::On);
    assert_eq!(entry.last_seen, Some(changed_at));
    assert_eq!(entry.confirmed_at, Some(confirmed));
    assert!(entry.verified);
    assert_eq!(engine.bus.active_source, Some(0x1000));
    assert_eq!(
        engine.handle(Event::Tick, now + Duration::from_secs(1), wall()),
        vec![Action::Identify {
            la: 8,
            queries: IdentifyQueries::ALL
        }]
    );
}

#[test]
fn physical_address_change_of_stopped_role_does_not_rewake_it() {
    let (mut engine, now) = console_before_address_move();
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    engine.handle(
        Event::Command(Command::Standby("console_b".into())),
        now,
        wall(),
    );
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84100004");
    frame(&mut engine, now + Duration::from_secs(1), 8, 0, "9000");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let retry_at = now + Duration::from_millis(engine.config.timing.takeover_settle_ms);
    let actions = engine.handle(Event::Tick, retry_at, wall());
    assert!(!engine.identity.roles.contains_key("console_b"));
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, Action::CecSend { .. }))
    );
    assert_no_standby_decision(&engine, "console_b");
}

#[test]
fn physical_address_change_defers_to_another_logical_address_holding_the_pa() {
    let (mut engine, now) = console_before_physical_change(Mode::Shadow);
    identify_atv(&mut engine, now);
    frame(&mut engine, now + Duration::from_secs(1), 8, 15, "84210004");
    assert!(!engine.bus.entries.contains_key(&4));
    let entry = &engine.bus.entries[&8];
    assert_eq!(entry.physical, Some(0x2100));
    assert_eq!(entry.vendor, Some(0x0010fa));
    assert_eq!(entry.osd.as_deref(), Some("Apple TV"));
    assert_eq!(engine.identity.roles["streamer"], 8);
    assert!(!engine.identity.roles.contains_key("console_a"));
    assert_eq!(engine.bus.active_source, None);
}

#[test]
fn physical_address_change_from_bridge_never_creates_a_bus_identity() {
    let (mut engine, now) = setup();
    for data in ["84250004", "870009BF", "47436F6E736F6C652041", "822500"] {
        frame(&mut engine, now, 0, 15, data);
    }
    frame(&mut engine, now + Duration::from_secs(1), 0, 15, "84100004");
    assert!(!engine.bus.entries.contains_key(&0));
    assert!(engine.identity.roles.is_empty());
    assert_eq!(engine.bus.active_source, None);
}

#[test]
fn different_device_claiming_a_known_address_does_not_wake_the_old_role() {
    for mode in [Mode::Active, Mode::Shadow] {
        let (mut engine, now) = console_before_physical_change(mode);
        frame(&mut engine, now, 8, 0, "36");
        assert_eq!(engine.roles["console_a"].power, RolePower::Off);
        assert_eq!(engine.identity.roles["console_a"], 8);
        assert!(engine.bus.entries[&8].verified);
        for (ms, data, to) in [
            (100, "84240004", 15),
            (200, "87080046", 15),
            (300, "47436F6E736F6C652042", 0),
            (400, "04", 0),
            (500, "822400", 15),
        ] {
            let effects = frame(&mut engine, now + Duration::from_millis(ms), 8, to, data);
            assert_eq!(engine.roles["console_a"].power, RolePower::Off);
            assert!(!engine.identity.roles.contains_key("console_a"));
            if ms == 100 {
                assert_eq!(engine.decisions.len(), 1);
                assert_eq!(
                    identity_row(&engine, "identity_replaced")["role"],
                    "console_a"
                );
            } else {
                assert!(
                    engine
                        .decisions
                        .iter()
                        .all(|decision| decision.role.as_deref() != Some("console_a"))
                );
            }
            if ms <= 300 {
                assert!(
                    effects
                        .iter()
                        .all(|action| matches!(action, Action::Identify { .. }))
                );
            }
        }
        assert_eq!(engine.identity.roles["console_b"], 8);
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert_eq!(engine.bus.active_source, Some(0x2400));
    }
}

#[test]
fn native_transport_failures_neither_ack_nor_establish_target_absence() {
    use choregos::engine::SendStatus;
    for status in [SendStatus::ArbLost, SendStatus::LineError, SendStatus::Busy] {
        for later_nacks in [false, true] {
            let (mut engine, takeover, settle) =
                takeover_from_streamer_with_policy(Mode::Active, Takeover::CecStandby);
            for round in 0..=engine.config.timing.standby_retries {
                let now = takeover + settle * u32::from(round) + Duration::from_millis(1);
                for opcode in [0x36, 0x8f] {
                    engine.handle(
                        Event::SendResult {
                            to: 4,
                            data: vec![opcode],
                            status,
                            attempts: Some(5),
                        },
                        now,
                        wall(),
                    );
                    if later_nacks {
                        engine.handle(
                            Event::SendResult {
                                to: 4,
                                data: vec![opcode],
                                status: SendStatus::Nack,
                                attempts: Some(1),
                            },
                            now,
                            wall(),
                        );
                    }
                }
                engine.handle(
                    Event::Tick,
                    takeover + settle * (u32::from(round) + 1),
                    wall(),
                );
            }
            assert_standby_unknown(&engine, "streamer", later_nacks);
        }
    }
}

#[test]
fn raw_send_limit_is_specific_to_the_selected_bridge() {
    use choregos::config::BridgeConfig;
    for bridge in [
        BridgeConfig::Tasmota {
            topic: "cec".into(),
            logical_address: 0,
        },
        BridgeConfig::Aether {
            node: "cec-bridge".into(),
            logical_address: 0,
        },
    ] {
        let max = bridge.max_raw_bytes();
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        config.bridge = bridge;
        let now = Instant::now();
        let mut engine = Engine::new(config, now, vec![], 1);
        for len in [14, 15, 16] {
            let data = vec![0x44; len];
            let actions = engine.handle(
                Event::Command(Command::SendRaw {
                    to: 4,
                    data: data.clone(),
                }),
                now,
                wall(),
            );
            assert_eq!(
                actions,
                if len <= max {
                    vec![Action::CecSend { to: 4, data }]
                } else {
                    vec![]
                }
            );
        }
    }
}

#[test]
fn promiscuous_bridge_address_frames_never_learn_or_signal_a_role() {
    let (mut engine, now) = setup();
    for data in ["84210004", "870010FA", "4753747265616D6572", "822100", "04"] {
        assert!(frame(&mut engine, now, 0, 15, data).is_empty());
        assert!(engine.bus.entries.is_empty());
        assert!(engine.decisions.is_empty());
        assert!(engine.identity.roles.is_empty());
        assert!(engine.intent.active_role.is_none());
        assert!(engine.bus.active_source.is_none());
    }
    // Also exercise BusModel directly: callers other than the engine must not insert own-LA entries.
    let f = Frame::from_hex(0, 15, "84210004").unwrap();
    assert!(engine.bus.handle(&f, now, wall(), false).is_empty());
    assert!(engine.bus.entries.is_empty());
}

#[test]
fn real_native_identify_capture_replays_announced_devices_and_excludes_own_echoes() {
    use choregos::runtime::{
        bridge::Correlation,
        trace::{self, TraceEntry},
    };
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config.bridge = choregos::config::BridgeConfig::Aether {
        node: "cec-bridge".into(),
        logical_address: 0,
    };
    let text = include_str!("../fixtures/aether-identify.jsonl");
    let mut output = vec![];
    choregos::runtime::cli::replay(config.clone(), text, &mut output).unwrap();
    let start = Instant::now();
    let mut engine = Engine::new(config, start, vec![], 1);
    let mut correlation = Correlation::default();
    let mut epoch = None;
    let mut outcomes = 0;
    for line in text.lines() {
        let (ts, entry) = trace::parse_checked(line).unwrap().unwrap();
        let epoch = *epoch.get_or_insert(ts);
        let now = start + (ts - epoch).to_std().unwrap();
        while let Some(deadline) = engine.next_deadline().filter(|d| *d < now) {
            engine.handle(Event::Tick, deadline, ts);
        }
        if let TraceEntry::Sent { to, data, id, .. } = entry {
            correlation.record_send(id, to, data, now);
        } else {
            for event in correlation.apply(&entry, now).events {
                if matches!(event, Event::SendResult { .. }) {
                    outcomes += 1;
                }
                engine.handle(event, now, ts);
            }
        }
        assert!(
            !engine.bus.entries.contains_key(&0),
            "own RX echo inserted bridge LA"
        );
    }
    assert_eq!(
        engine.bus.entries.keys().copied().collect::<Vec<_>>(),
        [1, 4, 5, 11]
    );
    assert!(engine.bus.entries[&4].identified);
    assert!(engine.bus.entries[&5].identified);
    assert_eq!(engine.bus.entries[&4].physical, Some(0x2100));
    assert_eq!(engine.bus.entries[&5].physical, Some(0x2000));
    assert_eq!(engine.bus.entries[&11].osd.as_deref(), Some("Console B"));
    // PA replies for 1/11 were timing errors in the actual capture: no invented PA or identification.
    assert!(engine.bus.entries[&1].physical.is_none());
    assert!(engine.bus.entries[&11].physical.is_none());
    assert!(!engine.bus.entries[&1].identified);
    assert!(!engine.bus.entries[&11].identified);
    assert_eq!(outcomes, 26);
}

#[test]
fn nack_cut_osd_reply_keeps_verified_identity_and_running_role() {
    use choregos::runtime::{bridge::Correlation, trace::TraceEntry};
    use serde_json::json;

    let (mut engine, start) = setup();
    frame(&mut engine, start, 1, 15, "84220001");
    frame(&mut engine, start, 1, 0, "474B6F6469");
    frame(&mut engine, start, 1, 15, "822200");
    assert_eq!(engine.identity.roles["kodi"], 1);
    assert_eq!(engine.roles["kodi"].power, RolePower::On);
    let now = start + Duration::from_secs(4);
    let entry = TraceEntry::AetherBus {
        node: "cec-bridge".into(),
        payload: json!({"ev":"rx","seq":1,"from":1,"to":0,"data":"474B6F","ack":false,"t_us":456}),
    };
    let decoded = Correlation::default().apply(&entry, now);
    let raw = decoded.raw_received.unwrap();
    assert_eq!(raw.data(), "474B6F");
    assert_eq!(raw.ack, Some(false));
    assert!(matches!(&decoded.events[..], [Event::Frame(Frame {
        opcode: None, params, ack: Some(false), t_us: Some(456), ..
    })] if params.is_empty()));
    for event in decoded.events {
        engine.handle(event, now, wall());
        assert!(!engine.decisions.iter().any(|d| d.reason == "identity_lost"));
    }
    engine.handle(Event::Tick, now + Duration::from_secs(4), wall());
    assert_eq!(engine.bus.entries[&1].osd.as_deref(), Some("Kodi"));
    assert!(engine.bus.entries[&1].verified);
    assert_eq!(engine.identity.roles["kodi"], 1);
    assert_eq!(engine.roles["kodi"].power, RolePower::On);
    assert_eq!(engine.bus.entries[&1].last_seen, Some(now));
    assert!(!engine.decisions.iter().any(|d| d.reason == "identity_lost"));
}

#[test]
fn decision_ids_are_monotonic_and_triggers_identify_inputs_and_due_timers() {
    let (mut engine, now) = setup();
    let mut ids = vec![];
    identify_atv(&mut engine, now);
    ids.extend(engine.decisions.iter().map(|decision| decision.id));
    frame(&mut engine, now, 4, 0, "04");
    let wake = engine
        .decisions
        .iter()
        .find(|decision| decision.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(
        wake.trigger,
        Trigger::Frame {
            from: 4,
            to: 0,
            data: "04".into()
        }
    );
    let wake_id = wake.id;
    ids.extend(engine.decisions.iter().map(|decision| decision.id));
    let settle = now + Duration::from_millis(engine.config.timing.takeover_settle_ms);
    // A timer due during an unrelated command must not inherit its command trigger.
    engine.handle(
        Event::Command(Command::SetMode(Mode::Active)),
        settle,
        wall(),
    );
    let command = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "command_set_mode")
        .unwrap();
    assert_eq!(
        command.trigger,
        Trigger::Command {
            command: Command::SetMode(Mode::Active)
        }
    );
    assert_eq!(command.parent, None);
    let settled = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "takeover_settled")
        .unwrap();
    assert_eq!(
        settled.trigger,
        Trigger::Timer {
            name: TimerKind::TakeoverSettle
        }
    );
    assert_eq!(settled.parent, Some(wake_id));
    ids.extend(engine.decisions.iter().map(|decision| decision.id));
    frame(&mut engine, settle, 4, 0, "36");
    ids.extend(engine.decisions.iter().map(|decision| decision.id));
    engine.handle(
        Event::Tick,
        settle + Duration::from_secs(engine.config.timing.off_delay_s),
        wall(),
    );
    assert!(
        engine
            .decisions
            .iter()
            .any(|decision| decision.reason == "off_timer_expired"
                && decision.trigger
                    == Trigger::Timer {
                        name: TimerKind::RoomOff
                    })
    );
    ids.extend(engine.decisions.iter().map(|decision| decision.id));
    assert!(!ids.is_empty());
    assert_eq!(ids[0], 1);
    assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1), "{ids:?}");
}

#[test]
fn standby_expectation_stays_on_the_wake_decision_across_retries() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    let wake = engine
        .decisions
        .iter()
        .find(|decision| decision.to == Some(RolePower::On))
        .unwrap();
    let parent = wake.id;
    assert!(
        wake.actions
            .iter()
            .any(|action| matches!(action, Action::CecSend { to: 4, data } if data == &[0x36]))
    );
    for round in 1..=u32::from(engine.config.timing.standby_retries) + 1 {
        engine.handle(Event::Tick, takeover + settle * round, wall());
        assert_no_standby_decision(&engine, "streamer");
        for followup in &engine.decisions {
            if followup.reason == "takeover_settled" {
                assert_eq!(followup.parent, Some(parent));
            }
        }
        assert_eq!(
            engine
                .expectations(parent)
                .unwrap()
                .iter()
                .find(|expectation| expectation.subject == "role:streamer")
                .unwrap()
                .attempts,
            round.min(u32::from(engine.config.timing.standby_retries)) as u8
        );
    }
    assert_standby_unknown(&engine, "streamer", false);
}

#[test]
fn mixed_all_off_attaches_every_dispatched_stop_to_the_command_decision() {
    let (mut engine, now) = console_before_address_move();
    engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall());
    engine.handle(
        Event::Command(Command::Standby("console_b".into())),
        now,
        wall(),
    );
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    engine.handle(Event::Command(Command::AllOff), now, wall());
    let stop = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "all_off")
        .unwrap();
    assert_eq!(stop.role.as_deref(), Some("streamer"));
    let stopping_id = stop.id;
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    engine.handle(Event::Tick, now + settle, wall());
    let expectations = engine.expectations(stopping_id).unwrap();
    for role in ["streamer", "console_b"] {
        assert_eq!(
            expectations
                .iter()
                .find(|expectation| expectation.subject.strip_prefix("role:") == Some(role))
                .unwrap()
                .attempts,
            1
        );
    }
}

#[test]
fn warmup_boundary_preserves_command_trigger_and_does_not_claim_buffered_role_rows() {
    let (mut engine, start) = setup();
    let now = start + Duration::from_secs(3);
    let command = Command::SendRaw {
        to: 4,
        data: vec![0x36],
    };
    engine.handle(Event::Command(command.clone()), now, wall());
    let row = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "command_send_raw")
        .unwrap();
    assert_eq!(row.trigger, Trigger::Command { command });
    assert_eq!(row.parent, None);

    // A bound but Off target is stopped during the same handle as another role's
    // buffered wake. That resync row must not become the stopped target's parent.
    let (mut engine, start) = setup();
    engine.handle(
        Event::Command(Command::SetMode(Mode::Active)),
        start,
        wall(),
    );
    identify_atv(&mut engine, start);
    frame(&mut engine, start, 8, 15, "84240004");
    frame(&mut engine, start, 8, 15, "87080046");
    frame(&mut engine, start, 8, 0, "47436F6E736F6C652042");
    engine.handle(Event::BridgeOnline, start, wall());
    frame(&mut engine, start, 4, 0, "04");
    let now = start + Duration::from_secs(3);
    engine.handle(
        Event::Command(Command::Standby("console_b".into())),
        now,
        wall(),
    );
    assert!(
        engine
            .decisions
            .iter()
            .any(|decision| decision.reason == "resync_complete"
                && decision.role.as_deref() == Some("streamer")
                && decision.trigger
                    == Trigger::Timer {
                        name: TimerKind::Warmup
                    })
    );
    let command = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "command_standby")
        .unwrap();
    assert_eq!(
        command.actions,
        vec![
            Action::CecSend {
                to: 8,
                data: vec![0x36]
            },
            Action::CecSend {
                to: 8,
                data: vec![0x8f]
            }
        ]
    );
    assert!(
        command
            .expectations
            .iter()
            .any(|expectation| expectation.subject == "role:console_b")
    );
    let settle = Duration::from_millis(engine.config.timing.takeover_settle_ms);
    engine.handle(Event::Tick, now + settle, wall());
    assert_no_standby_decision(&engine, "console_b");

    // Early completion by an unrelated device's reply is still warmup, not
    // evidence that this reply itself woke the buffered role.
    let (mut engine, start) = setup();
    identify_atv(&mut engine, start);
    engine.handle(Event::BridgeOnline, start, wall());
    frame(&mut engine, start, 4, 0, "04");
    frame(
        &mut engine,
        start + Duration::from_millis(300),
        5,
        0,
        "9001",
    );
    let row = engine
        .decisions
        .iter()
        .find(|decision| {
            decision.reason == "resync_complete" && decision.role.as_deref() == Some("streamer")
        })
        .unwrap();
    assert_eq!(
        row.trigger,
        Trigger::Timer {
            name: TimerKind::Warmup
        }
    );
}

#[test]
fn external_tv_on_does_not_override_off_intent_or_suppress_wake() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    engine.handle(Event::Command(Command::AllOff), now, wall());
    let now = now + Duration::from_secs(engine.config.timing.off_delay_s);
    engine.handle(Event::Tick, now, wall());
    let tv = engine.config.tv.entity.clone();
    ha(&mut engine, now, tv, "on", None);
    assert_eq!(engine.intent.power, RoomPower::Off);
    assert!(frame(&mut engine, now, 4, 0, "04").contains(&Action::WakeTv));
}

#[test]
fn room_intent_tracks_wake_settle_release_and_all_off() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    assert_eq!(engine.intent.power, RoomPower::On);
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    assert_eq!(engine.intent.receiver_source.as_deref(), Some("Streamer"));
    engine.handle(Event::Tick, now + Duration::from_secs(2), wall());
    assert_eq!(engine.intent.receiver_source.as_deref(), Some("Streamer"));
    frame(&mut engine, now + Duration::from_secs(3), 4, 0, "36");
    assert_eq!(engine.intent.power, RoomPower::On);
    assert_eq!(engine.intent.active_role, None);
    engine.handle(Event::Tick, now + Duration::from_secs(6), wall());
    assert_eq!(engine.intent, RoomIntent::off(wall()));
    frame(&mut engine, now + Duration::from_secs(7), 4, 0, "04");
    engine.handle(
        Event::Command(Command::AllOff),
        now + Duration::from_secs(8),
        wall(),
    );
    assert_eq!(engine.intent.power, RoomPower::On);
    assert_eq!(engine.intent.active_role, None);
    engine.handle(Event::Tick, now + Duration::from_secs(11), wall());
    assert_eq!(engine.intent, RoomIntent::off(wall()));
}

#[test]
fn direct_observations_update_only_their_truth_source() {
    let (mut engine, now) = setup();
    assert!(
        engine
            .handle(
                Event::TvPower {
                    state: DirectPower::On,
                    at: wall()
                },
                now,
                wall()
            )
            .is_empty()
    );
    assert!(engine.decisions.is_empty());
    assert_eq!(engine.tv_direct, Some((DirectPower::On, wall())));
    assert_eq!(engine.intent, RoomIntent::default());
    assert!(engine.ha.is_empty());
    let roles_before = engine.roles.len();
    for role in ["console_b", "unknown_role"] {
        assert!(
            engine
                .handle(
                    Event::ConsolePower {
                        role: role.into(),
                        state: choregos::state::ConsoleState::Awake,
                        at: wall(),
                    },
                    now,
                    wall()
                )
                .is_empty()
        );
        assert!(engine.decisions.is_empty());
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(
            engine.roles["console_b"].direct,
            Some((choregos::state::ConsoleState::Awake, wall()))
        );
        assert_eq!(engine.roles.len(), roles_before);
        assert!(!engine.roles.contains_key("unknown_role"));
        assert_eq!(engine.intent, RoomIntent::default());
        assert_eq!(engine.tv_direct, Some((DirectPower::On, wall())));
        assert!(engine.ha.is_empty());
    }
}

#[test]
fn repeated_rewake_requires_ha_on_observed_after_the_last_room_off() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    for entity in [
        engine.config.tv.entity.clone(),
        engine.config.receiver.entity.clone(),
    ] {
        ha(&mut engine, now, entity, "on", Some(wall()));
    }
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now + Duration::from_secs(1), 4, 0, "36");
    let off_wall = wall() + chrono::Duration::seconds(4);
    engine.handle(Event::Tick, now + Duration::from_secs(4), off_wall);
    assert_eq!(engine.intent.off_at, Some(off_wall));
    let first_wake = frame(&mut engine, now + Duration::from_millis(4001), 4, 0, "04");
    assert!(first_wake.contains(&Action::WakeTv));
    frame(&mut engine, now + Duration::from_millis(4500), 4, 0, "36");
    let second_wake = frame(&mut engine, now + Duration::from_millis(5000), 4, 0, "04");
    assert!(second_wake.contains(&Action::WakeTv));
    assert!(second_wake.contains(&Action::ha(
        "media_player",
        "turn_on",
        &engine.config.receiver.entity
    )));
    assert_eq!(engine.intent.off_at, Some(off_wall));
    for (step, changed, redundant) in [
        (6, off_wall, true),
        (7, off_wall + chrono::Duration::milliseconds(1), false),
    ] {
        for entity in [
            engine.config.tv.entity.clone(),
            engine.config.receiver.entity.clone(),
        ] {
            ha(
                &mut engine,
                now + Duration::from_secs(step),
                entity,
                "on",
                Some(changed),
            );
        }
        frame(&mut engine, now + Duration::from_secs(step), 4, 0, "36");
        let actions = frame(
            &mut engine,
            now + Duration::from_secs(step) + Duration::from_millis(1),
            4,
            0,
            "04",
        );
        assert_eq!(actions.contains(&Action::WakeTv), redundant);
        assert_eq!(
            actions.contains(&Action::ha(
                "media_player",
                "turn_on",
                &engine.config.receiver.entity
            )),
            redundant
        );
    }
}

#[test]
fn all_off_cancelled_before_expiry_does_not_force_redundant_power_requests() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    for entity in [
        engine.config.tv.entity.clone(),
        engine.config.receiver.entity.clone(),
    ] {
        ha(&mut engine, now, entity, "on", None);
    }
    frame(&mut engine, now, 4, 0, "04");
    engine.handle(
        Event::Command(Command::AllOff),
        now + Duration::from_secs(1),
        wall(),
    );
    assert_eq!(engine.intent.power, RoomPower::On);
    assert_eq!(engine.intent.off_at, None);
    let wake = frame(&mut engine, now + Duration::from_secs(2), 4, 0, "04");
    assert!(!wake.contains(&Action::WakeTv));
    assert!(!wake.contains(&Action::ha(
        "media_player",
        "turn_on",
        &engine.config.receiver.entity
    )));
    assert!(
        !engine
            .handle(Event::Tick, now + Duration::from_secs(5), wall())
            .contains(&Action::TvOff)
    );
}

#[test]
fn takeover_intent_uses_the_new_source_immediately_and_reload_clears_it() {
    let (mut engine, now) = setup();
    identify_atv(&mut engine, now);
    frame(&mut engine, now, 4, 0, "04");
    frame(&mut engine, now, 8, 15, "84230004");
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_a"));
    assert_eq!(engine.intent.receiver_source.as_deref(), Some("Console A"));
    let mut config = (*engine.config).clone();
    config.receiver.select_source = false;
    engine.handle(
        Event::ConfigReloaded(std::sync::Arc::new(config)),
        now,
        wall(),
    );
    assert_eq!(engine.intent.receiver_source, None);
    let mut config = (*engine.config).clone();
    config.bridge = choregos::config::BridgeConfig::Aether {
        node: "cec-bridge".into(),
        logical_address: 0,
    };
    engine.handle(
        Event::ConfigReloaded(std::sync::Arc::new(config)),
        now,
        wall(),
    );
    assert_eq!(engine.intent.active_role, None);
}

#[test]
fn config_reload_discards_all_direct_observations_without_a_bridge_change() {
    let (mut engine, now) = setup();
    engine.handle(
        Event::TvPower {
            state: DirectPower::On,
            at: wall(),
        },
        now,
        wall(),
    );
    for role in engine.roles.keys().cloned().collect::<Vec<_>>() {
        engine.handle(
            Event::ConsolePower {
                role,
                state: choregos::state::ConsoleState::Awake,
                at: wall(),
            },
            now,
            wall(),
        );
    }
    assert!(engine.roles.values().all(|role| role.direct.is_some()));
    engine.handle(Event::ConfigReloaded(engine.config.clone()), now, wall());
    assert_eq!(engine.tv_direct, None);
    assert!(engine.roles.values().all(|role| role.direct.is_none()));
}

fn verdict_event(engine: &mut Engine, start: Instant, ms: u64, event: Event) -> Vec<Action> {
    engine.handle(
        event,
        start + Duration::from_millis(ms),
        wall() + chrono::Duration::milliseconds(ms as i64),
    )
}

fn verdict_ha(engine: &mut Engine, start: Instant, ms: u64, entity: String, state: &str) {
    verdict_event(
        engine,
        start,
        ms,
        Event::HaState {
            entity,
            state: state.into(),
            attrs: BTreeMap::new(),
            changed: Some(wall() + chrono::Duration::milliseconds(ms as i64)),
            updated: None,
        },
    );
}

fn verdict_wake() -> (Engine, Instant, u64) {
    verdict_wake_transport(false)
}

fn verdict_wake_transport(direct: bool) -> (Engine, Instant, u64) {
    verdict_wake_observers(direct, false)
}

fn verdict_wake_observers(direct: bool, receiver: bool) -> (Engine, Instant, u64) {
    let (mut engine, start) = setup();
    if !direct {
        std::sync::Arc::make_mut(&mut engine.config).tv.off = choregos::config::TvOffConfig::Ha;
    }
    if receiver {
        std::sync::Arc::make_mut(&mut engine.config)
            .receiver
            .observe = Some(choregos::config::ReceiverObserveConfig::Denon {
            host: "receiver.example".into(),
            port: 8080,
        });
    }
    identify_atv(&mut engine, start);
    verdict_event(
        &mut engine,
        start,
        0,
        Event::Command(Command::SetMode(Mode::Active)),
    );
    verdict_event(
        &mut engine,
        start,
        100,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    let id = engine.decisions.last().unwrap().id;
    (engine, start, id)
}

#[test]
fn wake_verdict_achieves_with_fresh_ha_and_records_latency() {
    let (mut engine, start, id) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    // A retained pre-decision On is not evidence of this wake.
    verdict_event(
        &mut engine,
        start,
        200,
        Event::HaState {
            entity: tv.clone(),
            state: "on".into(),
            attrs: BTreeMap::new(),
            changed: Some(wall()),
            updated: None,
        },
    );
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    verdict_ha(&mut engine, start, 1000, receiver, "on");
    verdict_ha(&mut engine, start, 1500, tv, "on");
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);
    assert_eq!(
        update.expectations[0].outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "on".into(),
            latency_ms: 1400
        }
    );
    assert_eq!(
        update.expectations[1].outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "on".into(),
            latency_ms: 900
        }
    );
}

#[test]
fn wake_verdict_is_partial_when_receiver_never_reports_on() {
    let (mut engine, start, id) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 1000, tv, "on");
    verdict_event(&mut engine, start, 10100, Event::Tick);
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Partial);
    assert_eq!(
        update.expectations[1].outcome,
        Outcome::Unknown { observed: None }
    );
}

#[test]
fn direct_tv_observation_wins_before_ha_and_ha_only_configuration_excludes_it() {
    for direct in [true, false] {
        let (mut engine, start, id) = verdict_wake_transport(true);
        if !direct {
            // Change the transport before creating a fresh wake, through a reload.
            let mut config = (*engine.config).clone();
            config.tv.off = choregos::config::TvOffConfig::Ha;
            verdict_event(
                &mut engine,
                start,
                200,
                Event::ConfigReloaded(std::sync::Arc::new(config)),
            );
            assert_eq!(
                engine.expectations(id).unwrap()[0].outcome,
                Outcome::Unknown { observed: None }
            );
            verdict_event(
                &mut engine,
                start,
                4000,
                Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
            );
            verdict_event(
                &mut engine,
                start,
                4100,
                Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
            );
            let expectation = &engine.decisions.last().unwrap().expectations[0];
            assert_eq!(expectation.via, vec![Via::Ha]);
            continue;
        }
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 500, receiver, "on");
        verdict_event(
            &mut engine,
            start,
            600,
            Event::TvPower {
                state: DirectPower::On,
                at: wall() + chrono::Duration::milliseconds(600),
            },
        );
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(update.verdict, Verdict::Achieved);
        assert_eq!(
            update.expectations[0].outcome,
            Outcome::Met {
                via: Via::TvDirect,
                observed: "on".into(),
                latency_ms: 500
            }
        );
    }
}

#[test]
fn takeover_standby_uses_independent_console_evidence_or_honest_cec_only() {
    for direct in [true, false] {
        let (mut engine, start) = setup();
        let config = std::sync::Arc::make_mut(&mut engine.config);
        config.mode = Mode::Active;
        config.tv.off = choregos::config::TvOffConfig::Ha;
        config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
            host: "console.example".into(),
            port: 9302,
            idle_poll_s: 2,
            start_wake: choregos::config::StartWake::Off,
            boot_s: 30,
            rest_s: 30,
            standby_off_s: 0,
        });
        identify_atv(&mut engine, start);
        verdict_event(
            &mut engine,
            start,
            100,
            Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
        );
        verdict_event(
            &mut engine,
            start,
            1000,
            Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
        );
        let id = engine.decisions.last().unwrap().id;
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 1100, tv, "on");
        verdict_ha(&mut engine, start, 1200, receiver, "on");
        verdict_event(
            &mut engine,
            start,
            1300,
            Event::Frame(Frame::from_hex(4, 0, "9001").unwrap()),
        );
        // CEC cannot prematurely hide the independent probe's result.
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
        if direct {
            verdict_event(
                &mut engine,
                start,
                1400,
                Event::ConsolePower {
                    role: "streamer".into(),
                    state: choregos::state::ConsoleState::Standby,
                    at: wall() + chrono::Duration::milliseconds(1400),
                },
            );
        } else {
            let deadline = 1000 + engine.config.verify.probe_window_s * 1000;
            verdict_event(&mut engine, start, deadline, Event::Tick);
        }
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(update.verdict, Verdict::Achieved);
        let outcome = &update
            .expectations
            .iter()
            .find(|expectation| expectation.subject == "role:streamer")
            .unwrap()
            .outcome;
        if direct {
            assert!(matches!(outcome, Outcome::Met { via: Via::Ps5, .. }));
        } else {
            assert!(matches!(outcome, Outcome::CecOnly { observed } if observed == "standby"));
        }
    }
}

#[test]
fn displaced_role_reporting_on_misses_after_the_final_retry() {
    let (mut engine, takeover, settle) = takeover_from_streamer();
    for round in 1..=u32::from(engine.config.timing.standby_retries) + 1 {
        frame(
            &mut engine,
            takeover + settle * round - Duration::from_millis(1),
            4,
            0,
            "9000",
        );
        engine.handle(Event::Tick, takeover + settle * round, wall());
    }
    let expectation = standby_expectation(&engine, "streamer");
    assert_eq!(expectation.attempts, engine.config.timing.standby_retries);
    assert_eq!(
        expectation.outcome,
        Outcome::Missed {
            observed: "on".into()
        }
    );
}

#[test]
fn non_verifying_roles_without_probes_contribute_no_standby_expectations() {
    for report in [false, true] {
        let (mut engine, stopped, settle) = stop_non_verifying_console(Takeover::CecStandby, false);
        if report {
            frame(
                &mut engine,
                stopped + Duration::from_millis(1),
                8,
                0,
                "9001",
            );
        }
        engine.handle(Event::Tick, stopped + settle * 3, wall());
        assert!(
            (1..engine.next_decision_id)
                .filter_map(|id| engine.expectations(id))
                .flatten()
                .all(|expectation| expectation.subject != "role:console_a")
        );
    }
}

#[test]
fn room_off_verdict_reports_achieved_and_missed_without_changing_intent() {
    for reached in [true, false] {
        let (mut engine, start, _) = verdict_wake();
        verdict_event(
            &mut engine,
            start,
            200,
            Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
        );
        verdict_event(&mut engine, start, 3200, Event::Tick);
        let id = engine
            .decisions
            .iter()
            .find(|decision| decision.reason == "off_timer_expired")
            .unwrap()
            .id;
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        let value = if reached { "off" } else { "on" };
        verdict_ha(&mut engine, start, 4000, tv, value);
        verdict_ha(&mut engine, start, 4100, receiver, value);
        if !reached {
            let deadline = 3200 + engine.config.verify.tv_s * 1000;
            verdict_event(&mut engine, start, deadline, Event::Tick);
        }
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(
            update.verdict,
            if reached {
                Verdict::Achieved
            } else {
                Verdict::Missed
            }
        );
        assert_eq!(engine.intent.power, RoomPower::Off);
    }
}

/// The receiver reports off 0.2–10 s after `turn_off` (its integration polls), so its
/// off expectation has its own, longer deadline than the 2 s turn-on.
#[test]
fn receiver_off_uses_its_own_deadline_longer_than_receiver_on() {
    let (mut engine, start, _) = verdict_wake();
    assert!(engine.config.verify.receiver_off_s > engine.config.verify.receiver_s);
    verdict_event(
        &mut engine,
        start,
        200,
        Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
    );
    verdict_event(&mut engine, start, 3200, Event::Tick);
    let id = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "off_timer_expired")
        .unwrap()
        .id;
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 4000, tv, "off");
    // Past the on-deadline, inside the off-deadline: the live 10.17 s case.
    let late = 3200 + engine.config.verify.receiver_s * 1000 + 170;
    verdict_event(&mut engine, start, late - 10, Event::Tick);
    assert!(!engine.verdicts.iter().any(|update| update.id == id));
    verdict_ha(&mut engine, start, late, receiver, "off");
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);
}

fn room_off_after_confirmed_ha_on() -> (Engine, Instant, u64) {
    let (mut engine, start, _) = verdict_wake();
    std::sync::Arc::make_mut(&mut engine.config).tv.off = choregos::config::TvOffConfig::Webos {
        host: "tv.example".into(),
        port: 3001,
        key_env: "CHOREGOS_TV_KEY".into(),
    };
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 2000, tv, "on");
    verdict_ha(&mut engine, start, 2100, receiver, "on");
    verdict_event(
        &mut engine,
        start,
        5000,
        Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
    );
    verdict_event(&mut engine, start, 8000, Event::Tick);
    let id = engine
        .decisions
        .iter()
        .find(|row| row.reason == "off_timer_expired")
        .unwrap()
        .id;
    (engine, start, id)
}

#[test]
fn quick_rewake_cannot_reuse_ha_on_older_than_pending_room_off() {
    let (mut engine, start, off_id) = room_off_after_confirmed_ha_on();
    let actions = verdict_event(
        &mut engine,
        start,
        20000,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    assert!(actions.contains(&Action::WakeTv));
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.expectations[0].outcome, Outcome::Pending);
    assert_eq!(
        engine.expectations(off_id).unwrap()[0].outcome,
        Outcome::Unknown { observed: None }
    );
}

#[test]
fn quick_rewake_uses_newer_direct_off_instead_of_older_matching_ha_on() {
    let (mut engine, start, off_id) = room_off_after_confirmed_ha_on();
    verdict_event(
        &mut engine,
        start,
        9000,
        Event::TvPower {
            state: DirectPower::Off,
            at: wall() + chrono::Duration::milliseconds(9000),
        },
    );
    engine.settle_expectations(start + Duration::from_millis(30000));
    assert_eq!(
        engine
            .verdicts
            .iter()
            .find(|update| update.id == off_id)
            .unwrap()
            .verdict,
        Verdict::Partial
    );
    let actions = verdict_event(
        &mut engine,
        start,
        31000,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    assert!(actions.contains(&Action::WakeTv));
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.expectations[0].outcome, Outcome::Pending);
}

#[test]
fn quick_room_off_closes_the_pending_wake_before_ha_presettlement() {
    let (mut engine, start, wake_id) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    verdict_event(
        &mut engine,
        start,
        300,
        Event::HaState {
            entity: tv,
            state: "off".into(),
            attrs: BTreeMap::new(),
            changed: Some(wall() + chrono::Duration::milliseconds(50)),
            updated: None,
        },
    );
    verdict_event(
        &mut engine,
        start,
        5000,
        Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
    );
    verdict_event(&mut engine, start, 8000, Event::Tick);
    let off = engine
        .decisions
        .iter()
        .find(|row| row.reason == "off_timer_expired")
        .unwrap();
    assert_eq!(
        off.expectations[0].outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "off".into(),
            latency_ms: 0
        }
    );
    assert_eq!(
        engine.expectations(wake_id).unwrap()[0].outcome,
        Outcome::Unknown { observed: None }
    );
}

#[test]
fn all_off_keeps_creation_met_rows_when_attaching_an_already_off_role() {
    let (mut engine, start) = setup();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s: 2,
        start_wake: choregos::config::StartWake::Off,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 0,
    });
    identify_atv(&mut engine, start);
    frame(&mut engine, start, 8, 15, "84240004");
    frame(&mut engine, start, 8, 15, "87080046");
    frame(&mut engine, start, 8, 0, "47436F6E736F6C652042");
    verdict_event(
        &mut engine,
        start,
        100,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    assert_eq!(engine.roles["streamer"].power, RolePower::On);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    verdict_event(
        &mut engine,
        start,
        500,
        Event::ConsolePower {
            role: "streamer".into(),
            state: choregos::state::ConsoleState::Standby,
            at: wall() + chrono::Duration::milliseconds(500),
        },
    );
    verdict_event(&mut engine, start, 1000, Event::Command(Command::AllOff));
    let decision = engine
        .decisions
        .iter()
        .find(|row| row.reason == "all_off")
        .unwrap();
    let id = decision.id;
    assert_eq!(decision.verdict, Verdict::Pending);
    assert_eq!(decision.expectations.len(), 2);
    let met = Outcome::Met {
        via: Via::Ps5,
        observed: "standby".into(),
        latency_ms: 0,
    };
    assert_eq!(engine.expectations(id).unwrap().len(), 2);
    assert_eq!(engine.expectations(id).unwrap()[0].outcome, met);
    let deadline_ms = 1000
        + engine.config.timing.takeover_settle_ms
            * (u64::from(engine.config.timing.standby_retries) + 1);
    engine.settle_expectations(start + Duration::from_millis(deadline_ms));
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Partial);
    assert_eq!(update.expectations.len(), 2);
    assert_eq!(update.expectations[0].outcome, met);
    assert_eq!(update.expectations[1].subject, "role:console_b");
    assert_eq!(
        update.expectations[1].outcome,
        Outcome::Unknown { observed: None }
    );
}

#[test]
fn room_off_accepts_only_recent_already_off_receiver_samples_at_creation() {
    let window_ms = choregos::config::VerifyConfig::default().receiver_off_s * 1000;
    for age_ms in [1200, window_ms, window_ms + 1] {
        let (mut engine, start, _) = verdict_wake();
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 500, tv, "on");
        verdict_ha(&mut engine, start, 600, receiver, "on");
        verdict_event(
            &mut engine,
            start,
            37000,
            Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
        );
        let receiver = engine.config.receiver.entity.clone();
        verdict_event(
            &mut engine,
            start,
            39000,
            Event::HaState {
                entity: receiver,
                state: "off".into(),
                attrs: BTreeMap::new(),
                changed: Some(wall() + chrono::Duration::milliseconds((40000 - age_ms) as i64)),
                updated: Some(wall() + chrono::Duration::milliseconds(39000)),
            },
        );
        verdict_event(&mut engine, start, 40000, Event::Tick);
        let decision = engine
            .decisions
            .iter()
            .find(|decision| decision.reason == "off_timer_expired")
            .unwrap();
        let id = decision.id;
        let fresh = age_ms <= window_ms;
        let expected = if fresh {
            Outcome::Met {
                via: Via::Ha,
                observed: "off".into(),
                latency_ms: 0,
            }
        } else {
            Outcome::Pending
        };
        assert_eq!(decision.expectations[1].outcome, expected, "age {age_ms}");
        let tv = engine.config.tv.entity.clone();
        verdict_ha(&mut engine, start, 41000, tv, "off");
        if !fresh {
            assert_eq!(
                engine.expectations(id).unwrap()[1].outcome,
                Outcome::Pending
            );
            engine.settle_expectations(start + Duration::from_millis(40000 + window_ms + 1));
        }
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(
            update.verdict,
            if fresh {
                Verdict::Achieved
            } else {
                Verdict::Partial
            }
        );
        assert_eq!(
            update.expectations[1].outcome,
            if fresh {
                expected
            } else {
                Outcome::Unknown { observed: None }
            }
        );
    }
}

#[test]
fn room_off_already_satisfied_independent_sources_achieve_at_creation() {
    let (mut engine, start, _) = verdict_wake();
    std::sync::Arc::make_mut(&mut engine.config).tv.off = choregos::config::TvOffConfig::Webos {
        host: "tv.example".into(),
        port: 3001,
        key_env: "CHOREGOS_TV_KEY".into(),
    };
    // Settle the preceding wake before testing uncontested pre-settlement.
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 150, tv, "on");
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 160, receiver, "on");
    verdict_event(
        &mut engine,
        start,
        200,
        Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
    );
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 2000, receiver, "off");
    verdict_event(
        &mut engine,
        start,
        2100,
        Event::TvPower {
            state: DirectPower::Off,
            at: wall() + chrono::Duration::milliseconds(2100),
        },
    );
    verdict_event(&mut engine, start, 3200, Event::Tick);
    let decision = engine
        .decisions
        .iter()
        .find(|row| row.reason == "off_timer_expired")
        .unwrap();
    assert_eq!(decision.verdict, Verdict::Achieved);
    for (expectation, via) in decision.expectations.iter().zip([Via::TvDirect, Via::Ha]) {
        assert_eq!(
            expectation.outcome,
            Outcome::Met {
                via,
                observed: "off".into(),
                latency_ms: 0
            }
        );
    }
    assert!(
        engine
            .verdicts
            .iter()
            .all(|update| update.id != decision.id)
    );
}

#[test]
fn already_standby_probe_settles_an_attached_command_expectation_at_creation() {
    let (mut engine, start) = setup();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s: 2,
        start_wake: choregos::config::StartWake::Off,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 0,
    });
    identify_atv(&mut engine, start);
    verdict_event(
        &mut engine,
        start,
        100,
        Event::ConsolePower {
            role: "streamer".into(),
            state: choregos::state::ConsoleState::Standby,
            at: wall() + chrono::Duration::milliseconds(100),
        },
    );
    verdict_event(
        &mut engine,
        start,
        1000,
        Event::Command(Command::Standby("streamer".into())),
    );
    let decision = engine
        .decisions
        .iter()
        .find(|row| !row.expectations.is_empty())
        .unwrap();
    assert_eq!(decision.verdict, Verdict::Achieved);
    assert_eq!(
        decision.expectations[0].outcome,
        Outcome::Met {
            via: Via::Ps5,
            observed: "standby".into(),
            latency_ms: 0
        }
    );
}

#[test]
fn already_standby_cec_never_presettles_a_command_expectation() {
    let (mut engine, start) = setup();
    std::sync::Arc::make_mut(&mut engine.config).mode = Mode::Active;
    identify_atv(&mut engine, start);
    verdict_event(
        &mut engine,
        start,
        100,
        Event::Frame(Frame::from_hex(4, 0, "9001").unwrap()),
    );
    verdict_event(
        &mut engine,
        start,
        1000,
        Event::Command(Command::Standby("streamer".into())),
    );
    let decision = engine
        .decisions
        .iter()
        .find(|row| !row.expectations.is_empty())
        .unwrap();
    assert_eq!(decision.verdict, Verdict::Pending);
    assert_eq!(decision.expectations[0].via, vec![Via::Cec]);
    assert_eq!(decision.expectations[0].outcome, Outcome::Pending);
}

#[test]
fn source_selection_expectation_requires_a_new_ha_source_observation() {
    let (mut engine, start, wake) = verdict_wake();
    verdict_event(&mut engine, start, 2100, Event::Tick);
    let decision = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "takeover_settled")
        .unwrap();
    assert_eq!(decision.parent, Some(wake));
    let id = decision.id;
    let expectation = &decision.expectations[0];
    assert_eq!(expectation.field, choregos::action::Field::Source);
    let expected = expectation.expect.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_event(
        &mut engine,
        start,
        2500,
        Event::HaState {
            entity: receiver,
            state: "on".into(),
            attrs: [("source".into(), serde_json::json!(expected))].into(),
            changed: Some(wall()),
            updated: Some(wall() + chrono::Duration::milliseconds(2500)),
        },
    );
    assert_eq!(
        engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap()
            .verdict,
        Verdict::Achieved
    );
    let receiver_power = engine
        .expectations(wake)
        .unwrap()
        .iter()
        .find(|expectation| expectation.subject == "receiver")
        .unwrap();
    assert_eq!(
        receiver_power.outcome,
        Outcome::Pending,
        "attribute freshness is not power freshness"
    );
}

#[test]
fn bridge_offline_and_unrelated_reload_preserve_independent_expectations() {
    for cancellation in 0..3 {
        let (mut engine, start, id) = verdict_wake();
        let event = match cancellation {
            0 => Event::BridgeOffline,
            1 => Event::ConfigReloaded(engine.config.clone()),
            _ => Event::Command(Command::SetMode(Mode::Shadow)),
        };
        verdict_event(&mut engine, start, 500, event);
        if cancellation == 2 {
            let update = engine
                .verdicts
                .iter()
                .find(|update| update.id == id)
                .unwrap();
            assert_eq!(update.verdict, Verdict::Unknown);
            assert!(
                update
                    .expectations
                    .iter()
                    .all(|expectation| expectation.outcome == Outcome::Unknown { observed: None })
            );
            assert_eq!(engine.next_expectation_deadline(), None);
        } else {
            assert!(engine.verdicts.iter().all(|update| update.id != id));
            let tv = engine.config.tv.entity.clone();
            let receiver = engine.config.receiver.entity.clone();
            verdict_ha(&mut engine, start, 600, tv, "on");
            verdict_ha(&mut engine, start, 700, receiver, "on");
            assert_eq!(
                engine
                    .verdicts
                    .iter()
                    .find(|update| update.id == id)
                    .unwrap()
                    .verdict,
                Verdict::Achieved
            );
        }
    }
}

#[test]
fn shadow_rows_and_actionless_rows_have_no_observable_verdict() {
    let (mut engine, start) = setup();
    identify_atv(&mut engine, start);
    frame(&mut engine, start, 4, 0, "04");
    assert!(
        engine
            .decisions
            .iter()
            .all(|decision| decision.verdict == Verdict::None && decision.expectations.is_empty())
    );
    assert_eq!(engine.next_expectation_deadline(), None);
}

#[test]
fn an_unreachable_sample_replaces_the_sources_earlier_disagreement() {
    let (mut engine, start, id) = verdict_wake_transport(true);
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 500, receiver, "on");
    for (ms, state) in [
        (600, DirectPower::Off),
        (700, DirectPower::Unreachable),
        (800, DirectPower::Unreachable),
    ] {
        verdict_event(
            &mut engine,
            start,
            ms,
            Event::TvPower {
                state,
                at: wall() + chrono::Duration::milliseconds(ms as i64),
            },
        );
    }
    let deadline = 100 + engine.config.verify.tv_s * 1000;
    verdict_event(&mut engine, start, deadline, Event::Tick);
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Partial);
    assert_eq!(
        update.expectations[0].outcome,
        Outcome::Missed {
            observed: "unreachable".into()
        }
    );
}

#[test]
fn wake_power_expectations_exist_only_for_dispatched_power_actions() {
    for tv_on in [false, true] {
        for receiver_on in [false, true] {
            let (mut engine, start) = setup();
            identify_atv(&mut engine, start);
            verdict_event(
                &mut engine,
                start,
                0,
                Event::Command(Command::SetMode(Mode::Active)),
            );
            let tv = engine.config.tv.entity.clone();
            let receiver = engine.config.receiver.entity.clone();
            verdict_ha(&mut engine, start, 10, tv, if tv_on { "on" } else { "off" });
            verdict_ha(
                &mut engine,
                start,
                20,
                receiver,
                if receiver_on { "on" } else { "off" },
            );
            let actions = verdict_event(
                &mut engine,
                start,
                100,
                Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
            );
            let decision = engine.decisions.last().unwrap();
            assert_eq!(actions.contains(&Action::WakeTv), !tv_on);
            assert_eq!(
                decision
                    .expectations
                    .iter()
                    .any(|expectation| expectation.subject == "tv"),
                !tv_on
            );
            assert_eq!(
                decision
                    .expectations
                    .iter()
                    .any(|expectation| expectation.subject == "receiver"),
                !receiver_on
            );
            assert_eq!(
                decision.verdict,
                if tv_on && receiver_on {
                    Verdict::None
                } else {
                    Verdict::Pending
                }
            );
        }
    }
}

#[test]
fn opted_out_cec_standby_uses_only_a_configured_probe() {
    use choregos::{config::ProbeConfig, state::ConsoleState};
    for confirmed in [false, true] {
        let (mut engine, start) = setup();
        let config = std::sync::Arc::make_mut(&mut engine.config);
        config.mode = Mode::Active;
        config.tv.off = choregos::config::TvOffConfig::Ha;
        let console = config
            .device
            .iter_mut()
            .find(|device| device.role == "console_a")
            .unwrap();
        assert!(!console.verify_standby);
        console.probe = Some(ProbeConfig::Ps5 {
            host: "console.example".into(),
            port: 9302,
            idle_poll_s: 2,
            start_wake: choregos::config::StartWake::Off,
            boot_s: 30,
            rest_s: 30,
            standby_off_s: 0,
        });
        identify_atv(&mut engine, start);
        verdict_event(
            &mut engine,
            start,
            100,
            Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
        );
        verdict_event(
            &mut engine,
            start,
            1000,
            Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
        );
        let id = engine.decisions.last().unwrap().id;
        assert_eq!(
            standby_expectation(&engine, "console_a").deadline_ms,
            engine.config.verify.probe_window_s * 1000
        );
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 1100, tv, "on");
        verdict_ha(&mut engine, start, 1150, receiver, "on");
        for (ms, data) in [(1200, "9000"), (1250, "9001")] {
            verdict_event(
                &mut engine,
                start,
                ms,
                Event::Frame(Frame::from_hex(8, 0, data).unwrap()),
            );
            let expectation = standby_expectation(&engine, "console_a");
            assert_eq!(expectation.via, vec![Via::Ps5]);
            assert_eq!(
                expectation.outcome,
                Outcome::Pending,
                "CEC neither confirms nor refutes an opted-out role"
            );
        }
        for (ms, state) in [
            (1400, ConsoleState::Awake),
            (3400, ConsoleState::Unreachable),
            (5400, ConsoleState::Unreachable),
            (7400, ConsoleState::Unreachable),
            (9400, ConsoleState::Unreachable),
        ] {
            verdict_event(
                &mut engine,
                start,
                ms,
                Event::ConsolePower {
                    role: "console_a".into(),
                    state,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            );
            assert_eq!(
                standby_expectation(&engine, "console_a").outcome,
                Outcome::Pending
            );
        }
        if confirmed {
            verdict_event(
                &mut engine,
                start,
                11000,
                Event::ConsolePower {
                    role: "console_a".into(),
                    state: ConsoleState::Standby,
                    at: wall() + chrono::Duration::milliseconds(11000),
                },
            );
        } else {
            let deadline = 1000 + engine.config.verify.probe_window_s * 1000;
            let actions = verdict_event(&mut engine, start, deadline, Event::Tick);
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::CecSend { to: 8, .. }))
            );
        }
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        let expectation = update
            .expectations
            .iter()
            .find(|expectation| expectation.subject == "role:console_a")
            .unwrap();
        assert_eq!(expectation.attempts, 0);
        assert_eq!(
            update.verdict,
            if confirmed {
                Verdict::Achieved
            } else {
                Verdict::Partial
            }
        );
        if confirmed {
            assert_eq!(
                expectation.outcome,
                Outcome::Met {
                    via: Via::Ps5,
                    observed: "standby".into(),
                    latency_ms: 10000,
                }
            );
        } else {
            assert_eq!(expectation.outcome, Outcome::Unknown { observed: None });
        }
    }
}

#[test]
fn ha_tv_wake_with_reconnect_lag_is_within_the_default_observation_window() {
    let (mut engine, start, id) = verdict_wake();
    let receiver = engine.config.receiver.entity.clone();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 500, receiver, "on");
    verdict_ha(&mut engine, start, 33000, tv, "on");
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);
    assert_eq!(
        update.expectations[0].outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "on".into(),
            latency_ms: 32900
        }
    );
}

fn review_step(
    engine: &mut Engine,
    tag: &str,
    start: Instant,
    ms: u64,
    event: Event,
) -> Vec<String> {
    let actions = engine.handle(event, start + Duration::from_millis(ms), wall());
    let sends: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::CecSend { to, data } => Some(format!("{to}:{}", hex::encode_upper(data))),
            _ => None,
        })
        .collect();
    println!("PROBE {tag} +{ms}ms sends={sends:?}");
    sends
}

#[test]
fn review_p12_standby_then_on_keeps_verification_suppression_and_retries() {
    let (mut engine, start, _) = takeover_from_streamer();
    for (ms, event) in [
        (300, Event::Frame(Frame::from_hex(4, 0, "9001").unwrap())),
        (600, Event::Frame(Frame::from_hex(4, 0, "9000").unwrap())),
        (2000, Event::Tick),
        (4000, Event::Tick),
        (6000, Event::Tick),
        (8000, Event::Tick),
    ] {
        let sends = review_step(&mut engine, "p12", start, ms, event);
        assert_eq!(
            sends,
            if [2000, 4000, 6000].contains(&ms) {
                vec!["4:36", "4:8F"]
            } else {
                vec![]
            }
        );
        assert_eq!(engine.roles["streamer"].power, RolePower::Off);
        assert_eq!(engine.roles["console_a"].power, RolePower::On);
    }
}

#[test]
fn review_p7_confirmed_verification_releases_suppression_at_its_check() {
    let (mut engine, start) = setup();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s: 2,
        start_wake: choregos::config::StartWake::Off,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 0,
    });
    identify_atv(&mut engine, start);
    for (ms, event) in [
        (100, Event::Frame(Frame::from_hex(4, 0, "04").unwrap())),
        (
            1000,
            Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
        ),
        (2300, Event::Frame(Frame::from_hex(4, 0, "9001").unwrap())),
        (3000, Event::Tick),
        (4000, Event::Frame(Frame::from_hex(4, 0, "9000").unwrap())),
        (5000, Event::Tick),
        (7000, Event::Tick),
        (9000, Event::Tick),
    ] {
        let sends = review_step(&mut engine, "p7", start, ms, event);
        let expected = match ms {
            1000 => vec!["4:36", "4:8F"],
            4000 => vec!["8:36", "8:8F"],
            _ => vec![],
        };
        assert_eq!(sends, expected);
        if ms >= 4000 {
            assert_eq!(engine.roles["streamer"].power, RolePower::On);
        }
    }
}

#[test]
fn review_p10_warming_delays_retries_without_bunching_or_cancelling_them() {
    let (mut engine, start, _) = takeover_from_streamer();
    assert!(review_step(&mut engine, "p10", start, 1500, Event::BridgeOnline).is_empty());
    for ms in [2000, 4000, 4500, 4501, 5000, 6000, 6500, 8000, 10000, 12000] {
        let sends = review_step(&mut engine, "p10", start, ms, Event::Tick);
        assert_eq!(
            sends,
            if [4500, 6500, 10000].contains(&ms) {
                vec!["4:36", "4:8F"]
            } else {
                vec![]
            }
        );
    }
}

#[test]
fn review_p9_ha_media_stop_does_not_invent_a_cec_standby_expectation() {
    let (mut engine, start) = setup();
    std::sync::Arc::make_mut(&mut engine.config).mode = Mode::Active;
    identify_atv(&mut engine, start);
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 0, tv, "on");
    verdict_ha(&mut engine, start, 0, receiver, "on");
    frame(&mut engine, start, 1, 0, "474B6F6469");
    frame(
        &mut engine,
        start + Duration::from_millis(10),
        1,
        15,
        "822200",
    );
    let actions = frame(&mut engine, start + Duration::from_secs(1), 4, 0, "04");
    assert!(actions.iter().any(|action| service(action, "media_stop")));
    let wake = engine
        .decisions
        .iter()
        .find(|decision| decision.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.verdict, Verdict::None);
    assert!(wake.expectations.is_empty());
}

#[test]
fn review_p4r_all_off_ignores_unobservable_media_stop_roles() {
    let (mut engine, start) = console_before_address_move();
    engine.handle(
        Event::Command(Command::SetMode(Mode::Active)),
        start,
        wall(),
    );
    identify_atv(&mut engine, start);
    frame(&mut engine, start, 4, 0, "04");
    verdict_event(&mut engine, start, 500, Event::Command(Command::AllOff));
    let row = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "all_off")
        .unwrap();
    let id = row.id;
    assert_eq!(row.expectations.len(), 2);
    assert!(
        row.expectations
            .iter()
            .all(|expectation| expectation.subject != "role:kodi")
    );
    verdict_event(
        &mut engine,
        start,
        600,
        Event::Frame(Frame::from_hex(8, 0, "9001").unwrap()),
    );
    verdict_event(&mut engine, start, 2500, Event::Tick);
    verdict_event(
        &mut engine,
        start,
        2600,
        Event::Frame(Frame::from_hex(4, 0, "9001").unwrap()),
    );
    verdict_event(&mut engine, start, 4500, Event::Tick);
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);
    assert!(
        update
            .expectations
            .iter()
            .all(|expectation| matches!(expectation.outcome, Outcome::CecOnly { .. }))
    );
}

#[test]
fn ha_only_tv_ignores_direct_samples_including_unreachable() {
    for unreachable in [false, true] {
        let (mut engine, start, _) = verdict_wake();
        verdict_event(
            &mut engine,
            start,
            200,
            Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
        );
        verdict_event(&mut engine, start, 3200, Event::Tick);
        let id = engine
            .decisions
            .iter()
            .find(|decision| decision.reason == "off_timer_expired")
            .unwrap()
            .id;
        verdict_event(
            &mut engine,
            start,
            4000,
            Event::TvPower {
                state: DirectPower::On,
                at: wall() + chrono::Duration::milliseconds(4000),
            },
        );
        if unreachable {
            verdict_event(
                &mut engine,
                start,
                6000,
                Event::TvPower {
                    state: DirectPower::Unreachable,
                    at: wall() + chrono::Duration::milliseconds(6000),
                },
            );
        }
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 8000, tv, "off");
        verdict_ha(&mut engine, start, 8100, receiver, "off");
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(update.verdict, Verdict::Achieved);
        assert_eq!(
            update.expectations[0].outcome,
            Outcome::Met {
                via: Via::Ha,
                observed: "off".into(),
                latency_ms: 4800
            }
        );
    }
}

#[test]
fn reload_cancels_only_expectations_whose_relevant_configuration_changed() {
    for relevant in [false, true] {
        let (mut engine, start, id) = verdict_wake();
        let mut config = (*engine.config).clone();
        if relevant {
            config.tv.entity = "media_player.replacement_tv".into();
        } else {
            config.trace.keep_days += 1;
        }
        verdict_event(
            &mut engine,
            start,
            500,
            Event::ConfigReloaded(std::sync::Arc::new(config)),
        );
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 600, tv, "on");
        verdict_ha(&mut engine, start, 700, receiver, "on");
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(
            update.verdict,
            if relevant {
                Verdict::Partial
            } else {
                Verdict::Achieved
            }
        );
    }
}

#[test]
fn reload_of_the_other_receiver_deadline_preserves_a_pending_receiver_expectation() {
    // A pending receiver *on* expectation survives a `receiver_off_s` edit and vice versa.
    let (mut engine, start, id) = verdict_wake();
    let mut config = (*engine.config).clone();
    config.verify.receiver_off_s += 5;
    verdict_event(
        &mut engine,
        start,
        500,
        Event::ConfigReloaded(std::sync::Arc::new(config)),
    );
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 600, tv, "on");
    verdict_ha(&mut engine, start, 700, receiver, "on");
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);

    let (mut engine, start, _) = verdict_wake();
    verdict_event(
        &mut engine,
        start,
        200,
        Event::Frame(Frame::from_hex(4, 0, "36").unwrap()),
    );
    verdict_event(&mut engine, start, 3200, Event::Tick);
    let id = engine
        .decisions
        .iter()
        .find(|decision| decision.reason == "off_timer_expired")
        .unwrap()
        .id;
    let mut config = (*engine.config).clone();
    config.verify.receiver_s += 5;
    verdict_event(
        &mut engine,
        start,
        3300,
        Event::ConfigReloaded(std::sync::Arc::new(config)),
    );
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 4000, tv, "off");
    verdict_ha(&mut engine, start, 4100, receiver, "off");
    let update = engine
        .verdicts
        .iter()
        .find(|update| update.id == id)
        .unwrap();
    assert_eq!(update.verdict, Verdict::Achieved);
}

#[test]
fn bridge_offline_cancels_cec_only_but_preserves_independent_probe_expectations() {
    for probe in [false, true] {
        let (mut engine, start) = setup();
        let config = std::sync::Arc::make_mut(&mut engine.config);
        config.mode = Mode::Active;
        config.tv.off = choregos::config::TvOffConfig::Ha;
        if probe {
            config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
                host: "console.example".into(),
                port: 9302,
                idle_poll_s: 2,
                start_wake: choregos::config::StartWake::Off,
                boot_s: 30,
                rest_s: 30,
                standby_off_s: 0,
            });
        }
        identify_atv(&mut engine, start);
        verdict_event(
            &mut engine,
            start,
            100,
            Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
        );
        verdict_event(
            &mut engine,
            start,
            1000,
            Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
        );
        let id = engine.decisions.last().unwrap().id;
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 1100, tv, "on");
        verdict_ha(&mut engine, start, 1200, receiver, "on");
        verdict_event(&mut engine, start, 1300, Event::BridgeOffline);
        if probe {
            assert!(engine.verdicts.iter().all(|update| update.id != id));
            verdict_event(
                &mut engine,
                start,
                1400,
                Event::ConsolePower {
                    role: "streamer".into(),
                    state: choregos::state::ConsoleState::Standby,
                    at: wall() + chrono::Duration::milliseconds(1400),
                },
            );
        }
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(
            update.verdict,
            if probe {
                Verdict::Achieved
            } else {
                Verdict::Partial
            }
        );
    }
}

#[test]
fn bus_power_freshness_tracks_reports_not_identity_chatter_or_invalid_status() {
    let (mut engine, start) = setup();
    identify_atv(&mut engine, start);
    frame(&mut engine, start + Duration::from_secs(1), 4, 0, "04");
    assert_eq!(
        engine.bus.entries[&4].power_at,
        Some(start + Duration::from_secs(1))
    );
    frame(
        &mut engine,
        start + Duration::from_secs(2),
        4,
        15,
        "870010FA",
    );
    assert_eq!(
        engine.bus.entries[&4].power_at,
        Some(start + Duration::from_secs(1))
    );
    frame(&mut engine, start + Duration::from_secs(3), 4, 0, "9001");
    frame(
        &mut engine,
        start + Duration::from_millis(3500),
        4,
        0,
        "9007",
    );
    assert_eq!(
        engine.bus.entries[&4].power_at,
        Some(start + Duration::from_secs(3))
    );
    frame(&mut engine, start + Duration::from_secs(4), 4, 15, "822100");
    assert_eq!(engine.bus.entries[&4].power, BusPower::On);
    assert_eq!(
        engine.bus.entries[&4].power_at,
        Some(start + Duration::from_secs(4))
    );
}

#[test]
fn review_q7_transient_standby_does_not_confirm_a_device_still_on_at_exhaustion() {
    let (mut engine, start, settle) = takeover_from_streamer();
    for (ms, data) in [(300, "9001"), (600, "9000")] {
        frame(&mut engine, start + Duration::from_millis(ms), 4, 0, data);
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
    }
    for round in 1..=u32::from(engine.config.timing.standby_retries) + 1 {
        engine.handle(Event::Tick, start + settle * round, wall());
    }
    let expectation = standby_expectation(&engine, "streamer");
    assert_eq!(expectation.attempts, engine.config.timing.standby_retries);
    assert_eq!(
        expectation.outcome,
        Outcome::Missed {
            observed: "on".into()
        }
    );
}

#[test]
fn review_q6_only_checked_cec_confirmation_survives_a_later_user_wake() {
    for checked in [false, true] {
        let (mut engine, start) = setup();
        let config = std::sync::Arc::make_mut(&mut engine.config);
        config.tv.off = choregos::config::TvOffConfig::Ha;
        config.mode = Mode::Active;
        if checked {
            config.timing.takeover_settle_ms = 1000;
        }
        config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
            host: "console.example".into(),
            port: 9302,
            idle_poll_s: 2,
            start_wake: choregos::config::StartWake::Off,
            boot_s: 30,
            rest_s: 30,
            standby_off_s: 0,
        });
        identify_atv(&mut engine, start);
        verdict_event(
            &mut engine,
            start,
            100,
            Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
        );
        verdict_event(
            &mut engine,
            start,
            1000,
            Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
        );
        let id = engine.decisions.last().unwrap().id;
        let tv = engine.config.tv.entity.clone();
        let receiver = engine.config.receiver.entity.clone();
        verdict_ha(&mut engine, start, 1100, tv, "on");
        verdict_ha(&mut engine, start, 1200, receiver, "on");
        verdict_event(
            &mut engine,
            start,
            2300,
            Event::Frame(Frame::from_hex(4, 0, "9001").unwrap()),
        );
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
        if checked {
            verdict_event(&mut engine, start, 2400, Event::Tick);
        }
        verdict_event(
            &mut engine,
            start,
            2600,
            Event::Frame(Frame::from_hex(4, 15, "822100").unwrap()),
        );
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        let expectation = update
            .expectations
            .iter()
            .find(|expectation| expectation.subject == "role:streamer")
            .unwrap();
        if checked {
            assert_eq!(
                expectation.outcome,
                Outcome::CecOnly {
                    observed: "standby".into()
                }
            );
            assert_eq!(update.verdict, Verdict::Achieved);
        } else {
            assert_eq!(expectation.outcome, Outcome::Unknown { observed: None });
            assert_eq!(update.verdict, Verdict::Partial);
        }
        assert_eq!(engine.roles["streamer"].power, RolePower::On);
    }
}

fn probe_standby_verdict(cec: bool, probe_window_s: u64, settle_ms: u64) -> (Engine, Instant, u64) {
    let (mut engine, start) = setup();
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    config.tv.off = choregos::config::TvOffConfig::Ha;
    config.verify.probe_window_s = probe_window_s;
    config.timing.takeover_settle_ms = settle_ms;
    config.device[0].verify_standby = cec;
    config.device[0].probe = Some(choregos::config::ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s: 2,
        start_wake: choregos::config::StartWake::Off,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 0,
    });
    identify_atv(&mut engine, start);
    verdict_event(
        &mut engine,
        start,
        100,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    verdict_event(
        &mut engine,
        start,
        1000,
        Event::Frame(Frame::from_hex(8, 15, "84230004").unwrap()),
    );
    let id = engine.decisions.last().unwrap().id;
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 1100, tv, "on");
    verdict_ha(&mut engine, start, 1200, receiver, "on");
    (engine, start, id)
}

#[test]
fn standby_deadline_covers_only_the_enabled_observation_windows() {
    for (cec, probe_window_s, settle_ms, expected_ms) in [
        (false, 17, 2000, 17000),
        (false, 5, 10000, 5000),
        (true, 17, 2000, 17000),
        (true, 5, 10000, 40000),
    ] {
        let (mut engine, start, id) = probe_standby_verdict(cec, probe_window_s, settle_ms);
        assert_eq!(
            standby_expectation(&engine, "streamer").deadline_ms,
            expected_ms
        );
        engine.settle_expectations(start + Duration::from_millis(1000 + expected_ms - 1));
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
        assert_eq!(
            engine.next_expectation_deadline(),
            Some(start + Duration::from_millis(1000 + expected_ms))
        );
        engine.settle_expectations(start + Duration::from_millis(1000 + expected_ms));
        assert_eq!(
            engine.expectations(id).unwrap().last().unwrap().outcome,
            Outcome::Unknown { observed: None }
        );
    }
}

#[test]
fn mixed_standby_probe_can_confirm_after_unchanged_cec_retries_exhaust() {
    let (mut engine, start, id) = probe_standby_verdict(true, 45, 2000);
    for ms in [3000, 5000, 7000, 9000] {
        verdict_event(
            &mut engine,
            start,
            ms - 1,
            Event::Frame(Frame::from_hex(4, 0, "9000").unwrap()),
        );
        let actions = verdict_event(&mut engine, start, ms, Event::Tick);
        let resends = actions
            .iter()
            .filter(|action| matches!(action, Action::CecSend { to: 4, data } if data == &[0x36]))
            .count();
        assert_eq!(resends, usize::from(ms != 9000));
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
    }
    assert_eq!(standby_expectation(&engine, "streamer").attempts, 3);
    verdict_event(
        &mut engine,
        start,
        11500,
        Event::ConsolePower {
            role: "streamer".into(),
            state: choregos::state::ConsoleState::Standby,
            at: wall() + chrono::Duration::milliseconds(11500),
        },
    );
    assert_eq!(
        engine.expectations(id).unwrap().last().unwrap().outcome,
        Outcome::Met {
            via: Via::Ps5,
            observed: "standby".into(),
            latency_ms: 10500,
        }
    );
}

#[test]
fn probe_deadline_uses_only_the_current_fresh_sample_for_disagreement() {
    use choregos::state::ConsoleState;
    for (initial_awake, latest, fresh, missed) in [
        (true, ConsoleState::Awake, true, true),
        (true, ConsoleState::Unreachable, true, false),
        (false, ConsoleState::Awake, false, false),
        (true, ConsoleState::Awake, false, false),
    ] {
        let (mut engine, start, id) = probe_standby_verdict(false, 17, 2000);
        if initial_awake {
            verdict_event(
                &mut engine,
                start,
                1400,
                Event::ConsolePower {
                    role: "streamer".into(),
                    state: ConsoleState::Awake,
                    at: wall() + chrono::Duration::milliseconds(1400),
                },
            );
        }
        verdict_event(
            &mut engine,
            start,
            2000,
            Event::ConsolePower {
                role: "streamer".into(),
                state: latest,
                at: wall() + chrono::Duration::milliseconds(if fresh { 2000 } else { 0 }),
            },
        );
        engine.settle_expectations(start + Duration::from_millis(18000));
        assert_eq!(
            engine.expectations(id).unwrap().last().unwrap().outcome,
            if missed {
                Outcome::Missed {
                    observed: "on".into(),
                }
            } else {
                Outcome::Unknown { observed: None }
            }
        );
    }
}

#[test]
fn unavailable_or_unknown_ha_replaces_its_earlier_disagreement() {
    for unavailable in ["unavailable", "unknown"] {
        let (mut engine, start, id) = verdict_wake();
        let receiver = engine.config.receiver.entity.clone();
        let tv = engine.config.tv.entity.clone();
        verdict_ha(&mut engine, start, 500, receiver, "on");
        verdict_ha(&mut engine, start, 600, tv.clone(), "off");
        verdict_ha(&mut engine, start, 700, tv, unavailable);
        let deadline = 100 + engine.config.verify.tv_s * 1000;
        verdict_event(&mut engine, start, deadline, Event::Tick);
        let update = engine
            .verdicts
            .iter()
            .find(|update| update.id == id)
            .unwrap();
        assert_eq!(update.verdict, Verdict::Partial);
        assert_eq!(
            update.expectations[0].outcome,
            Outcome::Unknown { observed: None }
        );
    }
}

#[test]
fn reload_cancels_probe_expectations_only_for_their_enabled_deadline_config() {
    for probe_window_changed in [false, true] {
        let (mut engine, start, id) = probe_standby_verdict(false, 17, 2000);
        let mut config = (*engine.config).clone();
        if probe_window_changed {
            config.verify.probe_window_s += 1;
        } else {
            config.timing.takeover_settle_ms += 1;
            config.timing.standby_retries += 1;
        }
        verdict_event(
            &mut engine,
            start,
            1300,
            Event::ConfigReloaded(std::sync::Arc::new(config)),
        );
        assert_eq!(
            engine.expectations(id).unwrap().last().unwrap().outcome,
            if probe_window_changed {
                Outcome::Unknown { observed: None }
            } else {
                Outcome::Pending
            }
        );
    }
}

#[test]
fn waking_a_role_cancels_its_earlier_probe_standby_expectation() {
    for cec in [false, true] {
        let (mut engine, start, id) = probe_standby_verdict(cec, 45, 2000);
        verdict_event(
            &mut engine,
            start,
            20000,
            Event::Frame(Frame::from_hex(4, 15, "822100").unwrap()),
        );
        assert_eq!(
            engine.expectations(id).unwrap().last().unwrap().outcome,
            Outcome::Unknown { observed: None }
        );
        verdict_event(
            &mut engine,
            start,
            22000,
            Event::ConsolePower {
                role: "streamer".into(),
                state: choregos::state::ConsoleState::Awake,
                at: wall() + chrono::Duration::milliseconds(22000),
            },
        );
        verdict_event(&mut engine, start, 46000, Event::Tick);
        assert!(engine.verdicts.iter().all(|update| update.id != id));
    }
}

#[test]
fn a_sample_arriving_after_the_probe_deadline_cannot_replace_deadline_evidence() {
    use choregos::state::ConsoleState;
    for tick_first in [false, true] {
        for latest in [ConsoleState::Awake, ConsoleState::Unreachable] {
            for late in [
                ConsoleState::Awake,
                ConsoleState::Standby,
                ConsoleState::Unreachable,
            ] {
                let (mut engine, start, id) = probe_standby_verdict(false, 17, 2000);
                verdict_event(
                    &mut engine,
                    start,
                    17000,
                    Event::ConsolePower {
                        role: "streamer".into(),
                        state: latest,
                        at: wall() + chrono::Duration::milliseconds(17000),
                    },
                );
                let expected = if latest == ConsoleState::Awake {
                    Outcome::Missed {
                        observed: "on".into(),
                    }
                } else {
                    Outcome::Unknown { observed: None }
                };
                if tick_first {
                    verdict_event(&mut engine, start, 18000, Event::Tick);
                    assert_eq!(
                        engine.expectations(id).unwrap().last().unwrap().outcome,
                        expected
                    );
                }
                verdict_event(
                    &mut engine,
                    start,
                    18050,
                    Event::ConsolePower {
                        role: "streamer".into(),
                        state: late,
                        at: wall() + chrono::Duration::milliseconds(18050),
                    },
                );
                if tick_first {
                    assert!(engine.verdicts.iter().all(|update| update.id != id));
                } else {
                    assert_eq!(
                        engine.expectations(id).unwrap().last().unwrap().outcome,
                        expected
                    );
                }
            }
        }
    }
}

#[test]
fn late_tv_or_ha_samples_cannot_replace_expired_disagreement() {
    for direct in [false, true] {
        let (mut engine, start, id) = verdict_wake_transport(direct);
        let receiver = engine.config.receiver.entity.clone();
        let tv = engine.config.tv.entity.clone();
        verdict_ha(&mut engine, start, 500, receiver, "on");
        let sample = |ms, state: DirectPower| {
            if direct {
                Event::TvPower {
                    state,
                    at: wall() + chrono::Duration::milliseconds(ms),
                }
            } else {
                Event::HaState {
                    entity: tv.clone(),
                    state: if state == DirectPower::On {
                        "on"
                    } else {
                        "off"
                    }
                    .into(),
                    attrs: BTreeMap::new(),
                    changed: Some(wall() + chrono::Duration::milliseconds(ms)),
                    updated: None,
                }
            }
        };
        verdict_event(&mut engine, start, 44000, sample(44000, DirectPower::Off));
        verdict_event(&mut engine, start, 45150, sample(45150, DirectPower::On));
        assert_eq!(
            engine.expectations(id).unwrap()[0].outcome,
            Outcome::Missed {
                observed: "off".into(),
            }
        );
    }
}

#[test]
fn cancellation_preserves_checked_cec_evidence_while_waiting_for_the_probe() {
    for checked in [false, true] {
        for reload in [false, true] {
            let (mut engine, start, id) = probe_standby_verdict(true, 45, 2000);
            if checked {
                verdict_event(
                    &mut engine,
                    start,
                    2300,
                    Event::Frame(Frame::from_hex(4, 0, "9001").unwrap()),
                );
            }
            verdict_event(&mut engine, start, 3000, Event::Tick);
            assert_eq!(
                standby_expectation(&engine, "streamer").outcome,
                Outcome::Pending
            );
            let event = if reload {
                let mut config = (*engine.config).clone();
                config.verify.probe_window_s += 1;
                Event::ConfigReloaded(std::sync::Arc::new(config))
            } else {
                Event::Command(Command::SetMode(Mode::Shadow))
            };
            verdict_event(&mut engine, start, 4000, event);
            assert_eq!(
                engine.expectations(id).unwrap().last().unwrap().outcome,
                if checked {
                    Outcome::CecOnly {
                        observed: "standby".into(),
                    }
                } else {
                    Outcome::Unknown { observed: None }
                }
            );
        }
    }
}

fn drift_receiver(engine: &mut Engine, start: Instant, ms: u64, state: &str, source: &str) {
    verdict_event(
        engine,
        start,
        ms,
        Event::HaState {
            entity: engine.config.receiver.entity.clone(),
            state: state.into(),
            attrs: BTreeMap::from([("source".into(), Value::String(source.into()))]),
            changed: Some(wall() + chrono::Duration::milliseconds(ms as i64)),
            updated: Some(wall() + chrono::Duration::milliseconds(ms as i64)),
        },
    );
}

fn drift_ready() -> (Engine, Instant) {
    let (mut engine, start, _) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "on");
    drift_receiver(&mut engine, start, 300, "on", "Streamer");
    verdict_event(&mut engine, start, 2200, Event::Tick);
    (engine, start)
}

fn assert_no_drift_rows(engine: &Engine) {
    assert!(engine.decisions.iter().all(|row| row.drift.is_none()));
}

#[test]
fn drift_receiver_manual_off_reports_once_and_resolves_with_same_onset() {
    use choregos::action::Field;
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 32999, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_event(&mut engine, start, 33000, Event::Tick);
    let row = engine
        .decisions
        .iter()
        .find(|row| row.reason == "drift")
        .unwrap();
    assert_eq!(
        row.trigger,
        Trigger::Timer {
            name: TimerKind::DriftGrace
        }
    );
    assert!(row.actions.is_empty() && row.expectations.is_empty());
    assert_eq!(row.verdict, Verdict::None);
    assert!(row.role.is_none() && row.from.is_none() && row.to.is_none());
    let detail = row.drift.clone().unwrap();
    assert_eq!(
        (
            &*detail.subject,
            detail.field,
            &*detail.intended,
            &*detail.observed,
            detail.via
        ),
        ("receiver", Field::Power, "on", "off", Via::Ha)
    );
    assert_eq!(detail.since, wall() + chrono::Duration::seconds(3));
    assert_eq!(engine.drift(), vec![detail.clone()]);
    verdict_event(&mut engine, start, 34000, Event::Tick);
    assert_no_drift_rows(&engine);
    drift_receiver(&mut engine, start, 35000, "off", "Streamer");
    assert_no_drift_rows(&engine);
    drift_receiver(&mut engine, start, 36000, "on", "Streamer");
    let resolved = engine
        .decisions
        .iter()
        .find(|row| row.reason == "drift_resolved")
        .unwrap();
    assert_eq!(resolved.trigger, Trigger::Observation { source: Via::Ha });
    assert_eq!(resolved.drift.as_ref().unwrap().since, detail.since);
    assert_eq!(resolved.drift.as_ref().unwrap().observed, "on");
    assert!(engine.drift().is_empty());
}

fn drift_room_off(engine: &mut Engine, start: Instant) {
    verdict_event(engine, start, 3000, Event::Command(Command::AllOff));
    verdict_event(engine, start, 6000, Event::Tick);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(engine, start, 6100, tv, "off");
    drift_receiver(engine, start, 6200, "off", "Streamer");
    assert_eq!(engine.intent.power, RoomPower::Off);
}

#[test]
fn ha_only_tv_drift_ignores_direct_observations() {
    let (mut engine, start) = drift_ready();
    drift_room_off(&mut engine, start);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 7000, tv.clone(), "on");
    tv_sample(&mut engine, start, 8000, 8000, DirectPower::Off);
    verdict_event(&mut engine, start, 37000, Event::Tick);
    assert_eq!(engine.drift()[0].subject, "tv");
    assert_eq!(engine.drift()[0].observed, "on");
    tv_sample(&mut engine, start, 38000, 38000, DirectPower::Off);
    assert_eq!(engine.drift().len(), 1);
    verdict_ha(&mut engine, start, 39000, tv, "off");
    assert!(engine.drift().is_empty());
    assert_eq!(engine.decisions[0].drift.as_ref().unwrap().via, Via::Ha);
}

#[test]
fn drift_pending_field_blocks_until_settlement_but_other_fields_do_not() {
    let (mut engine, start, id) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "off");
    drift_receiver(&mut engine, start, 300, "on", "Streamer");
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert_eq!(engine.drift().len(), 1);
    assert_eq!(engine.drift()[0].subject, "receiver");
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    verdict_event(&mut engine, start, 45100, Event::Tick);
    assert!(matches!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Missed { .. }
    ));
    verdict_event(&mut engine, start, 75099, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_event(&mut engine, start, 75100, Event::Tick);
    assert_eq!(
        engine
            .decisions
            .iter()
            .filter(|row| row.reason == "drift")
            .count(),
        1
    );
    assert_eq!(
        engine
            .decisions
            .last()
            .unwrap()
            .drift
            .as_ref()
            .unwrap()
            .subject,
        "tv"
    );

    // A separate TV power expectation must not suppress receiver power drift.
    let (mut engine, start, id) = verdict_wake();
    std::sync::Arc::make_mut(&mut engine.config)
        .verify
        .drift_grace_s = 5;
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "off");
    drift_receiver(&mut engine, start, 300, "on", "Streamer");
    verdict_event(&mut engine, start, 2200, Event::Tick);
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    assert_eq!(engine.next_deadline(), Some(start + Duration::from_secs(8)));
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    verdict_event(&mut engine, start, 8000, Event::Tick);
    assert_eq!(engine.drift()[0].subject, "receiver");
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
}

#[test]
fn drift_unusable_samples_neither_start_nor_resolve_and_do_not_spin_deadlines() {
    let (mut engine, start) = drift_ready();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 3000, tv.clone(), "unavailable");
    verdict_event(
        &mut engine,
        start,
        4000,
        Event::TvPower {
            state: DirectPower::Unreachable,
            at: wall(),
        },
    );
    verdict_event(&mut engine, start, 40000, Event::Tick);
    assert!(engine.drift().is_empty());
    verdict_ha(&mut engine, start, 41000, tv.clone(), "off");
    verdict_ha(&mut engine, start, 71000, tv.clone(), "unknown");
    verdict_event(&mut engine, start, 71000, Event::Tick);
    assert!(engine.drift().is_empty());
    assert!(
        engine
            .next_deadline()
            .is_none_or(|at| at > start + Duration::from_secs(71))
    );
    verdict_ha(&mut engine, start, 72000, tv.clone(), "off");
    assert!(engine.drift().is_empty());
    verdict_event(&mut engine, start, 102000, Event::Tick);
    assert_eq!(engine.drift().len(), 1);
    verdict_ha(&mut engine, start, 103000, tv.clone(), "unavailable");
    verdict_event(
        &mut engine,
        start,
        104000,
        Event::TvPower {
            state: DirectPower::Unreachable,
            at: wall(),
        },
    );
    assert_eq!(engine.drift().len(), 1);
    verdict_ha(&mut engine, start, 105000, tv, "on");
    assert!(engine.drift().is_empty());
}

#[test]
fn drift_intent_changes_resolve_power_and_reload_undefined_source() {
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert_eq!(engine.drift().len(), 1);
    verdict_event(&mut engine, start, 34000, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 37000, Event::Tick);
    // An intent change closes the old drift immediately, even while the new
    // power-off command is still awaiting its own expectation.
    assert!(engine.drift().is_empty());
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "drift_resolved")
    );

    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "on", "Other");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    let onset = engine.drift()[0].since;
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 34000, Event::ConfigReloaded(config));
    assert_eq!(engine.drift().len(), 1);
    // Undefined intent closes even when current observation is unusable.
    drift_receiver(&mut engine, start, 35000, "unavailable", "Other");
    verdict_event(&mut engine, start, 37000, Event::Tick);
    assert!(engine.drift().is_empty());
    let detail = engine
        .decisions
        .iter()
        .find_map(|row| row.drift.as_ref())
        .unwrap();
    assert_eq!(detail.since, onset);
    assert_eq!(detail.observed, "unknown");
    assert_eq!(detail.intended, "Streamer");
}

#[test]
fn drift_sample_after_grace_records_observation_trigger_and_original_wall_onset() {
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    drift_redeliver_receiver(&mut engine, start, 34000);
    let row = engine
        .decisions
        .iter()
        .find(|row| row.reason == "drift")
        .unwrap();
    assert_eq!(row.trigger, Trigger::Observation { source: Via::Ha });
    assert_eq!(
        serde_json::to_value(&row.trigger).unwrap(),
        serde_json::json!({"kind":"observation","source":"ha"})
    );
    assert_eq!(
        row.drift.as_ref().unwrap().since,
        wall() + chrono::Duration::seconds(3)
    );
}

#[test]
fn drift_shadow_and_reload_warmup_do_not_accumulate_grace() {
    let (mut engine, start) = drift_ready();
    verdict_event(
        &mut engine,
        start,
        3000,
        Event::Command(Command::SetMode(Mode::Shadow)),
    );
    drift_receiver(&mut engine, start, 4000, "off", "Streamer");
    verdict_event(&mut engine, start, 40000, Event::Tick);
    assert!(engine.drift().is_empty());
    verdict_event(
        &mut engine,
        start,
        41000,
        Event::Command(Command::SetMode(Mode::Active)),
    );
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 42000, Event::ConfigReloaded(config));
    verdict_event(&mut engine, start, 44000, Event::Tick);
    assert!(engine.drift().is_empty());
    verdict_event(&mut engine, start, 45000, Event::Tick);
    verdict_event(&mut engine, start, 74999, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_event(&mut engine, start, 75000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(45)
    );
}

#[test]
fn drift_next_deadline_and_agreement_clear_the_grace_and_intent_changes_reset_it() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(33))
    );
    drift_receiver(&mut engine, start, 4000, "on", "Streamer");
    assert_eq!(engine.next_deadline(), None);
    drift_receiver(&mut engine, start, 5000, "on", "Other");
    // A source intent change starts a new disagreement clock, rather than
    // inheriting the original source's onset.
    engine.intent.receiver_source = Some("New source".into());
    verdict_event(&mut engine, start, 6000, Event::Tick);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(36))
    );
    let mut config = (*engine.config).clone();
    config.verify.drift_grace_s = 5;
    verdict_event(
        &mut engine,
        start,
        7000,
        Event::ConfigReloaded(std::sync::Arc::new(config)),
    );
    verdict_event(&mut engine, start, 10000, Event::Tick);
    assert_eq!(engine.next_deadline(), None); // reload made source undefined
}

#[test]
fn drift_unknown_startup_and_unconfigured_entities_are_not_monitored() {
    let (mut engine, start) = setup();
    verdict_event(
        &mut engine,
        start,
        4000,
        Event::Command(Command::SetMode(Mode::Active)),
    );
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 5000, tv, "on");
    verdict_event(&mut engine, start, 40000, Event::Tick);
    assert!(engine.drift().is_empty());
    engine.intent.power = RoomPower::Off;
    let mut config = (*engine.config).clone();
    config.tv.entity.clear();
    config.receiver.entity.clear();
    verdict_event(
        &mut engine,
        start,
        41000,
        Event::ConfigReloaded(std::sync::Arc::new(config)),
    );
    verdict_event(&mut engine, start, 80000, Event::Tick);
    assert!(engine.drift().is_empty());
}

#[test]
fn drift_config_defaults_bounds_and_legacy_rows_remain_compatible() {
    let old = include_str!("../choregos.example.toml")
        .lines()
        .filter(|line| !line.starts_with("drift_grace_s"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut config = Config::parse(&old).unwrap();
    assert_eq!(config.verify.drift_grace_s, 30);
    for seconds in [4, 601] {
        config.verify.drift_grace_s = seconds;
        assert!(config.validate().is_err());
    }
    for seconds in [5, 600] {
        config.verify.drift_grace_s = seconds;
        config.validate().unwrap();
    }
    let legacy: choregos::state::DecisionView = serde_json::from_value(serde_json::json!({
        "id":1,"trigger":{"kind":"service","name":"started"},"parent":null,
        "timestamp":wall(),"role":null,"from":null,"to":null,"reason":"service_started",
        "actions":[],"would":false
    }))
    .unwrap();
    assert!(legacy.drift.is_none());
    assert!(serde_json::to_value(legacy).unwrap().get("drift").is_none());
}

fn drift_redeliver_receiver(engine: &mut Engine, start: Instant, ms: u64) {
    let entity = engine.config.receiver.entity.clone();
    let cached = engine.ha[&entity].clone();
    verdict_event(
        engine,
        start,
        ms,
        Event::HaState {
            entity,
            state: cached.state,
            attrs: cached.attrs,
            changed: cached.changed,
            updated: cached.updated,
        },
    );
}

#[test]
fn drift_same_timestamp_and_value_redelivery_keeps_original_grace() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "on", "Other");
    drift_redeliver_receiver(&mut engine, start, 20000);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(33))
    );
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(3)
    );
}

fn drift_replacement_source(engine: &mut Engine, start: Instant, updated_s: i64, source: &str) {
    let entity = engine.config.receiver.entity.clone();
    verdict_event(
        engine,
        start,
        10000,
        Event::HaState {
            entity,
            state: "on".into(),
            attrs: BTreeMap::from([("source".into(), Value::String(source.into()))]),
            changed: Some(wall() + chrono::Duration::milliseconds(300)),
            updated: Some(wall() + chrono::Duration::seconds(updated_s)),
        },
    );
}

fn assert_restarted_source_grace(engine: &mut Engine, start: Instant) {
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(40))
    );
    drift_redeliver_receiver(engine, start, 20000);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(40))
    );
    verdict_event(engine, start, 39999, Event::Tick);
    assert_no_drift_rows(engine);
    verdict_event(engine, start, 40000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(10)
    );
}

#[test]
fn drift_new_timestamp_with_same_value_keeps_original_grace() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "on", "Other");
    drift_replacement_source(&mut engine, start, 10, "Other");
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(33))
    );
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(3)
    );
}

#[test]
fn drift_new_value_with_same_timestamp_restarts_grace() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "on", "Other");
    drift_replacement_source(&mut engine, start, 3, "Another");
    assert_restarted_source_grace(&mut engine, start);
}

#[test]
fn drift_ha_reconnect_off_unavailable_off_on_flap_does_not_report() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 3000, tv.clone(), "off");
    verdict_ha(&mut engine, start, 15000, tv.clone(), "unavailable");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_ha(&mut engine, start, 40000, tv.clone(), "off");
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(70))
    );
    assert_no_drift_rows(&engine);
    verdict_ha(&mut engine, start, 40001, tv, "on");
    verdict_event(&mut engine, start, 70000, Event::Tick);
    assert_no_drift_rows(&engine);
    assert!(engine.drift().is_empty());
}

#[test]
fn drift_unusable_at_or_after_grace_cancels_deadline_and_later_sample_starts_fresh() {
    for unavailable_at in [33000, 34000] {
        let (mut engine, start) = drift_ready();
        verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
        drift_receiver(&mut engine, start, 3000, "off", "Streamer");
        assert_eq!(
            engine.next_deadline(),
            Some(start + Duration::from_secs(33))
        );
        drift_receiver(
            &mut engine,
            start,
            unavailable_at,
            "unavailable",
            "Streamer",
        );
        assert_no_drift_rows(&engine);
        assert_eq!(engine.next_deadline(), None);
        drift_receiver(&mut engine, start, 35000, "off", "Streamer");
        assert_eq!(
            engine.next_deadline(),
            Some(start + Duration::from_secs(65))
        );
        verdict_event(&mut engine, start, 64999, Event::Tick);
        assert_no_drift_rows(&engine);
        verdict_event(&mut engine, start, 65000, Event::Tick);
        assert_eq!(
            engine.drift()[0].since,
            wall() + chrono::Duration::seconds(35)
        );
    }
}

#[test]
fn drift_shadow_transition_closes_open_drifts_in_the_command_pass() {
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    let onset = engine.drift()[0].since;
    drift_receiver(&mut engine, start, 34000, "unavailable", "Streamer");
    verdict_event(
        &mut engine,
        start,
        35000,
        Event::Command(Command::SetMode(Mode::Shadow)),
    );
    assert!(engine.drift().is_empty());
    let detail = engine
        .decisions
        .iter()
        .find(|row| row.reason == "drift_resolved")
        .unwrap()
        .drift
        .as_ref()
        .unwrap();
    assert_eq!(detail.since, onset);
    assert_eq!(detail.observed, "unknown");
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "command_set_mode")
    );
}

#[test]
fn drift_source_intent_change_closes_old_pair_and_opens_new_pair_after_grace() {
    let (mut engine, start) = drift_ready();
    verdict_event(&mut engine, start, 2300, Event::BridgeOffline);
    drift_receiver(&mut engine, start, 3000, "on", "Other");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    let old = engine.drift()[0].clone();
    engine.intent.receiver_source = Some("New source".into());
    verdict_event(&mut engine, start, 34000, Event::Tick);
    assert!(engine.drift().is_empty());
    let detail = engine.decisions[0].drift.as_ref().unwrap();
    assert_eq!(engine.decisions[0].reason, "drift_resolved");
    assert_eq!(detail.since, old.since);
    assert_eq!(detail.intended, "Streamer");
    assert_eq!(detail.observed, "Other");
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_secs(64))
    );
    verdict_event(&mut engine, start, 64000, Event::Tick);
    assert_eq!(engine.drift()[0].intended, "New source");
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(34)
    );
}

#[test]
fn drift_receiver_playing_is_power_on_for_verification_and_intent() {
    use choregos::action::Field;
    let (mut engine, start, id) = verdict_wake();
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "on");
    drift_receiver(&mut engine, start, 300, "playing", "Streamer");
    let receiver = engine
        .expectations(id)
        .unwrap()
        .iter()
        .find(|expectation| expectation.subject == "receiver" && expectation.field == Field::Power)
        .unwrap();
    assert!(
        matches!(&receiver.outcome, Outcome::Met { observed, via: Via::Ha, .. } if observed == "on")
    );
    verdict_event(&mut engine, start, 40000, Event::Tick);
    assert_no_drift_rows(&engine);
    assert!(engine.drift().is_empty());
}

#[test]
fn drift_source_grace_waits_for_delayed_takeover_selection_and_its_expectation() {
    let (mut engine, start) = setup();
    identify_atv(&mut engine, start);
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = Mode::Active;
    config.timing.takeover_settle_ms = 40000;
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 10, tv, "on");
    drift_receiver(&mut engine, start, 20, "on", "Other");
    verdict_event(
        &mut engine,
        start,
        100,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    verdict_event(&mut engine, start, 30100, Event::Tick);
    assert_no_drift_rows(&engine);
    assert!(engine.drift().is_empty());
    verdict_event(&mut engine, start, 40100, Event::Tick);
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "takeover_settled")
    );
    verdict_event(&mut engine, start, 50100, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_event(&mut engine, start, 80099, Event::Tick);
    assert_no_drift_rows(&engine);
    verdict_event(&mut engine, start, 80100, Event::Tick);
    assert_eq!(engine.drift()[0].field, choregos::action::Field::Source);
}

#[test]
fn drift_onset_trigger_requires_the_event_to_supply_the_selected_sample() {
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    let sonos = engine.config.sonos.entity.clone();
    verdict_ha(&mut engine, start, 34000, sonos, "on");
    assert_eq!(
        engine.decisions[0].trigger,
        Trigger::Timer {
            name: TimerKind::DriftGrace
        }
    );

    let (mut engine, start) = drift_ready();
    std::sync::Arc::make_mut(&mut engine.config).tv.off = choregos::config::TvOffConfig::Webos {
        host: "tv.example".into(),
        port: 3001,
        key_env: "CHOREGOS_TV_KEY".into(),
    };
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 3000, tv.clone(), "off");
    verdict_event(
        &mut engine,
        start,
        4000,
        Event::TvPower {
            state: DirectPower::Off,
            at: wall() + chrono::Duration::seconds(4),
        },
    );
    // A TV HA redelivery is not provenance for the newer selected direct sample.
    verdict_event(
        &mut engine,
        start,
        35000,
        Event::HaState {
            entity: tv,
            state: "off".into(),
            attrs: BTreeMap::new(),
            changed: Some(wall() + chrono::Duration::seconds(3)),
            updated: None,
        },
    );
    assert_eq!(
        engine.decisions[0].trigger,
        Trigger::Timer {
            name: TimerKind::DriftGrace
        }
    );
    assert_eq!(
        engine.decisions[0].drift.as_ref().unwrap().via,
        Via::TvDirect
    );
}

fn tv_sample(
    engine: &mut Engine,
    start: Instant,
    delivered: u64,
    sampled: i64,
    state: DirectPower,
) {
    verdict_event(
        engine,
        start,
        delivered,
        Event::TvPower {
            state,
            at: wall() + chrono::Duration::milliseconds(sampled),
        },
    );
}

#[test]
fn tv_shutdown_lag_requires_a_fresh_sustained_run_after_unknown_opposite_closure() {
    let (mut engine, start, off_id) = room_off_after_confirmed_ha_on();
    tv_sample(&mut engine, start, 10200, 10200, DirectPower::On);
    console_frame(&mut engine, start, 10240, 4, 0, "04");
    assert_eq!(
        engine.expectations(off_id).unwrap()[0].outcome,
        Outcome::Unknown { observed: None }
    );
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Pending
    );
    tv_sample(&mut engine, start, 10300, 10300, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Pending
    );
    tv_sample(&mut engine, start, 12000, 12000, DirectPower::Unreachable);
    for ms in [14000, 16000] {
        tv_sample(&mut engine, start, ms, ms as i64, DirectPower::On);
        assert_eq!(
            engine.expectations(wake).unwrap()[0].outcome,
            Outcome::Pending
        );
    }
    tv_sample(&mut engine, start, 18000, 18000, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::TvDirect,
            observed: "on".into(),
            latency_ms: 3760
        }
    );
}

#[test]
fn tv_transport_selects_the_only_reporting_source() {
    for direct in [false, true] {
        let (mut engine, start, id) = verdict_wake_transport(direct);
        assert_eq!(
            engine.expectations(id).unwrap()[0].via,
            if direct {
                vec![Via::TvDirect]
            } else {
                vec![Via::Ha]
            }
        );
        let tv = engine.config.tv.entity.clone();
        verdict_ha(&mut engine, start, 200, tv.clone(), "on");
        assert_eq!(
            engine.expectations(id).unwrap()[0].outcome,
            if direct {
                Outcome::Pending
            } else {
                Outcome::Met {
                    via: Via::Ha,
                    observed: "on".into(),
                    latency_ms: 100,
                }
            }
        );
        tv_sample(&mut engine, start, 300, 300, DirectPower::On);
        drift_receiver(&mut engine, start, 400, "on", "Streamer");
        verdict_event(&mut engine, start, 2200, Event::Tick);
        verdict_ha(&mut engine, start, 3000, tv.clone(), "off");
        verdict_event(&mut engine, start, 33000, Event::Tick);
        assert_eq!(engine.drift().is_empty(), direct);
        if !direct {
            verdict_ha(&mut engine, start, 34000, tv, "on");
            assert!(engine.drift().is_empty());
        }
    }
}

#[test]
fn direct_unreachable_meets_off_and_never_starts_off_intent_drift() {
    let (mut engine, start, id) = room_off_after_confirmed_ha_on();
    tv_sample(&mut engine, start, 9000, 9000, DirectPower::Unreachable);
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    tv_sample(&mut engine, start, 9050, 9050, DirectPower::Unreachable);
    drift_receiver(&mut engine, start, 9100, "off", "Streamer");
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::TvDirect,
            observed: "unreachable".into(),
            latency_ms: 1050,
        }
    );
    verdict_event(&mut engine, start, 40000, Event::Tick);
    assert!(engine.drift().is_empty());
}

#[test]
fn ha_receiver_presettles_when_its_sample_postdates_pending_off() {
    let (mut engine, start, _) = room_off_after_confirmed_ha_on();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 8500, receiver, "on");
    verdict_event(
        &mut engine,
        start,
        9000,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(
        wake.expectations
            .iter()
            .find(|e| e.subject == "receiver")
            .unwrap()
            .outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "on".into(),
            latency_ms: 0
        }
    );
}

#[test]
fn receiver_drift_requires_strictly_newer_agreement_and_preserves_since() {
    let (mut engine, start) = drift_ready();
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    let opening = engine.drift()[0].clone();
    let receiver = engine.config.receiver.entity.clone();
    for sampled in [2000, 3000] {
        verdict_event(
            &mut engine,
            start,
            34000 + sampled as u64,
            Event::HaState {
                entity: receiver.clone(),
                state: "on".into(),
                attrs: BTreeMap::from([("source".into(), Value::String("Streamer".into()))]),
                changed: Some(wall() + chrono::Duration::milliseconds(sampled)),
                updated: Some(wall() + chrono::Duration::seconds(34)),
            },
        );
        assert_eq!(engine.drift(), vec![opening.clone()]);
    }
    drift_receiver(&mut engine, start, 38000, "on", "Streamer");
    assert!(engine.drift().is_empty());
    assert_eq!(
        engine.decisions[0].drift.as_ref().unwrap().since,
        opening.since
    );
}

fn receiver_sample(engine: &mut Engine, start: Instant, ms: u64, state: DirectPower) {
    verdict_event(
        engine,
        start,
        ms,
        Event::ReceiverPower {
            state,
            at: wall() + chrono::Duration::milliseconds(ms as i64),
            source_code: None,
        },
    );
}

#[test]
fn receiver_direct_sources_ignore_ha_power_but_keep_ha_source() {
    let (mut engine, start, wake) = verdict_wake_observers(false, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv.clone(), "on");
    drift_receiver(&mut engine, start, 300, "on", "Streamer");
    assert_eq!(engine.expectations(wake).unwrap()[1].via, vec![Via::Denon]);
    assert_eq!(
        engine.expectations(wake).unwrap()[1].outcome,
        Outcome::Pending
    );
    receiver_sample(&mut engine, start, 400, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[1].outcome,
        Outcome::Met {
            via: Via::Denon,
            observed: "on".into(),
            latency_ms: 300,
        }
    );
    verdict_event(&mut engine, start, 2200, Event::Tick);
    drift_receiver(&mut engine, start, 3000, "off", "Streamer");
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert!(engine.drift().is_empty(), "HA off cannot start power drift");
    receiver_sample(&mut engine, start, 34000, DirectPower::Off);
    drift_receiver(&mut engine, start, 35000, "on", "Other");
    verdict_event(&mut engine, start, 64000, Event::Tick);
    let opening = engine
        .drift()
        .iter()
        .find(|d| d.field == choregos::action::Field::Power)
        .unwrap()
        .clone();
    assert_eq!(
        (&*opening.subject, &*opening.observed, opening.via),
        ("receiver", "off", Via::Denon)
    );
    drift_receiver(&mut engine, start, 65000, "on", "Other");
    assert!(
        engine.drift().contains(&opening),
        "HA on cannot clear direct drift"
    );
    assert!(
        engine
            .drift()
            .iter()
            .any(|d| d.field == choregos::action::Field::Source && d.via == Via::Ha)
    );
    receiver_sample(&mut engine, start, 66000, DirectPower::Unreachable);
    assert!(
        engine.drift().contains(&opening),
        "loss of evidence cannot resolve"
    );
    receiver_sample(&mut engine, start, 67000, DirectPower::On);
    assert!(
        !engine
            .drift()
            .iter()
            .any(|d| d.field == choregos::action::Field::Power)
    );

    verdict_event(&mut engine, start, 68000, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 71000, Event::Tick);
    let off = engine
        .decisions
        .iter()
        .find(|d| d.reason == "off_timer_expired")
        .unwrap()
        .id;
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 72000, receiver, "off");
    assert_eq!(
        engine.expectations(off).unwrap()[1].outcome,
        Outcome::Pending
    );
    receiver_sample(&mut engine, start, 73000, DirectPower::Unreachable);
    assert_eq!(
        engine.expectations(off).unwrap()[1].outcome,
        Outcome::Pending
    );
    receiver_sample(&mut engine, start, 74000, DirectPower::Off);
    assert_eq!(
        engine.expectations(off).unwrap()[1].outcome,
        Outcome::Met {
            via: Via::Denon,
            observed: "off".into(),
            latency_ms: 3000,
        }
    );
}

#[test]
fn receiver_unreachable_clears_grace_and_is_neither_off_nor_on_evidence() {
    let (mut engine, start, id) = verdict_wake_observers(false, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "on");
    receiver_sample(&mut engine, start, 300, DirectPower::Unreachable);
    verdict_event(&mut engine, start, 10100, Event::Tick);
    assert_eq!(
        engine.expectations(id).unwrap()[1].outcome,
        Outcome::Unknown { observed: None }
    );
    receiver_sample(&mut engine, start, 11000, DirectPower::Off);
    receiver_sample(&mut engine, start, 40000, DirectPower::Unreachable);
    verdict_event(&mut engine, start, 41000, Event::Tick);
    assert!(engine.drift().is_empty());
    receiver_sample(&mut engine, start, 42000, DirectPower::Off);
    receiver_sample(&mut engine, start, 57000, DirectPower::Off);
    verdict_event(&mut engine, start, 71999, Event::Tick);
    assert!(engine.drift().is_empty());
    verdict_event(&mut engine, start, 72000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(42)
    );
}

#[test]
fn receiver_direct_quick_rewake_inherits_lag_protection_until_a_fresh_run() {
    let (mut engine, start, _) = verdict_wake_observers(false, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "on");
    receiver_sample(&mut engine, start, 300, DirectPower::On);
    verdict_event(&mut engine, start, 1000, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 4000, Event::Tick);
    let off = engine
        .decisions
        .iter()
        .find(|row| row.reason == "off_timer_expired")
        .unwrap()
        .id;
    receiver_sample(&mut engine, start, 4500, DirectPower::On);
    console_frame(&mut engine, start, 5000, 4, 0, "04");
    assert_eq!(
        engine.expectations(off).unwrap()[1].outcome,
        Outcome::Unknown { observed: None }
    );
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    receiver_sample(&mut engine, start, 5500, DirectPower::Unreachable);
    for ms in [5800, 7800] {
        receiver_sample(&mut engine, start, ms, DirectPower::On);
        assert_eq!(
            engine.expectations(wake).unwrap()[1].outcome,
            Outcome::Pending
        );
    }
    receiver_sample(&mut engine, start, 9800, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[1].outcome,
        Outcome::Met {
            via: Via::Denon,
            observed: "on".into(),
            latency_ms: 800
        }
    );
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 12000, Event::ConfigReloaded(config));
    assert!(engine.receiver_direct.is_none());
}

#[test]
fn same_field_direct_closure_requires_three_samples_spanning_four_seconds() {
    for (samples, expected) in [
        (vec![9000], Outcome::Unknown { observed: None }),
        (
            vec![9000, 10000, 12000],
            Outcome::Unknown { observed: None },
        ),
        (
            vec![9000, 11000, 13000],
            Outcome::Missed {
                observed: "on".into(),
            },
        ),
    ] {
        let (mut engine, start, off) = room_off_after_confirmed_ha_on();
        for ms in samples {
            tv_sample(&mut engine, start, ms, ms as i64, DirectPower::On);
        }
        console_frame(&mut engine, start, 14000, 4, 0, "04");
        assert_eq!(engine.expectations(off).unwrap()[0].outcome, expected);
    }
}

#[test]
fn isolated_tv_unreachable_is_unusable_and_does_not_meet_off_or_hold_grace() {
    let (mut engine, start, id) = room_off_after_confirmed_ha_on();
    tv_sample(&mut engine, start, 8500, 8500, DirectPower::On);
    tv_sample(&mut engine, start, 9000, 9000, DirectPower::Unreachable);
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    tv_sample(&mut engine, start, 9500, 9500, DirectPower::On);
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Pending
    );
    tv_sample(&mut engine, start, 10000, 10000, DirectPower::Unreachable);
    tv_sample(&mut engine, start, 11000, 11000, DirectPower::Unreachable);
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::TvDirect,
            observed: "unreachable".into(),
            latency_ms: 3000,
        }
    );

    let (mut engine, start, _) = verdict_wake_transport(true);
    tv_sample(&mut engine, start, 200, 200, DirectPower::On);
    drift_receiver(&mut engine, start, 300, "on", "Streamer");
    verdict_event(&mut engine, start, 2200, Event::Tick);
    tv_sample(&mut engine, start, 3000, 3000, DirectPower::Unreachable);
    verdict_event(&mut engine, start, 33000, Event::Tick);
    assert!(engine.drift().is_empty());
    tv_sample(&mut engine, start, 34000, 34000, DirectPower::On);
    tv_sample(&mut engine, start, 35000, 35000, DirectPower::Unreachable);
    tv_sample(&mut engine, start, 36000, 36000, DirectPower::Unreachable);
    verdict_event(&mut engine, start, 65999, Event::Tick);
    assert!(engine.drift().is_empty());
    verdict_event(&mut engine, start, 66000, Event::Tick);
    assert_eq!(
        engine.drift()[0].since,
        wall() + chrono::Duration::seconds(36)
    );
}

#[test]
fn pairing_loss_clears_direct_cache_uses_ha_and_reload_restores_direct_sources() {
    let (mut engine, start, id) = verdict_wake_transport(true);
    tv_sample(&mut engine, start, 200, 200, DirectPower::Off);
    verdict_event(&mut engine, start, 300, Event::TvDirectUnavailable);
    assert!(engine.tv_direct.is_none());
    assert_eq!(engine.expectations(id).unwrap()[0].via, vec![Via::Ha]);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 400, tv.clone(), "on");
    assert_eq!(
        engine.expectations(id).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "on".into(),
            latency_ms: 300,
        }
    );
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 500, Event::ConfigReloaded(config));
    verdict_event(&mut engine, start, 3500, Event::Tick);
    verdict_event(&mut engine, start, 4000, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 7000, Event::Tick);
    verdict_event(
        &mut engine,
        start,
        7100,
        Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
    );
    let wake = engine
        .decisions
        .iter()
        .find(|d| d.to == Some(RolePower::On))
        .unwrap()
        .id;
    assert_eq!(
        engine.expectations(wake).unwrap()[0].via,
        vec![Via::TvDirect]
    );
    verdict_ha(&mut engine, start, 7200, tv, "on");
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Pending
    );
}

#[test]
fn ha_receiver_off_presettles_after_a_pending_wake_with_newer_off_evidence() {
    let (mut engine, start, _) = verdict_wake();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 200, receiver, "off");
    verdict_event(&mut engine, start, 300, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 3300, Event::Tick);
    let off = engine
        .decisions
        .iter()
        .find(|d| d.reason == "off_timer_expired")
        .unwrap();
    let expectation = off
        .expectations
        .iter()
        .find(|e| e.subject == "receiver")
        .unwrap();
    assert_eq!(
        expectation.outcome,
        Outcome::Met {
            via: Via::Ha,
            observed: "off".into(),
            latency_ms: 0
        }
    );
}

#[test]
fn new_tv_cycle_meets_on_first_fresh_sample_after_a_confirmed_off() {
    let (mut engine, start, _) = room_off_after_confirmed_ha_on();
    tv_sample(&mut engine, start, 8500, 8500, DirectPower::Unreachable);
    tv_sample(&mut engine, start, 8700, 8700, DirectPower::Unreachable);
    console_frame(&mut engine, start, 9000, 4, 0, "04");
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    tv_sample(&mut engine, start, 13200, 13200, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::TvDirect,
            observed: "on".into(),
            latency_ms: 4200,
        }
    );
}

#[test]
fn newer_receiver_cycle_ordinary_after_fresh_confirmed_off() {
    let (mut engine, start, _) = verdict_wake_observers(false, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 200, tv, "on");
    receiver_sample(&mut engine, start, 300, DirectPower::On);
    verdict_event(&mut engine, start, 1000, Event::Command(Command::AllOff));
    verdict_event(&mut engine, start, 4000, Event::Tick);
    receiver_sample(&mut engine, start, 4500, DirectPower::Off);
    console_frame(&mut engine, start, 5000, 4, 0, "04");
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    receiver_sample(&mut engine, start, 8000, DirectPower::On);
    assert_eq!(
        engine.expectations(wake).unwrap()[1].outcome,
        Outcome::Met {
            via: Via::Denon,
            observed: "on".into(),
            latency_ms: 3000,
        }
    );
}

fn console_start_engine(policy: choregos::config::StartWake) -> (Engine, Instant) {
    console_engine(policy, false)
}

fn console_engine(policy: choregos::config::StartWake, online: bool) -> (Engine, Instant) {
    let now = Instant::now();
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config.mode = Mode::Active;
    config.tv.off = choregos::config::TvOffConfig::Ha;
    config.device[0].takeover = Takeover::CecPauseStandby;
    let console = config
        .device
        .iter_mut()
        .find(|d| d.role == "console_b")
        .unwrap();
    console.probe = Some(choregos::config::ProbeConfig::Ps5 {
        host: "console.example".into(),
        port: 9302,
        idle_poll_s: 2,
        start_wake: policy,
        boot_s: 30,
        rest_s: 30,
        standby_off_s: 0,
    });
    console.verify_standby = false;
    console
        .on
        .retain(|event| *event != choregos::config::PowerEvent::PowerOn);
    let mut engine = Engine::new(config, now, vec![], 1);
    if online {
        verdict_event(&mut engine, now, 0, Event::BridgeOnline);
    }
    verdict_event(&mut engine, now, 3000, Event::Tick);
    identify_atv(&mut engine, now + Duration::from_secs(3));
    frame(&mut engine, now + Duration::from_secs(3), 8, 15, "84240004");
    frame(&mut engine, now + Duration::from_secs(3), 8, 15, "87080046");
    frame(
        &mut engine,
        now + Duration::from_secs(3),
        8,
        0,
        "47436F6E736F6C652042",
    );
    (engine, now)
}

fn console_sample(
    engine: &mut Engine,
    start: Instant,
    ms: u64,
    state: choregos::state::ConsoleState,
) -> Vec<Action> {
    verdict_event(
        engine,
        start,
        ms,
        Event::ConsolePower {
            role: "console_b".into(),
            state,
            at: wall() + chrono::Duration::milliseconds(ms as i64),
        },
    )
}

fn console_frame(
    engine: &mut Engine,
    start: Instant,
    ms: u64,
    from: u8,
    to: u8,
    data: &str,
) -> Vec<Action> {
    verdict_event(
        engine,
        start,
        ms,
        Event::Frame(Frame::from_hex(from, to, data).unwrap()),
    )
}

#[test]
fn console_start_e1_would_suppresses_the_older_start_but_preserves_live_takeover() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Would);
    // First Unreachable is t=0 at 60 s; the last Standby baseline is t=-54 s.
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_frame(&mut engine, start, 60530, 4, 15, "9000");
    let winner = engine.intent.clone();
    let winner_on = engine.roles["streamer"].on_since;
    assert!(console_sample(&mut engine, start, 61000, Unreachable).is_empty());
    assert!(
        engine.decisions.is_empty(),
        "act would not wake an older/ambiguous start"
    );
    assert_eq!(engine.intent.active_role, winner.active_role);
    assert_eq!(engine.roles["streamer"].on_since, winner_on);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let actions = console_frame(&mut engine, start, 69600, 8, 0, "0D");
    assert!(!actions.is_empty());
    let late = engine
        .decisions
        .iter()
        .find(|row| row.reason == "late_announcement")
        .unwrap();
    assert!(late.would);
    assert!(late.expectations.is_empty());
    assert!(late.actions.contains(&Action::CecSend {
        to: 8,
        data: vec![0x36]
    }));
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.role.as_deref() == Some("console_b") && row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.parent, None, "there was no early-wake would row");
    assert!(!wake.would);
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    console_sample(&mut engine, start, 73100, Awake);
    console_sample(&mut engine, start, 75000, Standby);
    assert!(
        engine.decisions.is_empty(),
        "a confirmed start cannot retract"
    );
}

#[test]
fn console_start_e1_act_reverses_repeats_and_closes_the_previous_standby_field() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_frame(&mut engine, start, 60530, 4, 15, "9000");
    let winner_on = engine.roles["streamer"].on_since;
    assert!(console_sample(&mut engine, start, 61000, Unreachable).is_empty());
    assert!(engine.decisions.is_empty());
    // The receiver has followed the late source on the wire, not in intent.
    let receiver = engine.config.receiver.entity.clone();
    verdict_event(
        &mut engine,
        start,
        69000,
        Event::HaState {
            entity: receiver,
            state: "on".into(),
            attrs: BTreeMap::from([("source".into(), Value::String("Console B".into()))]),
            changed: None,
            updated: None,
        },
    );
    let actions = console_frame(&mut engine, start, 69600, 8, 0, "0D");
    assert_eq!(
        &actions[..3],
        &[
            Action::CecSend {
                to: 8,
                data: vec![0x36]
            },
            Action::CecSend {
                to: 8,
                data: vec![0x8f]
            },
            Action::CecSend {
                to: 15,
                data: vec![0x86, 0x21, 0x00]
            },
        ]
    );
    assert!(actions.iter().any(|a| matches!(a, Action::HaCall { service, data, .. } if service == "select_source" && data["source"] == "Streamer")));
    let row = engine
        .decisions
        .iter()
        .find(|r| r.reason == "late_announcement")
        .unwrap();
    let late_id = row.id;
    assert!(!row.would);
    assert!(
        row.expectations
            .iter()
            .any(|e| e.subject == "role:console_b" && e.via == [Via::Ps5])
    );
    assert!(
        row.expectations
            .iter()
            .any(|e| e.subject == "receiver" && e.field == choregos::action::Field::Source)
    );
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    assert_eq!(engine.roles["streamer"].on_since, winner_on);
    assert!(
        console_frame(&mut engine, start, 80000, 8, 15, "822400")
            .iter()
            .any(|a| matches!(a, Action::CecSend { to: 8, data } if data == &[0x36]))
    );
    assert_eq!(
        engine.expectations(late_id).unwrap()[0].outcome,
        Outcome::Unknown { observed: None }
    );
    let late_id = engine
        .decisions
        .iter()
        .find(|row| row.reason == "late_announcement")
        .unwrap()
        .id;
    console_sample(&mut engine, start, 100000, Standby);
    assert!(
        engine
            .expectations(late_id)
            .unwrap()
            .iter()
            .any(|e| e.subject == "role:console_b"
                && matches!(e.outcome, Outcome::Met { via: Via::Ps5, .. }))
    );
}

#[test]
fn console_start_act_alone_confirms_without_a_second_wake_and_settles_normally() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    let actions = console_sample(&mut engine, start, 61000, Unreachable);
    assert!(actions.contains(&Action::WakeTv));
    assert!(actions.iter().any(|a| service(a, "turn_on")));
    let row = engine.decisions.last().unwrap();
    let id = row.id;
    assert_eq!(row.reason, "console_start");
    assert!(
        row.expectations
            .iter()
            .all(|e| e.subject != "role:console_b")
    );
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 62000, tv, "on");
    verdict_ha(&mut engine, start, 62001, receiver, "on");
    let actions = verdict_event(&mut engine, start, 63000, Event::Tick);
    assert!(actions.iter().any(|a| service(a, "select_source")));
    assert_eq!(engine.decisions.last().unwrap().parent, Some(id));
    assert!(console_frame(&mut engine, start, 69600, 8, 0, "0D").is_empty());
    assert!(engine.decisions.is_empty());
    console_sample(&mut engine, start, 73100, Awake);
    verdict_event(&mut engine, start, 91000, Event::Tick);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert!(
        !engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
}

#[test]
fn console_start_retraction_and_expiry_release_only_real_early_wakes() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for policy in [StartWake::Act, StartWake::Would, StartWake::Off] {
        for retract in [true, false] {
            let (mut engine, start) = console_start_engine(policy);
            console_sample(&mut engine, start, 6000, Standby);
            console_sample(&mut engine, start, 60000, Unreachable);
            console_sample(&mut engine, start, 61000, Unreachable);
            // Network 200 is not a confirming frame (Remote Play caveat).
            console_sample(&mut engine, start, 62000, Awake);
            if retract {
                console_sample(&mut engine, start, 63000, Standby);
            } else {
                assert!(engine.next_deadline().unwrap() <= start + Duration::from_secs(90));
                verdict_event(&mut engine, start, 90000, Event::Tick);
            }
            let reason = if retract {
                "console_start_retracted"
            } else {
                "console_start_expired"
            };
            if policy == StartWake::Off {
                assert!(engine.decisions.iter().all(|row| row.reason != reason));
            } else {
                let row = engine
                    .decisions
                    .iter()
                    .find(|row| row.reason == reason)
                    .unwrap();
                assert_eq!(row.would, policy == StartWake::Would);
                assert!(row.actions.is_empty());
                if !retract {
                    assert_eq!(
                        row.trigger,
                        Trigger::Timer {
                            name: TimerKind::ConsoleBoot
                        }
                    );
                }
            }
            assert_eq!(engine.roles["console_b"].power, RolePower::Off);
            let at = if retract { 66000 } else { 93000 };
            let actions = verdict_event(&mut engine, start, at, Event::Tick);
            assert_eq!(actions.contains(&Action::TvOff), policy == StartWake::Act);
            assert!(
                !engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "late_announcement")
            );
        }
    }
}

#[test]
fn console_start_act_older_boot_cannot_take_back_a_newer_remote_press() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    console_frame(&mut engine, start, 65000, 4, 0, "04");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let actions = console_frame(&mut engine, start, 69600, 8, 0, "0D");
    assert!(actions.contains(&Action::CecSend {
        to: 8,
        data: vec![0x36]
    }));
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    // Once the boot window has elapsed, the same frame is a fresh user intent.
    console_frame(&mut engine, start, 91000, 8, 0, "0D");
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
}

#[test]
fn console_start_off_still_orders_frames_and_probe_free_roles_keep_arrival_order() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Off);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_frame(&mut engine, start, 60530, 4, 0, "04");
    console_sample(&mut engine, start, 61000, Unreachable);
    assert!(engine.decisions.is_empty());
    console_frame(&mut engine, start, 69600, 8, 0, "0D");
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "late_announcement")
    );
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    console_frame(&mut engine, start, 70000, 11, 15, "84230004");
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_a"));
}

#[test]
fn console_start_needs_a_standby_baseline_and_reload_and_shadow_clear_it() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    for (ms, sample) in [
        (60000, Unreachable),
        (61000, Unreachable),
        (62000, Awake),
        (63000, Unreachable),
        (64000, Unreachable),
    ] {
        assert!(console_sample(&mut engine, start, ms, sample).is_empty());
        assert!(engine.decisions.is_empty());
    }
    console_sample(&mut engine, start, 65000, Standby);
    console_sample(&mut engine, start, 66000, Unreachable);
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 66500, Event::ConfigReloaded(config));
    console_sample(&mut engine, start, 67000, Unreachable);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    verdict_event(
        &mut engine,
        start,
        70000,
        Event::Command(Command::SetMode(Mode::Shadow)),
    );
    for (ms, sample) in [(71000, Standby), (72000, Unreachable), (73000, Unreachable)] {
        console_sample(&mut engine, start, ms, sample);
        assert!(engine.decisions.is_empty());
    }
}

#[test]
fn startup_resync_e2_adopts_only_a_known_on_receiver_and_never_replays_ignored_source() {
    for power in [Some(DirectPower::Off), Some(DirectPower::On), None] {
        let now = Instant::now();
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        config.mode = Mode::Active;
        let mut engine = Engine::new(config, now, vec![], 1);
        verdict_event(&mut engine, now, 0, Event::BridgeOnline);
        if let Some(state) = power {
            verdict_event(
                &mut engine,
                now,
                900,
                Event::ReceiverPower {
                    state,
                    at: wall() + chrono::Duration::milliseconds(900),
                    source_code: None,
                },
            );
        }
        console_frame(&mut engine, now, 1000, 1, 15, "84220001");
        console_frame(&mut engine, now, 1100, 1, 0, "474B6F6469");
        let actions = console_frame(&mut engine, now, 1600, 1, 15, "822200");
        assert_eq!(engine.bus.active_source, Some(0x2200));
        if power == Some(DirectPower::On) {
            assert_eq!(engine.intent.active_role.as_deref(), Some("kodi"));
            assert!(actions.contains(&Action::WakeTv));
        } else {
            assert!(actions.iter().all(|a| !matches!(a, Action::WakeTv)));
            verdict_event(&mut engine, now, 5000, Event::Tick);
            assert_eq!(engine.intent.power, RoomPower::Unknown);
            assert_eq!(engine.roles["kodi"].power, RolePower::Off);
        }
        let actions = console_frame(&mut engine, now, 6000, 1, 15, "822200");
        assert_eq!(engine.intent.active_role.as_deref(), Some("kodi"));
        assert_eq!(
            actions.contains(&Action::WakeTv),
            power != Some(DirectPower::On)
        );
    }
}

#[test]
fn late_console_announcement_preserves_the_winners_pending_settle_and_expectations() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 62000, tv, "on");
    verdict_ha(&mut engine, start, 62001, receiver, "on");
    console_frame(&mut engine, start, 65000, 4, 0, "04");
    let winner_id = engine
        .decisions
        .iter()
        .find(|row| row.role.as_deref() == Some("streamer") && row.to == Some(RolePower::On))
        .unwrap()
        .id;
    let intent = engine.intent.clone();
    let reverse = console_frame(&mut engine, start, 65900, 8, 0, "0D");
    assert!(
        !reverse
            .iter()
            .any(|action| service(action, "select_source"))
    );
    assert!(
        engine
            .decisions
            .iter()
            .filter(|row| row.reason == "late_announcement")
            .flat_map(|row| &row.expectations)
            .all(|expectation| expectation.field != choregos::action::Field::Source)
    );
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "late_announcement")
    );
    assert_eq!(engine.intent.active_role, intent.active_role);
    assert_eq!(engine.intent.receiver_source, intent.receiver_source);
    assert!(
        engine
            .expectations(winner_id)
            .unwrap()
            .iter()
            .all(|expectation| expectation.outcome == Outcome::Unknown { observed: None })
    );
    let actions = verdict_event(&mut engine, start, 67000, Event::Tick);
    assert!(actions.iter().any(|action| matches!(action, Action::HaCall { service, data, .. } if service == "select_source" && data["source"] == "Streamer")));
    let settle = engine
        .decisions
        .iter()
        .find(|row| row.reason == "takeover_settled")
        .unwrap();
    assert_eq!(settle.parent, Some(winner_id));
    assert_eq!(settle.role.as_deref(), Some("streamer"));
}

#[test]
fn startup_resync_ha_on_resolves_the_held_source_without_redundant_power_actions() {
    let start = Instant::now();
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config.mode = Mode::Active;
    let mut engine = Engine::new(config, start, vec![], 1);
    verdict_event(&mut engine, start, 0, Event::BridgeOnline);
    console_frame(&mut engine, start, 1000, 1, 15, "84220001");
    console_frame(&mut engine, start, 1100, 1, 0, "474B6F6469");
    console_frame(&mut engine, start, 1600, 1, 15, "822200");
    assert_eq!(engine.intent.power, RoomPower::Unknown);
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, 1700, tv, "on");
    verdict_ha(&mut engine, start, 1900, receiver, "on");
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(
        wake.trigger,
        Trigger::Frame {
            from: 1,
            to: 15,
            data: "822200".into()
        }
    );
    assert!(wake.actions.is_empty());
    assert!(wake.expectations.is_empty());
    assert_eq!(engine.intent.active_role.as_deref(), Some("kodi"));
}

#[test]
fn startup_resync_discards_once_and_does_not_lose_activation_behind_other_replies() {
    let start = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, start, vec![], 1);
    verdict_event(&mut engine, start, 0, Event::BridgeOnline);
    verdict_event(
        &mut engine,
        start,
        900,
        Event::ReceiverPower {
            state: DirectPower::Off,
            at: wall() + chrono::Duration::milliseconds(900),
            source_code: None,
        },
    );
    // Activation precedes verification; the following power/physical replies
    // are not configured Kodi wake signals and must not overwrite the held 82.
    console_frame(&mut engine, start, 1200, 1, 15, "822200");
    console_frame(&mut engine, start, 1300, 1, 0, "9000");
    console_frame(&mut engine, start, 1400, 1, 15, "84220001");
    console_frame(&mut engine, start, 1500, 1, 0, "474B6F6469");
    let ignored = engine
        .decisions
        .iter()
        .find(|row| row.reason == "startup_source_ignored")
        .unwrap();
    assert_eq!(
        ignored.trigger,
        Trigger::Frame {
            from: 1,
            to: 15,
            data: "822200".into()
        }
    );
    assert!(ignored.actions.is_empty());
    assert_eq!(ignored.verdict, Verdict::None);
    for ms in [1600, 1700, 3000, 5000] {
        if ms < 2000 {
            console_frame(&mut engine, start, ms, 1, 15, "822200");
        } else {
            verdict_event(&mut engine, start, ms, Event::Tick);
        }
        assert!(
            !engine
                .decisions
                .iter()
                .any(|row| row.reason == "startup_source_ignored" || row.to == Some(RolePower::On))
        );
    }
    assert_eq!(engine.intent.power, RoomPower::Unknown);
    assert_eq!(engine.roles["kodi"].power, RolePower::Off);
}

#[test]
fn console_start_orders_by_last_standby_not_the_delayed_unreachable_reply() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for policy in [StartWake::Act, StartWake::Would] {
        for (remote_ms, newer_console) in [(59700, true), (60100, false)] {
            let (mut engine, start) = console_start_engine(policy);
            console_sample(&mut engine, start, 6000, Standby);
            if remote_ms < 60000 {
                console_frame(&mut engine, start, remote_ms, 4, 0, "04");
            }
            console_sample(&mut engine, start, 60000, Standby);
            if remote_ms > 60000 {
                console_frame(&mut engine, start, remote_ms, 4, 0, "04");
            }
            // Query sent at 60.2 s, timeout delivered after the remote press.
            verdict_event(
                &mut engine,
                start,
                61200,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Unreachable,
                    at: wall() + chrono::Duration::milliseconds(60200),
                },
            );
            verdict_event(
                &mut engine,
                start,
                62200,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Unreachable,
                    at: wall() + chrono::Duration::milliseconds(61200),
                },
            );
            assert_eq!(
                engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "console_start"),
                newer_console
            );
            assert_eq!(
                engine.roles["console_b"].power == RolePower::On,
                newer_console && policy == StartWake::Act
            );
            console_frame(&mut engine, start, 69800, 8, 0, "0D");
            assert_eq!(
                engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "late_announcement"),
                !newer_console
            );
            assert_eq!(
                engine.intent.active_role.as_deref(),
                Some(if newer_console || policy == StartWake::Would {
                    "console_b"
                } else {
                    "streamer"
                })
            );
        }
    }
}

#[test]
fn console_start_would_eligible_row_is_inert_and_parents_the_later_real_wake() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Would);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Standby);
    console_sample(&mut engine, start, 61000, Unreachable);
    assert!(console_sample(&mut engine, start, 62000, Unreachable).is_empty());
    let row = engine.decisions.last().unwrap();
    let parent = row.id;
    assert_eq!(row.reason, "console_start");
    assert!(row.would);
    assert_eq!(row.trigger, Trigger::Observation { source: Via::Ps5 });
    assert!(row.actions.contains(&Action::WakeTv));
    assert!(row.actions.iter().any(|action| service(action, "turn_on")));
    assert!(row.expectations.is_empty());
    assert_eq!(row.verdict, Verdict::None);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(engine.intent.power, RoomPower::Unknown);
    console_frame(&mut engine, start, 65000, 4, 0, "04");
    console_frame(&mut engine, start, 70600, 8, 0, "0D");
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.role.as_deref() == Some("console_b") && row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.parent, Some(parent));
}

#[test]
fn console_start_expiry_uses_first_query_send_time_not_timeout_delivery() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 59000, Standby);
    for (sent, delivered) in [(60000, 61000), (61000, 62000)] {
        verdict_event(
            &mut engine,
            start,
            delivered,
            Event::ConsolePower {
                role: "console_b".into(),
                state: Unreachable,
                at: wall() + chrono::Duration::milliseconds(sent),
            },
        );
    }
    verdict_event(&mut engine, start, 89999, Event::Tick);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    verdict_event(&mut engine, start, 90000, Event::Tick);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
}

#[test]
fn unbound_early_console_is_displaced_even_without_stop_actions() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    verdict_event(&mut engine, start, 4000, Event::Command(Command::Forget(8)));
    assert!(!engine.identity.roles.contains_key("console_b"));
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    console_frame(&mut engine, start, 65000, 4, 0, "04");
    let displaced = engine
        .decisions
        .iter()
        .find(|row| row.role.as_deref() == Some("console_b") && row.reason == "taken_over")
        .unwrap();
    assert!(displaced.actions.is_empty());
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    for (ms, to, data) in [
        (69600, 0, "0D"),
        (69700, 15, "84240004"),
        (69800, 15, "87080046"),
    ] {
        console_frame(&mut engine, start, ms, 8, to, data);
    }
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "late_announcement")
    );
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
}

#[test]
fn late_announcement_releases_a_still_on_role_and_reports_the_actual_from_state() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    std::sync::Arc::make_mut(&mut engine.config)
        .device
        .iter_mut()
        .find(|d| d.role == "console_b")
        .unwrap()
        .takeover = Takeover::None;
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    console_frame(&mut engine, start, 62000, 8, 0, "0D");
    console_frame(&mut engine, start, 65000, 4, 0, "04");
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    console_frame(&mut engine, start, 69600, 8, 0, "0D");
    let late = engine
        .decisions
        .iter()
        .find(|row| row.reason == "late_announcement")
        .unwrap();
    assert_eq!(late.from, Some(RolePower::On));
    assert_eq!(late.to, Some(RolePower::Off));
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
}

#[test]
fn unconfirmed_console_expiry_and_retraction_wait_for_warmup_without_spinning() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    verdict_event(&mut engine, start, 89000, Event::BridgeOnline);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_millis(92000))
    );
    verdict_event(&mut engine, start, 90000, Event::Tick);
    console_sample(&mut engine, start, 91000, Standby);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert!(
        !engine
            .decisions
            .iter()
            .any(|row| row.reason.starts_with("console_start_"))
    );
    verdict_event(&mut engine, start, 92000, Event::Tick);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
    assert!(
        engine
            .next_deadline()
            .is_none_or(|deadline| deadline > start + Duration::from_millis(92000))
    );
}

#[test]
fn reload_and_shadow_release_unconfirmed_early_wakes_before_clearing_evidence() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for shadow in [false, true] {
        let (mut engine, start) = console_start_engine(StartWake::Act);
        console_sample(&mut engine, start, 6000, Standby);
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);
        verdict_event(&mut engine, start, 61500, Event::BridgeOnline);
        let event = if shadow {
            Event::Command(Command::SetMode(Mode::Shadow))
        } else {
            Event::ConfigReloaded(engine.config.clone())
        };
        verdict_event(&mut engine, start, 62000, event);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(engine.intent.active_role, None);
        let release = engine
            .decisions
            .iter()
            .find(|row| row.reason == "console_start_expired")
            .unwrap();
        assert_eq!(release.from, Some(RolePower::On));
        assert!(release.actions.is_empty());
        verdict_event(&mut engine, start, 65000, Event::Tick);
        assert_eq!(engine.intent.power, RoomPower::Off);
    }
}

#[test]
fn would_and_act_share_warmup_blocked_already_on_and_empty_plan_eligibility() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for policy in [StartWake::Would, StartWake::Act] {
        for gate in ["warming", "blocked", "already_on", "empty_plan"] {
            let (mut engine, start) = console_start_engine(policy);
            if gate == "already_on" {
                console_frame(&mut engine, start, 55000, 8, 0, "0D");
            }
            if gate == "empty_plan" {
                let tv = engine.config.tv.entity.clone();
                let receiver = engine.config.receiver.entity.clone();
                verdict_ha(&mut engine, start, 55000, tv, "on");
                verdict_ha(&mut engine, start, 55001, receiver, "on");
            }
            console_sample(&mut engine, start, 58000, Standby);
            if gate == "warming" {
                verdict_event(&mut engine, start, 59000, Event::BridgeOnline);
            }
            if gate == "blocked" {
                console_frame(&mut engine, start, 59000, 11, 15, "84250004");
                console_frame(&mut engine, start, 59001, 11, 15, "87080046");
                assert!(engine.identity.blocked.contains("console_b"));
            }
            console_sample(&mut engine, start, 60000, Unreachable);
            console_sample(&mut engine, start, 61000, Unreachable);
            assert!(
                !engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "console_start"),
                "{policy:?} {gate}"
            );
            assert_eq!(
                engine.roles["console_b"].power == RolePower::On,
                gate == "already_on"
            );
        }
    }
}

fn startup_unbound_source(power: Option<DirectPower>) -> (Engine, Instant) {
    let start = Instant::now();
    let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    config.mode = Mode::Active;
    let mut engine = Engine::new(config, start, vec![], 1);
    verdict_event(&mut engine, start, 0, Event::BridgeOnline);
    if let Some(state) = power {
        verdict_event(
            &mut engine,
            start,
            900,
            Event::ReceiverPower {
                state,
                at: wall() + chrono::Duration::milliseconds(900),
                source_code: None,
            },
        );
    }
    console_frame(&mut engine, start, 1000, 4, 15, "822100");
    assert!(!engine.identity.roles.contains_key("streamer"));
    (engine, start)
}

#[test]
fn startup_unbound_held_source_buffers_only_for_a_known_on_receiver_at_the_deadline() {
    for power in [Some(DirectPower::On), Some(DirectPower::Off), None] {
        let (mut engine, start) = startup_unbound_source(power);
        verdict_event(&mut engine, start, 5000, Event::Tick);
        if power == Some(DirectPower::On) {
            assert!(
                !engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "startup_source_ignored")
            );
        } else {
            let row = engine
                .decisions
                .iter()
                .find(|row| row.reason == "startup_source_ignored")
                .unwrap();
            assert_eq!(row.role, None);
            assert!(row.actions.is_empty());
            assert_eq!(
                row.trigger,
                Trigger::Frame {
                    from: 4,
                    to: 15,
                    data: "822100".into()
                }
            );
        }
        let mut actions = console_frame(&mut engine, start, 6000, 4, 15, "870010FA");
        actions.extend(console_frame(&mut engine, start, 6100, 4, 15, "84210004"));
        assert_eq!(
            engine.roles["streamer"].power == RolePower::On,
            power == Some(DirectPower::On)
        );
        assert_eq!(
            actions.contains(&Action::WakeTv),
            power == Some(DirectPower::On)
        );
    }
}

#[test]
fn second_resync_reports_held_source_discard_before_starting_a_new_window() {
    let (mut engine, start) = startup_unbound_source(None);
    let actions = verdict_event(&mut engine, start, 2000, Event::BridgeOnline);
    assert!(actions.contains(&Action::Resync));
    let ignored = engine
        .decisions
        .iter()
        .find(|row| row.reason == "startup_source_ignored")
        .unwrap();
    assert_eq!(ignored.role, None);
    assert_eq!(
        ignored.trigger,
        Trigger::Frame {
            from: 4,
            to: 15,
            data: "822100".into()
        }
    );
    console_frame(&mut engine, start, 3000, 4, 15, "822100");
    console_frame(&mut engine, start, 3100, 4, 15, "870010FA");
    console_frame(&mut engine, start, 3200, 4, 15, "84210004");
    verdict_event(
        &mut engine,
        start,
        3300,
        Event::ReceiverPower {
            state: DirectPower::Off,
            at: wall() + chrono::Duration::milliseconds(3300),
            source_code: None,
        },
    );
    let ignored = engine
        .decisions
        .iter()
        .find(|row| row.reason == "startup_source_ignored")
        .unwrap();
    assert_eq!(ignored.role.as_deref(), Some("streamer"));
    assert_eq!(engine.intent.power, RoomPower::Unknown);
}

#[test]
fn guarded_identification_still_replays_an_explicit_buffered_user_wake() {
    let start = Instant::now();
    let config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
    let mut engine = Engine::new(config, start, vec![restored_identity(4, 0x2100)], 1);
    verdict_event(&mut engine, start, 0, Event::BridgeOnline);
    console_frame(&mut engine, start, 1000, 4, 0, "04");
    console_frame(&mut engine, start, 1100, 4, 15, "870010FA");
    let actions = console_frame(&mut engine, start, 1200, 4, 15, "84210004");
    assert!(actions.contains(&Action::WakeTv));
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "ImageViewOn")
    );
}

#[test]
fn blocked_unconfirmed_start_keeps_its_deadline_until_identity_is_usable_again() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    console_frame(&mut engine, start, 88000, 11, 15, "84250004");
    console_frame(&mut engine, start, 88001, 11, 15, "87080046");
    assert!(engine.identity.blocked.contains("console_b"));
    console_sample(&mut engine, start, 91000, Standby);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert!(
        !engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
    assert!(
        engine
            .next_deadline()
            .is_none_or(|deadline| deadline > start + Duration::from_millis(91000))
    );
    verdict_event(
        &mut engine,
        start,
        92000,
        Event::Command(Command::Forget(11)),
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert!(
        engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
}

#[test]
fn forget_replay_confirms_a_blocked_consoles_buffered_on_signal() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for policy in [StartWake::Act, StartWake::Would] {
        let (mut engine, start) = console_start_engine(policy);
        console_sample(&mut engine, start, 6000, Standby);
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);
        console_frame(&mut engine, start, 63000, 11, 15, "84250004");
        console_frame(&mut engine, start, 63001, 11, 15, "87080046");
        assert!(engine.identity.blocked.contains("console_b"));
        console_frame(&mut engine, start, 64200, 8, 0, "0D");
        verdict_event(
            &mut engine,
            start,
            65000,
            Event::Command(Command::Forget(11)),
        );
        assert!(!engine.identity.blocked.contains("console_b"));
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        verdict_event(&mut engine, start, 90000, Event::Tick);
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert!(
            !engine
                .decisions
                .iter()
                .any(|row| row.reason == "console_start_expired"),
            "Forget adopted a configured On frame, not an unconfirmed boot"
        );
    }
}

#[test]
fn startup_adoption_confirms_would_start_without_a_contradictory_expiry() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Would);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    let start_id = engine.decisions.last().unwrap().id;
    verdict_event(&mut engine, start, 62000, Event::BridgeOnline);
    console_frame(&mut engine, start, 63000, 8, 15, "822400");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    verdict_event(
        &mut engine,
        start,
        64000,
        Event::ReceiverPower {
            state: DirectPower::On,
            at: wall() + chrono::Duration::milliseconds(64000),
            source_code: None,
        },
    );
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.role.as_deref() == Some("console_b") && row.to == Some(RolePower::On))
        .unwrap();
    assert_eq!(wake.parent, Some(start_id));
    assert_eq!(
        wake.trigger,
        Trigger::Frame {
            from: 8,
            to: 15,
            data: "822400".into()
        }
    );
    assert!(!wake.would);
    verdict_event(&mut engine, start, 90000, Event::Tick);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert!(
        !engine
            .decisions
            .iter()
            .any(|row| row.reason == "console_start_expired")
    );
}

#[test]
fn reload_and_shadow_close_unconfirmed_would_start_rows_without_control_effects() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for shadow in [false, true] {
        let (mut engine, start) = console_start_engine(StartWake::Would);
        console_sample(&mut engine, start, 6000, Standby);
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);
        let start_id = engine.decisions.last().unwrap().id;
        let event = if shadow {
            Event::Command(Command::SetMode(Mode::Shadow))
        } else {
            Event::ConfigReloaded(engine.config.clone())
        };
        assert!(verdict_event(&mut engine, start, 62000, event).is_empty());
        let expiry = engine
            .decisions
            .iter()
            .find(|row| row.reason == "console_start_expired")
            .unwrap();
        assert!(expiry.would);
        assert_eq!(expiry.parent, Some(start_id));
        assert!(expiry.actions.is_empty());
        assert!(expiry.expectations.is_empty());
        assert_eq!(expiry.verdict, Verdict::None);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(engine.intent.power, RoomPower::Unknown);
        verdict_event(&mut engine, start, 90000, Event::Tick);
        assert!(
            !engine
                .decisions
                .iter()
                .any(|row| row.reason == "console_start_expired")
        );
    }
}

#[test]
fn console_rest_entry_requires_a_trusted_thirty_second_standby_run() {
    use choregos::{config::StartWake, state::ConsoleState};
    for (rest_ms, starts) in [(10000, false), (29999, false), (30000, true), (31000, true)] {
        let (mut engine, start) = console_start_engine(StartWake::Would);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        console_frame(&mut engine, start, 20000, 8, 0, "9D2400");
        console_sample(&mut engine, start, 20001, ConsoleState::Awake);
        console_sample(&mut engine, start, 20002, ConsoleState::Unreachable);
        console_sample(&mut engine, start, 21000, ConsoleState::Standby);
        console_sample(
            &mut engine,
            start,
            21000 + rest_ms,
            ConsoleState::Unreachable,
        );
        console_sample(
            &mut engine,
            start,
            22000 + rest_ms,
            ConsoleState::Unreachable,
        );
        assert_eq!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "console_start"),
            starts
        );
    }
}

#[test]
fn console_standby_run_predating_rewake_cannot_confirm_a_later_stop() {
    use choregos::{config::StartWake, state::ConsoleState};
    for renew in [false, true] {
        let (mut engine, start) = console_start_engine(StartWake::Off);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        console_frame(&mut engine, start, 20000, 4, 0, "04");
        console_sample(&mut engine, start, 27000, ConsoleState::Standby);
        console_frame(&mut engine, start, 34000, 8, 0, "0D");
        console_frame(&mut engine, start, 40000, 4, 0, "04");
        let stop = engine
            .decisions
            .iter()
            .find(|row| row.to == Some(RolePower::On))
            .unwrap()
            .id;
        assert_eq!(console_standby_outcome(&engine, stop), &Outcome::Pending);
        console_sample(&mut engine, start, 41000, ConsoleState::Standby);
        assert_eq!(console_standby_outcome(&engine, stop), &Outcome::Pending);
        if renew {
            console_sample(&mut engine, start, 45000, ConsoleState::Awake);
            console_sample(&mut engine, start, 47000, ConsoleState::Standby);
            assert_eq!(
                console_standby_outcome(&engine, stop),
                &Outcome::Met {
                    via: Via::Ps5,
                    observed: "standby".into(),
                    latency_ms: 7000,
                }
            );
        } else {
            console_sample(&mut engine, start, 84000, ConsoleState::Standby);
            verdict_event(&mut engine, start, 85000, Event::Tick);
            assert_eq!(
                console_standby_outcome(&engine, stop),
                &Outcome::Unknown { observed: None }
            );
        }
    }
}

#[test]
fn all_off_can_presettle_a_long_rest_that_began_after_the_last_on() {
    use choregos::{config::StartWake, state::ConsoleState};
    let (mut engine, start) = console_start_engine(StartWake::Off);
    console_frame(&mut engine, start, 10000, 8, 0, "0D");
    console_frame(&mut engine, start, 20000, 8, 0, "9D2400");
    console_sample(&mut engine, start, 21000, ConsoleState::Standby);
    console_sample(&mut engine, start, 60000, ConsoleState::Standby);
    verdict_event(&mut engine, start, 61000, Event::Command(Command::AllOff));
    let expectation = engine
        .decisions
        .iter()
        .flat_map(|row| &row.expectations)
        .find(|expectation| expectation.subject == "role:console_b")
        .unwrap();
    assert_eq!(
        expectation.outcome,
        Outcome::Met {
            via: Via::Ps5,
            observed: "standby".into(),
            latency_ms: 0
        }
    );
}

#[test]
fn late_console_allows_three_repeat_sequences_then_suppresses_until_boot_expires() {
    use choregos::{config::StartWake, state::ConsoleState};
    for policy in [StartWake::Act, StartWake::Would] {
        let (mut engine, start) = console_start_engine(policy);
        console_sample(&mut engine, start, 6000, ConsoleState::Standby);
        console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
        console_frame(&mut engine, start, 60530, 4, 0, "04");
        console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
        verdict_event(&mut engine, start, 63000, Event::Tick);
        for ms in [65000, 82000, 84000, 86000] {
            let actions = console_frame(&mut engine, start, ms, 8, 0, "0D");
            let row = engine
                .decisions
                .iter()
                .find(|row| row.reason == "late_announcement")
                .unwrap();
            assert_eq!(row.would, policy == StartWake::Would);
            assert!(row.actions.iter().any(
                |action| matches!(action, Action::CecSend { to: 8, data } if data == &[0x36])
            ));
            assert!(row.actions.contains(&Action::CecSend {
                to: 15,
                data: vec![0x86, 0x21, 0x00]
            }));
            assert!(
                row.actions
                    .iter()
                    .any(|action| service(action, "select_source"))
            );
            if policy == StartWake::Act {
                assert_eq!(actions, row.actions);
                assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
            } else {
                assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
            }
        }
        let fourth = console_frame(&mut engine, start, 89000, 8, 0, "0D");
        assert!(
            fourth
                .iter()
                .all(|action| matches!(action, Action::CecSend { to: 4, .. })),
            "{policy:?}: {fourth:?}"
        );
        assert!(engine.decisions.is_empty());
        console_frame(&mut engine, start, 91000, 8, 0, "0D");
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    }
}

#[test]
fn newer_ha_source_selection_closes_the_older_source_on_current_fresh_evidence() {
    use choregos::action::Field;
    let (mut engine, start) = console_start_engine(choregos::config::StartWake::Off);
    console_frame(&mut engine, start, 10000, 4, 0, "04");
    verdict_event(&mut engine, start, 12000, Event::Tick);
    let old = engine
        .decisions
        .iter()
        .find(|row| row.reason == "takeover_settled")
        .unwrap()
        .id;
    drift_receiver(&mut engine, start, 12100, "on", "Other");
    console_frame(&mut engine, start, 13000, 8, 0, "0D");
    verdict_event(&mut engine, start, 15000, Event::Tick);
    assert_eq!(
        engine.expectations(old).unwrap()[0].outcome,
        Outcome::Missed {
            observed: "Other".into()
        }
    );
    let new = engine
        .decisions
        .iter()
        .find(|row| row.reason == "takeover_settled")
        .unwrap();
    assert_eq!(new.expectations[0].field, Field::Source);
    assert_eq!(new.expectations[0].expect, "Console B");
    assert_eq!(new.expectations[0].outcome, Outcome::Pending);
}

#[test]
fn tv_drift_intent_closure_keeps_latest_usable_on_across_one_failed_query() {
    let (mut engine, start, _) = room_off_after_confirmed_ha_on();
    for ms in [9000, 24000, 39000] {
        tv_sample(&mut engine, start, ms, ms as i64, DirectPower::On);
    }
    verdict_event(&mut engine, start, 53000, Event::Tick);
    verdict_event(&mut engine, start, 83000, Event::Tick);
    assert!(engine.drift().iter().any(|detail| detail.subject == "tv"));
    tv_sample(&mut engine, start, 84000, 84000, DirectPower::On);
    tv_sample(&mut engine, start, 85000, 85000, DirectPower::Unreachable);
    console_frame(&mut engine, start, 86000, 11, 15, "84230004");
    let resolved = engine
        .decisions
        .iter()
        .find(|row| row.reason == "drift_resolved")
        .unwrap()
        .drift
        .as_ref()
        .unwrap();
    assert_eq!(
        (
            resolved.subject.as_str(),
            resolved.observed.as_str(),
            resolved.via
        ),
        ("tv", "on", Via::TvDirect)
    );
}

#[test]
fn probe_rest_duration_defaults_and_inclusive_bounds_are_validated() {
    let text = include_str!("../choregos.example.toml");
    for (rest, valid) in [
        (None, true),
        (Some(4), false),
        (Some(5), true),
        (Some(300), true),
        (Some(301), false),
    ] {
        let key = rest
            .map(|value| format!(", rest_s = {value}"))
            .unwrap_or_default();
        let commented = text
            .lines()
            .find(|line| line.starts_with("# probe = {"))
            .unwrap();
        let text = text.replace(
            commented,
            &format!("probe = {{ kind = \"ps5\", host = \"console.lan\"{key} }}"),
        );
        let result = Config::parse(&text);
        assert_eq!(result.is_ok(), valid, "{rest:?}");
        if let Ok(config) = result {
            let probe = config
                .device
                .iter()
                .find_map(|device| device.probe.as_ref())
                .unwrap();
            assert_eq!(probe.rest_s(), rest.unwrap_or(30));
        }
    }
}

fn console_standby_outcome(engine: &Engine, id: u64) -> &Outcome {
    &engine
        .expectations(id)
        .unwrap()
        .iter()
        .find(|expectation| expectation.subject == "role:console_b")
        .unwrap()
        .outcome
}

#[test]
fn captured_quick_cycles_close_each_field_before_the_next_cycle() {
    let case =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/aether-quick-cycles");
    let mut output = vec![];
    choregos::runtime::cli::replay_file(
        &case.join("config.toml"),
        &case.join("trace.jsonl"),
        &mut output,
    )
    .unwrap();
    let rows: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (id, kind, latency) in [
        (4, "unknown", None),
        (5, "missed", None),
        (8, "met", Some(0)),
        (9, "met", Some(4002)),
        (12, "met", Some(6109)),
    ] {
        let settled = rows.iter().find(|row| row["verdict_for"] == id).unwrap();
        let tv = settled["expectations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["subject"] == "tv")
            .unwrap();
        assert_eq!(tv["outcome"]["kind"], kind, "decision {id}");
        if let Some(latency) = latency {
            assert_eq!(tv["outcome"]["latency_ms"], latency, "decision {id}");
        }
        let created = rows.iter().find(|row| row["id"] == id).unwrap();
        if let Some(next) = rows.iter().find(|row| {
            row.get("id").is_some()
                && row["at"].as_str() > created["at"].as_str()
                && row["expectations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["subject"] == "tv")
        }) {
            assert!(
                settled["at"].as_str() <= next["at"].as_str(),
                "decision {id} escaped its cycle"
            );
        }
    }
}

#[test]
fn repeated_stop_closure_preserves_only_checked_cec_evidence() {
    for (cec, checked) in [(false, false), (true, false), (true, true)] {
        let (mut engine, start, old) = probe_standby_verdict(cec, 45, 2000);
        if checked {
            console_frame(&mut engine, start, 2300, 4, 0, "9001");
        }
        verdict_event(&mut engine, start, 3000, Event::Tick);
        verdict_event(
            &mut engine,
            start,
            4000,
            Event::Command(Command::Standby("streamer".into())),
        );
        let outcome = &engine
            .expectations(old)
            .unwrap()
            .iter()
            .find(|e| e.subject == "role:streamer")
            .unwrap()
            .outcome;
        assert_eq!(
            outcome,
            &if checked {
                Outcome::CecOnly {
                    observed: "standby".into(),
                }
            } else {
                Outcome::Unknown { observed: None }
            }
        );
        let new = engine
            .decisions
            .iter()
            .flat_map(|row| &row.expectations)
            .find(|e| e.subject == "role:streamer")
            .unwrap();
        assert_eq!(new.outcome, Outcome::Pending);
        assert_eq!(new.via.contains(&Via::Cec), cec);
        assert!(new.via.contains(&Via::Ps5));
    }
}

#[test]
fn contested_deadline_keeps_usable_direct_evidence_across_one_failure() {
    let (mut engine, start, _) = room_off_after_confirmed_ha_on();
    console_frame(&mut engine, start, 9000, 4, 0, "04");
    let wake = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    tv_sample(&mut engine, start, 39000, 39000, DirectPower::On);
    tv_sample(&mut engine, start, 53000, 53000, DirectPower::Unreachable);
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Pending
    );
    verdict_event(&mut engine, start, 54000, Event::Tick);
    assert_eq!(
        engine.expectations(wake).unwrap()[0].outcome,
        Outcome::Met {
            via: Via::TvDirect,
            observed: "on".into(),
            latency_ms: 30000,
        }
    );
}

#[test]
fn rejected_console_standby_samples_preserve_episode_and_repeated_on_breaks_trust() {
    use choregos::{config::StartWake, state::ConsoleState};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, ConsoleState::Standby);
    console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
    console_frame(&mut engine, start, 60530, 4, 0, "04");
    console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
    verdict_event(&mut engine, start, 63000, Event::Tick);
    console_frame(&mut engine, start, 69600, 8, 0, "0D");
    for ms in [76600, 78600] {
        console_sample(&mut engine, start, ms, ConsoleState::Standby);
    }
    let actions = console_frame(&mut engine, start, 86600, 8, 0, "0D");
    assert!(actions.contains(&Action::CecSend {
        to: 8,
        data: vec![0x36]
    }));
    let late = engine
        .decisions
        .iter()
        .find(|row| row.reason == "late_announcement")
        .unwrap()
        .id;
    assert_eq!(console_standby_outcome(&engine, late), &Outcome::Pending);
    console_sample(&mut engine, start, 87600, ConsoleState::Standby);
    assert_eq!(console_standby_outcome(&engine, late), &Outcome::Pending);
    assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
    console_sample(&mut engine, start, 117600, ConsoleState::Unreachable);
    console_sample(&mut engine, start, 118600, ConsoleState::Unreachable);
    assert!(
        engine
            .decisions
            .iter()
            .all(|row| row.reason != "console_start")
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
}

#[test]
fn late_announcement_burst_coalesces_on_frames_within_settle_interval() {
    use choregos::{config::StartWake, state::ConsoleState};
    let (mut engine, start) = console_start_engine(StartWake::Act);
    console_sample(&mut engine, start, 6000, ConsoleState::Standby);
    console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
    console_frame(&mut engine, start, 60530, 4, 0, "04");
    console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
    verdict_event(&mut engine, start, 63000, Event::Tick);
    console_frame(&mut engine, start, 65000, 8, 0, "0D");
    assert!(console_frame(&mut engine, start, 65080, 8, 15, "822400").is_empty());
    assert!(engine.decisions.is_empty());
    for ms in [67000, 69000, 71000] {
        console_frame(&mut engine, start, ms, 8, 0, "0D");
        assert!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "late_announcement")
        );
    }
    assert!(console_frame(&mut engine, start, 73000, 8, 0, "0D").is_empty());
    assert!(engine.decisions.is_empty());
}

#[test]
fn late_episode_yields_to_an_ordinary_wake_when_the_room_holder_releases() {
    use choregos::{config::StartWake, state::ConsoleState};
    for policy in [StartWake::Act, StartWake::Would] {
        let (mut engine, start) = console_start_engine(policy);
        console_sample(&mut engine, start, 6000, ConsoleState::Standby);
        console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
        console_frame(&mut engine, start, 60530, 4, 0, "04");
        console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
        verdict_event(&mut engine, start, 63000, Event::Tick);
        console_frame(&mut engine, start, 69600, 8, 0, "0D");
        let holder = if policy == StartWake::Act { 4 } else { 8 };
        console_frame(&mut engine, start, 75000, holder, 0, "36");
        assert!(engine.intent.active_role.is_none());
        let actions = console_frame(&mut engine, start, 76000, 8, 0, "0D");
        assert!(actions.iter().all(
            |a| !matches!(a, Action::CecSend { to: 15, data } if data.first() == Some(&0x86))
        ));
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.reason != "late_announcement")
        );
        assert!(
            engine.decisions.iter().any(
                |row| row.role.as_deref() == Some("console_b") && row.to == Some(RolePower::On)
            )
        );
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    }
}

#[test]
fn same_probe_reload_preserves_stale_standby_distrust_after_rewake() {
    use choregos::{config::StartWake, state::ConsoleState};
    let (mut engine, start) = console_start_engine(StartWake::Off);
    console_frame(&mut engine, start, 10000, 8, 0, "0D");
    console_frame(&mut engine, start, 20000, 4, 0, "04");
    console_sample(&mut engine, start, 27000, ConsoleState::Standby);
    console_frame(&mut engine, start, 34000, 8, 0, "0D");
    let config = engine.config.clone();
    verdict_event(&mut engine, start, 35000, Event::ConfigReloaded(config));
    verdict_event(&mut engine, start, 38000, Event::Tick);
    console_sample(&mut engine, start, 39000, ConsoleState::Standby);
    console_frame(&mut engine, start, 40000, 4, 0, "04");
    let stop = engine
        .decisions
        .iter()
        .find(|row| row.to == Some(RolePower::On))
        .unwrap()
        .id;
    assert_eq!(console_standby_outcome(&engine, stop), &Outcome::Pending);
    console_sample(&mut engine, start, 41000, ConsoleState::Standby);
    assert_eq!(console_standby_outcome(&engine, stop), &Outcome::Pending);
    console_sample(&mut engine, start, 84000, ConsoleState::Standby);
    verdict_event(&mut engine, start, 85000, Event::Tick);
    assert_eq!(
        console_standby_outcome(&engine, stop),
        &Outcome::Unknown { observed: None }
    );
}

#[test]
fn reload_preserves_settled_rest_only_when_probe_configuration_is_unchanged() {
    use choregos::{
        config::{BridgeConfig, ProbeConfig, StartWake},
        state::ConsoleState,
    };
    for change in ["none", "probe", "bridge"] {
        let (mut engine, start) = console_start_engine(StartWake::Would);
        console_sample(&mut engine, start, 6000, ConsoleState::Standby);
        let mut config = (*engine.config).clone();
        if change == "probe" {
            let console = config
                .device
                .iter_mut()
                .find(|d| d.role == "console_b")
                .unwrap();
            let Some(ProbeConfig::Ps5 { host, .. }) = &mut console.probe else {
                unreachable!()
            };
            *host = "replacement.example".into();
        }
        if change == "bridge" {
            match &mut config.bridge {
                BridgeConfig::Tasmota { topic, .. } => *topic = "replacement".into(),
                BridgeConfig::Aether { node, .. } => *node = "replacement".into(),
            }
        }
        verdict_event(
            &mut engine,
            start,
            20000,
            Event::ConfigReloaded(std::sync::Arc::new(config)),
        );
        verdict_event(&mut engine, start, 23000, Event::Tick);
        console_sample(&mut engine, start, 35000, ConsoleState::Standby);
        console_sample(&mut engine, start, 36000, ConsoleState::Unreachable);
        console_sample(&mut engine, start, 37000, ConsoleState::Unreachable);
        assert_eq!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "console_start"),
            change != "probe",
            "{change}"
        );
    }
}

#[test]
fn shadow_drift_closure_uses_raw_sample_without_retained_fallback() {
    let (mut engine, start, _) = room_off_after_confirmed_ha_on();
    for ms in [9000, 24000, 39000] {
        tv_sample(&mut engine, start, ms, ms as i64, DirectPower::On);
    }
    verdict_event(&mut engine, start, 53000, Event::Tick);
    verdict_event(&mut engine, start, 83000, Event::Tick);
    assert!(engine.drift().iter().any(|detail| detail.subject == "tv"));
    tv_sample(&mut engine, start, 84000, 84000, DirectPower::On);
    tv_sample(&mut engine, start, 85000, 85000, DirectPower::Unreachable);
    verdict_event(
        &mut engine,
        start,
        86000,
        Event::Command(Command::SetMode(Mode::Shadow)),
    );
    let detail = engine
        .decisions
        .iter()
        .find_map(|row| row.drift.as_ref().filter(|d| d.subject == "tv"))
        .unwrap();
    assert_eq!(detail.observed, "unknown");
    assert_eq!(detail.via, Via::TvDirect);
    assert!(engine.drift().is_empty());
}

#[test]
fn would_suppression_preserves_live_takeover_for_coalesced_and_capped_announcements() {
    use choregos::{config::StartWake, state::ConsoleState};
    for (repeats, other_at, console_at, data) in [
        (vec![], 65040, 65080, "822400"),
        (vec![67000, 69000, 71000], 74000, 75000, "0D"),
    ] {
        let (mut engine, start) = console_start_engine(StartWake::Would);
        console_sample(&mut engine, start, 6000, ConsoleState::Standby);
        console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
        console_frame(&mut engine, start, 60530, 4, 0, "04");
        console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
        verdict_event(&mut engine, start, 63000, Event::Tick);
        console_frame(&mut engine, start, 65000, 8, 0, "0D");
        assert!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "late_announcement")
        );
        for ms in repeats {
            console_frame(&mut engine, start, ms, 8, 0, "0D");
            assert!(
                engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "late_announcement")
            );
        }
        console_frame(&mut engine, start, other_at, 4, 0, "04");
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
        console_frame(
            &mut engine,
            start,
            console_at,
            8,
            if data == "822400" { 15 } else { 0 },
            data,
        );
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.reason != "late_announcement")
        );
        assert!(
            engine
                .decisions
                .iter()
                .any(|row| row.role.as_deref() == Some("console_b")
                    && row.to == Some(RolePower::On)
                    && !row.would)
        );
    }
}

#[test]
fn trusted_settled_rest_ends_rejection_before_a_long_boot_window_expires() {
    use choregos::{
        config::{ProbeConfig, StartWake},
        state::ConsoleState,
    };
    for policy in [StartWake::Act, StartWake::Would] {
        let (mut engine, start) = console_start_engine(policy);
        let console = std::sync::Arc::make_mut(&mut engine.config)
            .device
            .iter_mut()
            .find(|device| device.role == "console_b")
            .unwrap();
        let Some(ProbeConfig::Ps5 { boot_s, .. }) = &mut console.probe else {
            unreachable!()
        };
        *boot_s = 90;
        console_sample(&mut engine, start, 6000, ConsoleState::Standby);
        console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
        console_frame(&mut engine, start, 60530, 4, 0, "04");
        console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
        verdict_event(&mut engine, start, 63000, Event::Tick);
        console_frame(&mut engine, start, 65000, 8, 0, "0D");
        assert!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "late_announcement")
        );
        // Would mode's real console must also enter rest, without starting another episode.
        if policy == StartWake::Would {
            console_frame(&mut engine, start, 66000, 8, 0, "9D2400");
        }
        for ms in [68000, 78000, 88000, 98000, 108000] {
            console_sample(&mut engine, start, ms, ConsoleState::Standby);
        }
        console_sample(&mut engine, start, 109000, ConsoleState::Unreachable);
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.reason != "console_start")
        );
        console_sample(&mut engine, start, 110000, ConsoleState::Unreachable);
        let new_start = engine
            .decisions
            .iter()
            .find(|row| row.reason == "console_start")
            .unwrap();
        assert_eq!(new_start.trigger, Trigger::Observation { source: Via::Ps5 });
        assert_eq!(new_start.would, policy == StartWake::Would);
        for ms in (111000..=121000).step_by(1000) {
            console_sample(&mut engine, start, ms, ConsoleState::Unreachable);
        }
        console_frame(&mut engine, start, 123000, 8, 0, "0D");
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.reason != "late_announcement")
        );
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
    }
}

#[test]
fn off_e1_reverses_late_announcements_without_early_wake_and_expires_to_normal_wake() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Off);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_frame(&mut engine, start, 60530, 4, 15, "9000");
    let winner_on = engine.roles["streamer"].on_since;
    assert!(console_sample(&mut engine, start, 61000, Unreachable).is_empty());
    assert!(engine.decisions.is_empty());
    verdict_event(&mut engine, start, 62530, Event::Tick);
    for ms in [69600, 80000] {
        let actions = console_frame(&mut engine, start, ms, 8, 0, "0D");
        assert_eq!(
            actions,
            vec![
                Action::CecSend {
                    to: 8,
                    data: vec![0x36]
                },
                Action::CecSend {
                    to: 8,
                    data: vec![0x8f]
                },
                Action::CecSend {
                    to: 15,
                    data: vec![0x86, 0x21, 0]
                },
                Action::HaCall {
                    domain: "media_player".into(),
                    service: "select_source".into(),
                    entity: engine.config.receiver.entity.clone(),
                    data: serde_json::json!({"source": "Streamer"}),
                },
            ]
        );
        let row = engine.decisions.last().unwrap();
        assert_eq!(row.reason, "late_announcement");
        assert!(!row.would);
        assert_eq!(row.parent, None);
        assert_eq!(
            (row.from, row.to),
            (Some(RolePower::Off), Some(RolePower::Off))
        );
        assert!(
            row.expectations
                .iter()
                .any(|e| e.subject == "role:console_b" && e.via == [Via::Ps5])
        );
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
        assert_eq!(engine.roles["streamer"].on_since, winner_on);
    }
    let actions = console_frame(&mut engine, start, 90001, 8, 0, "0D");
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::CecSend { to: 4, data } if data == &[0x36]))
    );
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    let wake = engine.decisions.last().unwrap();
    assert_eq!(wake.reason, "TextViewOn");
    assert_eq!(wake.parent, None);
}

#[test]
fn off_phantom_starts_never_create_rows_or_power_the_room() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    for dark_ms in [12000, 45000] {
        let (mut engine, start) = console_start_engine(StartWake::Off);
        console_sample(&mut engine, start, 6000, Standby);
        for (ms, event) in [
            (60000, Unreachable),
            (61000, Unreachable),
            (60000 + dark_ms, Standby),
        ] {
            assert!(console_sample(&mut engine, start, ms, event).is_empty());
            assert!(engine.decisions.is_empty());
        }
        let actions = verdict_event(&mut engine, start, 110000, Event::Tick);
        assert!(!actions.contains(&Action::WakeTv));
        assert!(!actions.contains(&Action::TvOff));
        assert!(engine.decisions.is_empty());
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(engine.intent.active_role.is_none());
        assert_ne!(engine.intent.power, RoomPower::On);
    }
}

#[test]
fn off_console_alone_waits_for_cec_and_wakes_without_a_parent() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    let (mut engine, start) = console_start_engine(StartWake::Off);
    for (ms, sample) in [(6000, Standby), (60000, Unreachable), (61000, Unreachable)] {
        assert!(console_sample(&mut engine, start, ms, sample).is_empty());
        assert!(engine.decisions.is_empty());
    }
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let actions = console_frame(&mut engine, start, 69600, 8, 0, "0D");
    assert!(actions.contains(&Action::WakeTv));
    assert!(actions.iter().any(|a| service(a, "turn_on")));
    let row = engine.decisions.last().unwrap();
    assert_eq!(row.reason, "TextViewOn");
    assert_eq!(row.parent, None);
    assert!(!row.would);
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    console_sample(&mut engine, start, 73100, Awake);
    verdict_event(&mut engine, start, 91000, Event::Tick);
    assert!(
        engine
            .decisions
            .iter()
            .all(|row| !row.reason.starts_with("console_start"))
    );
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
}

#[test]
fn off_matches_superseded_act_for_the_same_input_stream() {
    use choregos::{config::StartWake, state::ConsoleState::*};
    // Include E1, coalescing, the three allowed repeats, the cap, and expiry.
    let mut baseline = None;
    for policy in [StartWake::Off, StartWake::Act] {
        let (mut engine, start) = console_start_engine(policy);
        let mut stream = Vec::new();
        for (ms, event) in [
            (
                6000,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(6000),
                },
            ),
            (
                60000,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Unreachable,
                    at: wall() + chrono::Duration::milliseconds(60000),
                },
            ),
            (60530, Event::Frame(Frame::from_hex(4, 0, "04").unwrap())),
            (
                61000,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Unreachable,
                    at: wall() + chrono::Duration::milliseconds(61000),
                },
            ),
            (69600, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (
                69680,
                Event::Frame(Frame::from_hex(8, 15, "822400").unwrap()),
            ),
            (72000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (75000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (78000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (81000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (90001, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
        ] {
            let actions = verdict_event(&mut engine, start, ms, event);
            stream.push(serde_json::json!({
                "actions": actions,
                "rows": engine.decisions,
                "intent": engine.intent,
            }));
        }
        if let Some(baseline) = &baseline {
            assert_eq!(&stream, baseline, "{policy:?}");
        } else {
            baseline = Some(stream);
        }
    }
}

#[test]
fn calibrated_cec_window_accepts_the_six_point_seven_second_standby_report() {
    let (mut engine, takeover, settle) =
        takeover_from_streamer_with_policy(Mode::Active, Takeover::CecPauseStandby);
    assert_eq!(engine.config.timing.standby_retries, 3);
    assert_eq!(standby_expectation(&engine, "streamer").deadline_ms, 8000);
    let expected = streamer_stop_actions(Takeover::CecPauseStandby);
    let mut attempts = 1;
    for round in 1..=3 {
        let actions = engine.handle(Event::Tick, takeover + settle * round, wall());
        assert!(
            actions
                .windows(expected.len())
                .any(|sequence| sequence == expected)
        );
        attempts += 1;
        assert_eq!(
            standby_expectation(&engine, "streamer").attempts,
            round as u8
        );
        assert_eq!(
            standby_expectation(&engine, "streamer").outcome,
            Outcome::Pending
        );
    }
    assert_eq!(attempts, 4);
    frame(
        &mut engine,
        takeover + Duration::from_millis(6700),
        4,
        0,
        "9001",
    );
    assert_eq!(
        standby_expectation(&engine, "streamer").outcome,
        Outcome::Pending
    );
    let actions = engine.handle(Event::Tick, takeover + Duration::from_secs(8), wall());
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::CecSend { to: 4, .. }))
    );
    assert_eq!(
        standby_expectation(&engine, "streamer").outcome,
        Outcome::CecOnly {
            observed: "standby".into()
        }
    );
}

fn standby_backstop_engine(seconds: u64, mode: Mode) -> (Engine, Instant) {
    let (mut engine, start) = console_start_engine(choregos::config::StartWake::Off);
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.mode = mode;
    let probe = config
        .device
        .iter_mut()
        .find(|device| device.role == "console_b")
        .unwrap()
        .probe
        .as_mut()
        .unwrap();
    let choregos::config::ProbeConfig::Ps5 { standby_off_s, .. } = probe;
    *standby_off_s = seconds;
    (engine, start)
}

fn backstop_sample(
    engine: &mut Engine,
    start: Instant,
    delivered_ms: u64,
    sent_ms: u64,
    state: choregos::state::ConsoleState,
) -> Vec<Action> {
    verdict_event(
        engine,
        start,
        delivered_ms,
        Event::ConsolePower {
            role: "console_b".into(),
            state,
            at: wall() + chrono::Duration::milliseconds(sent_ms as i64),
        },
    )
}

#[test]
fn probe_standby_backstop_matches_sleep_timings_in_both_modes() {
    use choregos::state::ConsoleState::{Standby, Unreachable};
    // Milliseconds after 19:24:00 in the incident. Query-send time, not delivery,
    // controls both thresholds, including a delayed reply just before the boundary.
    for seconds in [10, 60] {
        for mode in [Mode::Active, Mode::Shadow] {
            let (mut engine, start) = standby_backstop_engine(seconds, mode);
            console_frame(&mut engine, start, 17973, 8, 0, "0D");
            console_frame(&mut engine, start, 17987, 8, 15, "822400");
            verdict_event(&mut engine, start, 19987, Event::Tick);
            backstop_sample(&mut engine, start, 25027, 24925, Unreachable);
            backstop_sample(&mut engine, start, 33026, 32924, Standby);
            backstop_sample(&mut engine, start, 44023, 42923, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert!(engine.decisions.is_empty());
            let fired_ms = if seconds == 10 {
                assert!(backstop_sample(&mut engine, start, 44024, 42924, Standby).is_empty());
                44024
            } else {
                backstop_sample(&mut engine, start, 48926, 47924, Unreachable);
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
                backstop_sample(&mut engine, start, 91085, 90972, Standby);
                backstop_sample(&mut engine, start, 152071, 150971, Standby);
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
                assert!(engine.decisions.is_empty());
                verdict_event(&mut engine, start, 152072, Event::Tick);
                assert_eq!(
                    engine.roles["console_b"].power,
                    RolePower::On,
                    "not timer-driven"
                );
                assert!(backstop_sample(&mut engine, start, 152073, 150972, Standby).is_empty());
                152073
            };
            assert_eq!(engine.roles["console_b"].power, RolePower::Off);
            let row = engine.decisions.last().unwrap();
            assert_eq!(row.reason, "probe_standby");
            assert_eq!(
                (row.from, row.to),
                (Some(RolePower::On), Some(RolePower::Off))
            );
            assert_eq!(row.trigger, Trigger::Observation { source: Via::Ps5 });
            assert_eq!(row.parent, None);
            assert!(row.actions.is_empty());
            assert!(row.expectations.is_empty());
            assert_eq!(row.verdict, Verdict::None);
            assert_eq!(engine.intent.active_role, None);
            assert_eq!(engine.intent.power, RoomPower::On);
            backstop_sample(&mut engine, start, fired_ms + 1, fired_ms + 1, Standby);
            assert!(engine.decisions.is_empty(), "Off cannot release twice");
            let actions = verdict_event(&mut engine, start, fired_ms + 3000, Event::Tick);
            assert!(actions.contains(&Action::TvOff));
            assert!(actions.iter().any(|action| service(action, "turn_off")));
            let off = engine.decisions.last().unwrap();
            assert_eq!(off.reason, "off_timer_expired");
            assert_eq!(engine.intent.power, RoomPower::Off);
            assert_eq!(off.expectations.is_empty(), mode == Mode::Shadow);
            console_frame(&mut engine, start, fired_ms + 4000, 8, 0, "0D");
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert_eq!(engine.decisions.last().unwrap().reason, "TextViewOn");
        }
    }
}

#[test]
fn probe_standby_backstop_resets_on_awake_and_unreachable() {
    use choregos::state::ConsoleState::{Awake, Standby, Unreachable};
    for breaker in [Awake, Unreachable] {
        let (mut engine, start) = standby_backstop_engine(10, Mode::Active);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        verdict_event(&mut engine, start, 12000, Event::Tick);
        console_sample(&mut engine, start, 20000, Standby);
        console_sample(&mut engine, start, 29999, breaker);
        console_sample(&mut engine, start, 30000, Standby);
        console_sample(&mut engine, start, 39999, Standby);
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert!(engine.decisions.is_empty());
        console_sample(&mut engine, start, 40000, Standby);
        assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
    }
}

#[test]
fn probe_standby_backstop_distrusts_runs_before_or_equal_to_on_evidence() {
    use choregos::state::ConsoleState::{Awake, Standby};
    for already_on in [false, true] {
        for run_start in [42632, 49150] {
            let (mut engine, start) = standby_backstop_engine(60, Mode::Active);
            if already_on {
                console_frame(&mut engine, start, 10000, 8, 0, "0D");
                verdict_event(&mut engine, start, 12000, Event::Tick);
            }
            // Counter-case: Standby at 20:50:42.632, On frame at 20:50:49.150.
            console_sample(&mut engine, start, run_start, Standby);
            console_frame(&mut engine, start, 49150, 8, 0, "0D");
            verdict_event(&mut engine, start, 51150, Event::Tick);
            console_sample(&mut engine, start, 120000, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert!(engine.decisions.is_empty());
            // An entirely new run after the most recent On frame is trusted.
            console_sample(&mut engine, start, 121000, Awake);
            console_sample(&mut engine, start, 122000, Standby);
            console_sample(&mut engine, start, 181999, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            console_sample(&mut engine, start, 182000, Standby);
            assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
        }
    }
}

#[test]
fn probe_standby_backstop_is_inert_when_disabled_or_already_off() {
    use choregos::state::ConsoleState::Standby;
    for (seconds, awake) in [(0, true), (60, false)] {
        let (mut engine, start) = standby_backstop_engine(seconds, Mode::Active);
        if awake {
            console_frame(&mut engine, start, 10000, 8, 0, "0D");
            verdict_event(&mut engine, start, 12000, Event::Tick);
        }
        for ms in [20000, 80000, 620000] {
            console_sample(&mut engine, start, ms, Standby);
            assert!(engine.decisions.is_empty());
            assert_eq!(engine.roles["console_b"].power == RolePower::On, awake);
        }
    }
}

#[test]
fn probe_standby_backstop_never_duplicates_an_ordinary_inactive_source_release() {
    use choregos::state::ConsoleState::Standby;
    let (mut engine, start) = standby_backstop_engine(60, Mode::Active);
    console_frame(&mut engine, start, 17973, 8, 0, "0D");
    verdict_event(&mut engine, start, 19973, Event::Tick);
    console_sample(&mut engine, start, 32924, Standby);
    console_frame(&mut engine, start, 38318, 8, 0, "9D2400");
    assert_eq!(engine.decisions.last().unwrap().reason, "InactiveSource");
    verdict_event(&mut engine, start, 41318, Event::Tick);
    for ms in [92924, 150972] {
        console_sample(&mut engine, start, ms, Standby);
        assert!(engine.decisions.is_empty());
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    }
}

#[test]
fn probe_standby_backstop_reload_preserves_only_unchanged_probe_runs() {
    use choregos::config::ProbeConfig;
    use choregos::state::ConsoleState::Standby;
    for changed in [false, true] {
        let (mut engine, start) = standby_backstop_engine(60, Mode::Active);
        // No cached CEC On: isolate probe-configuration preservation from the
        // existing resync replay, which separately invalidates trust below.
        verdict_event(
            &mut engine,
            start,
            10000,
            Event::Command(Command::Takeover("console_b".into())),
        );
        verdict_event(&mut engine, start, 12000, Event::Tick);
        console_sample(&mut engine, start, 20000, Standby);
        let mut config = (*engine.config).clone();
        if changed {
            let Some(ProbeConfig::Ps5 { standby_off_s, .. }) = &mut config
                .device
                .iter_mut()
                .find(|device| device.role == "console_b")
                .unwrap()
                .probe
            else {
                unreachable!()
            };
            *standby_off_s = 59;
        }
        verdict_event(
            &mut engine,
            start,
            70000,
            Event::ConfigReloaded(config.into()),
        );
        verdict_event(&mut engine, start, 73000, Event::Tick);
        console_sample(&mut engine, start, 80000, Standby);
        assert_eq!(engine.roles["console_b"].power == RolePower::On, changed);
        if changed {
            assert!(engine.decisions.is_empty());
            console_sample(&mut engine, start, 138999, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            console_sample(&mut engine, start, 139000, Standby);
        }
        assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
    }
}

#[test]
fn probe_standby_backstop_retries_after_warming_or_identity_block_without_consuming_run() {
    use choregos::state::ConsoleState::Standby;
    for warming in [false, true] {
        let (mut engine, start) = standby_backstop_engine(10, Mode::Active);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        verdict_event(&mut engine, start, 12000, Event::Tick);
        console_sample(&mut engine, start, 20000, Standby);
        if warming {
            let config = engine.config.clone();
            verdict_event(&mut engine, start, 29000, Event::ConfigReloaded(config));
        } else {
            engine.identity.blocked.insert("console_b".into());
        }
        let intent = engine.intent.clone();
        assert!(console_sample(&mut engine, start, 30000, Standby).is_empty());
        assert!(engine.decisions.is_empty());
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert_eq!(engine.intent, intent);
        if warming {
            assert!(engine.warming);
        } else {
            engine.identity.blocked.remove("console_b");
        }
        console_sample(&mut engine, start, 32000, Standby);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
    }
}

#[test]
fn probe_standby_backstop_preserves_ordinary_pending_settle_and_expectation_lifecycle() {
    use choregos::state::ConsoleState::Standby;
    let (mut engine, start) = standby_backstop_engine(10, Mode::Active);
    std::sync::Arc::make_mut(&mut engine.config)
        .timing
        .takeover_settle_ms = 20000;
    console_frame(&mut engine, start, 10000, 8, 0, "0D");
    let wake = engine.decisions.last().unwrap().id;
    console_sample(&mut engine, start, 10001, Standby);
    console_sample(&mut engine, start, 20001, Standby);
    assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
    assert_eq!(engine.intent.active_role, None);
    assert!(
        engine
            .expectations(wake)
            .unwrap()
            .iter()
            .any(|expectation| expectation.subject == "tv"
                && expectation.outcome == Outcome::Pending)
    );
    verdict_event(&mut engine, start, 23001, Event::Tick);
    let actions = verdict_event(&mut engine, start, 30000, Event::Tick);
    assert!(
        !actions
            .iter()
            .any(|action| service(action, "select_source"))
    );
    assert!(
        engine
            .decisions
            .iter()
            .all(|row| row.reason != "takeover_settled")
    );
}

#[test]
fn probe_standby_backstop_keeps_start_retraction_ahead_of_its_own_threshold() {
    use choregos::{config::StartWake, state::ConsoleState};
    let (mut engine, start) = standby_backstop_engine(10, Mode::Active);
    let probe = std::sync::Arc::make_mut(&mut engine.config)
        .device
        .iter_mut()
        .find(|device| device.role == "console_b")
        .unwrap()
        .probe
        .as_mut()
        .unwrap();
    let choregos::config::ProbeConfig::Ps5 { start_wake, .. } = probe;
    *start_wake = StartWake::Act;
    console_sample(&mut engine, start, 6000, ConsoleState::Standby);
    console_sample(&mut engine, start, 60000, ConsoleState::Unreachable);
    console_sample(&mut engine, start, 61000, ConsoleState::Unreachable);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.decisions.last().unwrap().reason, "console_start");
    console_sample(&mut engine, start, 62000, ConsoleState::Standby);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(
        engine.decisions.last().unwrap().reason,
        "console_start_retracted"
    );
    verdict_event(&mut engine, start, 65000, Event::Tick);
    console_sample(&mut engine, start, 72000, ConsoleState::Standby);
    assert!(
        engine.decisions.is_empty(),
        "no delayed duplicate probe release"
    );
}

#[test]
fn releasing_unconfirmed_start_during_warmup_preserves_the_real_buffered_wake() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Standby, Unreachable},
    };
    for reload in [false, true] {
        let (mut engine, start) = console_start_engine(StartWake::Act);
        console_sample(&mut engine, start, 6000, Standby);
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);
        assert_eq!(engine.decisions.last().unwrap().reason, "console_start");
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        verdict_event(&mut engine, start, 89000, Event::BridgeOnline);
        assert!(console_frame(&mut engine, start, 91500, 8, 0, "0D").is_empty());
        assert!(engine.warming);
        assert!(engine.decisions.is_empty());
        let event = if reload {
            Event::ConfigReloaded(engine.config.clone())
        } else {
            Event::Command(Command::SetMode(Mode::Shadow))
        };
        verdict_event(&mut engine, start, 91600, event);
        assert!(engine.warming);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(engine.decisions.iter().any(|row| {
            row.reason == "console_start_expired"
                && row.from == Some(RolePower::On)
                && row.to == Some(RolePower::Off)
        }));
        let actions = verdict_event(&mut engine, start, 95000, Event::Tick);
        assert!(actions.contains(&Action::WakeTv));
        assert!(!actions.contains(&Action::TvOff));
        assert!(!engine.warming);
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        assert_eq!(engine.decisions.len(), 1);
        let row = &engine.decisions[0];
        assert_eq!(row.reason, "resync_complete");
        assert_eq!(row.from, Some(RolePower::Off));
        assert_eq!(row.to, Some(RolePower::On));
        let actions = verdict_event(&mut engine, start, 100000, Event::Tick);
        assert!(!actions.contains(&Action::TvOff));
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
    }
}

#[test]
fn repeated_on_replayed_after_resync_conservatively_distrusts_probe_standby() {
    use choregos::state::ConsoleState::Standby;
    for mode in [Mode::Active, Mode::Shadow] {
        for repeat in [false, true] {
            let (mut engine, start) = standby_backstop_engine(10, mode);
            verdict_event(&mut engine, start, 4000, Event::BridgeOnline);
            console_frame(&mut engine, start, 10000, 8, 0, "0D");
            verdict_event(&mut engine, start, 12000, Event::Tick);
            if repeat {
                assert!(console_frame(&mut engine, start, 15000, 8, 0, "0D").is_empty());
                assert!(engine.decisions.is_empty());
            }
            console_sample(&mut engine, start, 20000, Standby);
            verdict_event(&mut engine, start, 29000, Event::Command(Command::Resync));
            assert!(engine.warming);
            verdict_event(&mut engine, start, 32000, Event::Tick);
            assert!(engine.decisions.is_empty());
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            console_sample(&mut engine, start, 100000, Standby);
            if repeat {
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
                assert!(engine.decisions.is_empty());
            } else {
                assert_eq!(engine.roles["console_b"].power, RolePower::Off);
                assert_eq!(engine.decisions.len(), 1);
                assert_eq!(engine.decisions[0].reason, "probe_standby");
            }
        }
    }
}

#[test]
fn probe_standby_backstop_preserves_trust_across_resync_but_not_a_real_wake() {
    use choregos::state::ConsoleState::{Standby, Unreachable};
    for mode in [Mode::Active, Mode::Shadow] {
        for reload in [false, true] {
            let (mut engine, start) = standby_backstop_engine(10, mode);
            verdict_event(&mut engine, start, 4000, Event::BridgeOnline);
            console_frame(&mut engine, start, 10000, 8, 0, "0D");
            verdict_event(&mut engine, start, 12000, Event::Tick);
            console_sample(&mut engine, start, 20000, Standby);
            let event = if reload {
                Event::ConfigReloaded(engine.config.clone())
            } else {
                Event::Command(Command::Resync)
            };
            verdict_event(&mut engine, start, 29000, event);
            assert!(engine.warming);
            assert!(console_sample(&mut engine, start, 30000, Standby).is_empty());
            assert!(engine.decisions.is_empty());
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert_eq!(engine.bus.entries[&8].power, BusPower::On);
            verdict_event(&mut engine, start, 32000, Event::Tick);
            assert!(engine.decisions.is_empty());
            // The applied On was consumed, so warm-up cannot refresh awake_at.
            console_sample(&mut engine, start, 100000, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::Off);
            assert_eq!(engine.decisions.len(), 1);
            assert_eq!(engine.decisions[0].reason, "probe_standby");
            console_frame(&mut engine, start, 100100, 8, 0, "0D");
            verdict_event(&mut engine, start, 102100, Event::Tick);
            console_sample(&mut engine, start, 110000, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert!(
                engine.decisions.is_empty(),
                "a real wake distrusts the preserved run"
            );
            console_sample(&mut engine, start, 111000, Unreachable);
            console_sample(&mut engine, start, 112000, Standby);
            console_sample(&mut engine, start, 121999, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert!(engine.decisions.is_empty());
            console_sample(&mut engine, start, 122000, Standby);
            assert_eq!(engine.roles["console_b"].power, RolePower::Off);
            assert_eq!(engine.decisions[0].reason, "probe_standby");
        }
    }
}

#[test]
fn probe_standby_backstop_discards_stale_cec_on_before_reload_or_bridge_resync() {
    use choregos::state::ConsoleState::Standby;
    for reload in [false, true] {
        let (mut engine, start) = standby_backstop_engine(10, Mode::Active);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        verdict_event(&mut engine, start, 12000, Event::Tick);
        console_sample(&mut engine, start, 20000, Standby);
        console_sample(&mut engine, start, 30000, Standby);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(engine.bus.entries[&8].power, BusPower::Unknown);
        assert_eq!(engine.bus.entries[&8].power_at, None);
        let event = if reload {
            Event::ConfigReloaded(engine.config.clone())
        } else {
            verdict_event(&mut engine, start, 31000, Event::BridgeOffline);
            Event::BridgeOnline
        };
        verdict_event(&mut engine, start, 32000, event);
        let actions = verdict_event(&mut engine, start, 35000, Event::Tick);
        assert!(!actions.contains(&Action::WakeTv));
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.to != Some(RolePower::On))
        );
        console_frame(&mut engine, start, 36000, 8, 0, "0D");
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert_eq!(engine.decisions.last().unwrap().reason, "TextViewOn");
    }
}

#[test]
fn guarded_probe_backstop_keeps_the_latest_standby_baseline_for_start_ordering() {
    use choregos::state::ConsoleState::{Standby, Unreachable};
    let mut disabled = None;
    for seconds in [0, 10] {
        let (mut engine, start) = standby_backstop_engine(seconds, Mode::Active);
        let mut events = vec![
            (10000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (
                12500,
                Event::Frame(Frame::from_hex(11, 15, "84250004").unwrap()),
            ),
            (
                12600,
                Event::Frame(Frame::from_hex(11, 15, "87080046").unwrap()),
            ),
        ];
        for second in 20..=50 {
            let ms = second * 1000;
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
            if second == 40 {
                events.push((40500, Event::Frame(Frame::from_hex(4, 0, "04").unwrap())));
            }
        }
        for ms in [51000, 52000] {
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Unreachable,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
        }
        events.push((53000, Event::Command(Command::Forget(11))));
        let mut stream = Vec::new();
        for (ms, event) in events {
            let actions = verdict_event(&mut engine, start, ms, event);
            assert!(
                actions.iter().all(|action| {
                    !matches!(action, Action::CecSend { to: 8, data } if data == &[0x36])
                }),
                "must not stop the newly announcing console at {ms}"
            );
            assert!(
                engine
                    .decisions
                    .iter()
                    .all(|row| row.reason != "late_announcement")
            );
            if (12600..53000).contains(&ms) {
                assert!(engine.identity.blocked.contains("console_b"));
            }
            stream.push(serde_json::json!({
                "actions": actions,
                "rows": engine.decisions,
                "verdicts": engine.verdicts,
                "intent": engine.intent,
            }));
        }
        assert!(!engine.identity.blocked.contains("console_b"));
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        if let Some(disabled) = &disabled {
            assert_eq!(&stream, disabled, "guarded samples must behave as key = 0");
        } else {
            disabled = Some(stream);
        }
    }
}

#[test]
fn guarded_probe_backstop_defers_to_a_single_pending_start_retraction() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Standby, Unreachable},
    };
    let mut disabled = None;
    for seconds in [0, 10] {
        let (mut engine, start) = standby_backstop_engine(seconds, Mode::Active);
        let probe = std::sync::Arc::make_mut(&mut engine.config)
            .device
            .iter_mut()
            .find(|device| device.role == "console_b")
            .unwrap()
            .probe
            .as_mut()
            .unwrap();
        let choregos::config::ProbeConfig::Ps5 { start_wake, .. } = probe;
        *start_wake = StartWake::Act;
        let mut events = Vec::new();
        for (ms, state) in [(6000, Standby), (60000, Unreachable), (61000, Unreachable)] {
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
        }
        events.extend([
            (
                61500,
                Event::Frame(Frame::from_hex(11, 15, "84250004").unwrap()),
            ),
            (
                61600,
                Event::Frame(Frame::from_hex(11, 15, "87080046").unwrap()),
            ),
        ]);
        for second in 62..=75 {
            let ms = second * 1000;
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
        }
        events.push((75500, Event::Command(Command::Forget(11))));
        for ms in [76000, 77000] {
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
        }
        let mut stream = Vec::new();
        let mut retractions = 0;
        for (ms, event) in events {
            let actions = verdict_event(&mut engine, start, ms, event);
            if ms == 61000 {
                assert_eq!(engine.decisions.last().unwrap().reason, "console_start");
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
            }
            if (61600..75500).contains(&ms) {
                assert!(engine.identity.blocked.contains("console_b"));
            }
            for row in &engine.decisions {
                assert_ne!(row.reason, "probe_standby");
                if row.reason == "console_start_retracted" {
                    retractions += 1;
                    assert_eq!(ms, 76000);
                    assert_eq!(
                        (row.from, row.to),
                        (Some(RolePower::On), Some(RolePower::Off))
                    );
                }
            }
            stream.push(serde_json::json!({
                "actions": actions,
                "rows": engine.decisions,
                "verdicts": engine.verdicts,
                "intent": engine.intent,
            }));
        }
        assert_eq!(retractions, 1);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        if let Some(disabled) = &disabled {
            assert_eq!(&stream, disabled, "start retraction must behave as key = 0");
        } else {
            disabled = Some(stream);
        }
    }
}

#[test]
fn due_standby_sample_ending_warmup_releases_before_buffered_on_can_replay() {
    use choregos::state::ConsoleState::Standby;
    for mode in [Mode::Active, Mode::Shadow] {
        let (mut engine, start) = standby_backstop_engine(10, mode);
        console_frame(&mut engine, start, 10000, 8, 0, "0D");
        verdict_event(&mut engine, start, 12000, Event::Tick);
        console_sample(&mut engine, start, 20000, Standby);
        let config = engine.config.clone();
        verdict_event(&mut engine, start, 29000, Event::ConfigReloaded(config));
        for ms in [30000, 31000] {
            assert!(console_sample(&mut engine, start, ms, Standby).is_empty());
            assert!(engine.warming);
            assert!(engine.decisions.is_empty());
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert_eq!(engine.bus.entries[&8].power, BusPower::On);
        }
        assert!(console_sample(&mut engine, start, 32001, Standby).is_empty());
        assert!(!engine.warming);
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert_eq!(engine.bus.entries[&8].power, BusPower::Unknown);
        assert_eq!(engine.bus.entries[&8].power_at, None);
        assert_eq!(engine.decisions.len(), 1);
        assert_eq!(engine.decisions[0].reason, "probe_standby");
        assert_eq!(engine.decisions[0].to, Some(RolePower::Off));
        let actions = verdict_event(&mut engine, start, 35001, Event::Tick);
        assert!(!actions.contains(&Action::WakeTv));
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(
            engine
                .decisions
                .iter()
                .all(|row| row.to != Some(RolePower::On))
        );
    }
}

#[test]
fn changing_only_probe_standby_off_cancels_pending_console_standby_expectations() {
    use choregos::config::ProbeConfig;
    for seconds in [0, 10] {
        let (mut engine, start, id) = probe_standby_verdict(false, 17, 2000);
        let mut config = (*engine.config).clone();
        let Some(ProbeConfig::Ps5 { standby_off_s, .. }) = &mut config.device[0].probe else {
            unreachable!()
        };
        *standby_off_s = seconds;
        verdict_event(
            &mut engine,
            start,
            1300,
            Event::ConfigReloaded(config.into()),
        );
        assert_eq!(
            engine.expectations(id).unwrap().last().unwrap().outcome,
            if seconds == 0 {
                Outcome::Pending
            } else {
                Outcome::Unknown { observed: None }
            }
        );
    }
}

fn assert_unbound_probe_backstop_matches_disabled(mode: Mode) {
    use choregos::state::ConsoleState::{Awake, Standby};
    let mut disabled = None;
    for seconds in [0, 10] {
        let (mut engine, start) = standby_backstop_engine(seconds, mode);
        let original = engine.config.clone();
        let mut changed = (*original).clone();
        changed
            .device
            .iter_mut()
            .find(|device| device.role == "console_b")
            .unwrap()
            .matches
            .vendor = Some("FFFFFF".into());
        let mut events = vec![
            (10000, Event::Frame(Frame::from_hex(8, 0, "0D").unwrap())),
            (12000, Event::Tick),
            (20000, Event::ConfigReloaded(changed.into())),
            (23000, Event::Tick),
        ];
        for second in 30..=40 {
            let ms = second * 1000;
            events.push((
                ms,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(ms as i64),
                },
            ));
        }
        events.extend([
            (43000, Event::Tick),
            (60000, Event::ConfigReloaded(original)),
            (63000, Event::Tick),
            (
                69000,
                Event::ConsolePower {
                    role: "console_b".into(),
                    state: Standby,
                    at: wall() + chrono::Duration::milliseconds(69000),
                },
            ),
        ]);
        let mut stream = Vec::new();
        for (ms, event) in events {
            let actions = verdict_event(&mut engine, start, ms, event);
            let released = seconds > 0 && ms == 69000;
            assert_eq!(
                engine.roles["console_b"].power,
                if released {
                    RolePower::Off
                } else {
                    RolePower::On
                }
            );
            assert_eq!(
                engine.identity.roles.contains_key("console_b"),
                !(20000..60000).contains(&ms)
            );
            if released {
                assert_eq!(engine.decisions.len(), 1);
                assert_eq!(engine.decisions[0].reason, "probe_standby");
            } else {
                assert!(engine.decisions.iter().all(|row| {
                    !matches!(row.reason.as_str(), "probe_standby" | "resync_complete")
                }));
            }
            if ms > 10000 {
                assert!(!actions.contains(&Action::WakeTv));
                assert!(!actions.iter().any(|action| {
                    matches!(action, Action::HaCall { domain, service, .. }
                        if domain == "media_player" && service == "turn_on")
                }));
            }
            if ms < 69000 {
                stream.push(serde_json::json!({
                    "actions": actions,
                    "rows": engine.decisions,
                    "verdicts": engine.verdicts,
                    "intent": engine.intent,
                }));
            }
        }
        if let Some(disabled) = &disabled {
            assert_eq!(
                &stream, disabled,
                "unbound/rebound stream before the next sample must match key = 0"
            );
        } else {
            disabled = Some(stream);
        }
        // E4 drops the old LA's On when reload unbinds it: warm-up no longer
        // distrusts this preserved run. A real wake still needs a new run.
        console_frame(&mut engine, start, 69500, 8, 0, "0D");
        console_sample(&mut engine, start, 70000, Awake);
        console_sample(&mut engine, start, 71000, Standby);
        verdict_event(&mut engine, start, 71500, Event::Tick);
        console_sample(&mut engine, start, 80999, Standby);
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
        assert!(engine.decisions.is_empty());
        console_sample(&mut engine, start, 81000, Standby);
        if seconds == 0 {
            assert_eq!(engine.roles["console_b"].power, RolePower::On);
            assert!(engine.decisions.is_empty());
        } else {
            assert_eq!(engine.roles["console_b"].power, RolePower::Off);
            assert_eq!(engine.decisions.len(), 1);
            assert_eq!(engine.decisions[0].reason, "probe_standby");
            assert_eq!(engine.bus.entries[&8].power, BusPower::Unknown);
            assert_eq!(engine.bus.entries[&8].power_at, None);
        }
    }
}

#[test]
fn unbound_probe_backstop_matches_disabled_until_rebound_without_stale_on_replay() {
    for mode in [Mode::Active, Mode::Shadow] {
        assert_unbound_probe_backstop_matches_disabled(mode);
    }
}

fn show_console(engine: &mut Engine, start: Instant, ms: u64) -> Vec<Action> {
    verdict_event(
        engine,
        start,
        ms,
        Event::Command(Command::Show("console_b".into())),
    )
}

#[test]
fn show_wakes_the_room_and_settles_like_manual_takeover() {
    use choregos::{config::StartWake, state::ConsoleState::Awake};

    let (mut shown, start) = console_engine(StartWake::Off, true);
    let (mut manual, manual_start) = console_engine(StartWake::Off, true);
    for (engine, start) in [(&mut shown, start), (&mut manual, manual_start)] {
        configure_stream_path_direct_tv(std::sync::Arc::make_mut(&mut engine.config));
        tv_sample(engine, start, 4000, 4000, DirectPower::On);
        console_sample(engine, start, 10000, Awake);
    }

    let actions = show_console(&mut shown, start, 10001);
    let expected = verdict_event(
        &mut manual,
        manual_start,
        10001,
        Event::Command(Command::Takeover("console_b".into())),
    );
    assert_eq!(actions, expected);
    assert_eq!(
        actions,
        [
            Action::WakeTv,
            Action::ha("media_player", "turn_on", &shown.config.receiver.entity),
        ]
    );
    let [decision] = &shown.decisions[..] else {
        panic!("expected exactly one takeover decision");
    };
    assert_eq!(decision.reason, "api_show");
    assert_eq!(decision.from, Some(RolePower::Off));
    assert_eq!(decision.to, Some(RolePower::On));
    assert_eq!(
        decision.trigger,
        Trigger::Command {
            command: Command::Show("console_b".into())
        }
    );
    assert_eq!(decision.expectations, manual.decisions[0].expectations);
    assert_eq!(decision.verdict, manual.decisions[0].verdict);
    assert_eq!(shown.intent.active_role.as_deref(), Some("console_b"));
    let parent = decision.id;
    let settle = 10001 + shown.config.timing.takeover_settle_ms;
    tv_sample(
        &mut shown,
        start,
        settle - 1,
        settle as i64 - 1,
        DirectPower::On,
    );
    tv_sample(
        &mut manual,
        manual_start,
        settle - 1,
        settle as i64 - 1,
        DirectPower::On,
    );
    assert_show_inert(&mut shown, start, settle - 1, "console_b");
    let actions = verdict_event(&mut shown, start, settle, Event::Tick);
    let mut expected = verdict_event(&mut manual, manual_start, settle, Event::Tick);
    expected.push(show_stream_path_action());
    assert_eq!(actions, expected);
    assert!(
        actions
            .iter()
            .any(|action| service(action, "select_source"))
    );
    let decision = shown.decisions.last().unwrap();
    let expected = manual.decisions.last().unwrap();
    assert_eq!(decision.reason, "takeover_settled");
    assert_eq!(decision.parent, Some(parent));
    assert_eq!(decision.expectations, expected.expectations);
    assert_eq!(decision.verdict, expected.verdict);
    assert!(show_console(&mut shown, start, settle + 1).is_empty());
    assert!(
        shown.decisions.is_empty(),
        "already active does not take over again"
    );
}

#[test]
fn show_takes_over_another_role_with_its_policy_and_can_transition_on_to_on() {
    use choregos::{config::StartWake, state::ConsoleState::Awake};

    for already_on in [false, true] {
        let (mut engine, start) = console_engine(StartWake::Off, true);
        if already_on {
            std::sync::Arc::make_mut(&mut engine.config).device[2].takeover = Takeover::None;
            console_frame(&mut engine, start, 6000, 8, 0, "0D");
        }
        console_frame(&mut engine, start, 10000, 4, 0, "04");
        console_sample(&mut engine, start, 12000, Awake);
        let actions = show_console(&mut engine, start, 13000);
        let cec: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::CecSend { to, data } => Some((*to, data.as_slice())),
                _ => None,
            })
            .collect();
        assert_eq!(cec, [(4, &[0x41, 0x25][..]), (4, &[0x36]), (4, &[0x8f])]);
        let [displaced, shown] = &engine.decisions[..] else {
            panic!("expected displaced-role and show decisions");
        };
        assert_eq!(displaced.role.as_deref(), Some("streamer"));
        assert_eq!(displaced.reason, "taken_over");
        assert_eq!(engine.roles["streamer"].power, RolePower::Off);
        assert_eq!(shown.reason, "api_show");
        assert_eq!(
            shown.from,
            Some(if already_on {
                RolePower::On
            } else {
                RolePower::Off
            })
        );
        assert_eq!(shown.to, Some(RolePower::On));
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    }
}

fn assert_show_inert(engine: &mut Engine, start: Instant, ms: u64, role: &str) {
    let room = engine.intent.clone();
    let deadline = engine.next_deadline();
    let next = engine.next_decision_id;
    let powers: Vec<_> = engine.roles.values().map(|state| state.power).collect();
    let actions = verdict_event(
        engine,
        start,
        ms,
        Event::Command(Command::Show(role.into())),
    );
    assert!(actions.is_empty());
    assert!(engine.decisions.is_empty());
    assert!(engine.verdicts.is_empty());
    assert_eq!(engine.next_decision_id, next);
    assert_eq!(engine.intent, room);
    assert_eq!(engine.next_deadline(), deadline);
    assert!(engine.roles.values().map(|state| state.power).eq(powers));
}

#[test]
fn hand_fed_show_refusals_do_not_advance_the_engine() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    let (mut engine, start) = console_engine(StartWake::Off, true);
    assert_show_inert(&mut engine, start, 6000, "missing");
    assert_show_inert(&mut engine, start, 6000, "streamer");
    assert_show_inert(&mut engine, start, 6000, "console_b"); // no sample
    for sample in [Standby, Unreachable] {
        console_sample(&mut engine, start, 6000, sample);
        assert_show_inert(&mut engine, start, 6000, "console_b");
    }
    console_sample(&mut engine, start, 6000, Awake);
    assert_show_inert(&mut engine, start, 16001, "console_b"); // stale
    verdict_event(&mut engine, start, 16002, Event::BridgeOffline);
    console_sample(&mut engine, start, 16003, Awake);
    assert_show_inert(&mut engine, start, 16003, "console_b");

    verdict_event(&mut engine, start, 16004, Event::BridgeOnline);
    assert_show_inert(&mut engine, start, 19004, "console_b"); // even at warm-up boundary
    verdict_event(&mut engine, start, 19004, Event::Tick);
    assert_show_inert(&mut engine, start, 21003, "console_b"); // still resyncing

    verdict_event(
        &mut engine,
        start,
        21004,
        Event::Command(Command::SetMode(Mode::Shadow)),
    );
    assert_show_inert(&mut engine, start, 21004, "console_b");
    verdict_event(
        &mut engine,
        start,
        21005,
        Event::Command(Command::SetMode(Mode::Active)),
    );
    verdict_event(
        &mut engine,
        start,
        21006,
        Event::Command(Command::Forget(8)),
    );
    assert_show_inert(&mut engine, start, 21006, "console_b"); // unbound
    console_frame(&mut engine, start, 21007, 8, 15, "84240004");
    console_frame(&mut engine, start, 21008, 8, 15, "87080046");
    console_frame(&mut engine, start, 21009, 9, 15, "84250004");
    console_frame(&mut engine, start, 21010, 9, 15, "87080046");
    assert!(engine.identity.blocked.contains("console_b"));
    assert_show_inert(&mut engine, start, 21010, "console_b");
}

#[test]
fn show_outranks_start_ordering_for_open_confirmed_and_rejected_episodes() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    for (episode, policy) in [
        ("open", StartWake::Act),
        ("confirmed", StartWake::Off),
        ("rejected", StartWake::Would),
    ] {
        let (mut engine, start) = console_engine(policy, true);
        console_sample(&mut engine, start, 6000, Standby);
        if episode == "rejected" {
            console_frame(&mut engine, start, 20000, 4, 0, "04");
        }
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);

        if episode == "confirmed" {
            console_frame(&mut engine, start, 62000, 8, 0, "0D");
            assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        }
        if episode != "rejected" {
            console_frame(&mut engine, start, 65000, 4, 0, "04");
        } else {
            console_frame(&mut engine, start, 65000, 8, 0, "0D");
            assert!(
                engine
                    .decisions
                    .iter()
                    .any(|row| row.reason == "late_announcement" && row.would)
            );
            // Would records a rejection but lets the CEC takeover happen. With
            // streamer selected again, show must clear even that old rejection.
            console_frame(&mut engine, start, 66000, 4, 0, "04");
        }
        assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
        let actions = console_sample(&mut engine, start, 67500, Awake);
        assert!(!actions.iter().any(|action| matches!(action, Action::TvOff)));
        show_console(&mut engine, start, 68000);
        assert_eq!(engine.decisions.last().unwrap().reason, "api_show");
        for (ms, to, data) in [(68001, 0, "0D"), (68002, 15, "822400")] {
            let actions = console_frame(&mut engine, start, ms, 8, to, data);
            assert!(actions.is_empty(), "{episode}: {actions:?}");
            assert!(
                engine.decisions.is_empty(),
                "{episode}: late On was not a repeat"
            );
        }
        verdict_event(&mut engine, start, 90000, Event::Tick);
        assert_eq!(engine.roles["console_b"].power, RolePower::On, "{episode}");
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    }
}

#[test]
fn console_can_announce_again_after_show_and_an_off_transition_inside_boot_window() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    for policy in [StartWake::Off, StartWake::Would, StartWake::Act] {
        for off in ["displaced", "inactive source", "all off", "manual standby"] {
            for (announce_to, announce_data, expected) in
                [(0, "0D", "TextViewOn"), (15, "822400", "ActiveSource")]
            {
                let (mut engine, start) = console_engine(policy, true);
                console_sample(&mut engine, start, 6000, Standby);
                console_sample(&mut engine, start, 60000, Unreachable);
                console_sample(&mut engine, start, 61000, Unreachable);
                let early_parent = engine
                    .decisions
                    .iter()
                    .find(|row| row.reason == "console_start" && row.would)
                    .map(|row| row.id);
                console_sample(&mut engine, start, 62000, Awake);
                show_console(&mut engine, start, 63000);
                let decision = engine.decisions.last().unwrap();
                assert_eq!(decision.reason, "api_show");
                if policy == StartWake::Would {
                    assert!(early_parent.is_some());
                    assert_eq!(decision.parent, early_parent);
                }

                match off {
                    "displaced" => console_frame(&mut engine, start, 68000, 4, 0, "04"),
                    "inactive source" => console_frame(&mut engine, start, 68000, 8, 0, "9D2400"),
                    "all off" => {
                        verdict_event(&mut engine, start, 68000, Event::Command(Command::AllOff))
                    }
                    "manual standby" => verdict_event(
                        &mut engine,
                        start,
                        68000,
                        Event::Command(Command::Standby("console_b".into())),
                    ),
                    _ => unreachable!(),
                };
                assert_eq!(engine.roles["console_b"].power, RolePower::Off, "{off}");

                console_frame(&mut engine, start, 73000, 8, announce_to, announce_data);
                assert_eq!(
                    engine.roles["console_b"].power,
                    RolePower::On,
                    "{policy:?}, {off}, {announce_data}"
                );
                assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
                assert_eq!(engine.decisions.last().unwrap().reason, expected);
                assert!(
                    engine
                        .decisions
                        .iter()
                        .all(|row| row.reason != "late_announcement")
                );
            }
        }
    }
}

#[test]
fn show_is_already_after_manual_takeover_in_a_would_episode() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    let (mut engine, start) = console_engine(StartWake::Would, true);
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    let would = engine.decisions.last().unwrap();
    assert_eq!(would.reason, "console_start");
    assert!(would.would);
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);

    verdict_event(
        &mut engine,
        start,
        62500,
        Event::Command(Command::Takeover("console_b".into())),
    );
    verdict_event(&mut engine, start, 66000, Event::Tick);
    console_sample(&mut engine, start, 66500, Awake);
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    assert_show_inert(&mut engine, start, 67000, "console_b");
}

#[test]
fn show_takes_an_unconfirmed_early_wake_and_keeps_its_pending_preset() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    let applies_preset = |actions: &[Action]| {
        actions.iter().any(|action| {
            matches!(action, Action::HaCall { domain, service, .. } if domain == "script" && service == "turn_on")
        })
    };
    for already_settled in [false, true] {
        let (mut engine, start) = console_engine(StartWake::Act, true);
        console_sample(&mut engine, start, 6000, Standby);
        console_sample(&mut engine, start, 60000, Unreachable);
        console_sample(&mut engine, start, 61000, Unreachable);
        assert_eq!(engine.decisions.last().unwrap().reason, "console_start");
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        for entity in [
            engine.config.tv.entity.clone(),
            engine.config.receiver.entity.clone(),
        ] {
            verdict_ha(&mut engine, start, 62000, entity, "on");
        }
        console_sample(&mut engine, start, 62050, Awake);

        let settle_ms = engine.config.timing.takeover_settle_ms;
        let show_at = if already_settled {
            let early_settle = 61000 + settle_ms;
            let actions = verdict_event(&mut engine, start, early_settle, Event::Tick);
            assert!(applies_preset(&actions), "the early settle ran the preset");
            early_settle + 100
        } else {
            62100
        };
        let actions = show_console(&mut engine, start, show_at);
        assert!(actions.is_empty(), "the TV and receiver are already on");
        let [decision] = &engine.decisions[..] else {
            panic!("an unconfirmed early wake must be taken, not already");
        };
        assert_eq!(decision.reason, "api_show");
        assert_eq!(
            (decision.from, decision.to),
            (Some(RolePower::On), Some(RolePower::On))
        );
        let parent = decision.id;
        let actions = verdict_event(&mut engine, start, show_at + settle_ms, Event::Tick);
        assert!(
            actions
                .iter()
                .any(|action| service(action, "select_source"))
        );
        assert_eq!(
            applies_preset(&actions),
            !already_settled,
            "only a pending preset carries over"
        );
        assert_eq!(engine.decisions.last().unwrap().parent, Some(parent));

        for ms in [90000, 93000] {
            let actions = verdict_event(&mut engine, start, ms, Event::Tick);
            assert_room_stays_on(&engine, &actions);
        }
    }
}

#[test]
fn show_stays_on_for_thirty_minutes_then_releases_on_trusted_probe_standby() {
    use choregos::{
        config::StartWake,
        state::ConsoleState::{Awake, Standby, Unreachable},
    };

    let (mut engine, start) = console_engine(StartWake::Act, true);
    let Some(choregos::config::ProbeConfig::Ps5 { standby_off_s, .. }) =
        &mut std::sync::Arc::make_mut(&mut engine.config).device[2].probe
    else {
        panic!("console fixture needs a probe");
    };
    *standby_off_s = 60;
    // Open an early-wake episode, then displace it without a configured On frame.
    console_sample(&mut engine, start, 6000, Standby);
    console_sample(&mut engine, start, 60000, Unreachable);
    console_sample(&mut engine, start, 61000, Unreachable);
    console_frame(&mut engine, start, 62000, 4, 0, "04");
    console_sample(&mut engine, start, 64000, Awake);
    show_console(&mut engine, start, 65000);
    assert_eq!(engine.decisions.last().unwrap().reason, "api_show");

    for ms in (66000..=1865000).step_by(1000) {
        while let Some(due) = engine
            .next_deadline()
            .filter(|due| *due <= start + Duration::from_millis(ms))
        {
            let due_ms = due.duration_since(start).as_millis() as u64;
            let actions = verdict_event(&mut engine, start, due_ms, Event::Tick);
            assert_room_stays_on(&engine, &actions);
        }
        let actions = console_sample(&mut engine, start, ms, Awake);
        assert_room_stays_on(&engine, &actions);
    }

    console_sample(&mut engine, start, 1866000, Standby);
    console_sample(&mut engine, start, 1895000, Unreachable);
    console_sample(&mut engine, start, 1896000, Standby);
    let actions = console_sample(&mut engine, start, 1955999, Standby);
    assert_room_stays_on(&engine, &actions);
    assert!(console_sample(&mut engine, start, 1956000, Standby).is_empty());
    assert_eq!(engine.decisions.last().unwrap().reason, "probe_standby");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    let off = engine.off_deadline().unwrap();
    assert_eq!(
        off,
        start
            + Duration::from_millis(1956000)
            + Duration::from_secs(engine.config.timing.off_delay_s)
    );
    let actions = verdict_event(
        &mut engine,
        start,
        off.duration_since(start).as_millis() as u64,
        Event::Tick,
    );
    assert!(actions.contains(&Action::TvOff));
    assert!(actions.iter().any(|action| service(action, "turn_off")));
    assert_eq!(engine.decisions.last().unwrap().reason, "off_timer_expired");
}

const STREAM_PATH_SHOW_MS: u64 = 10_000;

fn show_stream_path_action() -> Action {
    Action::CecSend {
        to: 15,
        data: vec![0x86, 0x24, 0x00],
    }
}

fn assert_no_stream_path(engine: &Engine, actions: &[Action]) {
    assert!(!actions.iter().any(|action| matches!(
        action, Action::CecSend { data, .. } if data.first() == Some(&0x86)
    )));
    assert!(
        engine
            .decisions
            .iter()
            .all(|row| row.reason != "show_stream_path")
    );
}

fn configure_stream_path_direct_tv(config: &mut Config) {
    config.tv.off = choregos::config::TvOffConfig::Webos {
        host: "tv.example".into(),
        port: 3001,
        key_env: "CHOREGOS_TV_KEY".into(),
    };
}

fn stream_path_fixture(configure: impl FnOnce(&mut Config)) -> (Engine, Instant, u64) {
    let (mut engine, start, parent) = stream_path_fixture_with_tv(configure, true);
    assert!(stream_path_tv_power(&mut engine, start, 1, DirectPower::On).is_empty());
    (engine, start, parent)
}

fn stream_path_fixture_with_tv(
    configure: impl FnOnce(&mut Config),
    tv_was_on: bool,
) -> (Engine, Instant, u64) {
    use choregos::config::StartWake;

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let config = std::sync::Arc::make_mut(&mut engine.config);
    configure_stream_path_direct_tv(config);
    configure(config);
    if tv_was_on {
        tv_sample(&mut engine, start, 4000, 4000, DirectPower::On);
    }
    let parent = take_stream_path_show(&mut engine, start);
    (engine, start, parent)
}

fn take_stream_path_show(engine: &mut Engine, start: Instant) -> u64 {
    console_sample(
        engine,
        start,
        STREAM_PATH_SHOW_MS - 1,
        choregos::state::ConsoleState::Awake,
    );
    let actions = show_console(engine, start, STREAM_PATH_SHOW_MS);
    assert_no_stream_path(engine, &actions);
    let [decision] = &engine.decisions[..] else {
        panic!("expected exactly one initial decision");
    };
    assert_eq!(decision.reason, "api_show");
    decision.id
}

fn stream_path_direct_tv_fixture() -> (Engine, Instant, u64) {
    stream_path_fixture_with_tv(|_| {}, false)
}

fn stream_path_tv_power(
    engine: &mut Engine,
    start: Instant,
    offset: u64,
    state: DirectPower,
) -> Vec<Action> {
    stream_path_tv_answer(engine, start, offset, offset, state)
}

fn stream_path_tv_answer(
    engine: &mut Engine,
    start: Instant,
    arrival: u64,
    query: u64,
    state: DirectPower,
) -> Vec<Action> {
    verdict_event(
        engine,
        start,
        STREAM_PATH_SHOW_MS + arrival,
        Event::TvPower {
            state,
            at: wall() + chrono::Duration::milliseconds((STREAM_PATH_SHOW_MS + query) as i64),
        },
    )
}

fn stream_path_report(engine: &mut Engine, start: Instant, offset: u64) -> Vec<Action> {
    console_frame(
        engine,
        start,
        STREAM_PATH_SHOW_MS + offset,
        8,
        15,
        "84240004",
    )
}

fn stream_path_tick(engine: &mut Engine, start: Instant, offset: u64) -> Vec<Action> {
    verdict_event(engine, start, STREAM_PATH_SHOW_MS + offset, Event::Tick)
}

fn drain_without_stream_path(engine: &mut Engine, start: Instant, through: u64) {
    drain_stream_path_deadlines(engine, start, through, assert_no_stream_path);
}

fn drain_quiet_show_deadlines(engine: &mut Engine, start: Instant, through: u64) {
    drain_stream_path_deadlines(engine, start, through, |engine, actions| {
        assert!(actions.is_empty(), "unexpected actions: {actions:?}");
        assert!(engine.decisions.is_empty());
    });
}

fn drain_stream_path_deadlines(
    engine: &mut Engine,
    start: Instant,
    through: u64,
    check: impl Fn(&Engine, &[Action]),
) {
    let end = start + Duration::from_millis(STREAM_PATH_SHOW_MS + through);
    while let Some(due) = engine.next_deadline().filter(|due| *due <= end) {
        let actions = verdict_event(
            engine,
            start,
            due.duration_since(start).as_millis() as u64,
            Event::Tick,
        );
        check(engine, &actions);
        assert_ne!(
            engine.next_deadline(),
            Some(due),
            "deadline did not advance"
        );
    }
}

fn assert_retry_deadline(engine: &mut Engine, start: Instant, offset: u64, parent: u64) {
    drain_quiet_show_deadlines(engine, start, offset - 1);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + offset))
    );
    let actions = stream_path_tick(engine, start, offset);
    assert_stream_path_row(engine, &actions, parent);
}

fn assert_send_on_tv_answer(engine: &mut Engine, start: Instant, offset: u64, parent: u64) {
    // A direct-TV stability deadline must not invent a send without this answer.
    drain_quiet_show_deadlines(engine, start, offset);
    let actions = stream_path_tv_power(engine, start, offset, DirectPower::On);
    assert_stream_path_row(engine, &actions, parent);
}

fn assert_stream_path_row(engine: &Engine, actions: &[Action], parent: u64) {
    assert_eq!(actions, [show_stream_path_action()]);
    let [decision] = &engine.decisions[..] else {
        panic!("expected exactly one stream-path retry");
    };
    assert_eq!(decision.reason, "show_stream_path");
    assert_eq!(
        decision.trigger,
        Trigger::Timer {
            name: TimerKind::StreamPath
        }
    );
    assert_eq!(decision.role.as_deref(), Some("console_b"));
    assert_eq!(decision.parent, Some(parent));
    assert_eq!((decision.from, decision.to), (None, None));
    assert_eq!(decision.actions, actions);
}

fn assert_stream_path_settled(engine: &Engine, actions: &[Action], parent: u64) {
    let decision = engine
        .decisions
        .iter()
        .find(|row| row.reason == "takeover_settled")
        .unwrap();
    assert_eq!(decision.parent, Some(parent));
    assert_eq!(decision.role.as_deref(), Some("console_b"));
    assert_eq!(decision.actions.last(), Some(&show_stream_path_action()));
    let path = show_stream_path_action();
    assert_eq!(actions.iter().filter(|action| **action == path).count(), 1);
}

fn assert_settle_waits_for_tv(engine: &mut Engine, start: Instant, parent: u64) {
    let actions = stream_path_tick(engine, start, 2000);
    assert_no_stream_path(engine, &actions);
    let [row] = &engine.decisions[..] else {
        panic!("expected only the ordinary settle");
    };
    assert_eq!(row.reason, "takeover_settled");
    assert_eq!(row.parent, Some(parent));
    assert_eq!(row.actions, actions);
    assert!(
        actions
            .iter()
            .any(|action| service(action, "select_source"))
    );
}

#[test]
fn show_stream_path_waits_for_the_tv_in_both_measured_sequences() {
    // At 1 s cadence the send is at T+22.2 s, and at 5 s cadence T+22.09 s.
    for (first_report, second_report, first_on, cadence) in
        [(3500, 8600, 17200, 1000), (3640, 8990, 17090, 5000)]
    {
        let (mut engine, start, parent) = stream_path_direct_tv_fixture();
        assert!(stream_path_tv_power(&mut engine, start, 1000, DirectPower::Off).is_empty());
        assert_settle_waits_for_tv(&mut engine, start, parent);
        for report in [first_report, second_report] {
            drain_quiet_show_deadlines(&mut engine, start, report - 1);
            assert!(stream_path_report(&mut engine, start, report).is_empty());
        }
        drain_quiet_show_deadlines(&mut engine, start, first_on - 1);
        let send_at = first_on + 5000;
        for answer in (first_on..send_at).step_by(cadence) {
            assert!(stream_path_tv_power(&mut engine, start, answer, DirectPower::On).is_empty());
        }
        assert_send_on_tv_answer(&mut engine, start, send_at, parent);
        let answer = console_frame(
            &mut engine,
            start,
            STREAM_PATH_SHOW_MS + send_at + 120,
            8,
            15,
            "822400",
        );
        assert!(answer.is_empty());
        assert!(engine.decisions.is_empty());
        assert!(stream_path_report(&mut engine, start, send_at + 500).is_empty());
        drain_quiet_show_deadlines(&mut engine, start, send_at + 2500);
    }
}

#[test]
fn stable_tv_waits_for_quiet_after_a_report_received_before_fresh_tv_evidence() {
    let (mut engine, start, parent) = stream_path_fixture_with_tv(|_| {}, true);
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 9500);
    assert!(stream_path_report(&mut engine, start, 9500).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 10000, DirectPower::On).is_empty());
    assert!(engine.decisions.is_empty());
    assert_retry_deadline(&mut engine, start, 11000, parent);
}

#[test]
fn stream_path_waits_after_tv_power_loss_without_spending_sends() {
    let (mut engine, start, parent) = stream_path_direct_tv_fixture();
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 9500);
    assert!(stream_path_report(&mut engine, start, 9500).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 10000, DirectPower::On).is_empty());

    assert!(stream_path_tv_power(&mut engine, start, 10500, DirectPower::Unreachable).is_empty());
    let first_retry_at = start + Duration::from_millis(STREAM_PATH_SHOW_MS + 11000);
    assert_eq!(engine.next_deadline(), Some(first_retry_at));
    drain_quiet_show_deadlines(&mut engine, start, 16000);
    assert!(stream_path_tv_power(&mut engine, start, 16500, DirectPower::On).is_empty());
    assert_send_on_tv_answer(&mut engine, start, 21500, parent);

    assert!(stream_path_report(&mut engine, start, 21900).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 22500, DirectPower::Off).is_empty());
    let second_retry_at = start + Duration::from_millis(STREAM_PATH_SHOW_MS + 23400);
    assert_eq!(engine.next_deadline(), Some(second_retry_at));
    drain_quiet_show_deadlines(&mut engine, start, 23400);
    assert!(stream_path_tv_power(&mut engine, start, 24000, DirectPower::On).is_empty());
    assert_send_on_tv_answer(&mut engine, start, 29000, parent);

    assert!(stream_path_report(&mut engine, start, 29500).is_empty());
    assert_retry_deadline(&mut engine, start, 31000, parent);
    assert!(stream_path_report(&mut engine, start, 31500).is_empty());
    drain_quiet_show_deadlines(&mut engine, start, 34000);
}

#[test]
fn stream_path_keeps_the_minimum_send_gap_when_tv_observation_falls_back() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let tv = engine.config.tv.entity.clone();
    verdict_event(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 1500,
        Event::HaState {
            entity: tv,
            state: "on".into(),
            attrs: BTreeMap::new(),
            changed: Some(wall() + chrono::Duration::seconds(4)),
            updated: None,
        },
    );
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    assert!(stream_path_tv_power(&mut engine, start, 2300, DirectPower::Off).is_empty());
    let actions = verdict_event(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 2500,
        Event::TvDirectUnavailable,
    );
    assert!(actions.is_empty());
    assert_retry_deadline(&mut engine, start, 3500, parent);
}

#[test]
fn stream_path_waiting_for_tv_uses_sixty_seconds_and_has_no_send_deadline() {
    for tv_on in [None, Some(54000), Some(59000), Some(61000)] {
        let (mut engine, start, parent) = stream_path_direct_tv_fixture();
        assert_settle_waits_for_tv(&mut engine, start, parent);
        for report in [3300, 8990, 52000] {
            drain_without_stream_path(&mut engine, start, report);
            assert!(stream_path_report(&mut engine, start, report).is_empty());
        }
        drain_without_stream_path(&mut engine, start, 53999);
        assert_eq!(
            engine.next_deadline(),
            None,
            "no send or expiry timer while waiting"
        );
        match tv_on {
            Some(54000) => {
                assert!(
                    stream_path_tv_power(&mut engine, start, 54000, DirectPower::On).is_empty()
                );
                assert_send_on_tv_answer(&mut engine, start, 59000, parent);
            }
            Some(late) => {
                let actions = stream_path_tv_power(&mut engine, start, late, DirectPower::On);
                assert!(actions.is_empty());
                assert!(engine.decisions.is_empty());
                assert_eq!(engine.next_deadline(), None);
            }
            None => {
                assert!(stream_path_tick(&mut engine, start, 61000).is_empty());
                assert!(engine.decisions.is_empty());
                assert_eq!(engine.next_deadline(), None);
            }
        }
        assert!(stream_path_report(&mut engine, start, 62000).is_empty());
        drain_quiet_show_deadlines(&mut engine, start, 65000);
    }
}

#[test]
fn stream_path_uses_ha_only_when_it_is_the_tv_expectations_source() {
    let (mut engine, start, parent) = stream_path_direct_tv_fixture();
    assert_settle_waits_for_tv(&mut engine, start, parent);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, STREAM_PATH_SHOW_MS + 3000, tv, "on");
    assert!(
        engine.decisions.is_empty(),
        "configured direct observation is still authoritative"
    );
    drain_quiet_show_deadlines(&mut engine, start, 3400);
    let actions = verdict_event(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 3500,
        Event::TvDirectUnavailable,
    );
    assert!(actions.is_empty());
    assert_retry_deadline(&mut engine, start, 8000, parent);
}

#[test]
fn show_stream_path_rejects_a_tv_on_run_from_before_room_off() {
    use choregos::config::StartWake;

    for direct in [false, true] {
        let (mut engine, start) = console_engine(StartWake::Off, true);
        let config = std::sync::Arc::make_mut(&mut engine.config);
        config.device[0].verify_standby = false;
        let tv = config.tv.entity.clone();
        if direct {
            configure_stream_path_direct_tv(config);
            tv_sample(&mut engine, start, 4000, 4000, DirectPower::On);
        } else {
            verdict_ha(&mut engine, start, 4000, tv.clone(), "on");
        }

        // All-off releases the room 1.4 seconds before the next show.
        verdict_event(&mut engine, start, 5600, Event::Command(Command::AllOff));
        let actions = verdict_event(&mut engine, start, 8600, Event::Tick);
        assert!(actions.contains(&Action::TvOff));
        let parent = take_stream_path_show(&mut engine, start);
        assert!(engine.decisions[0].actions.contains(&Action::WakeTv));

        if direct {
            assert!(stream_path_tv_power(&mut engine, start, 800, DirectPower::On).is_empty());
        } else {
            let actions = verdict_event(
                &mut engine,
                start,
                STREAM_PATH_SHOW_MS + 800,
                Event::HaState {
                    entity: tv.clone(),
                    state: "on".into(),
                    attrs: BTreeMap::new(),
                    changed: None,
                    updated: None,
                },
            );
            assert!(actions.is_empty());
        }
        assert_settle_waits_for_tv(&mut engine, start, parent);
        if direct {
            assert!(
                stream_path_tv_power(&mut engine, start, 2800, DirectPower::Unreachable).is_empty()
            );
        } else {
            verdict_ha(
                &mut engine,
                start,
                STREAM_PATH_SHOW_MS + 2800,
                tv.clone(),
                "unavailable",
            );
        }
        assert!(stream_path_report(&mut engine, start, 3000).is_empty());
        drain_without_stream_path(&mut engine, start, 10000);
    }
}

#[test]
fn tv_off_then_on_before_settle_starts_a_new_stability_interval() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    assert!(stream_path_tv_power(&mut engine, start, 500, DirectPower::Off).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 1000, DirectPower::On).is_empty());
    assert_settle_waits_for_tv(&mut engine, start, parent);
    assert_send_on_tv_answer(&mut engine, start, 6000, parent);
}

#[test]
fn tv_off_then_on_after_settle_rechecks_stability_before_resending() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    assert!(stream_path_tv_power(&mut engine, start, 2300, DirectPower::Off).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 2500, DirectPower::On).is_empty());
    assert_send_on_tv_answer(&mut engine, start, 7500, parent);
}

#[test]
fn show_keeps_a_pre_settle_registration_while_waiting_for_tv_evidence() {
    for tv_was_on in [false, true] {
        let (mut engine, start, parent) = stream_path_fixture_with_tv(|_| {}, tv_was_on);
        if !tv_was_on {
            assert!(stream_path_tv_power(&mut engine, start, 500, DirectPower::Off).is_empty());
        }
        assert!(stream_path_report(&mut engine, start, 1500).is_empty());
        assert!(stream_path_tv_power(&mut engine, start, 1800, DirectPower::On).is_empty());
        if tv_was_on {
            let actions = stream_path_tick(&mut engine, start, 2000);
            assert_stream_path_settled(&engine, &actions, parent);
            assert_retry_deadline(&mut engine, start, 3500, parent);
        } else {
            assert_settle_waits_for_tv(&mut engine, start, parent);
            assert_send_on_tv_answer(&mut engine, start, 6800, parent);
        }
    }
}

#[test]
fn show_waits_for_a_direct_tv_sample_queried_after_the_show() {
    let (mut engine, start, parent) = stream_path_fixture_with_tv(|_| {}, true);
    // Arrival after the show is not enough if this query left beforehand.
    tv_sample(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 1000,
        STREAM_PATH_SHOW_MS as i64 - 1,
        DirectPower::On,
    );
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 8000);
    let actions = stream_path_tv_power(&mut engine, start, 9000, DirectPower::On);
    assert_stream_path_row(&engine, &actions, parent);
}

#[test]
fn slow_first_tv_answer_then_unreachable_requires_a_new_on_run() {
    let (mut engine, start, parent) = stream_path_direct_tv_fixture();
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 17199);
    assert!(
        stream_path_tv_answer(&mut engine, start, 17200, 12000, DirectPower::On).is_empty(),
        "the first answer does not inherit the time spent waiting for its reply"
    );
    assert!(stream_path_tv_power(&mut engine, start, 17400, DirectPower::Unreachable).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 20000, DirectPower::On).is_empty());
    assert!(stream_path_tv_power(&mut engine, start, 24999, DirectPower::On).is_empty());
    assert_send_on_tv_answer(&mut engine, start, 25000, parent);
}

#[test]
fn stable_tv_sends_once_without_another_matching_address_report() {
    let (mut engine, start, parent) = stream_path_direct_tv_fixture();
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 7999);
    assert!(stream_path_tv_power(&mut engine, start, 8000, DirectPower::On).is_empty());
    assert_send_on_tv_answer(&mut engine, start, 13000, parent);
    drain_quiet_show_deadlines(&mut engine, start, 15000);
    assert!(stream_path_tv_power(&mut engine, start, 15000, DirectPower::On).is_empty());
    drain_quiet_show_deadlines(&mut engine, start, 61000);
}

#[test]
fn ha_only_tv_off_does_not_send_stream_path_at_settle() {
    use choregos::config::StartWake;

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, 4000, tv, "off");
    let parent = take_stream_path_show(&mut engine, start);
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_without_stream_path(&mut engine, start, 10000);
}

#[test]
fn ha_clock_ahead_uses_receipt_for_the_stability_deadline() {
    use choregos::config::StartWake;

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let parent = take_stream_path_show(&mut engine, start);
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 16999);
    let tv = engine.config.tv.entity.clone();
    let actions = verdict_event(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 17000,
        Event::HaState {
            entity: tv,
            state: "on".into(),
            attrs: BTreeMap::new(),
            changed: Some(
                wall() + chrono::Duration::milliseconds((STREAM_PATH_SHOW_MS + 17200) as i64),
            ),
            updated: None,
        },
    );
    assert!(actions.is_empty());
    assert_retry_deadline(&mut engine, start, 22000, parent);
}

#[test]
fn stream_path_stability_does_not_count_time_after_a_lone_on_answer() {
    let (mut engine, start, parent) = stream_path_direct_tv_fixture();
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 16999);
    assert!(stream_path_tv_power(&mut engine, start, 17000, DirectPower::On).is_empty());
    assert!(stream_path_report(&mut engine, start, 21000).is_empty());
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + 22500))
    );
    // The address quiet timer fires without a second TV answer.
    drain_quiet_show_deadlines(&mut engine, start, 61000);
}

#[test]
fn stream_path_stability_ha_deadline_ignores_receiver_events() {
    use choregos::config::StartWake;

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let parent = take_stream_path_show(&mut engine, start);
    assert_settle_waits_for_tv(&mut engine, start, parent);
    drain_quiet_show_deadlines(&mut engine, start, 16999);
    let tv = engine.config.tv.entity.clone();
    let receiver = engine.config.receiver.entity.clone();
    verdict_ha(&mut engine, start, STREAM_PATH_SHOW_MS + 17000, tv, "on");
    verdict_ha(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 18000,
        receiver,
        "on",
    );
    assert_retry_deadline(&mut engine, start, 22000, parent);
}

#[test]
fn shadow_breaks_the_direct_tv_answer_run() {
    use choregos::config::StartWake;

    let (mut engine, start) = console_engine(StartWake::Off, true);
    configure_stream_path_direct_tv(std::sync::Arc::make_mut(&mut engine.config));
    tv_sample(&mut engine, start, 4000, 4000, DirectPower::On);
    for (ms, mode) in [(4500, Mode::Shadow), (9500, Mode::Active)] {
        verdict_event(
            &mut engine,
            start,
            ms,
            Event::Command(Command::SetMode(mode)),
        );
    }

    let parent = take_stream_path_show(&mut engine, start);
    assert!(stream_path_tv_power(&mut engine, start, 500, DirectPower::On).is_empty());
    assert_settle_waits_for_tv(&mut engine, start, parent);
    assert_send_on_tv_answer(&mut engine, start, 5500, parent);
}

#[test]
fn show_stream_path_follows_measured_registration_and_rest_timing() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    drain_quiet_show_deadlines(&mut engine, start, 1999);
    assert_eq!(
        engine.next_deadline(),
        Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + 2000))
    );
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    assert_eq!(
        actions,
        [
            Action::HaCall {
                domain: "media_player".into(),
                service: "select_source".into(),
                entity: engine.config.receiver.entity.clone(),
                data: serde_json::json!({"source": "Console B"}),
            },
            Action::ha("script", "turn_on", "script.listening_day"),
            show_stream_path_action(),
        ]
    );
    assert_eq!(engine.decisions.len(), 1);
    assert_eq!(engine.decisions[0].actions, actions);

    // The bridge echoes its own send. The echo neither takes over nor closes the claim.
    let echoed = console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 2100,
        0,
        15,
        "862400",
    );
    assert!(echoed.is_empty());
    assert!(engine.decisions.is_empty());
    assert_eq!(engine.bus.active_source, None);

    for (reported, quiet) in [(3641, 5141), (8989, 10489)] {
        drain_quiet_show_deadlines(&mut engine, start, reported);
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
        assert!(engine.decisions.is_empty());
        assert_retry_deadline(&mut engine, start, quiet, parent);
    }
    let answered = console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 10609,
        8,
        15,
        "822400",
    );
    assert!(answered.is_empty());
    assert!(engine.decisions.is_empty());
    assert_eq!(engine.bus.active_source, Some(0x2400));
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));

    assert!(stream_path_report(&mut engine, start, 20000).is_empty());
    assert!(engine.decisions.is_empty());
    let inactive_at = 161_600; // Rest +13.4 s, relative to the measured show.
    drain_quiet_show_deadlines(&mut engine, start, inactive_at - 1);
    let actions = console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + inactive_at,
        8,
        0,
        "9D2400",
    );
    assert!(actions.is_empty());
    let [decision] = &engine.decisions[..] else {
        panic!("expected only the role's Off transition");
    };
    assert_eq!(decision.reason, "InactiveSource");
    assert_eq!(
        (decision.from, decision.to),
        (Some(RolePower::On), Some(RolePower::Off))
    );
    assert!(decision.actions.is_empty());
    let release = stream_path_tick(&mut engine, start, 164_600);
    assert_eq!(
        release,
        [
            Action::TvOff,
            Action::ha("media_player", "turn_off", &engine.config.receiver.entity)
        ]
    );
    assert_eq!(engine.decisions.last().unwrap().reason, "off_timer_expired");
    assert_no_stream_path(&engine, &release);
    drain_quiet_show_deadlines(&mut engine, start, 220_000);
}

#[test]
fn show_stream_path_stops_on_each_console_announcement() {
    for (to, announcement) in [(15, "822400"), (0, "04"), (0, "0D")] {
        let (mut engine, start, parent) = stream_path_fixture(|_| {});
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        assert!(stream_path_report(&mut engine, start, 2300).is_empty());
        assert_eq!(
            engine.next_deadline(),
            Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + 3800))
        );
        let actions = console_frame(
            &mut engine,
            start,
            STREAM_PATH_SHOW_MS + 2400,
            8,
            to,
            announcement,
        );
        assert!(actions.is_empty(), "{announcement}");
        assert!(engine.decisions.is_empty(), "{announcement}");
        assert!(stream_path_report(&mut engine, start, 2500).is_empty());
        assert_ne!(
            engine.next_deadline(),
            Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + 3800))
        );
        assert_ne!(
            engine.next_deadline(),
            Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + 4000))
        );
        drain_without_stream_path(&mut engine, start, 6000);
    }
}

#[test]
fn show_stream_path_treats_standby_but_not_unreachable_as_a_stop() {
    use choregos::state::ConsoleState::{Standby, Unreachable};

    for sample in [Standby, Unreachable] {
        let (mut engine, start, parent) = stream_path_fixture(|_| {});
        assert!(console_sample(&mut engine, start, STREAM_PATH_SHOW_MS + 1000, sample).is_empty());
        let actions = stream_path_tick(&mut engine, start, 2000);
        if sample == Standby {
            assert_no_stream_path(&engine, &actions);
            assert_eq!(engine.decisions.last().unwrap().reason, "takeover_settled");
            assert!(stream_path_report(&mut engine, start, 3000).is_empty());
            drain_quiet_show_deadlines(&mut engine, start, 5000);
        } else {
            assert_stream_path_settled(&engine, &actions, parent);
        }
        assert_eq!(engine.roles["console_b"].power, RolePower::On);

        let (mut engine, start, parent) = stream_path_fixture(|_| {});
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        assert!(stream_path_report(&mut engine, start, 3000).is_empty());
        let armed = start + Duration::from_millis(STREAM_PATH_SHOW_MS + 4500);
        assert_eq!(engine.next_deadline(), Some(armed));
        assert!(console_sample(&mut engine, start, STREAM_PATH_SHOW_MS + 3500, sample).is_empty());
        if sample == Standby {
            assert_ne!(engine.next_deadline(), Some(armed));
            drain_quiet_show_deadlines(&mut engine, start, 5000);
        } else {
            assert_retry_deadline(&mut engine, start, 4500, parent);
        }
        assert_eq!(engine.roles["console_b"].power, RolePower::On);
    }
}

#[test]
fn show_stream_path_does_not_close_on_view_on_from_a_different_address() {
    use choregos::config::PowerEvent::{ImageViewOn, TextViewOn};

    for announcement in ["04", "0D"] {
        let (mut engine, start, parent) = stream_path_fixture(|config| {
            let other = &mut config.device[0];
            other
                .on
                .retain(|event| !matches!(event, ImageViewOn | TextViewOn));
        });
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        assert!(stream_path_report(&mut engine, start, 3000).is_empty());
        let actions = console_frame(
            &mut engine,
            start,
            STREAM_PATH_SHOW_MS + 3500,
            4,
            0,
            announcement,
        );
        assert!(actions.is_empty());
        assert!(engine.decisions.is_empty());
        assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
        assert_retry_deadline(&mut engine, start, 4500, parent);
    }
}

#[test]
fn show_stream_path_coalesces_bursts_and_caps_sends() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    for reported in [3000, 3900, 4600, 6000] {
        drain_quiet_show_deadlines(&mut engine, start, reported);
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
    }
    assert_retry_deadline(&mut engine, start, 7500, parent);
    drain_without_stream_path(&mut engine, start, 12000);

    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    for (i, reported) in [3000, 7000, 11000, 15000].into_iter().enumerate() {
        drain_without_stream_path(&mut engine, start, reported);
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
        if i < 2 {
            assert_retry_deadline(&mut engine, start, reported + 1500, parent);
        }
    }
    drain_without_stream_path(&mut engine, start, 19000);
}

#[test]
fn show_stream_path_retries_during_a_steady_two_second_registration_cycle() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    for (reported, quiet) in [(2500, 4000), (4500, 6000)] {
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
        assert_retry_deadline(&mut engine, start, quiet, parent);
    }
    assert!(stream_path_report(&mut engine, start, 6500).is_empty());
    drain_quiet_show_deadlines(&mut engine, start, 8000);
}

#[test]
fn show_stream_path_before_settle_keeps_only_a_future_arm() {
    for (settle_ms, reported, retry) in [
        (4000, 1000, None),
        (2000, 1, None),
        (2000, 100, None),
        (2000, 1900, Some(3500)),
        (1000, 1, Some(2500)),
        (1000, 100, Some(2500)),
    ] {
        let (mut engine, start, parent) = stream_path_fixture(|config| {
            config.timing.takeover_settle_ms = settle_ms;
        });
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
        drain_without_stream_path(&mut engine, start, settle_ms - 1);
        assert_eq!(
            engine.next_deadline(),
            Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + settle_ms))
        );
        let actions = stream_path_tick(&mut engine, start, settle_ms);
        assert_stream_path_settled(&engine, &actions, parent);
        if let Some(retry) = retry {
            assert_retry_deadline(&mut engine, start, retry, parent);
        }
        drain_without_stream_path(&mut engine, start, 6000);
    }
}

#[test]
fn show_stream_path_cannot_send_at_or_after_its_own_window() {
    // Includes an arm due on the expiry boundary and an 84 after expiry.
    for reported in [58500, 60001] {
        let (mut engine, start, parent) = stream_path_fixture(|_| {});
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        drain_without_stream_path(&mut engine, start, reported - 1);
        assert!(stream_path_report(&mut engine, start, reported).is_empty());
        drain_without_stream_path(&mut engine, start, reported + 1500);
        assert!(stream_path_report(&mut engine, start, 63000).is_empty());
        drain_without_stream_path(&mut engine, start, 69000);
    }

    let (mut engine, start, _) = stream_path_fixture(|config| {
        config.timing.takeover_settle_ms = 60000;
    });
    let actions = stream_path_tick(&mut engine, start, 60000);
    assert_eq!(engine.decisions.last().unwrap().reason, "takeover_settled");
    assert_no_stream_path(&engine, &actions);
}

#[test]
fn show_stream_path_ignores_reports_from_another_address_or_with_a_different_pa() {
    let (mut engine, start, parent) = stream_path_fixture(|_| {});
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    let actions = console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 3000,
        4,
        15,
        "84210004",
    );
    assert!(actions.is_empty());
    drain_without_stream_path(&mut engine, start, 5100);
    assert!(stream_path_report(&mut engine, start, 5500).is_empty());
    assert_retry_deadline(&mut engine, start, 7000, parent);

    let actions = console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 8000,
        8,
        15,
        "84250004",
    );
    assert_no_stream_path(&engine, &actions);
    drain_without_stream_path(&mut engine, start, 10000);
}

#[test]
fn show_stream_path_drops_an_armed_retry_on_room_and_binding_changes() {
    #[derive(Debug, Clone, Copy)]
    enum Close {
        InactiveSource,
        ManualStandby,
        AllOff,
        Displaced,
        NewActiveWithoutStop,
        Reload,
        Shadow,
        Resync,
        BridgeOffline,
        ForgetBinding,
        MoveBinding,
        Conflict,
    }
    use Close::{
        AllOff, BridgeOffline, Conflict, Displaced, ForgetBinding, InactiveSource, ManualStandby,
        MoveBinding, NewActiveWithoutStop, Reload, Resync, Shadow,
    };

    for close in [
        InactiveSource,
        ManualStandby,
        AllOff,
        Displaced,
        NewActiveWithoutStop,
        Reload,
        Shadow,
        Resync,
        BridgeOffline,
        ForgetBinding,
        MoveBinding,
        Conflict,
    ] {
        let (mut engine, start, parent) = stream_path_fixture(|config| {
            if matches!(close, NewActiveWithoutStop) {
                config.device[2].takeover = Takeover::None;
            }
        });
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        let actions = stream_path_report(&mut engine, start, 2400);
        assert!(actions.is_empty());
        let armed = start + Duration::from_millis(STREAM_PATH_SHOW_MS + 3900);
        assert_eq!(engine.next_deadline(), Some(armed));

        let at = STREAM_PATH_SHOW_MS + 2500;
        let event = match close {
            Reload => Event::ConfigReloaded(engine.config.clone()),
            Shadow => Event::Command(Command::SetMode(Mode::Shadow)),
            Resync => Event::Command(Command::Resync),
            BridgeOffline => Event::BridgeOffline,
            ForgetBinding => Event::Command(Command::Forget(8)),
            ManualStandby => Event::Command(Command::Standby("console_b".into())),
            AllOff => Event::Command(Command::AllOff),
            InactiveSource => Event::Frame(Frame::from_hex(8, 0, "9D2400").unwrap()),
            Displaced | NewActiveWithoutStop => Event::Frame(Frame::from_hex(4, 0, "04").unwrap()),
            MoveBinding => Event::Frame(Frame::from_hex(9, 15, "84240004").unwrap()),
            Conflict => {
                console_frame(&mut engine, start, at - 1, 9, 15, "84250004");
                Event::Frame(Frame::from_hex(9, 15, "87080046").unwrap())
            }
        };
        let actions = verdict_event(&mut engine, start, at, event);
        assert_no_stream_path(&engine, &actions);
        assert_ne!(engine.next_deadline(), Some(armed), "{close:?}");
        match close {
            NewActiveWithoutStop => {
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
                assert_eq!(engine.intent.active_role.as_deref(), Some("streamer"));
            }
            MoveBinding => {
                assert_eq!(engine.identity.roles.get("console_b"), Some(&9));
                assert_eq!(engine.roles["console_b"].power, RolePower::On);
            }
            Conflict => {
                assert!(engine.identity.blocked.contains("console_b"));
                // Recover the old binding without needing a new `show`.
                verdict_event(
                    &mut engine,
                    start,
                    at + 1,
                    Event::Command(Command::Forget(9)),
                );
                assert_eq!(engine.identity.roles.get("console_b"), Some(&8));
            }
            _ => {}
        }

        let la = if matches!(close, MoveBinding) { 9 } else { 8 };
        let actions = console_frame(&mut engine, start, at + 200, la, 15, "84240004");
        assert_no_stream_path(&engine, &actions);
        let rearmed = start + Duration::from_millis(at + 1700);
        assert_ne!(engine.next_deadline(), Some(rearmed), "{close:?}");
        drain_without_stream_path(&mut engine, start, 11000);
    }
}

#[test]
fn show_stream_path_drops_the_claim_on_probe_standby_or_presence_timeout() {
    use choregos::{
        config::{Presence, ProbeConfig},
        state::ConsoleState::Standby,
    };

    for (probe, simultaneous_retry) in [(true, false), (false, false), (false, true)] {
        let (mut engine, start, parent) = stream_path_fixture(|config| {
            let device = &mut config.device[2];
            if probe {
                let Some(ProbeConfig::Ps5 { standby_off_s, .. }) = &mut device.probe else {
                    panic!("console fixture needs a probe");
                };
                *standby_off_s = 10;
            } else {
                device.presence = Presence::Poll;
                config.timing.presence_poll_s = 1;
                config.timing.presence_misses = 1;
            }
        });
        if !probe {
            let actions = stream_path_tick(&mut engine, start, 1000);
            assert_eq!(actions, [Action::PresencePoll { la: 8 }]);
            if simultaneous_retry {
                let reply =
                    console_frame(&mut engine, start, STREAM_PATH_SHOW_MS + 1500, 8, 0, "9000");
                assert!(reply.is_empty());
            } else {
                // Re-registration resets presence; arm before the last poll.
                assert!(stream_path_report(&mut engine, start, 1900).is_empty());
            }
        }
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_stream_path_settled(&engine, &actions, parent);
        let (off, actions) = if probe {
            let standby = STREAM_PATH_SHOW_MS + 3000;
            console_sample(&mut engine, start, standby, Standby);
            drain_without_stream_path(&mut engine, start, 12500);
            assert!(stream_path_report(&mut engine, start, 12500).is_empty());
            (
                13000,
                console_sample(&mut engine, start, standby + 10000, Standby),
            )
        } else {
            assert!(actions.contains(&Action::PresencePoll { la: 8 }));
            let off = if simultaneous_retry {
                // 84 re-arms the retry for 4 s and clears the 2 s poll.
                // With no reply to the 3 s poll, both timers are due at 4 s.
                assert!(stream_path_report(&mut engine, start, 2500).is_empty());
                assert_eq!(
                    stream_path_tick(&mut engine, start, 3000),
                    [Action::PresencePoll { la: 8 }]
                );
                4000
            } else {
                3000
            };
            assert_eq!(
                engine.next_deadline(),
                Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + off))
            );
            (off, stream_path_tick(&mut engine, start, off))
        };
        let [decision] = &engine.decisions[..] else {
            panic!(
                "expected only the Off transition, got {:?}",
                engine.decisions
            );
        };
        assert!(
            actions.is_empty(),
            "unexpected actions after Off: {actions:?}"
        );
        assert_eq!(
            decision.reason,
            if probe {
                "probe_standby"
            } else {
                "presence_timeout"
            }
        );
        assert_eq!(engine.roles["console_b"].power, RolePower::Off);
        assert!(stream_path_report(&mut engine, start, off + 100).is_empty());
        let room_off = engine.config.timing.off_delay_s * 1000;
        drain_without_stream_path(&mut engine, start, off + room_off - 1);
        assert_eq!(
            engine.next_deadline(),
            Some(start + Duration::from_millis(STREAM_PATH_SHOW_MS + off + room_off))
        );
        drain_without_stream_path(&mut engine, start, off + room_off);
    }
}

#[test]
fn show_stream_path_does_not_survive_a_late_announcement_after_displacement() {
    use choregos::{
        config::ProbeConfig,
        state::ConsoleState::{Standby, Unreachable},
    };

    let (mut engine, start, parent) = stream_path_fixture(|config| {
        let console = &mut config.device[2];
        console.takeover = Takeover::None;
        let Some(ProbeConfig::Ps5 { rest_s, .. }) = &mut console.probe else {
            panic!("console fixture needs a probe");
        };
        *rest_s = 5;
    });
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    console_sample(&mut engine, start, STREAM_PATH_SHOW_MS + 2500, Standby);
    drain_without_stream_path(&mut engine, start, 7400);
    assert!(stream_path_report(&mut engine, start, 7400).is_empty());
    console_sample(&mut engine, start, STREAM_PATH_SHOW_MS + 7600, Unreachable);
    console_frame(&mut engine, start, STREAM_PATH_SHOW_MS + 7650, 4, 0, "04");
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    console_sample(&mut engine, start, STREAM_PATH_SHOW_MS + 7700, Unreachable);
    let actions = console_frame(&mut engine, start, STREAM_PATH_SHOW_MS + 7800, 8, 0, "0D");
    assert_eq!(engine.decisions.last().unwrap().reason, "late_announcement");
    assert_eq!(engine.roles["console_b"].power, RolePower::Off);
    assert_eq!(
        actions,
        [Action::CecSend {
            to: 15,
            data: vec![0x86, 0x21, 0x00]
        }]
    );
    // The existing reversal names the winner, never the displaced show's role.
    assert!(stream_path_report(&mut engine, start, 7900).is_empty());
    drain_without_stream_path(&mut engine, start, 10000);
}

#[test]
fn show_stream_path_needs_a_live_unannounced_role_at_settle() {
    for prior_frame in ["9D2400", "0D"] {
        let (mut engine, start, _) = stream_path_fixture(|_| {});
        assert!(stream_path_report(&mut engine, start, 1100).is_empty());
        let actions = console_frame(
            &mut engine,
            start,
            STREAM_PATH_SHOW_MS + 1200,
            8,
            0,
            prior_frame,
        );
        assert!(actions.is_empty());
        assert!(stream_path_report(&mut engine, start, 1300).is_empty());
        let actions = stream_path_tick(&mut engine, start, 2000);
        assert_no_stream_path(&engine, &actions);
        assert_eq!(
            engine
                .decisions
                .iter()
                .any(|row| row.reason == "takeover_settled"),
            prior_frame == "0D",
            "the ordinary settle is suppressed only after Off"
        );
        drain_without_stream_path(&mut engine, start, 5000);
    }

    let (mut engine, start, _) = stream_path_fixture(|_| {});
    engine.bus.entries.get_mut(&8).unwrap().physical = None;
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_no_stream_path(&engine, &actions);
    stream_path_report(&mut engine, start, 3000);
    drain_without_stream_path(&mut engine, start, 5100);
}

#[test]
fn already_show_does_not_open_a_stream_path_claim() {
    use choregos::{config::StartWake, state::ConsoleState::Awake};

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let tv = engine.config.tv.entity.clone();
    verdict_ha(&mut engine, start, STREAM_PATH_SHOW_MS - 4000, tv, "on");
    verdict_event(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS - 3000,
        Event::Command(Command::Takeover("console_b".into())),
    );
    drain_without_stream_path(&mut engine, start, 0);
    console_sample(&mut engine, start, STREAM_PATH_SHOW_MS, Awake);
    assert_show_inert(&mut engine, start, STREAM_PATH_SHOW_MS, "console_b");
    assert!(stream_path_report(&mut engine, start, 3000).is_empty());
    drain_without_stream_path(&mut engine, start, 10000);
}

#[test]
fn on_to_on_show_arms_stream_path_and_a_new_show_starts_a_fresh_claim() {
    use choregos::{config::StartWake, state::ConsoleState::Awake};

    let (mut engine, start) = console_engine(StartWake::Off, true);
    let config = std::sync::Arc::make_mut(&mut engine.config);
    config.device[0].verify_standby = false;
    config.device[2].takeover = Takeover::None;
    configure_stream_path_direct_tv(config);
    tv_sample(&mut engine, start, 4000, 4000, DirectPower::On);
    console_frame(&mut engine, start, 5000, 8, 0, "0D");
    verdict_event(&mut engine, start, 7000, Event::Tick);
    console_frame(&mut engine, start, 7500, 4, 0, "04");
    verdict_event(&mut engine, start, 9500, Event::Tick);
    console_sample(&mut engine, start, STREAM_PATH_SHOW_MS - 1, Awake);

    show_console(&mut engine, start, STREAM_PATH_SHOW_MS);
    let decision = engine.decisions.last().unwrap();
    assert_eq!(decision.reason, "api_show");
    assert_eq!(
        (decision.from, decision.to),
        (Some(RolePower::On), Some(RolePower::On))
    );
    let parent = decision.id;
    assert!(stream_path_tv_power(&mut engine, start, 1, DirectPower::On).is_empty());
    let actions = stream_path_tick(&mut engine, start, 2000);
    assert_stream_path_settled(&engine, &actions, parent);
    stream_path_report(&mut engine, start, 2300);
    assert_retry_deadline(&mut engine, start, 3800, parent);
    stream_path_report(&mut engine, start, 4500);

    console_frame(
        &mut engine,
        start,
        STREAM_PATH_SHOW_MS + 4600,
        8,
        0,
        "9D2400",
    );
    show_console(&mut engine, start, STREAM_PATH_SHOW_MS + 5000);
    let next = engine.decisions.last().unwrap();
    assert_eq!(next.reason, "api_show");
    assert_ne!(next.id, parent);
    let parent = next.id;
    assert!(stream_path_tv_power(&mut engine, start, 5001, DirectPower::On).is_empty());
    drain_without_stream_path(&mut engine, start, 6999);
    let actions = stream_path_tick(&mut engine, start, 7000);
    assert_stream_path_settled(&engine, &actions, parent);
    for reported in [7300, 9600] {
        drain_without_stream_path(&mut engine, start, reported);
        stream_path_report(&mut engine, start, reported);
        assert_retry_deadline(&mut engine, start, reported + 1500, parent);
    }
    drain_without_stream_path(&mut engine, start, 15000);
}

fn assert_room_stays_on(engine: &Engine, actions: &[Action]) {
    assert_eq!(engine.roles["console_b"].power, RolePower::On);
    assert_eq!(engine.intent.active_role.as_deref(), Some("console_b"));
    assert!(
        engine
            .decisions
            .iter()
            .all(|row| row.to != Some(RolePower::Off))
    );
    assert!(!actions.iter().any(|action| {
        matches!(action, Action::TvOff)
            || matches!(action, Action::CecSend { to: 8, data } if data == &[0x36])
            || service(action, "turn_off")
    }));
}
