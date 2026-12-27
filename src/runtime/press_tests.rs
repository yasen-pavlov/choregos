use super::super::{
    Adapters, Input, Runtime,
    bridge::{AETHER_SEND_WINDOW, Correlation},
    executor::Executor,
    ha::Ha,
    mqtt::Mqtt,
    observe::Observer,
    trace,
};
use crate::{
    cec::Frame,
    config::{BridgeConfig, Config},
    engine::{Engine, Event},
    state::{
        AppState, Command, Mode, PressError, PressFrameStatus as Status, PressResult, UiEvent,
    },
};
use chrono::{DateTime, Utc};
use futures_util::poll;
use rumqttc::{EventLoop, Request};
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

type Answer = Result<PressResult, PressError>;

struct Rig {
    runtime: Runtime,
    rx: mpsc::Receiver<Input>,
    bus: EventLoop,
    directory: tempfile::TempDir,
    wall: DateTime<Utc>,
    seq: u32,
}

#[derive(Debug)]
struct Tx {
    id: String,
    to: u8,
    data: String,
}

fn configuration() -> Config {
    let mut config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
    config.mode = Mode::Active;
    config.bridge = BridgeConfig::Aether {
        node: "cec-bridge".into(),
        logical_address: 0,
    };
    config.device[1].role = "player".into();
    config
}

impl Rig {
    async fn new(config: Config) -> Self {
        let (mqtt, bus) = Mqtt::test_bridge_transport(config.bridge.clone(), true, 32);
        let (ha, _) = Ha::fake();
        let (effects, _effects_rx) = mpsc::channel(16);
        let (tx, rx) = mpsc::channel(16);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.toml");
        let state = AppState::new(config.clone(), String::new());
        state.attach(tx.clone());
        let active = Arc::new(AtomicBool::new(true));
        let adapters = Adapters {
            observer: Arc::new(Observer::new(tx.clone(), active.clone())),
            executor: Arc::new(Executor { mqtt, ha, active }),
            effects,
            worker: tokio::spawn(async {}),
            mqtt_task: tokio::spawn(async {}),
            ha_task: tokio::spawn(async {}),
        };
        let mut runtime = Runtime::new(state, path, tx, config.clone(), adapters).await;
        let wall = Utc::now();
        let now = Instant::now();
        let start = now - Duration::from_secs(30);
        let identify = start + Duration::from_secs(6);
        runtime.engine = Engine::new(config, start, vec![], runtime.engine.next_decision_id);
        runtime.engine.handle(Event::BridgeOnline, start, wall);
        for (from, to, data) in [(4, 15, "84210004"), (4, 15, "870010FA"), (4, 15, "822100")] {
            runtime.engine.handle(
                Event::Frame(Frame::from_hex(from, to, data).unwrap()),
                identify,
                wall,
            );
        }
        runtime.engine.handle(Event::Tick, now, wall);
        assert_eq!(
            runtime.engine.intent.active_role.as_deref(),
            Some("streamer")
        );
        Self {
            runtime,
            rx,
            bus,
            directory,
            wall,
            seq: 0,
        }
    }

    fn request(
        &self,
        key: &'static str,
        role: Option<&'static str>,
    ) -> impl Future<Output = Answer> + use<> {
        let state = self.runtime.state.clone();
        async move { state.press_key(key, role).await }
    }

    async fn drive_request(&mut self) {
        let input = self.rx.try_recv().expect("press was dispatched");
        self.runtime
            .handle_input(input, Instant::now(), self.wall)
            .await
            .unwrap();
    }

    fn assert_no_frame(&mut self) {
        self.bus.clean();
        assert!(self.bus.pending.is_empty(), "unexpected CEC send");
    }

    fn bridge_input(&self, entry: trace::TraceEntry) -> Input {
        self.runtime
            .adapters()
            .executor
            .mqtt
            .test_ingress(&self.runtime.engine.config, entry)
            .expect("bridge events use the main input channel")
    }

    async fn result(&mut self, frame: &Tx, status: &str) {
        self.seq += 1;
        let input = self.bridge_input(outcome(frame, self.seq, status));
        self.runtime
            .handle_input(input, Instant::now(), self.wall)
            .await
            .unwrap();
    }

