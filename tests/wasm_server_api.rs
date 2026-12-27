//! The wasm-facing server API (`ServerApi`, what `Server` forwards to) drives a dispatch through its
//! I/O over JSON strings: start, answer what is asked, resume until done.

use orbital_core::runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_wasm::api::{install_language, ServerApi};
use orbital_wasm::stored::{StoreCapabilities, StoredServer};
use std::sync::Arc;
use serde_json::{json, Value};

fn schema() -> Value {
    let emit = json!({ "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } });
    json!({
        "name": "notes",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{
                "name": "Draft", "linkedEntity": "Note", "emits": [{ "event": "MOVED" }],
                "stateMachine": {
                    "states": [{ "name": "editing", "isInitial": true }, { "name": "saving" }, { "name": "saved" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "editing", "to": "saving", "event": "SAVE", "effects": [["persist", "create", "Note", { "id": "d1", "title": "draft" }, emit]] },
                        { "from": "saving", "to": "saved", "event": "SAVED" },
                        { "from": "saving", "to": "failed", "event": "SAVE_FAILED" }
                    ]
                }
            }, {
                "name": "Watcher", "linkedEntity": "Note",
                "listens": [{ "event": "MOVED", "source": { "kind": "trait", "trait": "Draft" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
            }]
        }]
    })
}

/// `Draft` on a `boot` page only: one program-wide instance, whichever session's event reaches it.
fn boot_draft(mut program: Value) -> Value {
    program["orbitals"][0]["pages"] = json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Draft" }] }]);
    program
}

#[test]
fn control_an_unnamed_callers_save_on_a_session_trait_leaves_the_programs_instance_alone() {
    let (server, _) = stored(&schema());
    let done = progress(&server.start("Main", &save()).unwrap());
    assert_eq!(done["response"]["states"]["Draft"], json!("saved"), "{done:#}");
    assert_eq!(server.api().get_state("Draft", None), "editing");
}

fn progress(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn answer(pending: &Value, create: &dyn Fn(&Value) -> Value, read: &dyn Fn(&Value) -> Value) -> Value {
    let request = &pending["request"];
    let result = match request["kind"].as_str().unwrap() {
        "createRow" => json!({ "kind": "row", "result": create(&request["data"]) }),
        "listRows" => json!({ "kind": "rows", "result": { "ok": [] } }),
        "readRow" => json!({ "kind": "row", "result": read(&request["id"]) }),
        other => panic!("unexpected request {other}"),
    };
    json!({ "id": pending["id"], "answer": result })
}

fn run(create: &dyn Fn(&Value) -> Value) -> (Value, ServerApi) {
    run_with_read(create, &|_| json!({"ok":null}))
}

fn run_with_read(create: &dyn Fn(&Value) -> Value, read: &dyn Fn(&Value) -> Value) -> (Value, ServerApi) {
    run_program(&boot_draft(schema()), create, read)
}

fn run_program(program: &Value, create: &dyn Fn(&Value) -> Value, read: &dyn Fn(&Value) -> Value) -> (Value, ServerApi) {
    let api = ServerApi::new(&program.to_string()).unwrap();
    let mut step = progress(
        &api.start(
            "Main",
            &json!({ "event": "SAVE", "targetTrait": "Draft" }).to_string(),
        )
        .unwrap(),
    );
    assert_eq!(api.in_flight(), 1);
    loop {
        match step["status"].as_str().unwrap() {
            "done" => return (step["response"].clone(), api),
            "await" => {
                let replies: Vec<Value> = step["requests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| answer(p, create, read))
                    .collect();
                step = progress(
                    &api.resume(
                        step["flight"].as_u64().unwrap(),
                        &Value::Array(replies).to_string(),
                    )
                    .unwrap(),
                );
            }
            other => panic!("unknown status {other}"),
        }
    }
}

#[test]
fn a_dispatch_runs_to_its_response_through_the_hosts_answers() {
    let writes = std::cell::Cell::new(0);
    let (response, api) = run(&|data| {
        writes.set(writes.get() + 1);
        json!({ "ok": data })
    });
    assert_eq!(writes.get(), 1);
    assert_eq!(response["success"], json!(true));
    assert_eq!(response["states"]["Draft"], json!("saved"), "{response:#}");
    assert_eq!(api.get_state("Draft", None), "saved");
    assert_eq!(api.in_flight(), 0);
}

#[test]
fn control_a_refused_write_takes_the_failure_path() {
    let writes = std::cell::Cell::new(0);
    let (response, api) = run(&|_| {
        writes.set(writes.get() + 1);
        json!({ "error": "disk full" })
    });
    assert_eq!(writes.get(), 1);
    assert_eq!(response["effectResults"][0]["error"], "disk full");
    assert_eq!(response["states"]["Draft"], json!("failed"));
    assert_eq!(api.get_state("Draft", None), "failed");
}

#[test]
fn control_a_store_read_error_is_not_treated_as_an_absent_row() {
    let writes = std::cell::Cell::new(0);
    let (response, _) = run_with_read(&|data| {
        writes.set(writes.get() + 1);
        json!({"ok":data})
    }, &|_| json!({"error":"store unavailable"}));
    assert_eq!(writes.get(), 0);
    assert_eq!(response["states"]["Draft"], "failed");
    assert_eq!(response["effectResults"][0]["error"], "store unavailable");
}

#[test]
fn a_failed_call_is_the_error_and_the_last_error() {
    let api = ServerApi::new(&schema().to_string()).unwrap();
    let err = api
        .start("Nowhere", &json!({ "event": "SAVE" }).to_string())
        .unwrap_err();
    assert_eq!((err.code, err.status, err.message.as_str()), ("ORBITAL_NOT_FOUND", 404, "Orbital not found: Nowhere"), "{err}");
    assert_eq!(api.last_error(), err.to_string());
    assert!(api.resume(7, "[]").is_err());
    assert!(ServerApi::new(r#"{"name":"Empty","orbitals":[]}"#).is_err());
}

#[test]
fn the_mount_is_set_by_json() {
    let api = ServerApi::new(&schema().to_string()).unwrap();
    api.mount(r#"["Draft"]"#).unwrap();
    api.remount(r#"[]"#).unwrap();
    assert!(api.mount("not json").is_err());
}

#[test]
fn a_malformed_language_bundle_is_refused_with_its_code() {
    let err = install_language("{}").unwrap_err();
    assert!(err.starts_with("ORB_LANGUAGE_DATA_INVALID"), "{err}");
    assert!(err.contains("missing `core`"), "{err}");
    assert!(install_language("not json").is_err());
}

#[test]
fn the_mount_ledger_is_driven_by_json_and_a_bad_list_is_refused() {
    let api = ServerApi::new(&schema().to_string()).unwrap();
    api.mount_client("tab-1", "Main", r#"["Draft"]"#).unwrap();
    api.unmount_client("tab-1", "Main", r#"["Draft"]"#).unwrap();
    api.release_client("tab-1");
    let err = api.mount_client("tab-1", "Main", "not json").unwrap_err();
    assert_eq!(api.last_error(), err);
}

#[test]
fn the_tick_relay_is_gone_a_stamped_request_relays_nothing() {
    let api = ServerApi::new(&schema().to_string()).unwrap();
    let stamped = |x: u32| json!({ "event": "MOVED", "payload": x, "clientId": "tab-1", "tick": "beat", "targetTrait": "Watcher", "sourceTrait": "Draft" }).to_string();
    let mount = json!({ "event": "INIT", "clientId": "tab-1", "mount": [{ "trait": "Watcher", "event": "INIT" }] }).to_string();
    let finish = |request: &str| {
        let mut step = progress(&api.start("Main", request).unwrap());
        while step["status"] == "await" {
            let replies: Vec<Value> =
                step["requests"].as_array().unwrap().iter().map(|p| answer(p, &|_| json!({"ok":null}), &|_| json!({"ok":null}))).collect();
            step = progress(&api.resume(step["flight"].as_u64().unwrap(), &Value::Array(replies).to_string()).unwrap());
        }
        assert_eq!(step["status"], "done", "{step:#}");
    };
    finish(&mount);
    finish(&stamped(1));
    finish(&stamped(2));
    let woke: Value = serde_json::from_str(&api.wake(50).unwrap()).unwrap();
    assert_eq!(woke["relayed"], json!([]), "{woke:#}");
    assert!(woke["ticks"].is_object());
}

#[test]
fn os_allows_answers_the_programs_grants_and_a_control_is_refused() {
    let mut program = schema();
    program["osGrants"] = json!({ "exec": ["/usr/bin/git"], "fs": [{ "glob": "/data/**", "modes": ["read"] }] });
    let api = ServerApi::new(&program.to_string()).unwrap();
    let allows = |need: Value| api.os_allows(&need.to_string(), None);
    assert_eq!(allows(json!({"need":"exec","command":"/usr/bin/git"})), Ok(true));
    assert_eq!(allows(json!({"need":"exec","command":"/usr/bin/rm"})), Ok(false));
    assert_eq!(allows(json!({"need":"fs","path":"/data/a/b","mode":"read"})), Ok(true));
    assert_eq!(allows(json!({"need":"fs","path":"/data/a","mode":"write"})), Ok(false));
    assert_eq!(allows(json!({"need":"fs","path":"/data/../etc","mode":"read"})), Ok(false));
    assert!(allows(json!({"need":"nope"})).is_err());
    assert!(orbital_core::embed::os_glob_matches("/data/**", "/data/x/y"));
    assert!(!orbital_core::embed::os_glob_matches("/data/*", "/data/x/y"));
}

#[test]
fn os_allows_answers_the_calling_orbitals_grants_and_a_sibling_is_refused() {
    let mut program = schema();
    program["orbitals"][0]["osGrants"] = json!({ "exec": ["/usr/bin/git"] });
    let mut sibling = program["orbitals"][0].clone();
    sibling["name"] = json!("Other");
    sibling["entity"]["name"] = json!("Memo");
    sibling["traits"][0]["name"] = json!("OtherDraft");
    sibling["traits"][0]["linkedEntity"] = json!("Memo");
    sibling.as_object_mut().unwrap().remove("osGrants");
    program["orbitals"].as_array_mut().unwrap().push(sibling);
    let api = ServerApi::new(&program.to_string()).unwrap();
    let git = json!({"need":"exec","command":"/usr/bin/git"}).to_string();
    assert_eq!(api.os_allows(&git, Some("Main")), Ok(true));
    assert_eq!(api.os_allows(&git, Some("Other")), Ok(false));
    assert_eq!(api.os_allows(&git, None), Ok(false), "no orbital named: the app level alone");

    program["osGrants"] = json!({ "exec": ["/usr/bin/git"] });
    let app_level = ServerApi::new(&program.to_string()).unwrap();
    assert_eq!(app_level.os_allows(&git, Some("Other")), Ok(true), "control: an app-level grant answers every orbital");
}

#[test]
fn egress_allows_answers_the_programs_declared_origins_and_a_control_is_refused() {
    let mut program = schema();
    program["egress"] = json!(["https://auth.example.com"]);
    let api = ServerApi::new(&program.to_string()).unwrap();
    assert!(api.egress_allows("https://auth.example.com/token"));
    assert!(!api.egress_allows("https://evil.example.com/token"));
    assert!(!api.egress_allows("http://auth.example.com/token"));
    assert!(!ServerApi::new(&schema().to_string()).unwrap().egress_allows("https://auth.example.com/token"));
}

#[test]
fn a_browser_host_matches_tab_urls_with_the_kernels_one_rule() {
    use orbital_core::embed::tab_url_matches;
    assert!(tab_url_matches("https://*.example.com/*", "https://www.example.com/a?b=1"));
    assert!(tab_url_matches("<all_urls>", "https://anything.test/"));
    assert!(!tab_url_matches("https://example.com/*", "http://example.com/"));
    assert!(!tab_url_matches("https://*.example.com/*", "https://badexample.com/"));
    assert!(!tab_url_matches("not a pattern", "https://example.com/"));
}

#[test]
fn a_host_parses_a_dispatch_request_with_the_kernels_typed_parse() {
    use orbital_wasm::api::parse_event_request;
    let options = json!({ "event": "SAVE", "targetTrait": "Draft", "entityId": "" }).to_string();
    let parsed: Value = serde_json::from_str(&parse_event_request("{\"n\":\"x\"}", &options).unwrap()).unwrap();
    assert_eq!(parsed, json!({ "event": "SAVE", "payload": { "n": "x" }, "targetTrait": "Draft" }));
    let viewer = json!({ "event": "SAVE", "viewer": { "id": "u1" } }).to_string();
    let retired = parse_event_request("{}", &viewer).unwrap_err();
    assert!(retired.contains("`viewer` is retired"), "{retired}");
    let refused = parse_event_request("{}", "{}").unwrap_err();
    assert!(refused.starts_with("program/dispatch: not an event request: "), "{refused}");
}

fn stored(program: &Value) -> (StoredServer, Arc<InMemoryEntityCache>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let source: Arc<dyn EntitySource> = cache.clone();
    (StoredServer::new(&program.to_string(), source, StoreCapabilities { query: None, write: None }).unwrap(), cache)
}

#[test]
fn a_stored_server_reads_a_program_nested_past_serde_jsons_default_depth() {
    let mut program = schema();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["guard"] = (0..200).fold(json!(true), |guard, _| json!(["not", guard]));
    ServerApi::new(&program.to_string()).expect("control: the server itself reads it");
    stored(&program);
}

fn save() -> String {
    json!({ "event": "SAVE", "targetTrait": "Draft" }).to_string()
}

#[test]
fn a_stored_server_answers_its_own_row_asks_and_finishes_in_one_call() {
    let (server, cache) = stored(&schema());
    let done = progress(&server.start("Main", &save()).unwrap());
    assert_eq!(done["status"], "done", "{done:#}");
    assert_eq!(done["response"]["states"]["Draft"], json!("saved"), "{done:#}");
    assert_eq!(cache.list("notes").unwrap().len(), 1, "the row is in the store the ask named");
    assert_eq!(server.api().in_flight(), 0);
}

fn with_host_ask(mut program: Value) -> Value {
    let transition = &mut program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0];
    transition["effects"].as_array_mut().unwrap().push(json!([
        "browser/prompt", "hi", "{\"type\":\"object\"}", { "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } }
    ]));
    program
}

#[test]
fn control_a_stored_server_leaves_the_hosts_asks_to_the_host() {
    let (server, cache) = stored(&with_host_ask(schema()));
    let waiting = progress(&server.start("Main", &save()).unwrap());
    assert_eq!(waiting["status"], "await", "{waiting:#}");
    let kinds: Vec<&str> = waiting["requests"].as_array().unwrap().iter().map(|r| r["request"]["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["prompt"], "only the host's ask is listed");
    assert_eq!(cache.list("notes").unwrap().len(), 1, "the row was written before the host was asked");
    let id = waiting["requests"][0]["id"].clone();
    let reply = json!([{ "id": id, "answer": { "kind": "prompt", "result": { "ok": "{}" } } }]);
    let done = progress(&server.resume(waiting["flight"].as_u64().unwrap(), &reply.to_string()).unwrap());
    assert_eq!(done["status"], "done", "{done:#}");
    assert_eq!(server.api().in_flight(), 0);
}

#[test]
fn a_stored_server_answers_a_list_of_its_entity_without_the_host_seeing_a_row_ask() {
    let mut program = schema();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
        json!([["fetch", "Note", { "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } }]]);
    let (server, _) = stored(&program);
    let done = progress(&server.start("Main", &save()).unwrap());
    assert_eq!(done["status"], "done", "the host was asked something: {done:#}");
    assert_eq!(server.api().in_flight(), 0);
}

#[test]
fn a_stored_server_refuses_an_unknown_flight() {
    let (server, _) = stored(&schema());
    assert!(server.resume(9, "[]").is_err());
    assert!(!server.abandon(9));
}

#[test]
fn the_installed_language_exports_as_a_bundle_a_host_without_node_modules_installs() {
    let bundle = orbital_core::language_data::language_bundle_json().unwrap();
    let value: Value = serde_json::from_str(&bundle).unwrap();
    assert!(value["core"]["themes"].as_array().is_some_and(|t| !t.is_empty()));
    assert!(value["std"]["operators"].is_object() || value["std"]["operators"].is_array());
    let (language, operators, packs) = orbital_core::language_data::parse_language_bundle(&bundle, orbital_core::language_data::running_version()).unwrap();
    let installed = orbital_core::language_data::language_data().unwrap();
    assert_eq!(language.core_version, installed.core_version);
    assert_eq!(language.themes.len(), installed.themes.len());
    assert_eq!(operators.std_version, orbital_core::language_data::operator_data().unwrap().std_version);
    assert_eq!(packs.len(), orbital_core::i18n::packs::vocabulary_packs().unwrap().len());
    install_language(&bundle).unwrap();

    let mut tampered = value.clone();
    tampered["std"][orbital_core::language_data::LANGUAGE_RANGE_FIELD] = json!("^99");
    let err = install_language(&tampered.to_string()).unwrap_err();
    assert!(err.starts_with("ORB_LANGUAGE_DATA_INCOMPATIBLE"), "control: a std bundle for another language is refused: {err}");
}

#[test]
fn the_managed_program_is_set_by_json_and_a_malformed_one_is_refused() {
    let api = ServerApi::new(&schema().to_string()).unwrap();
    api.set_managed_program(r#"{"name":"shop","orbitals":[]}"#).unwrap();
    let err = api.set_managed_program("not json").unwrap_err();
    assert!(err.contains("program_json"), "{err}");
}

fn endpoint_program() -> Value {
    json!({
        "name": "endpoints",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "ViewT", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "a", "isInitial": true }], "transitions": [{ "from": "a", "to": "a", "event": "INIT", "effects": [] }] } },
                { "name": "HttpT", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "a", "isInitial": true }], "transitions": [{ "from": "a", "to": "a", "event": "INIT", "effects": [] }] } }
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "ViewT" }] },
                { "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "HttpT" }] }
            ]
        }]
    })
}

#[test]
fn the_boot_requests_are_the_kernels_for_the_side_one_batch_per_orbital_and_never_a_route_trait() {
    let api = ServerApi::new(&endpoint_program().to_string()).unwrap();
    let server: Value = serde_json::from_str(&api.boot_requests("server").unwrap()).unwrap();
    assert_eq!(server.as_array().map(Vec::len), Some(1), "{server}");
    assert_eq!(server[0]["orbital"], json!("Main"));
    assert_eq!(server[0]["request"]["mount"], json!([{ "trait": "HttpT", "event": "INIT" }]));
    assert_eq!(server[0]["request"]["event"], json!("INIT"));
}

#[test]
fn control_the_process_side_boots_no_http_trait_and_an_unknown_side_is_refused() {
    let api = ServerApi::new(&endpoint_program().to_string()).unwrap();
    assert_eq!(api.boot_requests("process").unwrap(), "[]");
    let route: Value = serde_json::from_str(&api.route_mounts("/").unwrap()).unwrap();
    assert_eq!(route, json!([{ "trait": "ViewT", "event": "INIT" }]));
    assert!(api.boot_requests("everywhere").is_err());
    assert!(api.last_error().contains("parse side"));
}

#[test]
fn a_kernel_opening_a_route_gets_only_that_routes_traits_and_the_client_side_boots_none() {
    let kernel = orbital_wasm::api::KernelApi::new(&endpoint_program().to_string(), "c1").unwrap();
    let route: Value = serde_json::from_str(&kernel.route_mounts("/").unwrap()).unwrap();
    assert_eq!(route, json!([{ "trait": "ViewT", "event": "INIT" }]));
    assert_eq!(kernel.route_mounts("/missing").unwrap(), "[]");
    assert_eq!(kernel.boot_mounts("client").unwrap(), "[]");
}

#[test]
fn the_page_circuit_is_the_kernels_for_the_server_and_kernel_apis() {
    let program = endpoint_program().to_string();
    let api = ServerApi::new(&program).unwrap();
    let kernel = orbital_wasm::api::KernelApi::new(&program, "c1").unwrap();
    let by_route: Value = serde_json::from_str(&api.page_circuit(None, Some("/")).unwrap()).unwrap();
    assert_eq!(by_route["page"], "Home");
    assert_eq!(by_route["notFound"], false);
    assert_eq!(by_route["mounts"], json!([{ "trait": "ViewT", "event": "INIT" }]));
    assert_eq!(by_route["orbitalByTrait"], json!({ "ViewT": "Main" }));
    let by_name: Value = serde_json::from_str(&kernel.page_circuit(Some("Home"), None).unwrap()).unwrap();
    assert_eq!(by_name["page"], "Home");
    assert_eq!(by_name["linkedEntityByTrait"], json!({ "ViewT": "Note" }));
}

#[test]
fn control_an_unknown_page_is_refused_and_recorded() {
    let program = endpoint_program().to_string();
    let api = ServerApi::new(&program).unwrap();
    assert!(api.page_circuit(Some("Nope"), None).is_err());
    assert!(api.last_error().contains("unknown page: Nope"));
    let kernel = orbital_wasm::api::KernelApi::new(&program, "c1").unwrap();
    assert!(kernel.page_circuit(Some("Nope"), None).unwrap_err().contains("unknown page"));
}

#[test]
fn the_trait_surface_is_the_kernels_for_the_kernel_api() {
    let program = endpoint_program().to_string();
    let kernel = orbital_wasm::api::KernelApi::new(&program, "c1").unwrap();
    let surface: Value = serde_json::from_str(&kernel.contract_query(r#"{"kind":"traitSurface","trait":"ViewT"}"#).unwrap()).unwrap();
    assert_eq!(surface["orbital"], "Main");
    assert_eq!(surface["entity"], "Note");
    assert_eq!(surface["initial"], "a");
    let server = ServerApi::new(&program).unwrap();
    let served: Value = serde_json::from_str(&server.contract_query(r#"{"kind":"traitSurface","trait":"ViewT"}"#).unwrap()).unwrap();
    assert_eq!(surface, served);
}

#[test]
fn control_an_unknown_trait_surface_is_refused_and_recorded_on_the_kernel_api() {
    let kernel = orbital_wasm::api::KernelApi::new(&endpoint_program().to_string(), "c1").unwrap();
    let err = kernel.contract_query(r#"{"kind":"traitSurface","trait":"Nope"}"#).unwrap_err();
    assert_eq!(kernel.last_error(), err);
    assert!(kernel.contract_query("{not json").is_err());
}

fn lambda_effects() -> Value {
    serde_json::from_str(r#"[
        ["set", "@entity.id", "me"],
        ["set", "@entity.ok", ["validate/email", "a@b.co"]],
        ["set", "@entity.mood", ["if", ["=", ["object/get", ["default", ["array/first", "@payload.data"], {}], "mood", ""], ""], "calm", ["object/get", ["default", ["array/first", "@payload.data"], {}], "mood"]]],
        ["set", "@entity.trusted", ["object/get", ["default", ["array/first", "@payload.data"], {}], "trustedChannels", []]],
        ["emit", "MOOD_SET", { "mood": "@entity.mood", "hide": ["object/get", ["default", ["array/find", ["list", { "name": "a" }], ["fn", "m", ["=", ["object/get", "@m", "name"], "@entity.mood"]]], {}], "hide", []], "paused": ["object/get", ["default", ["array/first", "@payload.data"], {}], "paused", false] }],
        ["render-ui", "main", { "type": "stack", "children": [
            { "type": "page-header", "title": "Feed", "icon": "leaf" },
            { "type": "stack", "children": ["array/map", ["list", { "name": "a" }], ["fn", "m", { "type": "button", "label": ["object/get", "@m", "name"], "action": "CHOOSE_MOOD", "actionPayload": { "mood": ["object/get", "@m", "name"] }, "variant": ["if", ["=", ["object/get", "@m", "name"], "@entity.mood"], "primary", "ghost"] }]] },
            { "type": "typography", "content": ["str/concat", "Hiding ", ["str/join", ["object/get", ["default", ["array/find", ["list", { "name": "a" }], ["fn", "m", ["=", ["object/get", "@m", "name"], "@entity.mood"]]], {}], "hide", []], ", "]] }
        ] }]
    ]"#).unwrap()
}

fn lambda_program() -> Value {
    json!({
        "name": "lambdas",
        "typeContractVersion": 1,
        "_metadata": { "dispatchFacts": { "busExcluded": [], "targetOptions": [] }, "protocols": [{ "name": "route", "address": null, "viewer": false, "grant": null, "side": "client" }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Pick", "linkedEntity": "Note",
                "emits": [
                    { "event": "PROFILE_LOADED", "payloadSchema": [{ "name": "data", "type": "array", "items": { "type": "Note" } }] },
                    { "event": "MOOD_SET", "payloadSchema": [{ "name": "mood", "type": "string" }, { "name": "hide", "type": "array", "items": { "type": "string" } }, { "name": "paused", "type": "boolean" }] }
                ],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "picked" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "PICK", "effects": [["fetch", "Note", { "emit": { "success": "PROFILE_LOADED", "failure": "PROFILE_FAILED" } }]] },
                        { "from": "idle", "to": "picked", "event": "PROFILE_LOADED", "effects": lambda_effects() }
                    ]
                }
            }]
        }]
    })
}

const NO_LANGUAGE_CHILD: &str = "ORBITAL_WASM_TEST_NO_LANGUAGE";

fn pick(api: &ServerApi) -> Result<String, String> {
    let mut step = api.start("Main", &json!({ "event": "PICK", "targetTrait": "Pick" }).to_string())?;
    loop {
        let value = progress(&step);
        if value["status"] != "await" {
            return Ok(step);
        }
        let replies: Vec<Value> = value["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pending| answer(pending, &|data| json!({ "ok": data }), &|_| json!({ "ok": { "id": "singleton" } })))
            .collect();
        step = api.resume(value["flight"].as_u64().unwrap(), &Value::Array(replies).to_string())?;
    }
}

#[test]
fn without_a_language_bundle_boot_answers_the_typed_error_and_a_server_boots_once_it_is_installed() {
    if std::env::var_os(NO_LANGUAGE_CHILD).is_none() {
        let empty = std::env::temp_dir().join(format!("orbital-wasm-no-language-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let bundle = empty.with_extension("bundle.json");
        std::fs::write(&bundle, orbital_core::language_data::language_bundle_json().unwrap()).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .arg("without_a_language_bundle_boot_answers_the_typed_error_and_a_server_boots_once_it_is_installed")
            .env(NO_LANGUAGE_CHILD, &bundle)
            .env("HOME", &empty)
            .env("USERPROFILE", &empty)
            .current_dir(&empty)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&empty).ok();
        std::fs::remove_file(&bundle).ok();
        assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let refused = format!("{:?}", ServerApi::new(&lambda_program().to_string()).err().expect("no bundle: boot is refused"));
    assert!(refused.contains("NotInstalled"), "{refused}");
    let bundle = std::env::var_os(NO_LANGUAGE_CHILD).expect("the parent passes the bundle's path");
    install_language(&std::fs::read_to_string(bundle).unwrap()).unwrap();
    let api = ServerApi::new(&lambda_program().to_string()).expect("the bundle installed: the same process boots");
    assert_eq!(progress(&pick(&api).unwrap())["status"], "done");
}

#[test]
fn control_the_same_lambda_program_runs_with_the_language_installed() {
    let bundle = orbital_core::language_data::language_bundle_json().unwrap();
    install_language(&bundle).unwrap();
    let api = ServerApi::new(&lambda_program().to_string()).unwrap();
    let step = progress(&pick(&api).unwrap());
    assert_eq!(step["status"], "done", "{step:#}");
    assert_eq!(step["response"]["states"]["Pick"], json!("picked"), "{step:#}");
}

fn handoff_program() -> Value {
    let machine = |arms: Value| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": arms });
    json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Source", "linkedEntity": "Job", "emits": [{ "event": "OUTSIDE", "scope": "external" }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                      ["emit", "HANDOFF", { "blob": "server-only-payload" }],
                      ["emit", "PAINT", { "label": "for-the-client" }],
                      ["emit", "OUTSIDE", {}]] }])) },
                { "name": "Sink", "linkedEntity": "Job",
                  "listens": [{ "event": "HANDOFF", "triggers": "TAKE", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "TAKE", "effects": [] }])) },
                { "name": "Painter", "linkedEntity": "Job", "dispatch": "client",
                  "listens": [{ "event": "PAINT", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [] }])) }
            ]
        }]
    })
}

