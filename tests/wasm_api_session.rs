//! The wasm-facing API (`KernelApi`, what `Kernel` forwards to) replays the embed scripted sessions
//! and must produce the C-ABI goldens recorded in orbital-core.
#![allow(clippy::disallowed_methods)] // these tests write the host's inputs, not the kernel's answers

use orbital_wasm::api::{
    contract_query_without_program, evaluate_guards, evaluate_many,
    evaluate_traced, map_listen_payload, row_action_payload, row_action_route, row_actions_shown, trace_effects, KernelApi,
    ServerApi,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[global_allocator]
static ALLOC: orbital_core::alloc_meter::CountingAlloc<std::alloc::System> = orbital_core::alloc_meter::CountingAlloc::thread_only(std::alloc::System);

fn p_086_allocs() -> usize {
    orbital_core::alloc_meter::set_metering(true);
    orbital_core::alloc_meter::thread_counts().allocs
}

fn embed_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../orbital-core/tests/fixtures/embed")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn reported(result: Result<String, String>) -> Value {
    match result {
        Ok(text) => parsed(&text),
        Err(e) => json!({ "error": e }),
    }
}

fn step(kernel: &KernelApi, step: &Value) -> Value {
    let s = |key: &str| step[key].as_str().unwrap();
    let entity = step.get("entityId").and_then(Value::as_str);
    let text = |key: &str| step[key].to_string();
    match step["op"].as_str().unwrap() {
        "dispatch" => {
            let payload = step.get("payload").map(Value::to_string);
            reported(kernel.dispatch(s("trait"), entity, s("event"), payload.as_deref()))
        }
        "apply" => reported(kernel.apply_server_response(
            &text("response"),
            Some(&text("alreadyDelivered")),
        )),
        "frame" => match kernel.frame(step["nowMs"].as_u64().unwrap()) {
            Ok(None) => Value::Null,
            other => reported(other.map(|o| o.unwrap())),
        },
        "tickCount" => json!(kernel.tick_count()),
        "getState" => json!(kernel.get_state(s("trait"), entity)),
        "snapshot" => reported(kernel.snapshot()),
        "setThemeMode" => {
            let _ = kernel.set_theme_mode(s("mode"));
            Value::Null
        }
        "seed" => {
            let _ = kernel.seed(s("entityType"), &text("rows"));
            Value::Null
        }
        "remount" => {
            let _ = kernel.remount(&text("traits"));
            Value::Null
        }
        "mount" => {
            let _ = kernel.mount(&text("traits"));
            Value::Null
        }
        "lastError" => json!(kernel.last_error()),
        other => panic!("unknown op {other}"),
    }
}

fn run_script(script: &Value) -> Vec<Value> {
    let schema = std::fs::read_to_string(
        embed_dir()
            .join("resolved")
            .join(format!("{}.json", script["schema"].as_str().unwrap())),
    )
    .unwrap();
    let kernel = KernelApi::new(&schema, script["clientId"].as_str().unwrap()).unwrap();
    let mut held = std::collections::BTreeMap::new();
    script["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let answer = resolve_held(step(&kernel, s), &mut held);
            for id in parsed(&kernel.held_released()).as_array().unwrap() {
                held.remove(&id.as_u64().unwrap());
            }
            answer
        })
        .collect()
}

/// The answer as the host reads it: each held leaf replaced by the value it names (EXEC-DIST-16).
fn resolve_held(v: Value, held: &mut std::collections::BTreeMap<u64, Value>) -> Value {
    match v {
        Value::Object(m) if m.contains_key("$held") => {
            let id = m["$held"].as_u64().expect("held id");
            match m.get("value") {
                Some(inner) => {
                    let full = resolve_held(inner.clone(), held);
                    held.insert(id, full.clone());
                    full
                }
                None => held.get(&id).cloned().expect("a held id the host was handed and not released"),
            }
        }
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, resolve_held(v, held))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().map(|v| resolve_held(v, held)).collect()),
        other => other,
    }
}