    async fn finish_release_in_loop(&mut self, request: impl Future<Output = Answer>) -> Answer {
        let mut frames = self.runtime.state.subscribe();
        let mqtt = self.runtime.adapters().executor.mqtt.clone();
        let config = self.runtime.engine.config.clone();
        let tx = self.runtime.tx.clone();
        let seq = self.seq + 1;
        let (stop, stopped) = oneshot::channel();
        let (runtime, result) = tokio::join!(
            self.runtime.run_loop(&mut self.rx, async {
                let _ = stopped.await;
            }),
            async {
                let result = tokio::time::timeout(AETHER_SEND_WINDOW * 3, async {
                    loop {
                        if matches!(frames.recv().await.unwrap(), UiEvent::Frame(frame) if frame.data == "45")
                        {
                            break;
                        }
                    }
                    let release = take_frame(&mut self.bus);
                    assert_eq!((release.to, release.data.as_str()), (4, "45"));
                    let result = mqtt
                        .test_ingress(&config, outcome(&release, seq, "ack"))
                        .unwrap();
                    tx.send(result).await.unwrap();
                    request.await
                })
                .await
                .expect("press did not complete");
                stop.send(()).unwrap();
                result
            },
        );
        runtime.unwrap();
        self.assert_no_frame();
        result
    }

    fn trace_text(&self) -> String {
        std::fs::read_to_string(trace::day_file(
            self.directory.path(),
            self.wall.date_naive(),
        ))
        .unwrap()
    }

    async fn refuse(&mut self, role: Option<&'static str>, expected: PressError) {
        let mut request = Box::pin(self.request("down", role));
        assert!(poll!(&mut request).is_pending());
        self.drive_request().await;
        assert_eq!(poll!(&mut request), std::task::Poll::Ready(Err(expected)));
        self.assert_no_frame();
    }
}

fn take_frame(bus: &mut EventLoop) -> Tx {
    // Drain the fake MQTT client queue; never poll the transport or open a socket.
    bus.clean();
    let Some(Request::Publish(publish)) = bus.pending.pop_front() else {
        panic!("expected a bus frame");
    };
    assert_eq!(publish.topic, "aether/cec-bridge/tx");
    let body: Value = serde_json::from_slice(&publish.payload).unwrap();
    Tx {
        id: body["id"].as_str().unwrap().into(),
        to: body["to"].as_u64().unwrap().try_into().unwrap(),
        data: body["data"].as_str().unwrap().into(),
    }
}

fn outcome(frame: &Tx, seq: u32, status: &str) -> trace::TraceEntry {
    let mut payload =
        json!({"ev":"tx", "seq":seq, "id":frame.id, "origin":"host", "status":status});
    // A rejection is useful even if the bridge could not form a frame at all.
    if status != "rejected" {
        payload["from"] = json!(0);
        payload["to"] = json!(frame.to);
        payload["data"] = json!(frame.data);
    }
    trace::TraceEntry::AetherBus {
        node: "cec-bridge".into(),
        payload,
    }
}

fn report(pressed: Status, released: Status) -> PressResult {
    PressResult {
        role: "streamer".into(),
        key: "down",
        pressed,
        released,
    }
}