/// `GO` to `trait_name` from the program's own door, asking the answer's browser view when `wire`.
fn go(api: &ServerApi, trait_name: &str, wire: bool) -> Value {
    let request = json!({ "event": "GO", "targetTrait": trait_name }).to_string();
    let caller = json!({ "input": false, "wire": wire, "client": false }).to_string();
    let step = progress(&api.start_as("Main", &request, &caller).unwrap());
    assert_eq!(step["status"], "done", "{step:#}");
    step["response"].clone()
}

fn emitted_by(api: &ServerApi, view: bool) -> Vec<String> {
    let answered = go(api, "Source", view);
    let response = if view { answered["clientView"].clone() } else { answered };
    response["emittedEvents"].as_array().unwrap().iter().map(|e| e["event"].as_str().unwrap().to_string()).collect()
}

#[test]
fn g_orbital_shell_typescript_143_client_view_drops_an_emit_only_server_traits_listen_to() {
    let api = ServerApi::new(&handoff_program().to_string()).unwrap();
    let names = emitted_by(&api, true);
    assert!(!names.contains(&"HANDOFF".to_string()), "{names:?}");
    assert!(names.contains(&"PAINT".to_string()) && names.contains(&"OUTSIDE".to_string()), "{names:?}");
}

#[test]
fn control_the_full_response_keeps_the_server_only_emit_and_a_bad_response_is_refused() {
    let api = ServerApi::new(&handoff_program().to_string()).unwrap();
    assert!(emitted_by(&api, false).contains(&"HANDOFF".to_string()));
    let err = api.browser_completion_payload("Source", "{not json").unwrap_err();
    assert_eq!(api.last_error(), err);
}