#[test]
fn every_script_matches_the_c_abi_golden() {
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(embed_dir().join("scripts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    scripts.sort();
    assert_eq!(scripts.len(), 5);
    let update = std::env::var("ORB_UPDATE_EMBED_GOLDEN").is_ok();
    for path in scripts {
        let script = read_json(&path);
        let golden = embed_dir().join("golden").join(path.file_name().unwrap());
        let outputs = run_script(&script);
        if update {
            std::fs::write(&golden, serde_json::to_string_pretty(&outputs).unwrap() + "\n").unwrap();
        }
        let expected = read_json(&golden);
        let expected = expected.as_array().unwrap();
        assert_eq!(outputs.len(), expected.len(), "{}", path.display());
        for (i, (got, want)) in outputs.iter().zip(expected).enumerate() {
            assert_eq!(
                got,
                want,
                "{} step {i} {}",
                path.display(),
                script["steps"][i]
            );
        }
    }
}

#[test]
fn control_a_changed_step_breaks_the_golden() {
    let mut script = read_json(&embed_dir().join("scripts/basic-entity.json"));
    let golden = read_json(&embed_dir().join("golden/basic-entity.json"));
    script["steps"][5]["event"] = json!("INIT");
    assert_ne!(Value::Array(run_script(&script)), golden);
}

#[test]
fn an_empty_schema_is_refused() {
    let err = KernelApi::new(r#"{"name":"Empty","orbitals":[]}"#, "c").err();
    assert!(matches!(
        err,
        Some(orbital_wasm::api::ApiError::Entry(
            orbital_core::runtime::kernel::EntryError::NoOrbitals
        ))
    ));
}

#[test]
fn skinning_bridge_projects_rig_and_affine_json_without_host_math() {
    use orbital_wasm::api::{
        skin_apply_affine, skin_compose_affine, skin_invert_affine, skin_triangle_affine,
        skin_vertex_bounds, skin_vertices, skin_world_matrices,
    };

    let bones = json!([
        {"name":"root","parent":null,"pivot":[0,0],"tip":[1,0]},
        {"name":"child","parent":"root","pivot":[1,0],"tip":[2,0]}
    ]);
    let bind = skin_world_matrices(&bones.to_string(), "{}").unwrap();
    let posed = skin_world_matrices(&bones.to_string(), r#"{"root":90}"#).unwrap();
    let mesh = json!({"vertices":[{"x":2,"y":0,"u":0,"v":0,
        "weights":[{"bone":1,"w":1}]}],"triangles":[]});
    let points = parsed(&skin_vertices(&mesh.to_string(), &bind, &posed).unwrap());
    assert!((points[0][0].as_f64().unwrap()).abs() < 1e-12);
    assert!((points[0][1].as_f64().unwrap() - 2.0).abs() < 1e-12);

    let world = parsed(&posed);
    let child = world[1].to_string();
    let inverse = skin_invert_affine(&child, 1).unwrap();
    let identity = skin_compose_affine(&child, &inverse).unwrap();
    let point = parsed(&skin_apply_affine(&identity, 7.0, -3.0).unwrap());
    assert!((point[0].as_f64().unwrap() - 7.0).abs() < 1e-12);
    assert!((point[1].as_f64().unwrap() + 3.0).abs() < 1e-12);

    let triangle =
        parsed(&skin_triangle_affine("[[0,0],[1,0],[0,1]]", "[[2,3],[4,3],[2,5]]").unwrap());
    assert_eq!(triangle, json!([2.0, 0.0, 0.0, 2.0, 2.0, 3.0]));
    let bounds = parsed(&skin_vertex_bounds("[[1,2],[-3,4],[0,-1]]").unwrap());
    assert_eq!(
        bounds,
        json!({"minX":-3.0,"minY":-1.0,"maxX":1.0,"maxY":4.0})
    );

    let orphan = json!([{"name":"arm","parent":"ghost","pivot":[0,0],"tip":[1,0]}]);
    let err = skin_world_matrices(&orphan.to_string(), "{}").unwrap_err();
    assert!(err.contains("unknown parent `ghost`"), "{err}");
    let err = skin_invert_affine("[0,0,0,0,0,0]", 3).unwrap_err();
    assert!(err.contains("bone 3"), "{err}");
}

#[test]
fn a_host_with_no_program_asks_the_kernel_for_the_empty_answers() {
    let ask = |q: &str| contract_query_without_program(q);
    assert!(pj(&ask(
        r#"{"kind":"findExternalInput","orbital":"Cal","trait":"Push","event":"ADD"}"#
    )
    .unwrap())
    .is_null());
    assert_eq!(pj(&ask(r#"{"kind":"externalInputs"}"#).unwrap()), json!([]));
    assert_eq!(
        pj(&ask(r#"{"kind":"findInbound","name":"hook"}"#).unwrap())["answer"]["status"],
        404
    );
    assert!(
        ask("{not json").is_err(),
        "control: a malformed query is a typed refusal"
    );
}

#[test]
fn a_failed_call_is_the_error_and_the_last_error() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let kernel = KernelApi::new(&schema, "c").unwrap();
    let err = kernel
        .dispatch("NoSuchTrait", None, "INIT", None)
        .unwrap_err();
    assert_eq!(kernel.last_error(), err);
    assert!(kernel.seed("Task", "{not json").is_err());
}

#[test]
fn the_declared_contract_is_asked_of_the_kernel_not_read_off_the_program() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let server = ServerApi::new(&schema).unwrap();
    {
        let ask = |q: &str| server.contract_query(q);
        assert_eq!(pj(&ask(r#"{"kind":"externalInputs"}"#).unwrap()), json!([]));
        let owner = pj(&ask(r#"{"kind":"entityOwner","entity":"NoSuchEntity"}"#).unwrap());
        assert!(
            owner.is_null(),
            "control: an entity no orbital declares has no owner"
        );
        assert!(
            ask(r#"{"kind":"noSuchQuery"}"#).is_err(),
            "control: an unknown query is a typed refusal"
        );
        assert!(ask("{not json").is_err());
    }
}

fn norm(value: Value) -> Value {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 9.0e15 => json!(f as i64),
            _ => Value::Number(n),
        },
        Value::Array(items) => Value::Array(items.into_iter().map(norm).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, norm(v))).collect()),
        other => other,
    }
}

fn pj(text: &str) -> Value {
    norm(parsed(text))
}

fn evaluated(context: &Value, expressions: &Value) -> Vec<Value> {
    pj(&evaluate_many(&context.to_string(), &expressions.to_string()).unwrap())
        .as_array()
        .unwrap()
        .clone()
}

fn value_of(outcome: &Value) -> &Value {
    assert_eq!(outcome["kind"], "value", "{outcome}");
    &outcome["value"]
}

#[test]
fn one_crossing_evaluates_every_binding_of_a_render_against_one_context() {
    let context = json!({
        "entity": { "qty": 3, "name": "ada", "tags": ["a", "b"] },
        "payload": { "step": 2 },
        "config": { "limit": 5 },
        "user": { "id": "u1", "role": "admin" },
        "state": "open",
        "now": 1000,
        "locale": "ar"
    });
    let out = evaluated(
        &context,
        &json!([
            ["+", "@entity.qty", "@payload.step"],
            ["=", "@user.role", "admin"],
            "@state",
            "@locale",
            ["time/add", "@now", 1, "ms"],
            ["str/upper", "@entity.name"],
            ["array/len", "@entity.tags"],
            ["<", "@entity.qty", "@config.limit"]
        ]),
    );
    let values: Vec<&Value> = out.iter().map(value_of).collect();
    assert_eq!(
        values,
        vec![
            &json!(5),
            &json!(true),
            &json!("open"),
            &json!("ar"),
            &json!("1970-01-01T00:00:01.001Z"),
            &json!("ADA"),
            &json!(2),
            &json!(true)
        ]
    );
}

#[test]
fn control_a_failing_expression_is_its_own_outcome_and_an_unbound_root_reads_null() {
    let context = json!({ "entity": { "qty": 3 } });
    let out = evaluated(
        &context,
        &json!([["+", 1, 2], ["/", 1, 0], "@user.id", ["+", 2, 2]]),
    );
    assert_eq!(
        value_of(&out[1]),
        &Value::Null,
        "division by zero answers null (P-010 ruling 2026-10-25), not an error"
    );
    let out = evaluated(
        &context,
        &json!([["+", 1, 2], ["/", 1], "@user.id", ["+", 2, 2]]),
    );
    assert_eq!(value_of(&out[0]), &json!(3));
    assert_eq!(out[1]["kind"], "error");
    assert!(out[1]["message"].as_str().unwrap().len() > 0);
    assert_eq!(value_of(&out[2]), &Value::Null);
    assert_eq!(value_of(&out[3]), &json!(4));
}

#[test]
fn a_malformed_context_or_expression_list_is_a_typed_error_not_an_outcome() {
    assert!(evaluate_many("{not json", "[]").is_err());
    assert!(evaluate_many("{}", "{\"not\":\"a list\"}").is_err());
    assert!(evaluate_many("{\"now\":\"soon\"}", "[]").is_err());
}

#[test]
fn guards_are_decided_in_one_crossing_as_booleans_and_a_failing_guard_is_its_own_error() {
    let context = json!({ "entity": { "qty": 3, "tags": [], "name": "", "ok": true } }).to_string();
    let guards = json!([
        [">", "@entity.qty", 1],
        [">", "@entity.qty", 9],
        ["/", 1],
        "@entity.tags",
        "@entity.name",
        "@entity.qty",
        "@entity.ok"
    ]);
    let verdicts = pj(&evaluate_guards(&context, &guards.to_string()).unwrap());
    assert_eq!(verdicts[0], json!({ "kind": "value", "value": true }));
    assert_eq!(verdicts[1], json!({ "kind": "value", "value": false }));
    assert_eq!(verdicts[2]["kind"], "error");
    for not_boolean in [3, 4, 5] {
        assert_eq!(
            verdicts[not_boolean]["kind"], "error",
            "a guard is a boolean, never truthiness: {}",
            verdicts[not_boolean]
        );
    }
    assert_eq!(
        verdicts[6],
        json!({ "kind": "value", "value": true }),
        "control: a boolean guard"
    );
}

fn traced(context: Value, expression: Value) -> Value {
    pj(&evaluate_traced(&context.to_string(), &expression.to_string()).unwrap())
}

fn steps(trace: &Value, kind: &str) -> Vec<Value> {
    trace["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == kind)
        .map(|s| s["path"].clone())
        .collect()
}

fn exit_value(trace: &Value, path: Value) -> Value {
    trace["trace"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "exit" && s["path"] == path)
        .map(|s| s["value"].clone())
        .unwrap()
}

#[test]
fn a_traced_evaluation_records_each_node_by_path_and_returns_the_untraced_value() {
    let expression = json!(["+", 1, ["*", 2, 3]]);
    let trace = traced(json!({}), expression.clone());
    assert_eq!(trace["outcome"], json!({ "kind": "value", "value": 7 }));
    let plain = evaluated(&json!({}), &json!([expression]));
    assert_eq!(value_of(&plain[0]), &json!(7));
    assert_eq!(exit_value(&trace, json!([])), json!(7));
    assert_eq!(exit_value(&trace, json!([2])), json!(6));
    assert_eq!(exit_value(&trace, json!([2, 1])), json!(2));
    assert_eq!(trace["trace"][0], json!({ "kind": "enter", "path": [] }));
    assert_eq!(
        trace["trace"].as_array().unwrap().last().unwrap(),
        &json!({ "kind": "exit", "path": [], "value": 7 })
    );
    assert_eq!(
        steps(&trace, "enter"),
        vec![
            json!([]),
            json!([1]),
            json!([2]),
            json!([2, 1]),
            json!([2, 2])
        ]
    );
}

#[test]
fn a_traced_binding_is_its_resolved_value() {
    let trace = traced(
        json!({ "entity": { "qty": 3 } }),
        json!([">", "@entity.qty", 0]),
    );
    assert_eq!(exit_value(&trace, json!([1])), json!(3));
}

#[test]
fn a_short_circuited_argument_is_skipped_and_control_a_fully_run_call_skips_nothing() {
    let context = json!({ "entity": { "qty": 0 } });
    assert_eq!(
        steps(
            &traced(
                context.clone(),
                json!(["and", [">", "@entity.qty", 0], ["=", 1, 1]])
            ),
            "skip"
        ),
        vec![json!([2])]
    );
    assert_eq!(
        steps(
            &traced(context.clone(), json!(["or", ["=", 1, 1], ["=", 2, 2]])),
            "skip"
        ),
        vec![json!([2])]
    );
    assert_eq!(
        steps(
            &traced(
                context.clone(),
                json!(["if", [">", "@entity.qty", 5], "big", "small"])
            ),
            "skip"
        ),
        vec![json!([2])]
    );
    assert_eq!(
        steps(
            &traced(context, json!(["and", ["=", 1, 1], ["=", 2, 2]])),
            "skip"
        ),
        Vec::<Value>::new()
    );
}

#[test]
fn a_lambda_body_is_traced_under_its_own_path_once_per_item() {
    let trace = traced(
        json!({}),
        json!(["array/map", ["list", 1, 2, 3], ["fn", "x", ["*", "@x", 2]]]),
    );
    let body_exits: Vec<Value> = trace["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "exit" && s["path"] == json!([2, 2]))
        .map(|s| s["value"].clone())
        .collect();
    assert_eq!(body_exits, vec![json!(2), json!(4), json!(6)]);
    assert_eq!(
        steps(&trace, "iter")
            .iter()
            .filter(|p| **p == json!([2, 2]))
            .count(),
        2
    );
}

#[test]
fn equal_literal_arguments_trace_as_separate_nodes() {
    let trace = traced(json!({}), json!(["+", 1, 1]));
    assert_eq!(
        steps(&trace, "enter"),
        vec![json!([]), json!([1]), json!([2])]
    );
}

#[test]
fn a_failing_trace_keeps_the_steps_up_to_the_failure_and_control_a_success_has_no_error() {
    let failed = traced(json!({}), json!(["+", 1, ["/", 1]]));
    assert_eq!(failed["outcome"]["kind"], "error");
    let failed_exits: Vec<Value> = failed["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "exit" && s.get("error").is_some())
        .map(|s| s["path"].clone())
        .collect();
    assert_eq!(failed_exits, vec![json!([2]), json!([])]);
    assert!(failed["trace"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "exit" && s["path"] == json!([1])));
    assert!(traced(json!({}), json!(["+", 1, 2]))["trace"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s.get("error").is_none()));
}

#[test]
fn tracing_one_expression_leaves_the_next_evaluation_untraced() {
    let _ = traced(json!({}), json!(["+", 1, 2]));
    let plain = evaluated(&json!({}), &json!([["+", 1, 2]]));
    assert_eq!(value_of(&plain[0]), &json!(3));
}

#[test]
fn a_listen_mapping_rewrites_the_payload_and_control_no_mapping_passes_it_through() {
    let payload = json!({ "id": "r1", "count": 4, "extra": true });
    let mapped = map_listen_payload(
        &json!({ "rowId": "@payload.id", "double": ["*", "@payload.count", 2], "label": "fixed", "broken": ["/", 1], "nulled": ["/", 1, 0] }).to_string(),
        &payload.to_string(),
    )
    .unwrap();
    assert_eq!(
        pj(&mapped),
        json!({ "rowId": "r1", "double": 8, "label": "fixed", "nulled": null })
    );
    assert_eq!(
        pj(&map_listen_payload("", &payload.to_string()).unwrap()),
        payload
    );
}

#[test]
fn a_string_operator_refuses_an_absent_value_and_control_a_present_string_null_stays() {
    let context = json!({ "payload": { "present": "null", "n": 3 } });
    let out = evaluated(
        &context,
        &json!([
            ["str/concat", "a", "@payload.missing", "b"],
            ["str/upper", "@payload.missing"],
            ["str/len", "@payload.missing"],
            ["str/trim", "@payload.missing"],
            ["str/concat", "a", "@payload.present"],
            ["str/upper", "@payload.present"],
            ["str/concat", "n=", "@payload.n"],
            ["str/upper", ["default", "@payload.missing", ""]]
        ]),
    );
    for absent in &out[..4] {
        assert_eq!(
            absent["kind"], "error",
            "an absent value is not a string (EXEC-EVAL-2): {absent}"
        );
    }
    let values: Vec<&Value> = out[4..].iter().map(value_of).collect();
    assert_eq!(
        values,
        vec![&json!("anull"), &json!("NULL"), &json!("n=3"), &json!("")],
        "controls: present values, and `default` says what absence means"
    );
}

#[test]
fn trace_effects_runs_a_list_against_a_row_through_the_wasm_api() {
    let context = json!({ "entity": { "n": 1 }, "state": "idle" });
    let effects = json!([["set", "@entity.n", ["+", "@entity.n", 4]], ["emit", "DONE", { "n": "@entity.n" }]]);
    let out = pj(&trace_effects(&context.to_string(), &effects.to_string()).unwrap());
    assert_eq!(out["entity"]["n"].as_f64(), Some(5.0));
    assert_eq!(out["emitted"][0]["event"], "DONE");
    assert_eq!(out["emitted"][0]["payload"]["n"].as_f64(), Some(5.0));
    assert_eq!(out["effects"][0]["status"], "executed");
    assert!(
        trace_effects("{}", "not json")
            .unwrap_err()
            .contains("parse effects"),
        "a malformed list is an error"
    );
}

fn greeting_schema() -> String {
    json!({
        "name": "site",
        "typeContractVersion": 1,
        "locales": ["en", "ar"],
        "messages": { "en": { "site:hero.title": "Hello" }, "ar": { "site:hero.title": "مرحبا" } },
        "orbitals": [{
            "name": "Home",
            "entity": { "name": "HomeView", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "HomePage", "linkedEntity": "HomeView", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "typography", "content": ["i18n/t", "site:hero.title"] }]] }]
                }
            }]
        }]
    })
    .to_string()
}

#[test]
fn the_client_kernel_paints_the_programs_messages_in_the_viewer_locale() {
    let kernel = KernelApi::new(&greeting_schema(), "c1").unwrap();
    kernel.set_viewer_locale(Some("ar".into())).unwrap();
    let wire = parsed(&kernel.dispatch("HomePage", None, "INIT", None).unwrap());
    assert!(
        wire["response"]["clientEffectsByTrait"]
            .to_string()
            .contains("مرحبا"),
        "{wire:#}"
    );
}

fn sign_out_schema(sites: Value, effects: Value) -> String {
    json!({
        "name": "site",
        "typeContractVersion": 1,
        "_metadata": { "operatorSites": sites },
        "orbitals": [{
            "name": "Home",
            "entity": { "name": "HomeView", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Chrome", "linkedEntity": "HomeView", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_OUT",
                        "effects": effects }]
                }
            }]
        }]
    })
    .to_string()
}

#[test]
fn the_client_kernel_hands_a_client_site_host_port_effect_back_as_a_host_ask() {
    let kernel = KernelApi::new(
        &sign_out_schema(
            json!({ "auth/sign-out": "client", "audio/play-sound": "client" }),
            json!([["audio/play-sound", "bye"], ["auth/sign-out"]]),
        ),
        "c1",
    )
    .unwrap();
    let wire = parsed(&kernel.dispatch("Chrome", None, "SIGN_OUT", None).unwrap());
    let effects: Vec<&Value> = wire["response"]["clientEffectsByTrait"]
        .as_array()
        .expect("client effects")
        .iter()
        .map(|e| &e["effect"])
        .collect();
    assert_eq!(
        effects,
        vec![
            &json!(["host-ask", "audio/play-sound", ["bye"]]),
            &json!(["host-ask", "auth/sign-out", []])
        ],
        "{wire:#}"
    );
    assert!(
        wire["serverLegs"].as_array().is_none_or(Vec::is_empty),
        "control: a client-site ask posts no server leg: {wire:#}"
    );
}

#[test]
fn the_client_kernel_hands_a_routed_host_ask_back_with_its_return_address() {
    let sign_in = json!(["auth/sign-in", { "method": "google" }, { "key": "k1", "emit": { "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" } }]);
    let kernel = KernelApi::new(
        &sign_out_schema(json!({ "auth/sign-in": "client" }), json!([sign_in])),
        "c1",
    )
    .unwrap();
    let wire = parsed(&kernel.dispatch("Chrome", None, "SIGN_OUT", None).unwrap());
    let effects: Vec<&Value> = wire["response"]["clientEffectsByTrait"]
        .as_array()
        .expect("client effects")
        .iter()
        .map(|e| &e["effect"])
        .collect();
    assert_eq!(
        effects,
        vec![
            &json!(["host-ask", "auth/sign-in", [{ "method": "google" }], { "trait": "Chrome", "key": "k1", "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" }])
        ],
        "{wire:#}"
    );
}

#[test]
fn control_a_server_site_effect_is_never_a_host_ask() {
    let kernel = KernelApi::new(
        &sign_out_schema(json!({}), json!([["persist", "create", "HomeView", {}]])),
        "c1",
    )
    .unwrap();
    let wire = parsed(&kernel.dispatch("Chrome", None, "SIGN_OUT", None).unwrap());
    assert!(
        !wire["response"].to_string().contains("host-ask"),
        "{wire:#}"
    );
}

#[test]
fn control_an_undeclared_viewer_locale_is_refused_by_name() {
    let kernel = KernelApi::new(&greeting_schema(), "c1").unwrap();
    let err = kernel.set_viewer_locale(Some("fr".into())).unwrap_err();
    assert!(err.contains("\"fr\""), "{err}");
}

fn visible_schema() -> String {
    let tick = |name: &str, visible: bool| {
        json!({
            "name": name, "linkedEntity": "E", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
            "ticks": [{ "name": "beat", "interval": "frame", "whileVisible": visible, "effects": [["set", "@entity.n", 1]] }]
        })
    };
    json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [tick("V", true), tick("P", false)]
        }]
    })
    .to_string()
}

