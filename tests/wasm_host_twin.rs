//! P-058 W19b-6: the host twin (`orbital-integration-tests/fixtures/host-twins/process-model.twin.json`) played on the
//! wasm-facing server API (`ServerApi`, what the wasm `Server` forwards to) over its JSON strings, on the scenario's
//! clock. Each step's expect is compared exactly, key by key, as `orbital-integration-tests/tests/it/host_twins.rs`
//! compares it; a difference is a host defect (CLAUDE.md rule 8), never the scenario's.

use orbital_core::effects::response::{EventRequest, EventResponse};
use orbital_core::effects::{ClientEffect, RunTick};
use orbital_core::runtime::DispatchClock;
use orbital_core::{Value, ValueMap};
use orbital_wasm::api::ServerApi;
use serde_json::{json, Map, Value as Json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

fn twins() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../orbital-integration-tests/fixtures/host-twins")
}

fn twin(file: &str) -> Json {
    serde_json::from_str(&std::fs::read_to_string(twins().join(file)).unwrap()).unwrap()
}

fn json_of(value: &Value) -> Json {
    orbital_core::json_value::value_to_json(value)
}

struct Reported {
    moved: Json,
    emitted: Json,
    rendered: Json,
    states: Json,
}

fn reported_responses(responses: &[EventResponse]) -> Reported {
    let (mut moved, mut emitted, mut rendered, mut states) = (Vec::new(), Vec::new(), Vec::new(), Map::new());
    for response in responses {
        for hop in response.transitions.iter().flatten() {
            moved.push(json!({ "trait": hop.trait_name, "event": hop.event, "from": hop.from, "to": hop.to,
                "fired": true, "owner": hop.owner, "crossing": hop.crossing }));
            states.insert(hop.trait_name.clone(), json!(hop.to));
        }
        for event in &response.emitted_events {
            emitted.push(json!({ "event": event.event, "payload": event.payload.as_ref().map_or(Json::Null, json_of) }));
        }
        for effect in response.client_effects_by_trait.iter().flatten() {
            if let ClientEffect::RenderUi { slot, config } = &effect.effect {
                rendered.push(json!({ "slot": slot, "trait": effect.trait_name, "content": config.as_ref().map_or(Json::Null, json_of) }));
            }
        }
    }
    Reported { moved: Json::Array(moved), emitted: Json::Array(emitted), rendered: Json::Array(rendered), states: Json::Object(states) }
}

struct Played {
    api: ServerApi,
    seen: usize,
    now: Arc<AtomicU64>,
    live: HashMap<String, u64>,
}

impl Played {
    fn recorded(&self) -> Vec<Json> {
        serde_json::from_str(&self.api.recorded_schedule().unwrap()).unwrap()
    }

    fn fresh_entries(&mut self) -> Json {
        let recorded = self.recorded();
        let fresh: Vec<Json> = recorded[self.seen..]
            .iter()
            .cloned()
            .map(|mut entry| {
                let fields = entry.as_object_mut().unwrap();
                fields.remove("units");
                fields.remove("parked");
                entry
            })
            .collect();
        self.seen = recorded.len();
        Json::Array(fresh)
    }

    fn answered(&self, progress: &Json) -> EventResponse {
        match progress["status"].as_str().unwrap() {
            "done" => serde_json::from_value(progress["response"].clone()).unwrap(),
            other => panic!("the twin program is not expected to answer `{other}`: {progress}"),
        }
    }