/// The ids of the emitted `Job` rows a wire answer's view keeps, under a rule that reads open rows only.
fn viewed_row_ids(rows: Value) -> Vec<String> {
    let mut program = handoff_program();
    program["orbitals"][0]["entity"]["read_policy"] = json!(["=", "@entity.open", true]);
    program["orbitals"][0]["entity"]["fields"] = json!([{ "name": "id", "type": "string" }, { "name": "open", "type": "boolean" }]);
    program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({
        "name": "Lister", "linkedEntity": "Job",
        "emits": [{ "event": "LOADED", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Job" }] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "LOADED", { "data": rows }]] }] }
    }));
    let api = ServerApi::new(&program.to_string()).unwrap();
    let response = go(&api, "Lister", true);
    let loaded = response["clientView"]["emittedEvents"].as_array().unwrap().iter().find(|e| e["event"] == "LOADED").expect("the external emit stays").clone();
    loaded["payload"]["data"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn client_view_removes_a_row_the_client_may_not_read() {
    assert_eq!(viewed_row_ids(json!([{ "id": "shut", "open": false }, { "id": "open", "open": true }])), ["open"]);
}

#[test]
fn control_client_view_keeps_every_row_the_client_may_read() {
    assert_eq!(viewed_row_ids(json!([{ "id": "a", "open": true }, { "id": "b", "open": true }])), ["a", "b"]);
}

#[test]
fn g_orbital_shell_typescript_143_a_server_trait_completion_carries_no_payload_to_the_browser() {
    let api = ServerApi::new(&handoff_program().to_string()).unwrap();
    assert_eq!(progress(&api.browser_completion_payload("Source", r#"{"text":"big"}"#).unwrap()), Value::Null);
}

fn store_driver_program() -> Value {
    let machine = json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [] });
    json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Viewer", "linkedEntity": "Note", "dispatch": "client", "stateMachine": machine }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Rows",
            "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun", "stateMachine": machine }]
        }]
    })
}