fn fired_names(kernel: &KernelApi, now_ms: u64) -> Vec<String> {
    let mut names: Vec<String> = kernel
        .frame(now_ms)
        .unwrap()
        .map(|wire| {
            parsed(&wire)["fired"]
                .as_object()
                .unwrap()
                .values()
                .flat_map(|ticks| ticks.as_array().unwrap())
                .map(|t| t["trait"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_visible_tick_is_skipped_once_the_host_reports_its_trait_off_screen() {
    let kernel = KernelApi::new(&visible_schema(), "c1").unwrap();
    kernel.remount(r#"["V","P"]"#).unwrap();
    kernel.set_trait_on_screen("V", false);
    kernel.set_trait_on_screen("P", false);
    assert_eq!(
        fired_names(&kernel, 0),
        ["P"],
        "EXEC-TICK-4: only the plain tick fires off screen"
    );
    kernel.set_trait_on_screen("V", true);
    assert_eq!(
        fired_names(&kernel, 1),
        ["P", "V"],
        "back on screen it resumes"
    );
}

#[test]
fn control_a_visible_tick_the_host_never_reported_fires() {
    let kernel = KernelApi::new(&visible_schema(), "c1").unwrap();
    kernel.remount(r#"["V","P"]"#).unwrap();
    assert_eq!(fired_names(&kernel, 0), ["P", "V"]);
}

fn paged_schema() -> String {
    json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "A", "linkedEntity": "E", "dispatch": "client", "emits": [{ "event": "PING" }],
                  "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                      "transitions": [{ "from": "on", "to": "on", "event": "INIT", "effects": [] }] } },
                { "name": "B", "linkedEntity": "E", "dispatch": "client",
                  "listens": [{ "event": "PING", "triggers": "SHOW", "source": { "kind": "trait", "trait": "A" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }],
                      "transitions": [{ "from": "idle", "to": "shown", "event": "SHOW", "effects": [] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "A" }, { "ref": "B" }] }]
        }]
    })
    .to_string()
}

#[test]
fn enter_and_leave_answer_the_seeds_and_the_unmount_legs_as_json() {
    let kernel = KernelApi::new(&paged_schema(), "tab").unwrap();
    let entered = parsed(&kernel.enter(Some("/"), "page", r#"["A","B"]"#).unwrap());
    assert_eq!(entered["seeds"], json!([{ "trait": "A", "event": "INIT" }]));
    assert_eq!(entered["left"], json!([]));
    let left = parsed(&kernel.leave().unwrap());
    assert_eq!(left.as_array().unwrap().len(), 1, "one orbital's traits leave in one leg");
    assert_eq!(left[0]["traits"], json!(["A", "B"]));
    assert_eq!(left[0]["leg"]["event"], json!("$UNMOUNT"));
    assert_eq!(left[0]["leg"]["unmount"], json!(["A", "B"]));
    assert_eq!(left[0]["leg"]["clientId"], json!("tab"));
    assert!(kernel.enter(Some("/"), "page", r#"["Nope"]"#).is_err());
}

#[test]
fn event_wires_lists_the_deliveries_between_traits() {
    let wires = parsed(&orbital_wasm::api::event_wires(&paged_schema()).unwrap());
    assert_eq!(
        wires,
        json!([{ "emitterOrbital": "Main", "emitterTrait": "A", "listenerOrbital": "Main", "listenerTrait": "B", "event": "PING", "triggers": "SHOW" }])
    );
}

fn http_pack(keyword: &str, effect: Option<&str>) -> String {
    let effects = effect.map_or(json!({}), |e| json!({ "http": e }));
    json!([{
        "package": "lolo-qi",
        "definition": {
            "meta": { "code": "qi", "name": "qi", "rtl": false },
            "keywords": { "orbital": "qi-orbital", "http": keyword },
            "effects": effects,
            "orb": { "orbitals": "qi-orbitals" }
        }
    }])
    .to_string()
}

#[test]
fn validate_packs_refuses_one_word_spelled_two_ways_naming_pack_section_word() {
    let err =
        orbital_wasm::api::validate_packs(&http_pack("qi-http-a", Some("qi-http-b"))).unwrap_err();
    assert!(
        err.contains("lolo-qi")
            && err.contains("Inconsistent effects.http")
            && err.contains("qi-http-a")
            && err.contains("qi-http-b"),
        "{err}"
    );
}

#[test]
fn validate_packs_control_consistent_and_single_section_packs_load() {
    assert_eq!(
        orbital_wasm::api::validate_packs(&http_pack("qi-http", Some("qi-http"))),
        Ok(())
    );
    assert_eq!(
        orbital_wasm::api::validate_packs(&http_pack("qi-http", None)),
        Ok(())
    );
}

#[test]
fn validate_packs_edge_malformed_json_is_an_error_not_a_pass() {
    assert!(orbital_wasm::api::validate_packs("{").is_err());
}

#[test]
fn fx_hash_api_matches_canvas() {
    assert_eq!(
        orbital_wasm::api::fx_hash01("fx-😀", 7),
        orbital_canvas::fx_hash::fx_hash01("fx-😀", 7)
    );
}

fn viewer_program() -> String {
    let mut schema = read_json(&embed_dir().join("resolved/entity-rerender.json"));
    let orbital = &mut schema["orbitals"][0];
    orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "program", "type": "object", "nullable": true, "properties": { "name": { "type": "string" }, "traits": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" } } } } } }));
    orbital["traits"].as_array_mut().unwrap().push(json!({
        "dispatch": "client",
        "effectRow": [{ "kind": "render-ui", "resource": "main" }, { "kind": "set", "resource": "@entity.program" }],
        "linkedEntity": "Arena",
        "name": "Viewer",
        "stateMachine": {
            "events": [{ "key": "LOAD", "name": "Load" }, { "key": "SHOW", "name": "Show" }],
            "states": [{ "isInitial": true, "name": "showing" }],
            "transitions": [
                { "event": "LOAD", "from": "showing", "to": "showing", "effects": [
                    ["set", "@entity.program", "@payload.program"],
                    ["render-ui", "main", { "type": "guest-view", "program": "@entity.program" }]
                ] },
                { "event": "SHOW", "from": "showing", "to": "showing", "effects": [
                    ["render-ui", "main", { "type": "guest-view", "program": "@entity.program" }]
                ] }
            ]
        }
    }));
    orbital["pages"][0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Viewer" }));
    schema.to_string()
}

fn rendered_program(answer: &Value) -> Value {
    let effects = answer["response"]["clientEffectsByTrait"].as_array().expect("client effects");
    let render = effects.iter().find(|e| e["traitName"] == "Viewer" && e["effect"][0] == "render-ui").expect("Viewer render");
    let root = &render["effect"][2];
    let root = if root.get("$held").is_some() { &root["value"] } else { root };
    root["program"].clone()
}

fn held_id(leaf: &Value) -> u64 {
    leaf["$held"].as_u64().expect("a held leaf")
}

/// What a host keeps of one kernel's held values (`HeldValues` in `@almadar/shell-runtime`): each answer read with every
/// held leaf replaced by the value it names.
#[derive(Default)]
struct HeldHost(std::collections::HashMap<u64, Value>);

impl HeldHost {
    fn read(&mut self, text: &str) -> Value {
        let mut answer = parsed(text);
        self.resolve(&mut answer);
        answer
    }

    fn resolve(&mut self, node: &mut Value) {
        if let Some(id) = node.get("$held").and_then(Value::as_u64) {
            *node = match node.get_mut("value").map(Value::take) {
                Some(mut sent) => {
                    self.resolve(&mut sent);
                    self.0.insert(id, sent.clone());
                    sent
                }
                None => self.0.get(&id).cloned().expect("a held value the host was handed"),
            };
            return;
        }
        match node {
            Value::Array(items) => items.iter_mut().for_each(|item| self.resolve(item)),
            Value::Object(fields) => fields.values_mut().for_each(|field| self.resolve(field)),
            _ => {}
        }
    }
}

fn held_leaf(answer: &Value) -> Value {
    let effects = answer["response"]["clientEffectsByTrait"].as_array().expect("client effects");
    let render = effects.iter().find(|e| e["traitName"] == "Viewer" && e["effect"][0] == "render-ui").expect("Viewer render");
    let root = &render["effect"][2];
    let root = if root.get("$held").is_some() { &root["value"] } else { root };
    root["program"].clone()
}

/// Whether `answer`'s Viewer render names the held program by reference and restates none of it: the program leaf is
/// `{ "$held": crm }`, or the whole render repeats one the host was handed (`{ "$held": n }` with no value; the kernel
/// shares an unchanged render with the slot's last one, EXEC-RENDER-9) that held it.
fn names_held_program(answer: &Value, crm: u64, handed: &std::collections::HashSet<u64>) -> bool {
    let effects = answer["response"]["clientEffectsByTrait"].as_array().expect("client effects");
    let render = effects.iter().find(|e| e["traitName"] == "Viewer" && e["effect"][0] == "render-ui").expect("Viewer render");
    let root = &render["effect"][2];
    match (root.get("$held").and_then(Value::as_u64), root.get("value")) {
        (Some(id), None) => handed.contains(&id),
        (Some(_), Some(value)) => value["program"] == json!({ "$held": crm }),
        (None, _) => root["program"] == json!({ "$held": crm }),
    }
}

/// Every held id `answer` hands with its value: what the host holds from it on.
fn handed_ids(node: &Value, into: &mut std::collections::HashSet<u64>) {
    if let (Some(id), Some(_)) = (node.get("$held").and_then(Value::as_u64), node.get("value")) {
        into.insert(id);
    }
    match node {
        Value::Array(items) => items.iter().for_each(|item| handed_ids(item, into)),
        Value::Object(fields) => fields.values().for_each(|field| handed_ids(field, into)),
        _ => {}
    }
}

#[test]
fn a_render_repeats_a_held_program_by_reference_and_releases_it_when_the_row_lets_go() {
    let kernel = KernelApi::new(&viewer_program(), "c").unwrap();
    let program = json!({ "name": "crm", "traits": [{ "name": "Deals" }, { "name": "Contacts" }] });
    let mut host = HeldHost::default();
    let mut handed = std::collections::HashSet::new();
    let text = kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": program }).to_string())).unwrap();
    let crm = held_id(&held_leaf(&parsed(&text)));
    handed_ids(&parsed(&text), &mut handed);
    assert_eq!(rendered_program(&host.read(&text)), program);
    for _ in 0..2 {
        let text = kernel.dispatch("Viewer", None, "SHOW", None).unwrap();
        assert!(names_held_program(&parsed(&text), crm, &handed), "the repeat restates the program: {text}");
        handed_ids(&parsed(&text), &mut handed);
        assert_eq!(rendered_program(&host.read(&text)), program);
    }
    assert!(!parsed(&kernel.held_released()).as_array().unwrap().contains(&json!(crm)));
    let other = json!({ "name": "hr", "traits": [] });
    let text = kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": other }).to_string())).unwrap();
    assert_eq!(rendered_program(&host.read(&text)), other);
    assert_ne!(held_id(&held_leaf(&parsed(&text))), crm);
    for n in 0..70 {
        let filler = json!({ "name": format!("p{n}"), "traits": [] });
        let _ = kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": filler }).to_string())).unwrap();
    }
    let _ = kernel.dispatch("Viewer", None, "SHOW", None).unwrap();
    assert!(parsed(&kernel.held_released()).as_array().unwrap().contains(&json!(crm)));
}

#[test]
fn a_dispatch_answer_writes_a_program_its_state_and_render_both_hold_once() {
    let kernel = KernelApi::new(&viewer_program(), "c").unwrap();
    let program = json!({ "name": "crm", "traits": [{ "name": "Deals" }] });
    let answer = kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": program }).to_string())).unwrap();
    assert_eq!(answer.matches(r#""name":"crm""#).count(), 1, "{answer}");
    let read = HeldHost::default().read(&answer);
    assert_eq!(rendered_program(&read), program, "the render still reads the whole program");
    let frames = read["response"]["frames"]["ops"].to_string();
    assert!(frames.contains(r#""program":{"name":"crm""#), "the state frame reads it too: {frames}");
}

#[test]
fn a_state_snapshot_names_a_program_the_host_was_handed_by_reference() {
    let kernel = KernelApi::new(&viewer_program(), "c").unwrap();
    let program = json!({ "name": "crm", "traits": [] });
    let crm = held_id(&held_leaf(&parsed(&kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": program }).to_string())).unwrap())));
    let frames = kernel.frames_since(0).unwrap();
    assert!(!frames.contains(r#""name":"crm""#), "{frames}");
    assert!(frames.contains(&format!(r#""program":{{"$held":{crm}}}"#)), "{frames}");
}

#[test]
fn control_a_state_snapshot_writes_a_scalar_field_inline() {
    let kernel = KernelApi::new(&viewer_program(), "c").unwrap();
    let _ = kernel.dispatch("Viewer", None, "LOAD", Some(&json!({ "program": { "name": "crm", "traits": [] } }).to_string())).unwrap();
    let frames = kernel.frames_since(0).unwrap();
    assert_eq!(frames.matches("$held").count(), 1, "only the shared program is named by reference: {frames}");
}

// EXEC-DIST-16b: the viewer folds a server answer whose SExpr-typed program the host keeps as a blob.
fn blob_viewer() -> String {
    json!({
        "name": "viewer", "typeContractVersion": 1, "orbitals": [{
            "name": "Sessions",
            "entity": { "name": "Session", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "GuestSession", "linkedEntity": "Session",
                "emits": [{ "event": "GUEST_CLIENT", "scope": "external", "payloadSchema": [
                    { "name": "guest", "type": "string", "required": true }, { "name": "program", "type": "SExpr", "required": true }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "LOAD", "effects": [] }] } }]
        }, {
            "name": "Stages",
            "entity": { "name": "Stage", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "client", "type": "SExpr" }] },
            "traits": [{ "name": "GuestStage", "linkedEntity": "Stage", "dispatch": "client",
                "listens": [{ "event": "GUEST_CLIENT", "triggers": "GUEST_CLIENT", "source": { "kind": "orbital", "orbital": "Sessions", "trait": "GuestSession" } }],
                "stateMachine": {
                    "events": [{ "key": "GUEST_CLIENT", "name": "Guest Client", "payloadSchema": [
                        { "name": "guest", "type": "string", "required": true }, { "name": "program", "type": "SExpr", "required": true }] }],
                    "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GUEST_CLIENT", "effects": [
                        ["set", "@entity.client", "@payload.program"],
                        ["render-ui", "main", { "type": "guest-view", "guest": "@payload.guest", "program": "@entity.client" }]] }] } }]
        }]
    })
    .to_string()
}

fn guest_client_answer(program: Value) -> String {
    json!({ "success": true, "transitioned": true, "emittedEvents": [{ "event": "GUEST_CLIENT",
        "payload": { "guest": "g", "program": program }, "source": { "orbital": "Sessions", "trait": "GuestSession" } }] })
    .to_string()
}

fn guest_view_program(answer: &Value) -> Value {
    let effects = answer["fold"]["response"]["clientEffectsByTrait"].as_array().expect("client effects");
    let render = effects.iter().find(|e| e["traitName"] == "GuestStage" && e["effect"][0] == "render-ui").expect("GuestStage render");
    let root = &render["effect"][2];
    let root = if root.get("$held").is_some() { &root["value"] } else { root };
    root["program"].clone()
}

/// Load the guest program `program` through the port: the host answers the leg with a framed answer that handed `handed`
/// as its blob ids (EXEC-DIST-16b); every out, in order.
fn guest_load(kernel: &KernelApi, host: &mut HeldHost, program: Value, handed: Option<&str>) -> Vec<Value> {
    kernel.post(&json!({ "kind": "dispatch", "trait": "GuestSession", "event": "LOAD" }).to_string()).unwrap();
    driven(kernel, host, |post| {
        let ask = post["ask"].as_u64().unwrap();
        kernel.answer_framed(ask, 200, &guest_client_answer(program.clone()), handed).unwrap();
    })
}

fn failed_message(outs: &[Value]) -> String {
    let failed = outs.iter().find(|out| out["kind"] == "failed").unwrap_or_else(|| panic!("a failed out: {outs:?}"));
    failed["message"].as_str().unwrap().to_string()
}

#[test]
fn a_folded_blob_is_stored_and_rendered_by_its_marker_and_released_when_replaced() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    let mut host = HeldHost::default();
    let outs = guest_load(&kernel, &mut host, json!({ "$blob": 5 }), Some("[5]"));
    assert!(!outs.iter().any(|out| out["kind"] == "failed"), "{outs:?}");
    assert_eq!(guest_view_program_folded(&outs), json!({ "$blob": 5 }));
    assert_eq!(parsed(&kernel.blobs_released()), json!([]), "the stage's entity holds blob 5");
    let outs = guest_load(&kernel, &mut host, json!({ "$blob": 6 }), Some("[6, 7]"));
    assert_eq!(guest_view_program_folded(&outs), json!({ "$blob": 6 }));
    let released = parsed(&kernel.blobs_released());
    assert!(released.as_array().unwrap().contains(&json!(5)), "the replaced blob is released: {released}");
    assert!(released.as_array().unwrap().contains(&json!(7)), "a handed blob the answer never named is released: {released}");
    assert!(!released.as_array().unwrap().contains(&json!(6)), "control: the held blob is not: {released}");
}

#[test]
fn a_fold_naming_a_blob_never_handed_is_refused() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    let outs = guest_load(&kernel, &mut HeldHost::default(), json!({ "$blob": 9 }), Some("[5]"));
    assert!(failed_message(&outs).contains("never handed"), "{outs:?}");
}

#[test]
fn control_a_fold_with_no_blobs_handed_reads_the_program_inline() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    let program = json!({ "name": "crm", "orbitals": [] });
    let outs = guest_load(&kernel, &mut HeldHost::default(), program.clone(), None);
    assert!(!outs.iter().any(|out| out["kind"] == "failed"), "{outs:?}");
    assert_eq!(guest_view_program_folded(&outs), program);
}

// The owner's idle error: a session that ended mounts again with the frames it holds, and the host echoes a blob marker
// the kernel still holds. It reads as that same handle; it was read as a plain record, and the blob was released.
#[test]
fn an_answer_echoing_a_blob_the_kernel_holds_keeps_it() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    let mut host = HeldHost::default();
    guest_load(&kernel, &mut host, json!({ "$blob": 5 }), Some("[5]"));
    let outs = guest_load(&kernel, &mut host, json!({ "$blob": 5 }), None);
    assert_eq!(guest_view_program_folded(&outs), json!({ "$blob": 5 }));
    assert_eq!(parsed(&kernel.blobs_released()), json!([]), "the echoed blob is the one the kernel holds");
}

#[test]
fn control_an_echo_of_a_blob_the_kernel_let_go_is_refused() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    let mut host = HeldHost::default();
    guest_load(&kernel, &mut host, json!({ "$blob": 5 }), Some("[5]"));
    guest_load(&kernel, &mut host, json!({ "$blob": 6 }), Some("[6]"));
    assert!(parsed(&kernel.blobs_released()).as_array().unwrap().contains(&json!(5)));
    let outs = guest_load(&kernel, &mut host, json!({ "$blob": 5 }), None);
    assert!(failed_message(&outs).contains("never handed"), "{outs:?}");
}

/// P-058 W12: a browser drives the kernel through `post`, `run` and `take` alone: it answers the register, then each
/// `post` out with the raw answer, and the input it posted ends `done`.
#[test]
fn a_host_drives_a_dispatch_through_post_run_and_take() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let kernel = KernelApi::new(&schema, "c").unwrap();
    let input = kernel.post(&json!({ "kind": "dispatch", "trait": "TaskCRUD", "event": "INIT", "payload": {} }).to_string()).unwrap();
    let mut kinds = Vec::new();
    for _ in 0..8 {
        kernel.run(0);
        let outs = parsed(&kernel.take().unwrap());
        let outs = outs.as_array().unwrap();
        if outs.is_empty() {
            break;
        }
        for out in outs {
            let kind = out["kind"].as_str().unwrap().to_string();
            match kind.as_str() {
                "register" => {
                    kernel.post(&json!({ "kind": "registered", "answer": { "kind": "answered", "status": 404, "body": "" } }).to_string()).unwrap();
                }
                "post" => {
                    let body = json!({ "success": true }).to_string();
                    kernel.post(&json!({ "kind": "answer", "ask": out["ask"], "answer": { "kind": "answered", "status": 200, "body": body } }).to_string()).unwrap();
                }
                "done" => assert_eq!(out["input"], input, "{out}"),
                _ => {}
            }
            kinds.push(kind);
        }
    }
    for kind in ["register", "local", "post", "done"] {
        assert!(kinds.iter().any(|k| k == kind), "{kind} in {kinds:?}");
    }
    assert!(!kinds.iter().any(|k| k == "failed"), "{kinds:?}");
}

#[test]
fn control_a_message_the_port_cannot_read_is_the_error_and_the_last_error() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let kernel = KernelApi::new(&schema, "c").unwrap();
    let err = kernel.post(&json!({ "kind": "nonsense" }).to_string()).unwrap_err();
    assert_eq!(kernel.last_error(), err);
    assert_eq!(parsed(&kernel.take().unwrap()), json!([]), "control: a refused message causes nothing");
}

/// Drive `kernel`'s port until it asks nothing more: the register answered as a host that holds circuit state (so a
/// dispatch posts its stateful leg), each `post` answered by `answer`; every out, in order.
fn driven(kernel: &KernelApi, host: &mut HeldHost, answer: impl Fn(&Value)) -> Vec<Value> {
    let mut outs = Vec::new();
    for _ in 0..8 {
        kernel.run(0);
        let taken = host.read(&kernel.take().unwrap()).as_array().unwrap().clone();
        if taken.is_empty() {
            break;
        }
        for out in &taken {
            match out["kind"].as_str().unwrap() {
                "register" => {
                    kernel.post(&json!({ "kind": "registered", "answer": { "kind": "answered", "status": 200, "body": r#"{"topology":"stateful"}"# } }).to_string()).unwrap();
                }
                "post" => answer(out),
                _ => {}
            }
        }
        outs.extend(taken);
    }
    outs
}

fn guest_view_program_folded(outs: &[Value]) -> Value {
    let folded = outs.iter().find(|out| out["kind"] == "folded").unwrap_or_else(|| panic!("a folded out: {outs:?}"));
    guest_view_program(&json!({ "fold": { "response": folded["response"] } }))
}

/// P-058 W12, EXEC-DIST-16b on the port: a framed answer's head is read under the blob ids the transport handed, so the
/// guest view renders the blob by its marker and the stage keeps it.
#[test]
fn a_framed_answer_posted_to_the_port_is_read_under_its_handed_blobs() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    kernel.post(&json!({ "kind": "dispatch", "trait": "GuestSession", "event": "LOAD" }).to_string()).unwrap();
    let outs = driven(&kernel, &mut HeldHost::default(), |post| {
        let ask = post["ask"].as_u64().unwrap();
        kernel.answer_framed(ask, 200, &guest_client_answer(json!({ "$blob": 5 })), Some("[5]")).unwrap();
    });
    assert!(!outs.iter().any(|out| out["kind"] == "failed"), "{outs:?}");
    assert_eq!(guest_view_program_folded(&outs), json!({ "$blob": 5 }));
    assert_eq!(parsed(&kernel.blobs_released()), json!([]), "the stage's entity holds blob 5");
}

#[test]
fn control_a_framed_answer_naming_a_blob_never_handed_fails_its_input() {
    let kernel = KernelApi::new(&blob_viewer(), "c").unwrap();
    kernel.post(&json!({ "kind": "dispatch", "trait": "GuestSession", "event": "LOAD" }).to_string()).unwrap();
    let outs = driven(&kernel, &mut HeldHost::default(), |post| {
        let ask = post["ask"].as_u64().unwrap();
        kernel.answer_framed(ask, 200, &guest_client_answer(json!({ "$blob": 5 })), None).unwrap();
    });
    let failed = outs.iter().find(|out| out["kind"] == "failed").unwrap_or_else(|| panic!("a failed out: {outs:?}"));
    assert!(failed["message"].as_str().unwrap().contains("never handed"), "{failed}");
}

#[test]
fn g_cross_1060_row_action_when_payload_and_route_are_the_kernels_verdicts() {
    let owner_only = json!(["fn", "row", ["=", ["object/get", "@row", "ownerId"], "@user.id"]]);
    let config_gate = json!(["fn", "row", ["=", "@config.mode", "edit"]]);
    let actions = json!([
        { "event": "VIEW" },
        { "event": "EDIT", "when": owner_only },
        { "event": "BOOM", "when": ["fn", "row", ["no-such-operator-anywhere", "@row"]] },
        { "event": "ONE", "when": ["fn", "row", 1] },
        { "event": "RAW", "when": ["=", 1, 1] },
        { "event": "CFG", "when": config_gate }
    ])
    .to_string();
    let alice = json!({ "user": { "id": "u-alice", "role": "member" }, "config": { "mode": "edit" } }).to_string();
    let own = pj(&row_actions_shown(&actions, &json!({ "ownerId": "u-alice" }).to_string(), &alice).unwrap());
    assert_eq!(own, json!([true, true, false, false, false, true]), "a failing, non-boolean or malformed `when` hides");
    let other = pj(&row_actions_shown(&actions, &json!({ "ownerId": "u-bob" }).to_string(), "{}").unwrap());
    assert_eq!(other, json!([true, false, false, false, false, false]), "control: anonymous viewer, no config");

    let row = json!({ "id": "r1", "ownerId": "u-alice" }).to_string();
    let declared = json!({ "payload": ["fn", "row", { "owner": ["object/get", "@row", "ownerId"], "by": "@user.id" }] }).to_string();
    let payload = pj(&row_action_payload(&declared, &row, &alice).unwrap());
    assert_eq!(payload["kind"], "value");
    assert_eq!(payload["value"]["id"], "r1");
    assert_eq!(payload["value"]["owner"], "u-alice");
    assert_eq!(payload["value"]["by"], "u-alice");
    let broken = json!({ "payload": ["fn", "row", 3] }).to_string();
    assert_eq!(pj(&row_action_payload(&broken, &row, &alice).unwrap())["kind"], "error", "no silent id-and-row fallback");
    assert_eq!(pj(&row_action_payload("{}", &row, &alice).unwrap())["value"]["id"], "r1", "control: no declared payload");

    let lambda = json!(["fn", "row", ["str/concat", "/items/", ["object/get", "@row", "id"]]]).to_string();
    assert_eq!(pj(&row_action_route(&lambda, &row, &alice).unwrap()), json!({ "kind": "value", "value": "/items/r1" }));
    assert_eq!(pj(&row_action_route("\"/items\"", &row, &alice).unwrap())["value"], "/items");
    let not_string = json!(["fn", "row", 3]).to_string();
    assert_eq!(pj(&row_action_route(&not_string, &row, &alice).unwrap())["kind"], "error");
}

fn program_named(name: &str) -> String {
    let mut program = read_json(&embed_dir().join("resolved/basic-entity.json"));
    program["name"] = json!(name);
    program.to_string()
}

/// What a host sends to open `program`: its hash when the module holds it, else the program whole; a hash the module
/// let go of since is answered by one more open with the whole program.
fn opened(program: &str, sent: &mut Vec<&'static str>) -> Result<KernelApi, String> {
    let digest = orbital_wasm::api::program_digest(program)?;
    if orbital_wasm::api::holds_program(&digest) {
        sent.push("held");
        match KernelApi::new_held(&digest, "c") {
            Ok(Some(kernel)) => return Ok(kernel),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    sent.push("whole");
    KernelApi::new(program, "c").map_err(|e| e.to_string())
}

#[test]
fn a_second_open_with_the_same_program_sends_its_hash_and_boots() {
    let program = program_named("held-twice");
    let mut sent = Vec::new();
    let _running = opened(&program, &mut sent).unwrap();
    opened(&program, &mut sent).unwrap();
    assert_eq!(sent, ["whole", "held"]);
}

#[test]
fn a_closed_kernels_program_is_let_go_so_its_next_open_sends_it_whole() {
    let program = program_named("closed-then-reopened");
    let mut sent = Vec::new();
    drop(opened(&program, &mut sent).unwrap());
    opened(&program, &mut sent).unwrap();
    assert_eq!(sent, ["whole", "whole"], "G-ORBITAL-CORE-377: the module keeps a program only while a kernel runs it");
}

#[test]
fn g_cross_1285_a_receiver_without_the_program_answers_none_and_the_whole_retry_boots() {
    let program = program_named("never-opened");
    let digest = orbital_wasm::api::program_digest(&program).unwrap();
    assert!(KernelApi::new_held(&digest, "c").unwrap().is_none());
    let _running = KernelApi::new(&program, "c").unwrap();
    assert!(KernelApi::new_held(&digest, "c").unwrap().is_some(), "the whole open held it");
    assert!(KernelApi::new_held("nothex", "c").is_err(), "control: text that is not a hash is refused");
}

#[test]
fn a_kernel_reports_the_hash_of_the_program_it_opened() {
    let program = program_named("reports-its-digest");
    let running = KernelApi::new(&program, "c").unwrap();
    assert_eq!(running.program_digest().unwrap(), orbital_wasm::api::program_digest(&program).unwrap());
    let other = KernelApi::new(&program_named("reports-another-digest"), "c").unwrap();
    assert_ne!(other.program_digest().unwrap(), running.program_digest().unwrap(), "control: another program has another hash");
}

#[test]
fn control_a_changed_program_is_sent_whole() {
    let mut sent = Vec::new();
    opened(&program_named("changed-a"), &mut sent).unwrap();
    opened(&program_named("changed-b"), &mut sent).unwrap();
    assert_eq!(sent, ["whole", "whole"]);
}

/// G-ORBITAL-CORE-083 codec measurement over the kernel-to-host wire of the scripted sessions (mount, events, ticks,
/// frames, and the versioned frame log): JSON against CBOR, bytes and encode/decode time.
#[test]
#[ignore = "a measurement, not a check: run it with --ignored --nocapture"]
fn measure_json_against_cbor_on_the_session_wire() {
    const ROUNDS: u32 = 500;
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(embed_dir().join("scripts")).unwrap().map(|e| e.unwrap().path()).collect();
    scripts.sort();
    let mut messages: Vec<Value> = Vec::new();
    for path in scripts {
        let script = read_json(&path);
        let schema = std::fs::read_to_string(embed_dir().join("resolved").join(format!("{}.json", script["schema"].as_str().unwrap()))).unwrap();
        let kernel = KernelApi::new(&schema, script["clientId"].as_str().unwrap()).unwrap();
        for s in script["steps"].as_array().unwrap() {
            let answer = step(&kernel, s);
            if matches!(s["op"].as_str().unwrap(), "dispatch" | "apply" | "frame" | "snapshot") && !answer.is_null() {
                messages.push(answer);
            }
        }
        messages.push(parsed(&kernel.frames_since(0).unwrap()));
    }
    let json: Vec<Vec<u8>> = messages.iter().map(|m| serde_json::to_vec(m).unwrap()).collect();
    let cbor: Vec<Vec<u8>> = messages
        .iter()
        .map(|m| {
            let mut out = Vec::new();
            ciborium::into_writer(m, &mut out).unwrap();
            out
        })
        .collect();
    for (bytes, message) in cbor.iter().zip(&messages) {
        assert_eq!(&ciborium::from_reader::<Value, _>(bytes.as_slice()).unwrap(), message, "CBOR reads back the message");
    }

    let timed = |run: &dyn Fn()| {
        let start = std::time::Instant::now();
        for _ in 0..ROUNDS {
            run();
        }
        start.elapsed() / ROUNDS
    };
    let json_encode = timed(&|| {
        for m in &messages {
            std::hint::black_box(serde_json::to_vec(m).unwrap());
        }
    });
    let cbor_encode = timed(&|| {
        for m in &messages {
            let mut out = Vec::new();
            ciborium::into_writer(m, &mut out).unwrap();
            std::hint::black_box(out);
        }
    });
    let json_decode = timed(&|| {
        for bytes in &json {
            std::hint::black_box(serde_json::from_slice::<Value>(bytes).unwrap());
        }
    });
    let cbor_decode = timed(&|| {
        for bytes in &cbor {
            std::hint::black_box(ciborium::from_reader::<Value, _>(bytes.as_slice()).unwrap());
        }
    });
    let total = |wire: &[Vec<u8>]| wire.iter().map(Vec::len).sum::<usize>();
    println!("messages: {}", messages.len());
    println!("json: {} bytes, encode {json_encode:?}, decode {json_decode:?}", total(&json));
    println!("cbor: {} bytes, encode {cbor_encode:?}, decode {cbor_decode:?}", total(&cbor));
}

/// G-CROSS-1067: where a client kernel's start goes for a real program, and what a binary form would save.
/// `ORB_MEASURE_PROGRAM` names the client program to read.
#[test]
#[ignore = "a measurement, not a check: run it with --ignored --nocapture"]
fn measure_the_client_program_start() {
    use orbital_core::program_ref::ProgramDigest;
    use orbital_core::OrbitalSchema;

    let Ok(path) = std::env::var("ORB_MEASURE_PROGRAM") else { return };
    let text = std::fs::read(path).unwrap();
    let timed = |label: &str, started: std::time::Instant| println!("{label}: {:?}", started.elapsed());

    let started = std::time::Instant::now();
    let schema: OrbitalSchema = orbital_core::json_value::program_from_json(&text).unwrap();
    timed("json read", started);
    let started = std::time::Instant::now();
    ProgramDigest::of(&schema).unwrap();
    timed("digest", started);
    let started = std::time::Instant::now();
    let copy = schema.clone();
    timed("clone", started);
    let mut cbor = Vec::new();
    ciborium::into_writer(&copy, &mut cbor).unwrap();
    println!("json bytes: {}, cbor bytes: {}", text.len(), cbor.len());
    let started = std::time::Instant::now();
    let read = ciborium::from_reader::<OrbitalSchema, _>(cbor.as_slice());
    timed("cbor read", started);
    match read {
        Ok(read) => assert_eq!(ProgramDigest::of(&read).unwrap(), ProgramDigest::of(&schema).unwrap(), "CBOR is lossless"),
        Err(error) => println!("cbor does not read back: {error}"),
    }
    let started = std::time::Instant::now();
    let text = std::str::from_utf8(&text).unwrap();
    KernelApi::new(text, "measure").unwrap();
    timed("whole kernel_new", started);
}

#[test]
#[ignore = "tool: K7 measurement: JSON vs CBOR on the frame wire; run by name, prints bytes and timings"]
fn k7_frame_wire_json_vs_cbor_size_and_time() {
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(embed_dir().join("scripts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    scripts.sort();
    let deltas: Vec<Value> = scripts
        .iter()
        .flat_map(|p| run_script(&read_json(p)))
        .filter(|v| !v.is_null())
        .collect();
    assert!(!deltas.is_empty());
    let json_bytes: Vec<Vec<u8>> = deltas.iter().map(|d| serde_json::to_vec(d).unwrap()).collect();
    let cbor_bytes: Vec<Vec<u8>> = deltas
        .iter()
        .map(|d| {
            let mut out = Vec::new();
            ciborium::into_writer(d, &mut out).unwrap();
            out
        })
        .collect();
    for ((d, j), c) in deltas.iter().zip(&json_bytes).zip(&cbor_bytes) {
        assert_eq!(&serde_json::from_slice::<Value>(j).unwrap(), d);
        assert_eq!(&ciborium::from_reader::<Value, _>(c.as_slice()).unwrap(), d);
    }
    let iterations = 1_000;
    let t = std::time::Instant::now();
    for _ in 0..iterations {
        for d in &deltas {
            let b = serde_json::to_vec(d).unwrap();
            let back: Value = serde_json::from_slice(&b).unwrap();
            std::hint::black_box(back);
        }
    }
    let json_time = t.elapsed();
    let t = std::time::Instant::now();
    for _ in 0..iterations {
        for d in &deltas {
            let mut b = Vec::new();
            ciborium::into_writer(d, &mut b).unwrap();
            let back: Value = ciborium::from_reader(b.as_slice()).unwrap();
            std::hint::black_box(back);
        }
    }
    let cbor_time = t.elapsed();
    eprintln!(
        "K7 deltas={} json_bytes={} cbor_bytes={}",
        deltas.len(),
        json_bytes.iter().map(Vec::len).sum::<usize>(),
        cbor_bytes.iter().map(Vec::len).sum::<usize>()
    );
    eprintln!("K7 encode+decode x{iterations}: json={json_time:?} cbor={cbor_time:?}");
}

fn canvas_program() -> String {
    let mut schema = read_json(&embed_dir().join("resolved/basic-entity.json"));
    schema["orbitals"][0]["traits"][0]["dispatch"] = json!("client");
    let transitions = schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    let create = transitions.iter_mut().find(|t| t["event"] == "CREATE").unwrap();
    create["effects"] = json!([["render-ui", "main", {
        "type": "canvas", "painter": "orbital", "mode": "2d",
        "drawables": [{ "type": "draw-text", "id": "t", "text": "hi", "position": { "x": 1, "y": 1 } }]
    }]]);
    schema.to_string()
}

fn canvas_drawables(answer: &Value) -> Value {
    let effects = answer["response"]["clientEffectsByTrait"].as_array().expect("client effects");
    let render = effects.iter().find(|e| e["effect"][0] == "render-ui").expect("a render-ui");
    let config = resolve_held(render["effect"][2].clone(), &mut std::collections::BTreeMap::new());
    assert_eq!(config["type"], json!("canvas"), "the canvas render: {config}");
    config["drawables"].clone()
}

#[test]
fn a_kernel_keeping_orbital_canvases_hands_their_drawables_to_this_module_by_id() {
    let kernel = KernelApi::new(&canvas_program(), "c").unwrap();
    kernel.keep_scenes(r#"[{ "type": "canvas", "props": { "painter": "orbital", "mode": "2d" } }]"#).unwrap();
    kernel.dispatch("TaskCRUD", None, "INIT", None).unwrap();
    let answer = parsed(&kernel.dispatch("TaskCRUD", None, "CREATE", None).unwrap());
    let drawables = canvas_drawables(&answer);
    let id = drawables["$kept"].as_u64().unwrap_or_else(|| panic!("kept marker, got {drawables} in {answer}"));
    let list = kernel.kept(id).expect("the kernel holds its list");
    assert_eq!(serde_json::to_value(&list).unwrap()[0]["text"], json!("hi"));
}

#[test]
fn a_kept_list_an_expression_built_is_still_held_after_the_answer() {
    let mut schema: Value = serde_json::from_str(&canvas_program()).unwrap();
    let transitions = schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    let create = transitions.iter_mut().find(|t| t["event"] == "CREATE").unwrap();
    create["effects"][0][2]["drawables"] = json!(["array/concat",
        [{ "type": "draw-text", "id": "t", "text": "hi", "position": { "x": 1, "y": 1 } }],
        [{ "type": "draw-text", "id": "u", "text": "yo", "position": { "x": 2, "y": 2 } }]]);
    let kernel = KernelApi::new(&schema.to_string(), "c").unwrap();
    kernel.keep_scenes(r#"[{ "type": "canvas", "props": { "painter": "orbital", "mode": "2d" } }]"#).unwrap();
    kernel.dispatch("TaskCRUD", None, "INIT", None).unwrap();
    let answer = parsed(&kernel.dispatch("TaskCRUD", None, "CREATE", None).unwrap());
    let drawables = canvas_drawables(&answer);
    let id = drawables["$kept"].as_u64().unwrap_or_else(|| panic!("kept marker, got {drawables} in {answer}"));
    let list = kernel.kept(id).expect("the kernel holds the list its expression built");
    assert_eq!(serde_json::to_value(&list).unwrap()[1]["text"], json!("yo"));
}

#[test]
fn a_kept_list_is_read_only_through_the_kernel_that_holds_it() {
    let keeping = || {
        let kernel = KernelApi::new(&canvas_program(), "c").unwrap();
        kernel.keep_scenes(r#"[{ "type": "canvas", "props": { "painter": "orbital", "mode": "2d" } }]"#).unwrap();
        kernel.dispatch("TaskCRUD", None, "INIT", None).unwrap();
        kernel
    };
    let (holder, other) = (keeping(), keeping());
    let answer = parsed(&holder.dispatch("TaskCRUD", None, "CREATE", None).unwrap());
    let id = canvas_drawables(&answer)["$kept"].as_u64().expect("kept marker");
    assert_eq!(other.kept(id), None, "another kernel's number does not resolve");
    assert!(holder.kept(id).is_some(), "control: the holder reads its own list");
}

#[test]
fn control_a_kernel_that_keeps_nothing_writes_the_canvas_drawables_out() {
    let kernel = KernelApi::new(&canvas_program(), "c").unwrap();
    kernel.dispatch("TaskCRUD", None, "INIT", None).unwrap();
    let answer = parsed(&kernel.dispatch("TaskCRUD", None, "CREATE", None).unwrap());
    let drawables = canvas_drawables(&answer);
    assert_eq!(drawables[0]["text"], json!("hi"), "nothing declared, the drawables are written out: {drawables}");
    assert!(kernel.keep_scenes("{not json").is_err(), "edge: a malformed declaration is refused");
}

/// A meter whose clock moves 1 µs per reading, so each timed stage reads a known nonzero span.
struct Ticking(std::sync::atomic::AtomicU64);

impl orbital_core::cost::CostMeter for Ticking {
    fn now_ns(&self) -> u64 {
        self.0.fetch_add(1_000, std::sync::atomic::Ordering::SeqCst)
    }
    fn allocations(&self) -> (u64, u64) {
        (0, 0)
    }
}

fn first_dispatch_of(script: &Value) -> &Value {
    script["steps"].as_array().unwrap().iter().find(|s| s["op"] == "dispatch").expect("a dispatch step")
}

#[test]
fn a_dispatch_reports_its_kernel_run_and_its_encode_apart_with_the_answers_size() {
    let script = read_json(&embed_dir().join("scripts/basic-entity.json"));
    let schema = std::fs::read_to_string(embed_dir().join("resolved").join(format!("{}.json", script["schema"].as_str().unwrap()))).unwrap();
    let kernel = KernelApi::new(&schema, script["clientId"].as_str().unwrap()).unwrap();
    kernel.set_cost_meter(Some(std::sync::Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)))));
    assert_eq!(kernel.dispatch_stages(), None, "edge: nothing is reported before a dispatch");
    let d = first_dispatch_of(&script);
    let payload = d.get("payload").map(Value::to_string);
    let answer = kernel
        .dispatch(d["trait"].as_str().unwrap(), d.get("entityId").and_then(Value::as_str), d["event"].as_str().unwrap(), payload.as_deref())
        .unwrap();
    let stages = kernel.dispatch_stages().expect("a dispatch with a meter reports its stages");
    assert!(stages.run_ns > 0, "the kernel run is timed: {stages:?}");
    assert!(stages.encode_ns > 0, "the encode is timed apart from the run: {stages:?}");
    assert_eq!(stages.bytes, answer.len() as u64, "the size is the answer the host reads");
}

#[test]
fn control_a_kernel_without_a_meter_reports_no_stages() {
    let script = read_json(&embed_dir().join("scripts/basic-entity.json"));
    let schema = std::fs::read_to_string(embed_dir().join("resolved").join(format!("{}.json", script["schema"].as_str().unwrap()))).unwrap();
    let kernel = KernelApi::new(&schema, script["clientId"].as_str().unwrap()).unwrap();
    let d = first_dispatch_of(&script);
    let payload = d.get("payload").map(Value::to_string);
    let _ = kernel.dispatch(d["trait"].as_str().unwrap(), d.get("entityId").and_then(Value::as_str), d["event"].as_str().unwrap(), payload.as_deref());
    assert_eq!(kernel.dispatch_stages(), None, "no meter, no timing");
}

/// P-086 P0: the browser's own path (post, run, take) reports the port run and the take's encode apart, with the size of
/// the text the host reads; an empty take reports nothing new.
#[test]
fn p_086_a_port_run_and_its_take_report_their_stages_with_the_answers_size() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let kernel = KernelApi::new(&schema, "c").unwrap();
    kernel.set_cost_meter(Some(std::sync::Arc::new(Ticking(std::sync::atomic::AtomicU64::new(0)))));
    kernel.post(&json!({ "kind": "dispatch", "trait": "TaskCRUD", "event": "INIT", "payload": {} }).to_string()).unwrap();
    kernel.run(0);
    let text = kernel.take().unwrap();
    assert!(!parsed(&text).as_array().unwrap().is_empty(), "the run painted or asked something: {text}");
    let stages = kernel.dispatch_stages().expect("a metered take reports its stages");
    assert!(stages.run_ns > 0, "the port run is timed: {stages:?}");
    assert!(stages.encode_ns > 0, "the take's encode is timed apart: {stages:?}");
    assert_eq!(stages.bytes, text.len() as u64, "the size is the text the host reads");
    assert!(stages.read_ns > 0, "reading the posted message is timed: {stages:?}");
    assert_eq!(kernel.take().unwrap(), "[]", "edge: nothing left to take");
    assert_eq!(kernel.dispatch_stages(), Some(stages), "an empty take keeps the last stages");
}

#[test]
fn control_a_port_without_a_meter_reports_no_stages() {
    let schema = std::fs::read_to_string(embed_dir().join("resolved/basic-entity.json")).unwrap();
    let kernel = KernelApi::new(&schema, "c").unwrap();
    kernel.post(&json!({ "kind": "dispatch", "trait": "TaskCRUD", "event": "INIT", "payload": {} }).to_string()).unwrap();
    kernel.run(0);
    let _ = kernel.take().unwrap();
    assert_eq!(kernel.dispatch_stages(), None, "no meter, no timing");
}

/// Bytes per path, two levels into each out under its kind and three under any `response`.
fn p_086_parts(parts: &mut std::collections::BTreeMap<String, u64>, at: &str, value: &Value, depth: usize) {
    let limit = if at.contains(".response") { 7 } else { 3 };
    match value {
        Value::Object(fields) if depth < limit => {
            for (key, field) in fields {
                p_086_parts(parts, &format!("{at}.{key}"), field, depth + 1);
            }
        }
        Value::Array(items) if depth < limit && at.ends_with("s") => {
            for item in items {
                p_086_parts(parts, &format!("{at}[]"), item, depth + 1);
            }
        }
        _ => *parts.entry(at.to_string()).or_default() += value.to_string().len() as u64,
    }
}

/// Render effects by trait and effect head, frame ops by op and target field.
fn p_086_detail(parts: &mut std::collections::BTreeMap<String, u64>, out: &Value) {
    let responses = out["responses"].as_array().cloned().unwrap_or_default().into_iter().chain(out["seeds"].as_array().cloned().unwrap_or_default().into_iter().map(|s| s["response"].clone()));
    for response in responses {
        if let Some(by_trait) = response["clientEffectsByTrait"].as_object() {
            for (name, effects) in by_trait {
                for effect in effects.as_array().into_iter().flatten() {
                    let head = effect.get(0).and_then(Value::as_str).or_else(|| effect["type"].as_str()).unwrap_or("?");
                    let slot = effect.get(1).and_then(Value::as_str).unwrap_or("");
                    *parts.entry(format!("~fx {name} {head} {slot}")).or_default() += effect.to_string().len() as u64;
                }
            }
        }
        if let Some(by_trait) = response["clientEffectsByTrait"].as_array() {
            for fx in by_trait {
                let render = &fx["effect"][2];
                let body = if render.get("value").is_some() { &render["value"] } else { render };
                let slot = fx["effect"][1].as_str().unwrap_or("");
                let name = fx["traitName"].as_str().unwrap_or("?");
                *parts.entry(format!("~fx {name} {slot} total")).or_default() += fx.to_string().len() as u64;
                if let Some(items) = body["drawables"].as_array() {
                    for item in items {
                        let held = item.get("$held").is_some() && item.get("value").is_none();
                        *parts.entry(format!("~fx {name} {slot} drawable {}", if held { "ref" } else { "inline" })).or_default() += item.to_string().len() as u64;
                        *parts.entry(format!("~n {name} drawables {}", if held { "ref" } else { "inline" })).or_default() += 1;
                        if !held {
                            let id = item["id"].as_str().unwrap_or("").to_string();
                            let same = P086_SEEN.with(|seen| {
                                let mut seen = seen.borrow_mut();
                                let same = seen.get(&id) == Some(item);
                                if same && std::env::var("P086_SHAPE").is_ok() { println!("P086 sample unchanged {}", item.to_string().chars().take(500).collect::<String>()); }
                                if !same {
                                    if let (Some(Value::Object(before)), Value::Object(now)) = (seen.get(&id), item) {
                                        for (k, v) in now {
                                            if before.get(k) != Some(v) {
                                                *parts.entry(format!("~chg {k}")).or_default() += 1;
                                            }
                                        }
                                    }
                                }
                                seen.insert(id, item.clone());
                                same
                            });
                            *parts.entry(format!("~n inline {}", if same { "unchanged" } else { "changed" })).or_default() += 1;
                        }
                    }
                }
            }
        }
        for op in response["frames"]["ops"].as_array().into_iter().flatten() {
            let kind = op[0].as_str().unwrap_or("?");
            match op[1].as_object() {
                Some(frames) if kind == "set" || kind == "put" => {
                    for (frame, fields) in frames {
                        for (field, value) in fields.as_object().into_iter().flatten() {
                            if field == "paints" {
                                let map = if value.get("value").is_some() { &value["value"] } else { value };
                                for (key, paint) in map.as_object().into_iter().flatten() {
                                    let inner = if paint.get("value").is_some() { &paint["value"] } else { paint };
                                    let state = if paint.get("$held").is_some() && paint.get("value").is_none() { "ref" } else if paint.get("$held").is_some() { "first" } else { "inline" };
                                    *parts.entry(format!("~paint {state} {key}")).or_default() += paint.to_string().len() as u64;
                                    *parts.entry(format!("~n paint {state}")).or_default() += 1;
                                    if state != "ref" && std::env::var("P086_SHAPE").is_ok() { println!("P086 paint {key} {}", inner.to_string().chars().take(260).collect::<String>()); }
                                }
                            }
                            *parts.entry(format!("~op {kind} {frame}.{field}")).or_default() += value.to_string().len() as u64;
                        }
                    }
                }
                _ => *parts.entry(format!("~op {kind}")).or_default() += op.to_string().len() as u64,
            }
        }
        if std::env::var("P086_SHAPE").is_ok() {
            if let Some(op) = response["frames"]["ops"].get(0) { println!("P086 shape op {}", op.to_string().chars().take(300).collect::<String>()); }
            println!("P086 shape fx {}", response["clientEffectsByTrait"].to_string().chars().take(400).collect::<String>());
        }
    }
}

std::thread_local! {
    static P086_SEEN: std::cell::RefCell<std::collections::HashMap<String, Value>> = std::cell::RefCell::new(std::collections::HashMap::new());
    static P086_PARTS: std::cell::RefCell<std::collections::BTreeMap<String, u64>> = std::cell::RefCell::new(std::collections::BTreeMap::new());
    static P086_DUMPED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static P086_TAKE_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Runs what was posted at `now` and answers what the port asks (register refused, every leg `{ success: true }`), until
/// nothing is left; answers the outs' kinds and the bytes of text the host read.
fn p_086_drive(kernel: &KernelApi, now: u64, kinds: &mut std::collections::BTreeMap<String, u64>) -> u64 {
    let mut bytes = 0u64;
    for _ in 0..64 {
        kernel.run(now);
        let at = std::time::Instant::now();
        let text = kernel.take().unwrap();
        P086_TAKE_NS.with(|t| t.set(t.get() + at.elapsed().as_nanos() as u64));
        if let Ok(dir) = std::env::var("P086_DUMP") {
            if text.len() > 2 {
                let n = P086_DUMPED.with(|d| { d.set(d.get() + 1); d.get() });
                std::fs::write(format!("{dir}/answer-{n:05}.json"), &text).unwrap();
            }
        }
        bytes += text.len() as u64;
        let outs = parsed(&text);
        if std::env::var("P086_KEEP").is_ok() {
            for id in text.match_indices(r#""$kept":"#).filter_map(|(i, m): (usize, &str)| text[i + m.len()..].split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<u64>().ok())) {
                let kinds: Vec<String> = outs.as_array().map(|a| a.iter().filter_map(|o| o["kind"].as_str().map(str::to_string)).collect()).unwrap_or_default();
                println!("P086 kept {id} held={} in {kinds:?}", kernel.kept(id).is_some());
            }
        }
        let outs = outs.as_array().unwrap();
        if outs.is_empty() {
            break;
        }
        for out in outs {
            let kind = out["kind"].as_str().unwrap_or("?").to_string();
            P086_PARTS.with(|parts| p_086_parts(&mut parts.borrow_mut(), &kind, out, 0));
            P086_PARTS.with(|parts| p_086_detail(&mut parts.borrow_mut(), out));
            match kind.as_str() {
                "register" => {
                    kernel.post(&json!({ "kind": "registered", "answer": { "kind": "answered", "status": 404, "body": "" } }).to_string()).unwrap();
                }
                "post" => {
                    let body = json!({ "success": true }).to_string();
                    kernel.post(&json!({ "kind": "answer", "ask": out["ask"], "answer": { "kind": "answered", "status": 200, "body": body } }).to_string()).unwrap();
                }
                _ => {}
            }
            *kinds.entry(kind).or_default() += 1;
        }
    }
    bytes
}

fn p_086_print_parts(phase: &str) {
    let parts = P086_PARTS.with(|parts| std::mem::take(&mut *parts.borrow_mut()));
    let mut rows: Vec<_> = parts.into_iter().filter(|(k, n)| *n >= 2048 || k.starts_with("~n") || k.starts_with("~chg")).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    for (path, bytes) in rows.iter().filter(|(k, _)| k.starts_with("~n") || k.starts_with("~chg")) {
        println!("P086 count {phase} {bytes} {path}");
    }
    for (path, bytes) in rows.iter().take(24) {
        println!("P086 part {phase} {:>9.1} KB {path}", *bytes as f64 / 1024.0);
    }
}

/// Enters `page` at `route` and posts its mount, as the browser does for a first paint.
fn p_086_enter(kernel: &KernelApi, page: &Value, route: &str) {
    let traits: Vec<Value> = page["traits"].as_array().unwrap().iter().map(|t| t["ref"].clone()).collect();
    let entered = parsed(&kernel.enter(Some(route), "page", &Value::Array(traits).to_string()).unwrap());
    kernel.post(&json!({ "kind": "mount", "route": route, "seeds": entered["seeds"] }).to_string()).unwrap();
}

/// P-086: the measured workload. Opens a program's first page through the port as the browser does (enter, then mount),
/// starts a game (`TW_START`) and drags the board `P086_PANS` times (down, 30 moves 12 px apart at 16 ms, up), then
/// prints each phase's wall time and answer bytes. Run by hand: `P086_PROGRAM=<resolved trait-wars.json> cargo test -p
/// orbital-wasm --test wasm_api_session --release -- --ignored p_086_ --nocapture`; profile the test binary with samply.
#[test]
#[ignore = "tool: measures the trait-wars open and pan workload"]
fn p_086_trait_wars_open_and_pan_workload() {
    let path = std::env::var("P086_PROGRAM").expect("P086_PROGRAM names a resolved program");
    let pans: u64 = std::env::var("P086_PANS").ok().and_then(|n| n.parse().ok()).unwrap_or(20);
    let schema = std::fs::read_to_string(&path).unwrap();
    let program = parsed(&schema);
    let mut kinds = std::collections::BTreeMap::new();
    let mut now = 0u64;
    let started = std::time::Instant::now();
    let kernel = KernelApi::new(&schema, "tab").unwrap();
    if std::env::var("P086_KEEP").is_ok() {
        kernel.keep_scenes(r#"[{ "type": "canvas", "props": { "painter": "orbital", "mode": "2d" } }]"#).unwrap();
    }
    let tracing = std::env::var("P086_TRACE").is_ok();
    kernel.set_trace_on(tracing);
    let boot_ms = started.elapsed().as_secs_f64() * 1e3;
    let at = std::time::Instant::now();
    let open_allocs = p_086_allocs();
    p_086_enter(&kernel, &program["orbitals"][0]["pages"][0], "/");
    let open_bytes = p_086_drive(&kernel, now, &mut kinds);
    p_086_print_parts("open");
    let open_ms = at.elapsed().as_secs_f64() * 1e3;
    println!("P086 open done");
    for _ in 0..3 {
        now += 16;
        kernel.post(&json!({ "kind": "wake" }).to_string()).unwrap();
        p_086_drive(&kernel, now, &mut kinds);
    }
    println!("P086 after_open_wakes surface={} dialog={} preload={}", kernel.get_state("TraitWarsOrbitalSurface", None), kernel.get_state("Dialog", None), kernel.get_state("Preload", None));
    let at = std::time::Instant::now();
    kernel.post(&json!({ "kind": "dispatch", "trait": "Game", "event": "TW_START", "payload": {} }).to_string()).unwrap();
    let start_bytes = p_086_drive(&kernel, now, &mut kinds);
    let start_ms = at.elapsed().as_secs_f64() * 1e3;
    let pointer = |kind: &str, x: f64, y: f64| json!({ "kind": "dispatch", "trait": "Game", "event": "RASM_POINTER", "payload": { "kind": kind, "id": "board:hit", "x": x, "y": y } }).to_string();
    let open_allocs = p_086_allocs() - open_allocs;
    let at = std::time::Instant::now();
    let pan_allocs = p_086_allocs();
    let mut pan_bytes = 0u64;
    let mut moves = 0u64;
    for pan in 0..pans {
        let (x0, y0) = (400.0, 300.0 + (pan % 5) as f64 * 10.0);
        kernel.post(&pointer("down", x0, y0)).unwrap();
        pan_bytes += p_086_drive(&kernel, now, &mut kinds);
        for step in 1..=30u64 {
            now += 16;
            kernel.post(&pointer("move", x0 + 12.0 * step as f64, y0 + 6.0 * step as f64)).unwrap();
            kernel.post(&json!({ "kind": "wake" }).to_string()).unwrap();
            pan_bytes += p_086_drive(&kernel, now, &mut kinds);
            moves += 1;
        }
        kernel.post(&pointer("up", x0 + 360.0, y0 + 180.0)).unwrap();
        pan_bytes += p_086_drive(&kernel, now, &mut kinds);
    }
    let pan_ms = at.elapsed().as_secs_f64() * 1e3;
    let pan_allocs = p_086_allocs() - pan_allocs;
    p_086_print_parts("pan");
    println!("P086 open_allocs={open_allocs} pan_allocs={pan_allocs} per_move_allocs={}", pan_allocs as u64 / moves.max(1));
    println!("P086 boot_ms={boot_ms:.1} open_ms={open_ms:.1} open_kb={:.1} start_ms={start_ms:.1} start_kb={:.1}", open_bytes as f64 / 1024.0, start_bytes as f64 / 1024.0);
    println!("P086 pans={pans} moves={moves} pan_ms={pan_ms:.1} per_move_ms={:.3} pan_kb={:.1} per_move_kb={:.2}", pan_ms / moves as f64, pan_bytes as f64 / 1024.0, pan_bytes as f64 / 1024.0 / moves as f64);
    println!("P086 outs {kinds:?}");
    println!("P086 take_ms_total={:.1}", P086_TAKE_NS.with(|t| t.get()) as f64 / 1e6);
    if tracing {
        let items = parsed(&kernel.take_trace().unwrap());
        let mut by_event = std::collections::BTreeMap::<String, u64>::new();
        for item in items.as_array().unwrap() {
            let seed = item["dispatch"]["seed"].as_str().unwrap_or("?");
            let name = if seed.is_empty() {
                let o = &item["dispatch"]["outcomes"];
                let firsts: Vec<String> = o.as_array().map(|a| a.iter().take(2).map(|x| format!("{}:{}", x["trait"].as_str().unwrap_or("?"), x["event"].as_str().unwrap_or(x["transition"]["event"].as_str().unwrap_or("?")))).collect()).unwrap_or_default();
                format!("tick[{}]", firsts.join(" "))
            } else {
                seed.to_string()
            };
            *by_event.entry(name).or_default() += 1;
        }
        println!("P086 dispatches {by_event:?}");
    }
}

/// P-086: measures a page's first paint natively (`P086_ROUTE`, `P086_REPEAT` fresh kernels) so it can be profiled with samply.
#[test]
#[ignore = "tool: measures a page first paint"]
fn p_086_page_open_workload() {
    let path = std::env::var("P086_PROGRAM").expect("P086_PROGRAM names a resolved program");
    let route = std::env::var("P086_ROUTE").unwrap_or_else(|_| "/".to_string());
    let repeat: u64 = std::env::var("P086_REPEAT").ok().and_then(|n| n.parse().ok()).unwrap_or(20);
    let schema = std::fs::read_to_string(&path).unwrap();
    let program = parsed(&schema);
    let mut kinds = std::collections::BTreeMap::new();
    let page = program["orbitals"].as_array().unwrap().iter().flat_map(|o| o["pages"].as_array().unwrap()).find(|p| p["path"] == route.as_str()).expect("no page at P086_ROUTE");
    let mut times = Vec::new();
    for run in 0..repeat {
        let at = std::time::Instant::now();
        let allocs = p_086_allocs();
        let kernel = KernelApi::new(&schema, "tab").unwrap();
        let load_allocs = p_086_allocs() - allocs;
        p_086_enter(&kernel, page, &route);
        let bytes = p_086_drive(&kernel, 0, &mut kinds);
        let ms = at.elapsed().as_secs_f64() * 1e3;
        let allocs = p_086_allocs() - allocs;
        println!("P086 run={run} open_ms={ms:.1} open_kb={:.1} load_allocs={load_allocs} open_allocs={allocs}", bytes as f64 / 1024.0);
        times.push(ms);
    }
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    let min = times.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = times.iter().cloned().fold(0.0, f64::max);
    println!("P086 route={route} repeat={repeat} mean_ms={mean:.1} min_ms={min:.1} max_ms={max:.1}");
    println!("P086 outs {kinds:?}");
}

fn row_set_kernel(persistence: &str) -> KernelApi {
    let schema = json!({
        "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": {
                "name": "Ticket", "persistence": persistence,
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }],
                "read_policy": true
            },
            "traits": [{ "name": "Tickets", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Tickets" }] }]
        }]
    });
    KernelApi::new(&schema.to_string(), "resolve-rows").unwrap()
}

fn ticket_reference() -> String {
    json!({ "entityType": "Ticket", "ids": ["t1"], "total": 1, "query": {} }).to_string()
}

#[test]
fn a_reference_to_a_server_held_entity_is_refused_by_a_client_with_no_server() {
    let kernel = row_set_kernel("persistent");
    let error = kernel.resolve_rows(&ticket_reference()).unwrap_err();
    assert!(error.contains("held by a server"), "{error}");
    assert!(kernel.last_error().contains("held by a server"), "{}", kernel.last_error());
}

#[test]
fn control_a_reference_to_a_browser_held_entity_resolves_against_this_kernels_rows() {
    let kernel = row_set_kernel("runtime");
    kernel.seed("Ticket", &json!([{ "id": "t1", "title": "alpha" }]).to_string()).unwrap();
    let page = parsed(&kernel.resolve_rows(&ticket_reference()).unwrap());
    assert_eq!(page["rows"][0]["title"], "alpha", "{page}");
}