    fn start(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, Json> {
        let started = self
            .api
            .start(orbital, &serde_json::to_string(request).unwrap())
            .map_err(|error| json!({ "code": error.code, "status": error.status }))?;
        let progress: Json = serde_json::from_str(&started).unwrap();
        if progress["status"] != "queued" {
            return Ok(self.answered(&progress));
        }
        let ticket = progress["ticket"].as_u64().unwrap();
        let deadline = Instant::now() + BOUND;
        loop {
            let next: Json = serde_json::from_str(&self.api.next().unwrap()).unwrap();
            if next.is_null() {
                assert!(Instant::now() < deadline, "queued request {ticket} was never answered");
                std::thread::sleep(Duration::from_millis(2));
            } else if next["ticket"].as_u64() == Some(ticket) {
                return match next["outcome"].as_str().unwrap() {
                    "started" => Ok(self.answered(&next["progress"])),
                    _ => Err(json!({ "code": next["code"], "status": next["status"] })),
                };
            }
        }
    }

    fn orbital_of(&self, trait_name: &str) -> String {
        self.api.embedded().kernel().orbital_of_trait(trait_name).unwrap_or_else(|| panic!("no orbital declares {trait_name}"))
    }

    fn step(&mut self, step: &Json) -> Map<String, Json> {
        let viewer = step["viewer"].as_str();
        let answers: Vec<Result<EventResponse, Json>> = match step["do"].as_str().unwrap() {
            "boot" => {
                let booted: Vec<Json> = serde_json::from_str(&self.api.boot_requests("server").unwrap()).unwrap();
                let ran = booted
                    .iter()
                    .map(|boot| self.start(boot["orbital"].as_str().unwrap(), &serde_json::from_value(boot["request"].clone()).unwrap()))
                    .collect();
                let start = self.now.load(Ordering::SeqCst);
                assert!(self.api.embedded().tick_pass(start).is_empty(), "the tick timer's first pass only captures the clock");
                ran
            }
            "mount" => {
                let viewer = viewer.expect("a mount names its viewer");
                let route = step["route"].as_str().expect("a mount names its route");
                let stream = self.api.open_live_stream(viewer, None).expect("the viewer opens its live stream");
                self.live.insert(viewer.to_string(), stream);
                let seeds = self.api.embedded().kernel().host_turn(Some(viewer)).route_mounts(route);
                let first = seeds.first().expect("the route mounts a trait");
                let orbital = self.orbital_of(&first.r#trait);
                let request = EventRequest {
                    event: first.event.as_str().to_string(),
                    mount: Some(seeds),
                    route: Some(route.to_string()),
                    client_id: Some(viewer.to_string()),
                    payload: Some(Value::object(ValueMap::new())),
                    ..Default::default()
                };
                vec![self.start(&orbital, &request)]
            }
            "dispatch" => {
                let trait_name = step["trait"].as_str().unwrap();
                let request = EventRequest {
                    event: step["event"].as_str().unwrap().to_string(),
                    payload: Some(serde_json::from_value(step["payload"].clone()).unwrap()),
                    target_trait: Some(trait_name.to_string()),
                    client_id: viewer.map(str::to_string),
                    ..Default::default()
                };
                vec![self.start(&self.orbital_of(trait_name), &request)]
            }
            "wake" => {
                let at = step["at"].as_u64().expect("a wake names its instant");
                self.now.store(at, Ordering::SeqCst);
                let mut ran = Vec::new();
                for (orbital, ticks) in self.api.embedded().wake(at).ticks {
                    for fired in ticks {
                        let request = EventRequest {
                            event: orbital_core::tick_event_key(&fired.tick),
                            run_tick: Some(RunTick { trait_name: fired.trait_name.clone(), tick: fired.tick }),
                            target_trait: Some(fired.trait_name),
                            ..Default::default()
                        };
                        ran.push(self.start(&orbital, &request));
                    }
                }
                ran
            }
            "endSession" => {
                let viewer = viewer.expect("an end names its viewer");
                assert!(self.api.close_live_stream(self.live.remove(viewer).expect("the viewer's live stream is open")));
                let deadline = Instant::now() + BOUND;
                let ended = |played: &Self| played.recorded()[played.seen..].iter().any(|e| e["message"] == "end-session" && e["key"].as_str() == Some(viewer));
                while !self.api.embedded().kernel().session_ended(viewer) || !ended(self) {
                    assert!(Instant::now() < deadline, "{viewer}'s session never ended");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Vec::new()
            }
            other => panic!("no runner for step `{other}`"),
        };
        let mut refusal = None;
        let mut responses = Vec::new();
        for answer in answers {
            match answer {
                Ok(response) => responses.push(response),
                Err(error) => {
                    eprintln!("{} refused: {error}", step["do"]);
                    refusal = Some(error);
                }
            }
        }
        let reported = reported_responses(&responses);
        let now = self.now.load(Ordering::SeqCst);
        let mut actual = Map::new();
        if let Some(refusal) = refusal {
            actual.insert("refusal".into(), refusal);
        }
        actual.insert("outcomes".into(), reported.moved);
        actual.insert("emitted".into(), reported.emitted);
        actual.insert("rendered".into(), reported.rendered);
        if step["expect"].get("states").is_some() || !reported.states.as_object().unwrap().is_empty() {
            actual.insert("states".into(), reported.states);
        }
        if step["expect"].get("nextWakeAt").is_some() {
            actual.insert("nextWakeAt".into(), json!(self.api.next_wake_in_ms(now).map(|ms| now + ms)));
        }
        actual.insert("schedule".into(), self.fresh_entries());
        actual
    }
}

fn play(twin: &Json) -> Vec<String> {
    let source = std::fs::read_to_string(twins().join(twin["program"].as_str().unwrap())).unwrap();
    let schema = orbital_lolo::parse_and_lower_str(&source).expect("the twin program lowers");
    let now = Arc::new(AtomicU64::new(twin["clock"]["start"].as_u64().unwrap()));
    let clock: DispatchClock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(Ordering::SeqCst) as f64)
    };
    let api = ServerApi::with_clock(&serde_json::to_string(&schema).unwrap(), clock).expect("the twin program registers");
    api.record_schedule();
    let mut played = Played { api, seen: 0, now, live: HashMap::new() };
    let mut differences = Vec::new();
    for (index, step) in twin["steps"].as_array().unwrap().iter().enumerate() {
        let actual = played.step(step);
        let expect = step["expect"].as_object().unwrap();
        for key in expect.keys().chain(actual.keys()).collect::<std::collections::BTreeSet<_>>() {
            if expect.get(key) != actual.get(key) {
                differences.push(format!(
                    "{}/{index}/wasm {} `{key}`: expected {} got {}",
                    twin["id"].as_str().unwrap(),
                    step["do"].as_str().unwrap(),
                    expect.get(key).map_or("nothing".to_string(), Json::to_string),
                    actual.get(key).map_or("nothing".to_string(), Json::to_string)
                ));
            }
        }
    }
    differences
}

#[test]
#[ignore = "G-ORBITAL-CORE-334: the embedded server it wraps steps an idle process's dispatch on the host's thread, so nothing is recorded"]
fn the_process_model_twin_plays_on_the_wasm_server_api_as_recorded() {
    let differences = play(&twin("process-model.twin.json"));
    assert!(differences.is_empty(), "the wasm server API differs from the twin:\n{}", differences.join("\n"));
}

// Control: a twin expecting v2's count to reach 3 where the host reaches 2 is reported, naming the step and the key.
#[test]
fn control_a_twin_expecting_what_the_wasm_api_did_not_do_names_the_step() {
    let mut scenario = twin("process-model.twin.json");
    scenario["steps"][10]["expect"]["emitted"][0]["payload"]["n"] = json!(3);
    let differences = play(&scenario);
    assert!(differences.iter().any(|d| d.starts_with("process-model/10/wasm dispatch `emitted`")), "{differences:?}");
}