#[test]
fn a_store_driver_orbitals_trait_is_not_browser_run() {
    let api = ServerApi::new(&store_driver_program().to_string()).unwrap();
    assert!(!api.browser_runs("RowsDriver"));
}

#[test]
fn control_a_client_trait_is_browser_run() {
    let api = ServerApi::new(&store_driver_program().to_string()).unwrap();
    assert!(api.browser_runs("Viewer"));
}

#[test]
fn control_a_client_trait_completion_keeps_its_payload() {
    let api = ServerApi::new(&handoff_program().to_string()).unwrap();
    assert_eq!(progress(&api.browser_completion_payload("Painter", r#"{"text":"big"}"#).unwrap()), json!({ "text": "big" }));
}

#[test]
fn kv_requests_are_checked_and_scans_ordered_by_the_kernel() {
    use orbital_wasm::api::{kv_check_request, kv_order_scan};
    let bad = kv_check_request("kv/get", r#"["../x","k"]"#).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&bad).unwrap()["error"]["kind"], "invalid");
    let scan = kv_check_request("kv/scan", r#"["rows","p",2]"#).unwrap();
    let scan: Value = serde_json::from_str(&scan).unwrap();
    assert_eq!(scan["ok"]["mode"], "read");
    assert_eq!(scan["ok"]["action"], json!({ "kind": "scan", "prefix": "p", "limit": 2 }));
    let batch = kv_check_request("kv/batch", r#"["rows",[{"kind":"put","key":"a","value":1},{"kind":"delete","key":"b"}]]"#).unwrap();
    let batch: Value = serde_json::from_str(&batch).unwrap();
    assert_eq!(batch["ok"]["mode"], "write");
    assert_eq!(batch["ok"]["action"]["ops"].as_array().unwrap().len(), 2);
    let entries = r#"[{"key":"￿","value":1},{"key":"𐀀","value":2},{"key":"b","value":3},{"key":"a","value":4}]"#;
    let ordered: Value = serde_json::from_str(&kv_order_scan(entries, "", Some(3)).unwrap()).unwrap();
    let keys: Vec<&str> = ordered.as_array().unwrap().iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(keys, vec!["a", "b", "\u{FFFF}"]);
    assert_eq!(ordered[0], json!({ "key": "a", "value": 4 }));
}

#[test]
fn lolo_source_is_lexed_and_localized_by_the_kernel() {
    use orbital_wasm::api::{lex_lolo, localize_lolo, localize_map, localize_orb};
    let tokens: Value = serde_json::from_str(&lex_lolo("(set @entity.title \"x\")").unwrap()).unwrap();
    assert!(tokens.as_array().unwrap().iter().any(|t| t["kind"] == "sigil" && t["text"] == "entity.title"));
    let source = "app A \"1\"\n";
    assert_eq!(localize_lolo(source, "en").unwrap(), source);
    assert!(localize_lolo(source, "zz").is_err());
    let map: Value = serde_json::from_str(&localize_map("en").unwrap()).unwrap();
    assert_eq!(map["app"], "app");
    let orb: Value = serde_json::from_str(&localize_orb(r#"{"orbitals":[]}"#, "en").unwrap()).unwrap();
    assert_eq!(orb, json!({ "orbitals": [] }));
}

#[test]
fn the_kernel_keeps_a_hook_open_while_a_background_tick_runs_and_settles_it_when_the_answer_event_is_emitted() {
    let route = json!({ "name": "hook", "orbital": "Main", "trait": "Draft", "event": "SAVE", "answer": "HOOK_DONE" });
    let heard = || std::sync::mpsc::channel::<Value>();
    let hold = |api: &ServerApi, emitted: Value, told: std::sync::mpsc::Sender<Value>| {
        let answered = Box::new(move |answer: Result<String, String>| drop(told.send(serde_json::from_str(&answer.unwrap()).unwrap())));
        api.inbound_hold(&json!({ "route": route, "emitted": emitted }).to_string(), 0, answered).unwrap()
    };
    let settle = |api: &ServerApi, emitted: Value| api.inbound_settle(&json!({ "emitted": emitted }).to_string(), 0).unwrap();
    let failed = |api: &ServerApi, emitted: Value| api.inbound_settle(&json!({ "emitted": emitted, "failure": "tick broke" }).to_string(), 0).unwrap();
    let mut program = boot_draft(schema());
    program["orbitals"][0]["traits"][0]["ticks"] = json!([{ "name": "poll", "interval": 1000, "runsInBackground": true, "appliesTo": ["saved"], "effects": [["set", "@entity.title", "polled"]] }]);
    let (response, api) = run_program(&program, &|data| json!({ "ok": data }), &|_| json!({"ok":null}));
    assert_eq!(response["states"]["Draft"], json!("saved"), "the hook's event leaves Draft in saved: {response:#}");
    api.drive_due(0).unwrap();
    let (told, answer) = heard();
    hold(&api, json!([]), told);
    assert!(answer.try_recv().is_err(), "unanswered with a background tick in its state, the kernel keeps it open");
    settle(&api, json!([]));
    assert!(answer.try_recv().is_err(), "a wake that emitted nothing leaves it open");
    failed(&api, json!([{ "event": "HOOK_DONE", "payload": { "ok": true } }]));
    let settled = answer.try_recv().expect("the answer event closes the open delivery");
    assert!(!settled.to_string().contains("tick broke"), "an answer wins over another tick's failure: {settled}");
    let (told, answer) = heard();
    hold(&api, json!([]), told);
    failed(&api, json!([]));
    let unanswered = answer.try_recv().expect("a failed tick closes what nothing answered");
    assert!(unanswered.to_string().contains("tick broke"), "with its reason: {unanswered}");
    let (told, answer) = heard();
    hold(&api, json!([{ "event": "HOOK_DONE", "payload": { "ok": true } }]), told);
    assert!(answer.try_recv().is_ok(), "an answer already emitted is answered at once");
    let (quiet, _) = stored(&schema());
    assert_eq!(progress(&quiet.start("Main", &save()).unwrap())["status"], "done");
    let (told, answer) = heard();
    hold(quiet.api(), json!([]), told);
    assert!(answer.try_recv().is_ok(), "control: no background tick, nothing to wait for");
}

#[test]
fn drive_due_hands_a_due_tick_as_its_run_tick_request_once_at_its_instant() {
    let mut program = schema();
    program["orbitals"][0]["traits"][0]["ticks"] = json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["set", "@entity.title", "beat"]] }]);
    let api = ServerApi::new(&program.to_string()).unwrap();
    let drive = |now: u64| -> Value { serde_json::from_str(&api.drive_due(now).unwrap()).unwrap() };
    let none = |driven: &Value| driven["requests"].as_object().unwrap().values().all(|list| list.as_array().unwrap().is_empty());
    assert!(none(&drive(0)), "the first pass only captures the phase");
    let first = api.next_wake_in_ms(0).expect("a declared tick names when it is due");
    assert!(first > 0, "control: the tick is not due at the phase");
    assert!(none(&drive(first - 1)), "nothing before its instant");
    let due = drive(first);
    let requests = due["requests"]["Main"].as_array().expect("the tick's orbital keys its request");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["event"], json!(orbital_core::tick_event_key("beat")));
    assert_eq!(requests[0]["runTick"], json!({ "trait": "Draft", "tick": "beat" }));
    assert_eq!(requests[0]["targetTrait"], json!("Draft"));
    assert!(none(&drive(first)), "fired once");
    let gap = api.next_wake_in_ms(first).expect("the tick names its next instant");
    assert!(gap > 0, "control: the next firing is ahead");
    assert!(none(&drive(first + gap - 1)), "nothing before its next instant");
    assert_eq!(drive(first + gap)["requests"]["Main"].as_array().map(Vec::len), Some(1), "due again at its instant");
}