#[tokio::test]
async fn sends_named_key_to_active_address_and_traces_both_matched_results_without_decisions() {
    let mut rig = Rig::new(configuration()).await;
    let decisions = rig.runtime.snapshot.decisions.len();
    let role_power = rig.runtime.engine.roles["streamer"].power;
    let mut request = Box::pin(rig.request("down", Some("streamer")));
    assert!(poll!(&mut request).is_pending());
    rig.drive_request().await;
    let press = take_frame(&mut rig.bus);
    assert_eq!((press.to, press.data.as_str()), (4, "4402"));
    rig.assert_no_frame();
    rig.result(
        &Tx {
            id: "unknown".into(),
            to: press.to,
            data: press.data.clone(),
        },
        "ack",
    )
    .await;
    rig.assert_no_frame();
    assert!(poll!(&mut request).is_pending());
    rig.result(&press, "ack").await;
    let release = take_frame(&mut rig.bus);
    assert_eq!((release.to, release.data.as_str()), (4, "45"));
    assert_ne!(press.id, release.id);
    assert!(poll!(&mut request).is_pending());
    rig.result(&release, "ack").await;
    assert_eq!(request.await, Ok(report(Status::Ack, Status::Ack)));
    rig.assert_no_frame();
    assert_eq!(rig.runtime.snapshot.decisions.len(), decisions);
    assert_eq!(rig.runtime.engine.roles["streamer"].power, role_power);

    rig.runtime.trace.take().unwrap().flush().await;
    let mut correlation = Correlation::default();
    let mut recorded = vec![];
    for (_, entry) in rig.trace_text().lines().filter_map(trace::parse) {
        let now = Instant::now();
        match entry {
            trace::TraceEntry::Sent {
                to,
                data,
                id: Some(id),
                ..
            } => {
                recorded.push((id.clone(), hex::encode_upper(&data)));
                correlation.record_send(Some(id), to, data, now);
            }
            trace::TraceEntry::AetherBus { .. } => {
                let decoded = correlation.apply(&entry, now);
                assert!(
                    decoded.events.is_empty(),
                    "machine responses must not drive replay policy"
                );
                if let Some(super::super::bridge::SendKey::Id(id)) = decoded.result_for {
                    assert_eq!(decoded.press_result, Some(Status::Ack));
                    recorded.push((id, "ack".into()));
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        recorded,
        [
            (press.id.clone(), "4402".into()),
            (press.id, "ack".into()),
            (release.id.clone(), "45".into()),
            (release.id, "ack".into())
        ]
    );
}

#[tokio::test]
async fn key_validation_precedes_runtime_and_offline_precedes_unsupported_and_shadow() {
    let state = AppState::new(configuration(), String::new());
    assert_eq!(
        state.press_key("power", None).await,
        Err(PressError::BadRequest)
    );
    assert_eq!(
        state.press_key("down", None).await,
        Err(PressError::Unavailable)
    );
    let mut config = configuration();
    config.bridge = BridgeConfig::Tasmota {
        topic: "cec-bridge".into(),
        logical_address: 0,
    };
    config.mode = Mode::Shadow;
    let mut rig = Rig::new(config).await;
    rig.runtime.engine.bridge_online = false;
    rig.refuse(None, PressError::Unavailable).await;
    rig.runtime.engine.bridge_online = true;
    rig.refuse(None, PressError::Unsupported).await;
}

#[tokio::test]
async fn shadow_request_and_direct_executor_call_cannot_send() {
    let mut config = configuration();
    config.mode = Mode::Shadow;
    let mut rig = Rig::new(config).await;
    rig.runtime.engine.warming = true;
    rig.refuse(None, PressError::Shadow).await;
    let executor = &rig.runtime.adapters().executor;
    // Bypass even the runtime admission check: the actual send lane refuses both frames.
    for data in [[0x44, 0x02].as_slice(), [0x45].as_slice()] {
        assert!(matches!(
            executor.press_frame(&rig.runtime.engine.config, 4, data),
            Err(PressError::Shadow)
        ));
    }
    rig.assert_no_frame();
}

#[tokio::test]
async fn a_shadow_switch_after_press_cannot_send_the_release() {
    let mut rig = Rig::new(configuration()).await;
    let mut request = Box::pin(rig.request("down", None));
    assert!(poll!(&mut request).is_pending());
    rig.drive_request().await;
    let press = take_frame(&mut rig.bus);
    rig.runtime
        .adapters()
        .executor
        .active
        .store(false, std::sync::atomic::Ordering::Release);
    // Exercise the executor's live safety latch while the engine config is still active.
    rig.result(&press, "ack").await;
    assert_eq!(
        poll!(&mut request),
        std::task::Poll::Ready(Err(PressError::SendFailed(report(
            Status::Ack,
            Status::NotSent
        ))))
    );
    rig.assert_no_frame();
}

#[tokio::test]
async fn warming_resync_unbound_unverified_absent_and_mismatched_sources_refuse() {
    let mut rig = Rig::new(configuration()).await;
    rig.runtime.engine.warming = true;
    rig.refuse(None, PressError::NotReady).await;
    rig.runtime.engine.warming = false;
    let now = Instant::now();
    rig.runtime
        .engine
        .handle(Event::Command(Command::Resync), now, rig.wall);
    rig.refuse(None, PressError::NotReady).await;
    let mut rig = Rig::new(configuration()).await;
    let roles = std::mem::take(&mut rig.runtime.engine.identity.roles);
    rig.refuse(Some("player"), PressError::NotReady).await;
    rig.runtime.engine.identity.roles = roles;
    rig.runtime.engine.bus.entries.get_mut(&4).unwrap().verified = false;
    rig.refuse(Some("player"), PressError::NotReady).await;
    rig.runtime.engine.bus.entries.get_mut(&4).unwrap().verified = true;
    rig.refuse(
        Some("player"),
        PressError::NotActive {
            active_role: "streamer".into(),
        },
    )
    .await;
    rig.runtime.engine.intent.active_role = None;
    rig.refuse(Some("player"), PressError::NoActiveSource).await;
}

#[tokio::test]
async fn nack_or_rejection_does_not_send_release() {
    for (wire, status) in [("nack", Status::Nack), ("rejected", Status::Rejected)] {
        let mut rig = Rig::new(configuration()).await;
        let mut request = Box::pin(rig.request("down", None));
        assert!(poll!(&mut request).is_pending());
        rig.drive_request().await;
        let press = take_frame(&mut rig.bus);
        rig.result(&press, wire).await;
        assert_eq!(
            request.await,
            Err(PressError::SendFailed(report(status, Status::NotSent)))
        );
        rig.assert_no_frame();
    }
}

#[tokio::test]
async fn uncertain_press_results_still_release_and_are_not_reported_as_success() {
    for (wire, status) in [
        ("busy", Status::Busy),
        ("arb_lost", Status::ArbLost),
        ("line_error", Status::LineError),
    ] {
        let mut rig = Rig::new(configuration()).await;
        let mut request = Box::pin(rig.request("down", None));
        assert!(poll!(&mut request).is_pending());
        rig.drive_request().await;
        let press = take_frame(&mut rig.bus);
        rig.result(&press, wire).await;
        let release = take_frame(&mut rig.bus);
        assert_eq!((release.to, release.data.as_str()), (4, "45"));
        rig.result(&release, "ack").await;
        assert_eq!(
            request.await,
            Err(PressError::SendFailed(report(status, Status::Ack)))
        );
        rig.assert_no_frame();
    }
}

#[tokio::test(start_paused = true)]
async fn runtime_times_out_missing_results() {
    let mut rig = Rig::new(configuration()).await;
    let mut request = Box::pin(rig.request("down", None));
    assert!(poll!(&mut request).is_pending());
    rig.drive_request().await;
    assert_eq!(take_frame(&mut rig.bus).data, "4402");
    assert_eq!(
        rig.finish_release_in_loop(request).await,
        Err(PressError::SendFailed(report(Status::Timeout, Status::Ack)))
    );
}

#[tokio::test(start_paused = true)]
async fn queued_press_result_beats_timeout_without_reordering_received_frames_in_replay() {
    // All three branches can be ready on the first poll. Run enough trials to
    // catch a receipt shortcut that randomly beats older channel entries.
    for _ in 0..32 {
        let mut rig = Rig::new(configuration()).await;
        let mut request = Box::pin(rig.request("down", None));
        assert!(poll!(&mut request).is_pending());
        rig.drive_request().await;
        let press = take_frame(&mut rig.bus);
        let received = trace::TraceEntry::AetherBus {
            node: "cec-bridge".into(),
            payload: json!({"ev":"rx","seq":1,"from":4,"to":15,"data":"822100"}),
        };
        for entry in [received, outcome(&press, 2, "ack")] {
            assert!(rig.runtime.tx.try_send(rig.bridge_input(entry)).is_ok());
        }
        rig.seq = 2;
        // Acknowledge before the runtime next polls, then make the timer ready.
        tokio::time::advance(AETHER_SEND_WINDOW + Duration::from_millis(1)).await;
        assert_eq!(
            rig.finish_release_in_loop(request).await,
            Ok(report(Status::Ack, Status::Ack))
        );

        let mut replay = Correlation::default();
        let mut seqs = vec![];
        let mut replayed_rx = false;
        let base = Instant::now();
        let mut epoch = None;
        for (wall, entry) in rig.trace_text().lines().filter_map(trace::parse) {
            let time = base + (wall - *epoch.get_or_insert(wall)).to_std().unwrap();
            match &entry {
                trace::TraceEntry::Sent { to, data, id, .. } => {
                    replay.record_send(id.clone(), *to, data.clone(), time);
                }
                trace::TraceEntry::AetherBus { payload, .. } => {
                    seqs.push(payload["seq"].as_u64().unwrap());
                    let decoded = replay.apply(&entry, time);
                    replayed_rx |= matches!(&decoded.events[..], [Event::Frame(frame)] if frame.from == 4 && frame.data() == "822100");
                }
                _ => {}
            }
        }
        assert_eq!(seqs, [1, 2, 3]);
        assert!(replayed_rx, "replay discarded the Active Source frame");
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_releases_only_if_no_release_has_been_handed_over() {
    for (pressed, prior_releases, connected, shadow) in [
        (Status::Timeout, 0, true, false),
        (Status::Ack, 1, true, false),
        (Status::Ack, 2, true, false), // Shutdown during the second outstanding release.
        (Status::Ack, 1, false, false), // Transport drops after the release went out.
        (Status::Ack, 0, true, false), // Transport recovers before the delayed retry.
        (Status::Timeout, 0, false, false),
        (Status::Timeout, 0, true, true),
    ] {
        let mut rig = Rig::new(configuration()).await;
        let mut request = Box::pin(rig.request("down", None));
        assert!(poll!(&mut request).is_pending());
        rig.drive_request().await;
        let press = take_frame(&mut rig.bus);
        assert_eq!((press.to, press.data.as_str()), (4, "4402"));
        let executor = rig.runtime.adapters().executor.clone();
        if pressed == Status::Ack {
            executor.mqtt.test_set_connected(prior_releases > 0);
            rig.result(&press, "ack").await;
            if prior_releases > 0 {
                let release = take_frame(&mut rig.bus);
                assert_eq!((release.to, release.data.as_str()), (4, "45"));
                if prior_releases == 2 {
                    rig.result(&release, "nack").await;
                    let retry = take_frame(&mut rig.bus);
                    assert_eq!((retry.to, retry.data.as_str()), (4, "45"));
                }
            }
        }
        rig.assert_no_frame();
        executor.mqtt.test_set_connected(connected);
        executor
            .active
            .store(!shadow, std::sync::atomic::Ordering::Release);
        rig.runtime
            .run_loop(&mut rig.rx, std::future::ready(()))
            .await
            .unwrap();

        let sent = prior_releases == 0 && connected && !shadow;
        let released = if sent || prior_releases > 0 {
            Status::Timeout
        } else {
            Status::NotSent
        };
        let shutdown_release = sent.then(|| take_frame(&mut rig.bus));
        if let Some(frame) = &shutdown_release {
            assert_eq!((frame.to, frame.data.as_str()), (4, "45"));
        }
        assert_eq!(
            poll!(&mut request),
            std::task::Poll::Ready(Err(PressError::SendFailed(report(pressed, released))))
        );
        let sent_frames: Vec<_> = rig
            .trace_text()
            .lines()
            .filter_map(trace::parse)
            .filter_map(|(_, entry)| match entry {
                trace::TraceEntry::Sent {
                    id: Some(id), data, ..
                } => Some((id, data)),
                _ => None,
            })
            .collect();
        assert_eq!(sent_frames.len(), 1 + prior_releases + usize::from(sent));
        if let Some(frame) = &shutdown_release {
            assert_eq!(sent_frames.last(), Some(&(frame.id.clone(), vec![0x45])));
        }
        rig.assert_no_frame();
    }
}

#[tokio::test(start_paused = true)]
async fn release_retries_after_one_window_if_transport_was_down() {
    let mut rig = Rig::new(configuration()).await;
    let mut request = Box::pin(rig.request("down", None));
    assert!(poll!(&mut request).is_pending());
    rig.drive_request().await;
    let press = take_frame(&mut rig.bus);
    rig.seq = 1;
    let ack = rig.bridge_input(outcome(&press, rig.seq, "ack"));
    let mqtt = rig.runtime.adapters().executor.mqtt.clone();
    mqtt.test_set_connected(false);
    let at = tokio::time::Instant::now();
    rig.runtime
        .handle_input(ack, Instant::now(), rig.wall)
        .await
        .unwrap();
    rig.assert_no_frame();
    assert!(poll!(&mut request).is_pending());

    // Restore the transport between attempts. The loop must send the release
    // only after the cooldown; it must not wait an extra result window first.
    tokio::time::advance(Duration::from_secs(2)).await;
    mqtt.test_set_connected(true);
    assert_eq!(
        rig.finish_release_in_loop(request).await,
        Ok(report(Status::Ack, Status::Ack))
    );
    let elapsed = at.elapsed();
    assert!(
        (AETHER_SEND_WINDOW..AETHER_SEND_WINDOW + Duration::from_millis(2)).contains(&elapsed),
        "retry was sent at {elapsed:?}"
    );
}

#[tokio::test]
async fn release_failure_retries_once_and_reports_the_last_status() {
    for (wire, status) in [("ack", Status::Ack), ("line_error", Status::LineError)] {
        let mut rig = Rig::new(configuration()).await;
        let mut request = Box::pin(rig.request("down", None));
        assert!(poll!(&mut request).is_pending());
        rig.drive_request().await;
        let press = take_frame(&mut rig.bus);
        rig.result(&press, "ack").await;
        let release = take_frame(&mut rig.bus);
        rig.result(&release, "nack").await;
        let retry = take_frame(&mut rig.bus);
        assert_eq!((retry.to, retry.data.as_str()), (4, "45"));
        assert_ne!(retry.id, release.id);
        rig.result(&retry, wire).await;
        let result = report(Status::Ack, status);
        let expected = if status == Status::Ack {
            Ok(result)
        } else {
            Err(PressError::SendFailed(result))
        };
        assert_eq!(request.await, expected);
        rig.assert_no_frame();
    }
}

#[tokio::test]
async fn concurrent_request_is_refused_without_waiting_and_target_is_pinned_through_takeover() {
    let mut rig = Rig::new(configuration()).await;
    let mut first = Box::pin(rig.request("down", None));
    assert!(poll!(&mut first).is_pending());
    rig.drive_request().await;
    let press = take_frame(&mut rig.bus);
    rig.refuse(
        Some("player"),
        PressError::NotActive {
            active_role: "streamer".into(),
        },
    )
    .await;
    rig.refuse(None, PressError::Busy).await;
    assert!(poll!(&mut first).is_pending());
    let now = Instant::now();
    for (to, data) in [(15, "84300004"), (0, "474B6F6469"), (15, "823000")] {
        rig.runtime.engine.handle(
            Event::Frame(Frame::from_hex(8, to, data).unwrap()),
            now,
            rig.wall,
        );
    }
    assert_eq!(
        rig.runtime.engine.intent.active_role.as_deref(),
        Some("player")
    );
    assert_eq!(rig.runtime.engine.identity.roles.get("player"), Some(&8));
    rig.result(&press, "ack").await;
    let release = take_frame(&mut rig.bus);
    assert_eq!((release.to, release.data.as_str()), (press.to, "45"));
    rig.result(&release, "ack").await;
    assert_eq!(first.await, Ok(report(Status::Ack, Status::Ack)));
    rig.assert_no_frame();
}

#[tokio::test]
async fn dropping_request_after_press_does_not_cancel_release() {
    let mut rig = Rig::new(configuration()).await;
    let mut request = Box::pin(rig.request("down", None));
    assert!(poll!(&mut request).is_pending());
    rig.drive_request().await;
    let press = take_frame(&mut rig.bus);
    drop(request);
    rig.result(&press, "ack").await;
    let release = take_frame(&mut rig.bus);
    assert_eq!((release.to, release.data.as_str()), (press.to, "45"));
    rig.result(&release, "ack").await;
    rig.assert_no_frame();
    let mut next = Box::pin(rig.request("down", None));
    assert!(poll!(&mut next).is_pending());
    rig.drive_request().await;
    assert_eq!(take_frame(&mut rig.bus).data, "4402");
}
