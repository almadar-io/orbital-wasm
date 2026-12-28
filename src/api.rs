//! The host-facing operations, one per C-ABI operation, as plain functions over JSON strings.
//! `Kernel` (wasm-bindgen) forwards to these unchanged, so a native test drives the same code the
//! JS host calls. Marshalling only: every decision is `orbital_core::embed`'s.

use orbital_core::effects::MountSeed;
use orbital_core::embed::{
    parse_theme_mode, EmbeddedKernel, EmbeddedServer, ServerRefusal,
};
use orbital_core::runtime::kernel::request::RequestCaller;
use orbital_core::runtime::kernel::EntryError;
use orbital_core::{EventResponse, OrbitalSchema, Value};
use orbital_canvas::canvas_wire::{
    AffineAnswer, PointAnswer, SkinnedVertices, TriangleAffine, VertexBoundsAnswer, WorldMatrices,
};
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Mutex;

/// Why a kernel or server entry refused to start: the program did not parse or serialize, or the kernel refused it.
#[derive(Debug)]
pub enum ApiError {
    Marshal(String),
    Entry(EntryError),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Marshal(message) => f.write_str(message),
            Self::Entry(error) => error.fmt(f),
        }
    }
}

impl From<EntryError> for ApiError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

pub struct KernelApi {
    port: orbital_core::client::ClientPort,
    last_error: Mutex<String>,
    trace: std::sync::Arc<orbital_core::runtime::dispatch_trace::TraceFeed>,
    held: Mutex<orbital_core::held_values::HeldValues>,
    blobs: Mutex<orbital_core::blobs::Blobs>,
    /// What the host declared in its `/register` answer; stateless until it has.
    topology: Mutex<orbital_core::client::bridge::HostTopology>,
    /// The program this kernel booted from, shared with every [`OpenedProgram`] taken from it.
    program: std::sync::Arc<OrbitalSchema>,
    /// The last dispatch's stages, kept only while the kernel has a cost meter.
    stages: Mutex<Option<DispatchStages>>,
    /// The last port run's span, waiting for the `take` that encodes what it painted.
    port_run_ns: Mutex<Option<u64>>,
    /// The host text read since the last `take`.
    port_read_ns: Mutex<u64>,
}

/// The last dispatch's time in the kernel and in encoding its answer, and the answer's size (EXEC-COST-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchStages {
    pub run_ns: u64,
    pub encode_ns: u64,
    pub bytes: u64,
    /// Reading what the host posted in since the last answer (its messages and the server answers it carried).
    pub read_ns: u64,
}

fn to_json<T: Serialize>(value: &T) -> Result<String, String> {
    orbital_core::js_readable::to_js_readable_json(value)
}

fn parse<T: serde::de::DeserializeOwned>(json: &str, what: &str) -> Result<T, String> {
    orbital_core::json_value::from_json_str(json).map_err(|e| format!("parse {what}: {e}"))
}

/// A program a kernel of this module opened: another kernel boots from it without its text being parsed again.
pub struct OpenedProgram(std::sync::Arc<OrbitalSchema>);

impl OpenedProgram {
    /// Boots a kernel on this program, on a host that states the program's halves (EXEC-TICK-3).
    pub fn boot(&self, client_id: &str, halves: &str) -> Result<KernelApi, ApiError> {
        KernelApi::boot(std::sync::Arc::clone(&self.0), client_id, halves_named(halves)?)
    }
}

/// A program document: its repeated parts may be written once (`$def`, `json_value::program_from_json`).
pub(crate) fn parse_program(json: &str, what: &str) -> Result<OrbitalSchema, String> {
    orbital_core::json_value::program_from_json(json.as_bytes()).map_err(|e| format!("parse {what}: {e}"))
}

fn side_of(side: &str) -> Result<orbital_core::protocols::ProtocolSide, String> {
    serde_json::from_value(serde_json::Value::String(side.to_string()))
        .map_err(|e| format!("parse side: {e}"))
}

impl KernelApi {
    /// An answer as text, each held render value this host was already handed written by reference (EXEC-DIST-16).
    fn json<T: Serialize>(&self, value: &T) -> Result<String, String> {
        let mut held = self.held.lock().map_err(|_| "held values poisoned".to_string())?;
        orbital_core::held_values::to_js_readable_json_held(value, &mut held)
    }

    /// The last dispatch's stages, when the kernel has a cost meter.
    pub fn dispatch_stages(&self) -> Option<DispatchStages> {
        self.stages.lock().ok().and_then(|s| *s)
    }

    fn keep_stages(&self, stages: DispatchStages) {
        if let Ok(mut slot) = self.stages.lock() {
            *slot = Some(stages);
        }
    }

    /// Runs `run`, then encodes its answer; with a cost meter, records both spans and the answer's size.
    fn staged<T: Serialize>(&self, run: impl FnOnce() -> Result<T, String>) -> Result<String, String> {
        let meter = self.embedded().kernel().cost_meter();
        let start = meter.as_ref().map(|m| m.now_ns());
        let answer = run()?;
        let ran = meter.as_ref().map(|m| m.now_ns());
        let text = self.json(&answer)?;
        if let (Some(m), Some(start), Some(ran)) = (meter, start, ran) {
            self.keep_stages(DispatchStages { run_ns: ran - start, encode_ns: m.now_ns() - ran, bytes: text.len() as u64, read_ns: self.port_read_ns.lock().map(|mut r| core::mem::take(&mut *r)).unwrap_or(0) });
        }
        Ok(text)
    }

    /// The drawables list this kernel kept as `{ "$kept": id }`, while it still holds it.
    pub fn kept(&self, id: u64) -> Option<Value> {
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).kept(id)
    }

    /// The held-value ids the kernel has let go of since the last call, as a JSON array; the host drops them.
    pub fn held_released(&self) -> String {
        let released = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take_released();
        serde_json::Value::from(released).to_string()
    }

    /// A host's text read with every blob this kernel holds readable by its marker (EXEC-DIST-16b), so a host that echoes
    /// state it was handed (a remount with the frames it holds) keeps the kernel's handle.
    fn read_held<T: serde::de::DeserializeOwned>(&self, json: &str, what: &str) -> Result<T, String> {
        let mut blobs = self.blobs.lock().map_err(|_| "blobs poisoned".to_string())?;
        orbital_core::blobs::read_with(&mut blobs, &[], || parse(json, what))
    }

    /// The blob ids (EXEC-DIST-16b) the kernel has let go of since the last call, as a JSON array; the host drops their bytes.
    pub fn blobs_released(&self) -> String {
        let released = self.blobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take_released();
        serde_json::Value::from(released).to_string()
    }

    /// The program this kernel booted from, for a later kernel on the same module.
    pub fn opened_program(&self) -> OpenedProgram {
        OpenedProgram(std::sync::Arc::clone(&self.program))
    }

    /// Boots a kernel from the whole program.
    pub fn new(resolved_schema_json: &str, client_id: &str) -> Result<Self, ApiError> {
        Self::with_halves(resolved_schema_json, client_id, "whole")
    }

    /// [`Self::new`] on a host that states the program's halves, `"whole"` or `"split"` (EXEC-TICK-3).
    pub fn with_halves(resolved_schema_json: &str, client_id: &str, halves: &str) -> Result<Self, ApiError> {
        let halves = halves_named(halves)?;
        let schema: OrbitalSchema =
            parse_program(resolved_schema_json, "resolved schema").map_err(ApiError::Marshal)?;
        Self::boot(std::sync::Arc::new(schema), client_id, halves)
    }

    fn boot(program: std::sync::Arc<OrbitalSchema>, client_id: &str, halves: orbital_core::runtime::config::ProgramHalves) -> Result<Self, ApiError> {
        let port = orbital_core::client::ClientPort::reading_lazy((*program).clone(), client_id, None, halves, orbital_core::runtime::config::HostScheduler::CallingThread)?;
        let trace = std::sync::Arc::new(orbital_core::runtime::dispatch_trace::TraceFeed::default());
        port.kernel().embedded().kernel().set_dispatch_observer(Some(std::sync::Arc::new(trace.observer())));
        Ok(Self {
            port,
            last_error: Mutex::new(String::new()),
            trace,
            held: Mutex::new(orbital_core::held_values::HeldValues::new()),
            blobs: Mutex::new(orbital_core::blobs::Blobs::new()),
            topology: Mutex::new(Default::default()),
            program,
            stages: Mutex::new(None),
            port_run_ns: Mutex::new(None),
            port_read_ns: Mutex::new(0),
        })
    }

    fn record<T>(&self, result: Result<T, String>) -> Result<T, String> {
        if let Err(e) = &result {
            self.set_last_error(e.clone());
        }
        result
    }

    pub fn embedded(&self) -> &EmbeddedKernel {
        self.port.kernel().embedded()
    }

    /// Post one `ClientIn` (JSON) into the client port; nothing runs until [`Self::run`]. Answers the input's number.
    pub fn post(&self, message_json: &str) -> Result<u64, String> {
        let message = self.timed_read(|| self.read_held(message_json, "client message"));
        self.record(message.map(|message| self.port.post(message)))
    }

    /// Runs a read of host text; with a cost meter, adds its span to what the next `take` reports.
    fn timed_read<T>(&self, read: impl FnOnce() -> T) -> T {
        let meter = self.embedded().kernel().cost_meter();
        let start = meter.as_ref().map(|m| m.now_ns());
        let out = read();
        if let (Some(m), Some(start), Ok(mut total)) = (meter, start, self.port_read_ns.lock()) {
            *total += m.now_ns() - start;
        }
        out
    }

    /// Answer `ClientOut::Post` `ask` with a framed answer (EXEC-DIST-16b): the transport split the body, kept its blobs
    /// under the ids `handed_json` lists and renamed the head's markers to them; the head is read here under those ids.
    pub fn answer_framed(&self, ask: u64, status: u16, head: &str, handed_json: Option<&str>) -> Result<u64, String> {
        self.record((|| {
            let handed: Vec<u64> = match handed_json {
                Some(ids) if !ids.is_empty() => parse(ids, "handed_json")?,
                _ => Vec::new(),
            };
            let answer = self.timed_read(|| {
                let mut blobs = self.blobs.lock().map_err(|_| "blobs poisoned".to_string())?;
                Ok::<_, String>(orbital_core::blobs::read_with(&mut blobs, &handed, || orbital_core::client::refusal::answer_of_leg(status, head)))
            })?;
            Ok(self.port.post_read_answer(ask, answer))
        })())
    }

    /// Run what was posted, at the host's monotonic `now_ms`, until every job waits on an answer.
    pub fn run(&self, now_ms: u64) {
        let meter = self.embedded().kernel().cost_meter();
        let start = meter.as_ref().map(|m| m.now_ns());
        self.port.run(now_ms);
        if let (Some(m), Some(start), Ok(mut slot)) = (meter, start, self.port_run_ns.lock()) {
            *slot = Some(slot.unwrap_or(0) + (m.now_ns() - start));
        }
    }

    /// Everything the port asks of the host now, in order, as one JSON array of `ClientOut`.
    pub fn take(&self) -> Result<String, String> {
        let outs: Vec<orbital_core::client::ClientOut> = std::iter::from_fn(|| self.port.take()).collect();
        if outs.is_empty() {
            return Ok("[]".to_string());
        }
        let meter = self.embedded().kernel().cost_meter();
        let start = meter.as_ref().map(|m| m.now_ns());
        let text = self.record(self.json(&outs))?;
        if let (Some(m), Some(start), false) = (meter, start, outs.is_empty()) {
            let encode_ns = m.now_ns() - start;
            let run_ns = self.port_run_ns.lock().ok().and_then(|mut s| s.take()).unwrap_or(0);
            let read_ns = self.port_read_ns.lock().map(|mut r| core::mem::take(&mut *r)).unwrap_or(0);
            self.keep_stages(DispatchStages { run_ns, encode_ns, bytes: text.len() as u64, read_ns });
        }
        Ok(text)
    }

    /// [`Self::dispatch`] with the payload the kernel holds under `ticket` (a gpu completion's).
    pub fn dispatch_held(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        ticket: u64,
    ) -> Result<String, String> {
        self.record((|| {
            self.embedded().owning_orbital(trait_name)?;
            self.staged(|| self.embedded().dispatch_held(trait_name, entity_id, event, ticket))
        })())
    }

    fn set_last_error(&self, message: String) {
        keep_error(&self.last_error, message);
    }

    pub fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload_json: Option<&str>,
    ) -> Result<String, String> {
        self.record((|| {
            self.embedded().owning_orbital(trait_name)?;
            let payload: Value = match payload_json {
                Some(s) if !s.is_empty() => parse(s, "payload_json")?,
                _ => Value::Null,
            };
            self.staged(|| self.embedded().dispatch(trait_name, entity_id, event, payload))
        })())
    }

    pub fn apply_server_response(
        &self,
        response_json: &str,
        already_delivered_json: Option<&str>,
    ) -> Result<String, String> {
        self.record((|| {
            let response: EventResponse = self.read_held(response_json, "response_json")?;
            let already: HashSet<(String, String)> = match already_delivered_json {
                Some(s) if !s.is_empty() => {
                    let pairs: Vec<(String, String)> = parse(s, "already_delivered_json")?;
                    pairs.into_iter().collect()
                }
                _ => HashSet::new(),
            };
            self.json(&self.embedded().apply_server_response_since(&response, &already, None)?)
        })())
    }

    /// Open a flight for work the kernel did not wire (a dispatch the host ran on its own, a frame's browser leg).
    pub fn open_flight(&self) -> u64 {
        self.embedded().open_flight()
    }

    /// The flight is done: its answers are folded, or the host gave up on them.
    pub fn end_flight(&self, flight: u64) -> bool {
        self.embedded().end_flight(flight)
    }

    /// The leg as a host that holds the circuit state takes it: only the `[shared]` frame rows its traits read.
    pub fn stateful_leg(&self, leg_json: &str) -> Result<String, String> {
        self.record((|| {
            let leg: orbital_core::EventRequest = parse(leg_json, "leg_json")?;
            self.json(&self.embedded().stateful_leg(leg))
        })())
    }

    fn topology(&self) -> Result<orbital_core::client::bridge::HostTopology, String> {
        self.topology.lock().map(|held| *held).map_err(|_| "topology lock poisoned".to_string())
    }

    /// Hold the topology the host's `/register` answer (JSON) declares: the one every plan below is made for.
    pub fn declare_topology(&self, register_answer_json: &str) -> Result<(), String> {
        self.record((|| {
            let declared = orbital_core::client::bridge::plans::declare_topology(register_answer_json)?;
            *self.topology.lock().map_err(|_| "topology lock poisoned".to_string())? = declared;
            Ok(())
        })())
    }

    /// What a dispatch wire (`DispatchWire` JSON) posts to the declared host: a `PlannedDispatch` as JSON.
    pub fn plan_dispatch(&self, dispatch_wire_json: &str) -> Result<String, String> {
        self.record(self.topology().and_then(|topology| self.json(&orbital_core::client::bridge::plans::plan_dispatch(topology, dispatch_wire_json)?)))
    }

    /// The mount legs the declared host is posted: a `MountWire`'s `legs` or `statefulLegs`, each a JSON array.
    pub fn mount_legs(&self, legs_json: &str, stateful_legs_json: &str) -> Result<String, String> {
        self.record(self.topology().and_then(|topology| self.json(&orbital_core::client::bridge::plans::mount_legs(topology, legs_json, stateful_legs_json)?)))
    }

    /// What to post when the host refuses a leg with `SESSION_ENDED`: a `ReseedPlan` as JSON from a `SessionHeld`.
    pub fn plan_reseed(&self, session_held_json: &str) -> Result<String, String> {
        self.record(self.topology().and_then(|topology| orbital_core::client::bridge::plans::reseed(self.embedded(), session_held_json, topology).and_then(|plan| self.json(&plan))))
    }

    /// The `$FRAMES` request for a host that numbered `session`'s frames past version `since`.
    pub fn resync_leg(&self, session: &str, since: u64) -> Result<String, String> {
        self.record(self.json(&orbital_core::client::bridge::plans::resync(self.embedded(), session, since)))
    }

    /// Dispatch a mount batch (`MountSeed[]` as JSON); a `MountWire` as JSON.
    pub fn dispatch_mount(
        &self,
        seeds_json: &str,
        entity_id: Option<&str>,
        payload_json: Option<&str>,
        route: Option<&str>,
        crumb: Option<&str>,
    ) -> Result<String, String> {
        self.record((|| {
            let seeds: Vec<MountSeed> = parse(seeds_json, "seeds_json")?;
            let payload: Value = match payload_json {
                Some(s) if !s.is_empty() => parse(s, "payload_json")?,
                _ => Value::Null,
            };
            self.json(&self.embedded().dispatch_route_mount_crumbed(route, crumb, &seeds, entity_id, payload)?)
        })())
    }

    /// The delta a painter at version `since` of this kernel's frames needs: empty when current, else a snapshot.
    pub fn frames_since(&self, since: u64) -> Result<String, String> {
        self.record(self.json(&self.embedded().frames_since(since)?))
    }

    /// What a painter of this kernel's frames does with a delta: `applied`, `stale` or `gap` (EXEC-DIST-7).
    pub fn frame_admits(&self, painted_json: &str, delta_json: &str) -> Result<String, String> {
        use orbital_core::runtime::kernel::client_fold::{paint_admits, Painted};
        let painted: Painted = parse(painted_json, "painted_json")?;
        let delta: orbital_core::effects::FrameDelta = parse(delta_json, "delta_json")?;
        Ok(paint_admits(&painted, &delta).as_str().to_string())
    }

    /// The resync this client owes now (a `FramesResync` as JSON), or `None`: asked after each `end_flight`.
    pub fn frames_resync(&self) -> Result<Option<String>, String> {
        self.record(self.embedded().frames_resync().map(|resync| self.json(&resync)).transpose())
    }

    /// `None` when no tick is due this frame.
    pub fn frame(&self, now_ms: u64) -> Result<Option<String>, String> {
        self.record((|| match self.embedded().frame(now_ms)? {
            None => Ok(None),
            Some(wire) => {
                if let Some(first) = wire.errors.first() {
                    self.set_last_error(first.clone());
                }
                self.json(&wire).map(Some)
            }
        })())
    }

    pub fn tick_count(&self) -> usize {
        self.embedded().tick_count()
    }

    /// The theme key the server bound to this client's session with `theme/set`, mirrored from its frames; `None` when
    /// none is bound and the declared themes apply (G-CROSS-395).
    /// Seed the identity the browser kept (`FrameIdentity` JSON) while no server frame has set one; `false` when one has.
    pub fn seed_identity(&self, identity_json: &str) -> Result<bool, String> {
        let identity: orbital_core::effects::FrameIdentity = parse(identity_json, "identity")?;
        Ok(self.embedded().seed_cached_identity(&identity))
    }

    /// The identity this client holds as `FrameIdentity` JSON, for the browser to keep; `None` while pending.
    pub fn session_identity(&self) -> Result<Option<String>, String> {
        self.embedded().session_identity_frame().map(|identity| to_json(&identity)).transpose()
    }

    /// The `@user` the kernel binds for this client's session, as JSON.
    pub fn session_viewer(&self) -> Result<String, String> {
        self.record(self.embedded().session_viewer().and_then(|user| to_json(&user)))
    }

    pub fn session_theme(&self) -> Option<String> {
        self.embedded()
            .kernel()
            .program_turn()
            .session_theme()
            .map(|key| key.to_string())
    }

    /// Seed the locale the browser kept while this client holds none; `false` when it holds one or `code` is undeclared.
    pub fn seed_locale(&self, code: &str) -> bool {
        self.embedded().seed_cached_locale(code)
    }

    pub fn session_locale(&self) -> Option<String> {
        self.embedded().kernel().program_turn().session_locale().map(|code| code.to_string())
    }

    pub fn trait_config(&self, trait_name: &str) -> Result<String, String> {
        self.record((|| self.json(&self.embedded().trait_config(trait_name)?))())
    }

    pub fn registered_schema(&self, name: &str) -> Result<String, String> {
        self.record((|| {
            let schema = self
                .embedded()
                .kernel()
                .registered_schema(name)
                .ok_or_else(|| format!("registered schema: '{name}' is not a registered program"))?;
            self.json(&*schema)
        })())
    }

    pub fn dispatch_mode(&self, trait_name: &str) -> Result<String, String> {
        self.record((|| self.json(&self.embedded().dispatch_mode(trait_name)?))())
    }

    pub fn host_dispatch_mode(&self, trait_name: &str) -> Result<String, String> {
        self.record(self.json(&self.embedded().host_dispatch_mode(trait_name)))
    }

    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        self.embedded().get_state(trait_name, entity_id)
    }

    pub fn snapshot(&self) -> Result<String, String> {
        self.record(self.json(&self.embedded().snapshot()))
    }

    pub fn keep_scenes(&self, keep_json: &str) -> Result<(), String> {
        let keep: Vec<orbital_core::held_values::KeepScenes> = parse(keep_json, "keep_json")?;
        let mut held = self.held.lock().map_err(|_| "held values poisoned".to_string())?;
        held.keep_scenes(keep);
        Ok(())
    }

    pub fn set_theme_mode(&self, mode: &str) -> Result<(), String> {
        self.record(parse_theme_mode(mode).map(|m| self.embedded().set_theme_mode(m)))
    }

    /// Record each dispatch as a trace item, for the host's `program/live { kind: "trace" }` streams (EXEC-DIST-14).
    pub fn set_trace_on(&self, on: bool) {
        self.trace.set_on(on);
    }

    /// The trace items recorded since the last take, in dispatch order, as a JSON array.
    pub fn take_trace(&self) -> Result<String, String> {
        to_json(&self.trace.take()).map_err(|e| format!("trace items: {e}"))
    }

    /// Measure each recorded dispatch while on (EXEC-COST-1).
    pub fn set_trace_cost(&self, on: bool) {
        if on {
            orbital_core::alloc_meter::set_metering(true);
        }
        self.trace.set_cost(on);
        orbital_canvas::pass_times::measure(if on { self.embedded().kernel().cost_meter() } else { None });
    }

    /// Record each dispatch's seeds as replay steps while on (EXEC-DIST-14).
    pub fn set_trace_steps(&self, on: bool) {
        self.trace.set_steps(on);
    }

    /// The items recorded since the last take, each as `{ plain, costed?, steps? }`: the view a stream without cost
    /// reads, for a measured dispatch the view a cost stream reads, and the dispatch's replay steps for a steps stream.
    pub fn take_trace_views(&self) -> Result<String, String> {
        let mut text = self.trace.take_views_text().map_err(|e| format!("trace items: {e}"))?;
        for times in orbital_canvas::pass_times::take_items() {
            let item = to_json(&serde_json::json!({ "graphics": times })).map_err(|e| format!("trace items: {e}"))?;
            text.pop();
            if text.len() > 1 {
                text.push(',');
            }
            text.push_str(&item);
            text.push(']');
        }
        Ok(text)
    }

    /// The host's cost meter for this kernel (EXEC-COST-1).
    pub fn set_cost_meter(&self, meter: Option<std::sync::Arc<dyn orbital_core::cost::CostMeter>>) {
        self.embedded().kernel().set_cost_meter(meter);
    }

    /// Carry each hop's `@entity` before and after it on the dispatch's transitions, for a verifier (EXEC-STEP-10).
    pub fn set_record_entity_after(&self, record: bool) {
        self.embedded().set_record_entity_after(record);
    }

    /// Declare that the host observes transitions: local answers carry `transitions[]` only then.
    pub fn set_observes_transitions(&self, on: bool) {
        self.port.kernel().set_observes_transitions(on);
    }

    /// Carry each executed hop's effects on the dispatch's transitions, for a verifier or debugger (P-049).
    pub fn set_hop_effects(&self, carry: bool) {
        self.embedded().set_hop_effects(carry);
    }

    /// Carry each tick's `effectResults` on the frame response, for a verifier (P-015).
    pub fn set_frame_effect_results(&self, carry: bool) {
        self.embedded().set_frame_effect_results(carry);
    }

    pub fn resolve_rows(&self, ref_json: &str) -> Result<String, String> {
        self.record(
            parse::<orbital_core::runtime::row_query::RowSetRef>(ref_json, "ref_json")
                .and_then(|reference| self.port.kernel().resolve_rows_through(&reference, None))
                .and_then(|page| self.json(&page)),
        )
    }

    pub fn seed(&self, entity_type: &str, rows_json: &str) -> Result<(), String> {
        self.record(
            parse::<Vec<Value>>(rows_json, "rows_json")
                .and_then(|rows| self.embedded().seed(entity_type, rows)),
        )
    }

    /// Declare a new mount: the traits the page had entered that it no longer holds, with the legs that release them
    /// (`Left[]` as JSON).
    pub fn remount(&self, traits_json: &str) -> Result<String, String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json")
                .and_then(|t| self.embedded().remount(t))
                .and_then(|left| self.json(&left)),
        )
    }

    /// The page `mount_key` holds `traits_json`, opened at `route_path` if it has one: the seeds to mount and the traits
    /// that left, an `Entered` as JSON.
    pub fn enter(
        &self,
        route_path: Option<&str>,
        mount_key: &str,
        traits_json: &str,
    ) -> Result<String, String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json")
                .and_then(|t| self.embedded().enter(route_path, mount_key, t))
                .and_then(|entered| self.json(&entered)),
        )
    }

    /// Every trait the page entered leaves: the legs that release them (`Left[]` as JSON).
    pub fn leave(&self) -> Result<String, String> {
        self.record(self.json(&self.embedded().leave()))
    }

    /// The host states that it opened a `"store"` kernel for this client ([`EmbeddedKernel::state_browser_store`]).
    pub fn state_browser_store(&self) {
        self.embedded().state_browser_store();
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none (`None`: the program's first declared).
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), String> {
        self.record(self.embedded().set_viewer_locale(locale).map_err(|e| e.to_string()))
    }

    pub fn mount(&self, traits_json: &str) -> Result<(), String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json").and_then(|t| self.embedded().mount(t)),
        )
    }

    /// The kernel's mounts for a host start on `side` (`client|server|process|start`), `MountSeed[]` as JSON.
    pub fn boot_mounts(&self, side: &str) -> Result<String, String> {
        self.record(side_of(side).and_then(|side| self.json(&self.embedded().boot_mounts(side))))
    }

    /// The kernel's mounts for a client opening `route_path`, `MountSeed[]` as JSON.
    pub fn route_mounts(&self, route_path: &str) -> Result<String, String> {
        self.record(self.json(&self.embedded().route_mounts(route_path)))
    }

    /// The circuit a client mounts for `page` or `route` (neither: the initial page), a `PageCircuit` as JSON.
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<String, String> {
        self.record(
            self.embedded()
                .page_circuit(page, route)
                .and_then(|c| self.json(&c)),
        )
    }

    /// One question about the registered program (a `ContractQuery` as JSON): its answer as JSON.
    pub fn contract_query(&self, query_json: &str) -> Result<String, String> {
        self.record(
            parse::<orbital_core::runtime::kernel::contract_query::ContractQuery>(
                query_json,
                "query_json",
            )
            .and_then(|query| self.embedded().contract_query(query))
            .and_then(|answer| self.json(&answer)),
        )
    }

    /// The legs that release the traits of `traits_json` the page had entered (`Left[]` as JSON).
    pub fn unmount(&self, traits_json: &str) -> Result<String, String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json")
                .and_then(|t| self.embedded().unmount(t))
                .and_then(|left| self.json(&left)),
        )
    }

    pub fn set_trait_on_screen(&self, trait_name: &str, on_screen: bool) {
        self.embedded().set_trait_on_screen(trait_name, on_screen);
    }

    pub fn last_error(&self) -> String {
        kept_error(&self.last_error)
    }

    /// Load a lazy page's resolved program into this kernel (EXEC-LOAD-2).
    pub fn register_lazy(&self, resolved_schema_json: &str) -> Result<(), String> {
        self.record((|| {
            let schema: OrbitalSchema = parse_program(resolved_schema_json, "lazy schema")?;
            self.embedded().register_lazy(schema).map_err(|e| e.to_string())
        })())
    }

    /// The page entered under `mount_key` closes; nothing when another page of this kernel entered since.
    pub fn leave_mount(&self, mount_key: &str) -> Result<String, String> {
        self.record(self.json(&self.embedded().leave_mount(mount_key)))
    }
}

/// A host's statement of the program's halves as it crosses the boundary (EXEC-TICK-3).
fn halves_named(halves: &str) -> Result<orbital_core::runtime::config::ProgramHalves, ApiError> {
    match halves {
        "whole" => Ok(orbital_core::runtime::config::ProgramHalves::Whole),
        "split" => Ok(orbital_core::runtime::config::ProgramHalves::Split),
        other => Err(ApiError::Marshal(format!("halves: `{other}` is not \"whole\" or \"split\""))),
    }
}

/// [`halves_named`] for a server-role kernel, which may also be the one that keeps the browser's rows (`"store"`).
fn server_halves_named(halves: &str) -> Result<orbital_core::runtime::config::ProgramHalves, ApiError> {
    if halves == "store" {
        return Ok(orbital_core::runtime::config::ProgramHalves::Store);
    }
    halves_named(halves)
}

/// The server role: dispatches that stop at their I/O and go on when the host has answered.
pub struct ServerApi {
    embedded: EmbeddedServer,
    last_error: Mutex<String>,
}

/// The completion a host ran for a deferred call, as `liveItemsOfCompletion` takes it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveRanWire {
    #[serde(default)]
    orbital: Option<String>,
    trait_name: String,
    event: String,
    #[serde(default)]
    payload: Option<Value>,
    #[serde(default)]
    entity_id: Option<String>,
}

impl ServerApi {
    pub fn new(resolved_schema_json: &str) -> Result<Self, ApiError> {
        Self::with_lazy_source(resolved_schema_json, None)
    }

    /// [`Self::new`] on a host that states the program's halves, `"whole"` or `"split"` (EXEC-TICK-3).
    pub fn with_halves(resolved_schema_json: &str, halves: &str) -> Result<Self, ApiError> {
        Self::with_halves_lazy(resolved_schema_json, halves, None)
    }

    /// [`Self::with_halves`], with the source the kernel loads lazy orbitals through (EXEC-LOAD-2).
    pub fn with_halves_lazy(
        resolved_schema_json: &str,
        halves: &str,
        lazy: Option<std::sync::Arc<dyn orbital_core::runtime::LazySource>>,
    ) -> Result<Self, ApiError> {
        let halves = server_halves_named(halves)?;
        let schema: OrbitalSchema = parse_program(resolved_schema_json, "resolved schema").map_err(ApiError::Marshal)?;
        Ok(Self { embedded: EmbeddedServer::with_halves(schema, halves, orbital_core::runtime::config::HostScheduler::CallingThread, lazy)?, last_error: Mutex::new(String::new()) })
    }

    /// [`Self::new`] with the source the kernel loads the program's lazy orbitals through (EXEC-LOAD-2).
    pub fn with_lazy_source(
        resolved_schema_json: &str,
        lazy: Option<std::sync::Arc<dyn orbital_core::runtime::LazySource>>,
    ) -> Result<Self, ApiError> {
        let schema: OrbitalSchema =
            parse_program(resolved_schema_json, "resolved schema").map_err(ApiError::Marshal)?;
        Ok(Self {
            embedded: EmbeddedServer::with_halves(schema, orbital_core::runtime::config::ProgramHalves::Whole, orbital_core::runtime::config::HostScheduler::CallingThread, lazy)?,
            last_error: Mutex::new(String::new()),
        })
    }

    /// [`Self::new`] whose kernel answers row asks from `source` itself; the host answers the rest.
    pub fn with_source(
        resolved_schema_json: &str,
        source: std::sync::Arc<dyn orbital_core::runtime::entity_source::EntitySource>,
    ) -> Result<Self, ApiError> {
        let schema: OrbitalSchema =
            parse_program(resolved_schema_json, "resolved schema").map_err(ApiError::Marshal)?;
        Ok(Self { embedded: EmbeddedServer::with_source(schema, source, orbital_core::runtime::config::HostScheduler::CallingThread)?, last_error: Mutex::new(String::new()) })
    }

    /// [`Self::new`] whose dispatches stamp `@now` from `clock` instead of the wall clock.
    pub fn with_clock(resolved_schema_json: &str, clock: orbital_core::runtime::DispatchClock) -> Result<Self, ApiError> {
        let schema: OrbitalSchema = parse_program(resolved_schema_json, "resolved schema").map_err(ApiError::Marshal)?;
        Ok(Self { embedded: EmbeddedServer::with_clock(schema, clock, orbital_core::runtime::config::HostScheduler::CallingThread)?, last_error: Mutex::new(String::new()) })
    }

    /// Load the lazy `files` the host read into this server together, `resolved_schema_jsons` their programs in the same
    /// order, so the requests for their traits run here (EXEC-LOAD-2). One that cannot be loaded fails alone: the answer is
    /// the files not taken, a `RefusedLazyFile[]`.
    pub fn load_lazy_files(&self, files: &[String], resolved_schema_jsons: &[String]) -> Result<String, String> {
        if files.len() != resolved_schema_jsons.len() {
            return self.record(Err(format!("{} lazy files came with {} programs", files.len(), resolved_schema_jsons.len())));
        }
        let mut refused = Vec::new();
        let mut programs = Vec::new();
        for (file, json) in files.iter().zip(resolved_schema_jsons) {
            match parse_program(json, "lazy schema") {
                Ok(schema) => programs.push((file.clone(), schema)),
                Err(e) => refused.push(orbital_core::embed::wire::RefusedLazyFile { file: file.clone(), reason: e.to_string() }),
            }
        }
        self.record(self.embedded.load_lazy_files(programs).and_then(|left| {
            refused.extend(left);
            to_json(&refused)
        }))
    }

    /// Follow a free-running schedule that records every mailbox turn; [`Self::recorded_schedule`] reads it. Native
    /// kernels also run their mailboxes on the schedule's one-slot scheduler; wasm32 has none, so it only records.
    pub fn record_schedule(&self) {
        let schedule = orbital_core::runtime::kernel::schedule::Schedule::new();
        #[cfg(not(target_arch = "wasm32"))]
        schedule.pick_runnables();
        schedule.run_free();
        self.embedded.kernel().follow_schedule(schedule, "program");
    }

    /// The entries the followed schedule recorded, as `RecordedEntry[]` JSON; `[]` while none is followed.
    pub fn recorded_schedule(&self) -> Result<String, String> {
        self.record(to_json(&self.embedded.recorded_schedule()))
    }

    fn record<T, E: std::fmt::Display>(&self, result: Result<T, E>) -> Result<T, E> {
        if let Err(e) = &result {
            keep_error(&self.last_error, e.to_string());
        }
        result
    }

    /// A server holding this one's registered program and none of its session (`EmbeddedServer::fork_session`).
    pub fn fork(&self) -> Result<Self, EntryError> {
        Ok(Self {
            embedded: self.record(self.embedded.fork_session())?,
            last_error: Mutex::new(String::new()),
        })
    }

    pub fn fork_program(&self, program_json: &str) -> Result<Self, ApiError> {
        let schema: OrbitalSchema = self
            .record(parse_program(program_json, "program_json"))
            .map_err(ApiError::Marshal)?;
        Ok(Self {
            embedded: self.record(self.embedded.fork_program(schema))?,
            last_error: Mutex::new(String::new()),
        })
    }

    /// The server underneath, for a native host that answers its asks from the program's own egress and grants.
    pub fn embedded(&self) -> &EmbeddedServer {
        &self.embedded
    }

    /// Whether the `os/` grants of `orbital` (the app level alone when none is named) cover `requirement_json` (an `OsRequirement`).
    pub fn os_allows(&self, requirement_json: &str, orbital: Option<&str>) -> Result<bool, String> {
        self.record(self.embedded.os_allows_json(requirement_json, orbital))
    }

    /// Whether `url`'s origin is declared in the program's `egress`.
    pub fn egress_allows(&self, url: &str) -> bool {
        self.embedded.egress_allows(url)
    }

    /// Place the program's anchored grants and arguments under the host's anchors; answers what grants nothing.
    pub fn set_os_anchors(&self, anchors_json: &str) -> Result<String, String> {
        self.record(self.embedded.set_os_anchors_json(anchors_json))
    }

    /// An `os/` call's arguments with its anchored parts resolved under the host's anchors (`Settled<args, OsError>`).
    pub fn os_resolve_args(&self, op: &str, args_json: &str) -> Result<String, String> {
        self.record(self.embedded.os_resolve_args_json(op, args_json))
    }

    /// The next step of a TLS operation the kernel parked on a deferred raw ask (`tls_complete_json`).
    pub fn tls_complete(&self, key: &str, outcome_json: &str) -> Result<String, String> {
        self.record(self.embedded.tls_complete_json(key, outcome_json))
    }

    /// The `program/live` value `client_id` (none: the anonymous viewer) receives for one `LiveBroadcastItem`, without
    /// the rows it may not read; `None` when the item does not reach it.
    pub fn live_item_for_client(&self, item_json: &str, client_id: Option<&str>) -> Result<Option<String>, String> {
        self.record(self.embedded.live_item_for_client(item_json, client_id))
    }

    pub fn dispatch_stream(&self) -> Result<String, String> {
        self.record(self.embedded.dispatch_stream_json())
    }

    /// The live items `response_json` (an `EventResponse`) makes for the connection `client_id`, as `LiveBroadcastItem[]` JSON.
    pub fn live_items(&self, response_json: &str, client_id: Option<&str>) -> Result<String, String> {
        self.record(self.embedded.kernel().live_items_json(response_json, client_id))
    }

    /// One live message of a running `call-service`, stamped by the kernel as its calling trait, as `LiveBroadcastItem` JSON.
    pub fn live_message_item(&self, trait_name: &str, event: &str, payload_json: &str, client_id: Option<&str>, ran_as_ref: Option<&str>) -> Result<String, String> {
        self.record(self.embedded.kernel().live_message_item_json(trait_name, event, payload_json, client_id, ran_as_ref))
    }

    /// [`Self::live_items`] for a deferred completion (`ran_json`: `{ orbital?, traitName, event, payload?, entityId }`).
    pub fn live_items_completion(&self, ran_json: &str, response_json: &str, client_id: Option<&str>) -> Result<String, String> {
        self.record((|| {
            let ran: LiveRanWire = parse(ran_json, "ran_json")?;
            let response: EventResponse = parse(response_json, "response_json")?;
            let payload = ran.payload.unwrap_or(Value::Null);
            let host = orbital_core::HostRan { orbital: ran.orbital, trait_name: &ran.trait_name, event: &ran.event, payload: &payload, entity_id: ran.entity_id.as_deref() };
            to_json(&self.embedded.kernel().live_items_of_completion(&host, response, client_id))
        })())
    }

    /// Open a live stream of `client`, resumed after the frame `since` names; answers the stream's id.
    pub fn open_live_stream(&self, client: &str, since: Option<&str>) -> Result<u64, String> {
        self.record(self.embedded.open_live_stream(client, since))
    }

    /// The next frame of live stream `id` as JSON with its `id`, or `null`.
    pub fn live_stream_next(&self, id: u64) -> Result<String, String> {
        self.record(self.embedded.live_stream_next(id))
    }

    pub fn close_live_stream(&self, id: u64) -> bool {
        self.embedded.close_live_stream(id)
    }

    /// Publish `item_json` to the clients' live windows; answers the ids of the open live streams with a frame to read.
    pub fn live_publish(&self, item_json: &str) -> Result<String, String> {
        self.record(self.embedded.live_publish(item_json))
    }

    /// [`Self::live_publish`] in frame-version order; answers `{ items, streams }` as JSON.
    pub fn live_release(&self, item_json: &str) -> Result<String, String> {
        self.record(self.embedded.live_release(item_json))
    }

    /// A response with frames `delta_json` was answered straight to its tab: its session's waiting pushes are released.
    pub fn live_direct_answered(&self, delta_json: &str) -> Result<String, String> {
        self.record(self.embedded.live_direct_answered(delta_json))
    }

    /// Start a request against `orbital`; a `ServerProgressWire` as JSON.
    pub fn start(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.record(self.embedded.start_json(orbital, request_json))
    }

    /// [`Self::start`] for a client's request: the kernel admits only an event the client side can produce or a declared external input (G-CROSS-959).
    pub fn start_client(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.record(self.embedded.start_client_json(orbital, request_json))
    }

    /// [`Self::start`] for a caller the request does not describe: `input` admits only a declared external input, `wire` is a browser's request, `client` is the door's stated `client` option, absent when it states none (G-CROSS-959).
    pub fn start_as(&self, orbital: &str, request_json: &str, caller_json: &str) -> Result<String, ServerRefusal> {
        let caller: RequestCaller = orbital_core::json_value::from_json_str(caller_json).map_err(|e| ServerRefusal::from(format!("caller: {e}")))?;
        self.record(self.embedded.start_json_as(orbital, request_json, caller))
    }

    /// Answer the requests a flight is waiting on (`IoReplyWire[]` as JSON); a `ServerProgressWire` as JSON.
    pub fn resume(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.record(self.embedded.resume_json(flight, replies_json))
    }

    /// The answer of the next work that waited for its process, which the kernel already ran; a `NextWire` as JSON, or `null`.
    pub fn next(&self) -> Result<String, ServerRefusal> {
        self.record(self.embedded.next_json())
    }

    /// Whether `flight` is a dispatch parked holding the lane.
    pub fn holds_process(&self, flight: u64) -> bool {
        self.embedded.holds_process(flight)
    }

    /// A live stream of `client`'s session opened; the id closes it.
    pub fn open_session_stream(&self, client: &str) -> u64 {
        self.embedded.open_session_stream(client)
    }

    /// The live stream `id` dropped.
    pub fn close_session_stream(&self, id: u64) -> bool {
        self.embedded.close_session_stream(id)
    }

    /// Resolve a row-set reference (`RowSetRef` as JSON) through the host-answered store, for the identity bound to the
    /// session `client_id` names; a `ResolveProgressWire` as JSON.
    pub fn resolve_rows(&self, ref_json: &str, client_id: Option<&str>) -> Result<String, ServerRefusal> {
        self.record(self.embedded.resolve_rows_json(ref_json, client_id))
    }

    pub fn read_entity_rows(&self, entity: &str, viewer_json: Option<&str>) -> Result<String, ServerRefusal> {
        self.record(self.embedded.read_entity_rows_json(entity, viewer_json))
    }

    /// Run `wake` once the resolve `flight`, which awaited no host request, has the reply it is parked on; `false` when none waits as `flight`.
    pub fn when_resolve_ready(&self, flight: u64, wake: Box<dyn FnOnce() + Send>) -> bool {
        self.embedded.when_resolve_ready(flight, wake)
    }

    /// Call `told` each time [`Self::next`] has something to run or take (`EmbeddedServer::on_ready`). It may run on a
    /// worker thread or inside a host call: it only wakes the host.
    pub fn on_ready(&self, told: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.embedded.on_ready(told)
    }

    /// Answer the requests a resolve flight is waiting on (`IoReplyWire[]` as JSON); a `ResolveProgressWire` as JSON.
    pub fn resume_resolve(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.record(self.embedded.resume_resolve_json(flight, replies_json))
    }

    pub fn abandon(&self, flight: u64) -> bool {
        self.embedded.abandon(flight)
    }

    pub fn in_flight(&self) -> usize {
        self.embedded.in_flight()
    }

    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        self.embedded.get_state(trait_name, entity_id)
    }

    /// The program (as JSON) whose declared credentials this server's credential effects manage beside its own.
    pub fn set_managed_program(&self, program_json: &str) -> Result<(), String> {
        self.record(
            parse::<serde_json::Value>(program_json, "program_json")
                .map(|p| self.embedded.set_managed_program(&p)),
        )
    }

    pub fn mount(&self, traits_json: &str) -> Result<(), String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json").map(|t| self.embedded.mount(t)),
        )
    }

    pub fn remount(&self, traits_json: &str) -> Result<(), String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json").map(|t| self.embedded.remount(t)),
        )
    }

    /// What the host's row store honours for `entity_type`: `QueryCapabilities` and `WriteCapabilities` as JSON (`null` declares nothing).
    pub fn set_capabilities(
        &self,
        entity_type: &str,
        query_json: &str,
        write_json: &str,
    ) -> Result<(), String> {
        self.record(
            self.embedded
                .set_capabilities_json(entity_type, query_json, write_json),
        )
    }

    /// The requests a host start on `side` (`server|process|start`) runs (EXEC-ENDPOINT-3): the kernel's boot mounts, one
    /// mount batch per owning orbital, as `[{ orbital, request }]` JSON. The host sends each and groups nothing.
    pub fn boot_requests(&self, side: &str) -> Result<String, String> {
        #[derive(Serialize)]
        struct BootRequest {
            orbital: String,
            request: orbital_core::EventRequest,
        }
        self.record(side_of(side).and_then(|side| {
            let requests: Vec<BootRequest> = self.embedded.boot_requests(side, None).into_iter().map(|(orbital, request)| BootRequest { orbital, request }).collect();
            to_json(&requests)
        }))
    }

    /// The requests a client opening `route_path` sends, as `[{ orbital, request }]` JSON.
    pub fn route_requests(&self, route_path: &str) -> Result<String, String> {
        #[derive(Serialize)]
        struct RouteRequest {
            orbital: String,
            request: orbital_core::EventRequest,
        }
        let requests: Vec<RouteRequest> = self.embedded.route_requests(route_path).into_iter().map(|(orbital, request)| RouteRequest { orbital, request }).collect();
        self.record(to_json(&requests))
    }

    /// The request a deferred keyed ask's outcome starts (`CompletionWire` in), built by the kernel for the tab that
    /// asked (EXEC-QUEUE-10): `{ orbital, request }` or `null` when its call site routes nothing for it.
    pub fn completion_request(&self, completion_json: &str) -> Result<String, String> {
        self.record(self.embedded.completion_request_json(completion_json))
    }

    /// A keyed ask whose outcome takes no declared route ends (EXEC-QUEUE-10): the kernel drops its record and the row it
    /// held, as the native host does when a completion has no route. `site_json` is the ask's `CallSiteWire`; the session
    /// is the tab the asking dispatch served, the program session with none.
    pub fn end_keyed_ask(&self, site_json: &str, key: &str) -> Result<(), String> {
        self.record((|| {
            let site: orbital_core::embed::wire::CallSiteWire = parse(site_json, "site_json")?;
            let session = site.asker.as_ref().and_then(|asker| asker.client_id.clone());
            let site = orbital_core::runtime::resumable::CallSite::from(site);
            self.embedded
                .kernel()
                .host_turn(session.as_deref())
                .end_keyed_ask(&site.trait_name, &site.entity_id, key)
                .map_err(|error| error.to_string())
        })())
    }

    /// The payload a deferred completion's push carries to the browser (EXEC-QUEUE-10), as JSON.
    pub fn browser_completion_payload(&self, trait_name: &str, payload_json: &str) -> Result<String, String> {
        self.record(
            parse::<orbital_core::Value>(payload_json, "payload_json")
                .map(|payload| self.embedded.kernel().browser_completion_payload(trait_name, &payload))
                .and_then(|shaped| to_json(&shaped)),
        )
    }

    /// Whether a browser runs `trait_name` (EXEC-STORE-4, EXEC-DIST-9); a host pushes no dispatch of one it does not.
    pub fn browser_runs(&self, trait_name: &str) -> bool {
        self.embedded.kernel().browser_runs(trait_name)
    }

    /// The kernel's mounts for a client opening `route_path`, `MountSeed[]` as JSON.
    pub fn route_mounts(&self, route_path: &str) -> Result<String, String> {
        self.record(to_json(&self.embedded.route_mounts(route_path)))
    }

    /// The circuit a client mounts for `page` or `route` (neither: the initial page), a `PageCircuit` as JSON.
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<String, String> {
        self.record(
            self.embedded
                .page_circuit(page, route)
                .and_then(|c| to_json(&c)),
        )
    }

    /// One question about the registered program (a `ContractQuery` as JSON): its answer as JSON.
    pub fn contract_query(&self, query_json: &str) -> Result<String, String> {
        self.record(
            parse::<orbital_core::runtime::kernel::contract_query::ContractQuery>(
                query_json,
                "query_json",
            )
            .and_then(|query| self.embedded.contract_query(query))
            .and_then(|answer| to_json(&answer)),
        )
    }

    /// `client` mounted the traits of `traits_json` (`string[]`) of `orbital`: their mount-scoped ticks fire while any client holds them.
    pub fn mount_client(
        &self,
        client: &str,
        orbital: &str,
        traits_json: &str,
    ) -> Result<(), String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json")
                .map(|t| self.embedded.mount_client(client, orbital, t)),
        )
    }

    /// `client` unmounted the traits of `traits_json` (`string[]`) of `orbital`.
    pub fn unmount_client(
        &self,
        client: &str,
        orbital: &str,
        traits_json: &str,
    ) -> Result<(), String> {
        self.record(
            parse::<Vec<String>>(traits_json, "traits_json")
                .map(|t| self.embedded.unmount_client(client, orbital, t)),
        )
    }

    /// `client` is gone: everything it had mounted is released.
    pub fn release_client(&self, client: &str) {
        self.embedded.release_client(client);
    }

    /// How long, in ms, a session whose live stream never opened may stay quiet before it is freed (EXEC-DIST-9);
    /// `None` never frees such a session.
    pub fn set_unconnected_session_expiry(&self, expiry_ms: Option<u64>) {
        self.embedded.kernel().set_unconnected_session_expiry(expiry_ms.map(std::time::Duration::from_millis));
    }

    /// One wake of the program's clock at monotonic `now_ms` (`EmbeddedServer::wake`), as `Wake` JSON: the ticks due by
    /// orbital, the published live items, and the next wake.
    pub fn wake(&self, now_ms: u64) -> Result<String, String> {
        self.record(to_json(&self.embedded.wake(now_ms)))
    }

    /// One drive of the program's clock at monotonic `now_ms` (`EmbeddedServer::drive_due`), as `DriveDue` JSON: the `runTick`
    /// requests due by orbital, the relayed items, the released completions and the next wake.
    pub fn drive_due(&self, now_ms: u64) -> Result<String, String> {
        self.record(self.embedded.drive_due_json(now_ms))
    }

    /// An inbound delivery the host evaluated (`EmbeddedServer::inbound_hold_json`): `answered` hears its answer, now or
    /// after a later wake.
    pub fn inbound_hold(&self, hold_json: &str, now_ms: u64, answered: Box<dyn FnOnce(Result<String, String>) + Send>) -> Result<(), String> {
        self.record(self.embedded.inbound_hold_json(hold_json, now_ms, answered))
    }

    /// What a wake evaluated, added to the open inbound deliveries (`EmbeddedServer::inbound_settle_json`).
    pub fn inbound_settle(&self, settle_json: &str, now_ms: u64) -> Result<(), String> {
        self.record(self.embedded.inbound_settle_json(settle_json, now_ms))
    }

    /// How long after monotonic `now_ms` the host wakes the clock next; `None` while nothing is ever due.
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.embedded.next_wake_in_ms(now_ms)
    }

    /// This host holds the circuit state: a client's copy is taken only on a delegated leg.
    pub fn set_stateful(&self, stateful: bool) {
        self.embedded.set_stateful(stateful);
    }

    /// The `(trait, tick)` pairs a `[background]` tick naming its states is waiting on, as `[{trait, tick}]` JSON: the trait's
    /// instance is in one of them, so the tick will fire (EXEC-INBOUND awaited answer).
    pub fn pending_background_ticks(&self) -> Result<String, String> {
        let pending: Vec<serde_json::Value> = self
            .embedded
            .kernel()
            .program_turn()
            .pending_background_ticks()
            .into_iter()
            .map(|(trait_name, tick)| serde_json::json!({ "trait": trait_name, "tick": tick }))
            .collect();
        self.record(to_json(&pending))
    }

    /// Whether the program declares any tick.
    pub fn declares_ticks(&self) -> bool {
        self.embedded.declares_ticks()
    }

    /// Stop the tick clock; its phase is kept.
    pub fn tick_pause(&self) {
        self.embedded.tick_pause();
    }

    /// Restart the tick clock; the paused span is never counted.
    pub fn tick_resume(&self) {
        self.embedded.tick_resume();
    }

    /// Whether the tick clock is stopped.
    pub fn tick_paused(&self) -> bool {
        self.embedded.tick_paused()
    }

    pub fn last_error(&self) -> String {
        kept_error(&self.last_error)
    }
}

/// The last error stays readable after a panic elsewhere poisoned its lock: empty would read as "no error".
fn keep_error(slot: &Mutex<String>, message: String) {
    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = message;
}

fn kept_error(slot: &Mutex<String>) -> String {
    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Install the language data (pattern vocabulary, theme presets, operator table) a host without
/// `node_modules` hands over, once, before the first kernel is built.
pub fn install_language(bundle_json: &str) -> Result<(), String> {
    orbital_core::language_data::install_language_bundle(bundle_json)
        .map_err(|e| format!("{}: {e}", e.code()))
}

/// Whether the absolute `glob` matches `path`: the one-grant matcher `os/glob` filters with.
pub fn os_glob_matches(glob: &str, path: &str) -> bool {
    orbital_core::embed::os_glob_matches(glob, path)
}

/// The typed event request a `program/dispatch` call names (`EventRequest::from_dispatch`), as JSON: the payload and
/// the option record in, the request the kernel would dispatch out. A record that is no event request is the `Err`.
pub fn parse_event_request(payload_json: &str, options_json: &str) -> Result<String, String> {
    let payload: serde_json::Value = parse(payload_json, "payload_json")?;
    let options: serde_json::Map<String, serde_json::Value> = parse(options_json, "options_json")?;
    to_json(&orbital_core::EventRequest::from_dispatch(
        payload,
        |key| options.get(key).cloned(),
    )?)
}

/// Whether the Chrome match pattern `pattern` matches `url`.
pub fn event_wires(schema_json: &str) -> Result<String, String> {
    let mut schema = parse_program(schema_json, "schema_json")?;
    orbital_core::link::link(&mut schema).map_err(|e| e.to_string())?;
    to_json(&orbital_core::event_wires::event_wires(&schema).map_err(|e| e.to_string())?)
}

pub fn skin_world_matrices(bones_json: &str, pose_json: &str) -> Result<String, String> {
    let bones = parse::<Vec<orbital_canvas::skinning_2d::BoneDef>>(bones_json, "bones_json")?;
    let pose = parse::<orbital_canvas::skinning_2d::Pose>(pose_json, "pose_json")?;
    let worlds = orbital_canvas::skinning_2d::compute_world_matrices(&bones, &pose)
        .map_err(|e| e.to_string())?;
    to_json(&WorldMatrices(worlds))
}

pub fn skin_vertices(
    mesh_json: &str,
    bind_json: &str,
    current_json: &str,
) -> Result<String, String> {
    let mesh = parse::<orbital_canvas::skinning_2d::SkinMesh>(mesh_json, "mesh_json")?;
    let bind = parse::<Vec<orbital_canvas::skinning_2d::Affine2D>>(bind_json, "bind_json")?;
    let current =
        parse::<Vec<orbital_canvas::skinning_2d::Affine2D>>(current_json, "current_json")?;
    let points = orbital_canvas::skinning_2d::skin_vertices(&mesh, &bind, &current)
        .map_err(|e| e.to_string())?;
    to_json(&SkinnedVertices(points))
}

pub fn skin_compose_affine(a_json: &str, b_json: &str) -> Result<String, String> {
    let a = parse::<orbital_canvas::skinning_2d::Affine2D>(a_json, "a_json")?;
    let b = parse::<orbital_canvas::skinning_2d::Affine2D>(b_json, "b_json")?;
    to_json(&AffineAnswer(orbital_canvas::skinning_2d::compose_affine(a, b)))
}

pub fn skin_invert_affine(matrix_json: &str, bone: u32) -> Result<String, String> {
    let matrix = parse::<orbital_canvas::skinning_2d::Affine2D>(matrix_json, "matrix_json")?;
    let inverse = orbital_canvas::skinning_2d::invert_affine(matrix, bone as usize)
        .map_err(|e| e.to_string())?;
    to_json(&AffineAnswer(inverse))
}

pub fn skin_apply_affine(matrix_json: &str, x: f64, y: f64) -> Result<String, String> {
    let matrix = parse::<orbital_canvas::skinning_2d::Affine2D>(matrix_json, "matrix_json")?;
    to_json(&PointAnswer(orbital_canvas::skinning_2d::apply_affine(matrix, x, y)))
}

pub fn skin_triangle_affine(src_json: &str, dst_json: &str) -> Result<String, String> {
    let src = parse::<[[f64; 2]; 3]>(src_json, "src_json")?;
    let dst = parse::<[[f64; 2]; 3]>(dst_json, "dst_json")?;
    to_json(&TriangleAffine(orbital_canvas::skinning_2d::triangle_affine(src, dst)))
}

pub fn skin_vertex_bounds(points_json: &str) -> Result<String, String> {
    let points = parse::<Vec<[f64; 2]>>(points_json, "points_json")?;
    let bounds = orbital_canvas::skinning_2d::vertex_bounds(&points)
        .map(orbital_canvas::skinning_2d::VertexBounds::from);
    to_json(&VertexBoundsAnswer(bounds))
}

#[derive(serde::Deserialize)]
struct PackWire {
    package: String,
    definition: orbital_core::i18n::tables::I18nDefinition,
}

/// The kernel's verdict on a set of language packs (`[{ package, definition }]` as JSON): `Ok` when every pack loads, else the
/// refusal `validate_packs` states, naming each pack, section and word.
pub fn validate_packs(packs_json: &str) -> Result<(), String> {
    let wires: Vec<PackWire> = parse(packs_json, "packs_json")?;
    let packs: Vec<orbital_core::i18n::packs::VocabularyPack> = wires
        .into_iter()
        .map(|w| orbital_core::i18n::packs::VocabularyPack {
            package: w.package,
            version: String::new(),
            language: String::new(),
            definition: w.definition,
        })
        .collect();
    orbital_core::i18n::packs::validate_packs(&packs).map_err(|e| e.to_string())
}

pub fn tab_url_matches(pattern: &str, url: &str) -> bool {
    orbital_core::embed::tab_url_matches(pattern, url)
}

/// What a host's refused answer means to a client: a `RefusalWire` as JSON from the answer's HTTP `status` and `body`.
pub fn refusal_of_answer(status: u16, body: &str) -> Result<String, String> {
    orbital_core::client::refusal::refusal_of_answer_json(status, body)
}

/// One question (a `ContractQuery` as JSON) for a host with no registered program: the kernel's answer on an empty kernel, as JSON.
pub fn contract_query_without_program(query_json: &str) -> Result<String, String> {
    parse::<orbital_core::runtime::kernel::contract_query::ContractQuery>(query_json, "query_json")
        .and_then(orbital_core::embed::contract_query_without_program)
        .and_then(|answer| to_json(&answer))
}

/// The traits each of `traits_json` (a `TraitDefinition[]`) embeds, by the kernel: `string[][]` as JSON, in the order given.
pub fn embedded_trait_refs(traits_json: &str) -> Result<String, String> {
    // A trait nests as deep as its expressions: read as a resolved program is, past serde_json's default depth.
    orbital_core::json_value::parse_deep_json::<Vec<orbital_core::schema::types::TraitDefinition>>(traits_json, "traits_json")
        .and_then(|traits| orbital_core::embed::embedded_trait_refs(&traits))
        .and_then(|refs| to_json(&refs))
}

/// The names of the `os/` operations whose keyed call may defer its completion, as a JSON array.
pub fn os_deferring_ops() -> Result<String, String> {
    orbital_core::embed::os_deferring_ops_json()
}

pub fn credential_reads(op: &str, args_json: &str, principal: Option<&str>) -> Result<String, String> {
    use orbital_core::runtime::os::{credential_reads, OsOp};
    let op = OsOp::from_name(op).ok_or_else(|| format!("credentialReads: {op} is no os/ operation"))?;
    let args: Vec<Value> = orbital_core::json_value::from_json_str(args_json).map_err(|e| format!("credentialReads: {e}"))?;
    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Answer {
        Ok(Vec<orbital_core::runtime::os::CredentialRead>),
        Error(orbital_core::runtime::os::OsError),
    }
    to_json(&match credential_reads(op, &args, principal) {
        Ok(reads) => Answer::Ok(reads),
        Err(error) => Answer::Error(error),
    })
}

/// One credential the host read for [`credential_reads`]; no `value`: it holds none.
#[derive(serde::Deserialize)]
struct HeldCredential {
    name: String,
    owner: Option<String>,
    value: Option<String>,
}

/// The `args` with the data segments filled from what the host read. The values are in this call only; nothing records it.
pub fn resolve_credential_segments(op: &str, args_json: &str, principal: Option<&str>, held_json: &str) -> Result<String, String> {
    use orbital_core::runtime::os::{resolve_credential_segments, OsError, OsOp};
    let op = OsOp::from_name(op).ok_or_else(|| format!("resolveCredentialSegments: {op} is no os/ operation"))?;
    let args: Vec<Value> = orbital_core::json_value::from_json_str(args_json).map_err(|e| format!("resolveCredentialSegments: {e}"))?;
    let held: Vec<HeldCredential> = orbital_core::json_value::from_json_str(held_json).map_err(|_| "resolveCredentialSegments: unreadable credentials".to_string())?;
    let source = |name: &str, owner: Option<&str>| {
        held.iter()
            .find(|one| one.name == name && one.owner.as_deref() == owner)
            .map(|one| one.value.clone())
            .ok_or_else(|| "not read by the host".to_string())
    };
    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Answer {
        Ok(Vec<Value>),
        Error(OsError),
    }
    to_json(&match resolve_credential_segments(op, &args, principal, Some(&source)) {
        Ok(resolved) => Answer::Ok(resolved),
        Err(error) => Answer::Error(error),
    })
}

pub fn os_stream_ops() -> Result<String, String> {
    orbital_core::embed::os_stream_ops_json()
}

pub fn fx_hash01(seed: &str, salt: u32) -> f64 {
    orbital_canvas::fx_hash::fx_hash01(seed, salt)
}

// Expression evaluation and row access: the kernel's one evaluator over JSON strings, for hosts that bind
// a render's expressions in one crossing. Each forwards to `orbital_core::embed::eval_wire` unchanged.

/// Evaluate `expressions_json` (`SExpr[]`) against `context_json` (`EvalContextWire`): `EvalOutcomeWire[]` as JSON, in order.
pub fn evaluate_many(context_json: &str, expressions_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::evaluate_many_json(context_json, expressions_json)
}

/// Resolve `values_json` (prop values) against `context_json`: every binding, embedded ones included, and every
/// operator call. `EvalOutcomeWire[]` as JSON, in order.
pub fn resolve_values(context_json: &str, values_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::resolve_values_json(context_json, values_json)
}

/// Evaluate `guards_json` (`SExpr[]`) against `context_json`: `GuardOutcomeWire[]` as JSON, in order.
pub fn evaluate_guards(context_json: &str, guards_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::evaluate_guards_json(context_json, guards_json)
}

/// A form's `rules_json` (`FormRulesWire`) against its `values_json` (`FormValuesWire`): `FormOutcomesWire` as JSON.
pub fn form_outcomes(rules_json: &str, values_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::form_outcomes_json(rules_json, values_json)
}

/// A `renderItem` lambda's body for one row, as JSON.
pub fn row_template(lambda_json: &str, row_json: &str, index: u32) -> Result<String, String> {
    orbital_core::embed::eval_wire::row_template::row_template_json(lambda_json, row_json, index)
}

/// Whether each row action is drawn for a row (`boolean[]` as JSON).
pub fn row_actions_shown(actions_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::row_actions::row_actions_shown_json(actions_json, row_json, bindings_json)
}

/// A row action's event payload (`RowActionOutcomeWire` as JSON).
pub fn row_action_payload(action_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::row_actions::row_action_payload_json(action_json, row_json, bindings_json)
}

/// A row action's resolved destination (`RowActionOutcomeWire` as JSON).
pub fn row_action_route(destination_json: &str, row_json: &str, bindings_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::row_actions::row_action_route_json(destination_json, row_json, bindings_json)
}

/// Evaluate one expression with its trace: an `EvalTracedWire` as JSON.
pub fn evaluate_traced(context_json: &str, expression_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::evaluate_traced_json(context_json, expression_json)
}

/// A listen route's `with` mapping (`{ field: SExpr }`, empty for none) applied to the source payload: the mapped payload as JSON.
pub fn map_listen_payload(mapping_json: &str, payload_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::map_listen_payload_json(Some(mapping_json), payload_json)
}

/// The pattern `route` resolves to among `patterns_json` (`string[]`): the most specific match, the first declared on a
/// tie (EXEC-ENDPOINT-3); `None` when no pattern matches.
pub fn best_path_match(route: &str, patterns_json: &str) -> Result<Option<String>, String> {
    let patterns: Vec<String> = parse(patterns_json, "patterns_json")?;
    Ok(orbital_core::route::best_path_match(route, patterns.iter().map(String::as_str)).map(str::to_string))
}

/// The `:param` values `route` gives `pattern`, raw, as a JSON object; `null` when the route does not match.
pub fn route_params(pattern: &str, route: &str) -> Result<String, String> {
    to_json(&orbital_core::route::route_params(pattern, route))
}

/// The event a client host's `outcome_json` (`{ ok } | { error, kind } | { unprovided }`) fires on the ask's `completion_json`
/// route, as `{ trait, entityId?, event, payload }`; `null` when the ask declared no route for that outcome.
pub fn host_ask_route(completion_json: &str, outcome_json: &str) -> Result<Option<String>, String> {
    match orbital_core::client::client_core::host_ask_route_json(completion_json, outcome_json)? {
        Some(route) => to_json(&route).map(Some),
        None => Ok(None),
    }
}

/// `browser/read-file` over `args_json` (`Value[]`), answered as `{ ok } | { error, kind }`.
pub fn read_picked_file(args_json: &str) -> Result<String, String> {
    let args: Vec<orbital_core::Value> = parse(args_json, "args_json")?;
    to_json(&orbital_core::host_ask::read_picked_file(&args))
}

/// The declared locale `path` renders under: the one its first segment names, else the viewer's when declared, else the
/// first declared; `None` when `locales_json` (`string[]`) is empty.
pub fn locale_of_path(path: &str, locales_json: &str, viewer: Option<String>) -> Result<Option<String>, String> {
    let locales: Vec<String> = parse(locales_json, "locales_json")?;
    Ok(orbital_core::messages::viewer_locale_of_path(&locales, path, viewer.as_deref()).map(str::to_string))
}

/// A `kv/` ask checked by the kernel's own rules (`orbital_core::kv_wire`), answered as its `KvCheckWire`. The browser
/// host only stores.
pub fn kv_check_request(op: &str, args_json: &str) -> Result<String, String> {
    use orbital_core::kv_wire::{check_request, KvCheckWire};
    use orbital_core::runtime::os::OsOp;
    let op = OsOp::from_name(op).ok_or_else(|| format!("kv_check_request: {op} is not an os/ operation"))?;
    let args: Vec<orbital_core::Value> = parse(args_json, "args_json")?;
    to_json(&KvCheckWire::from(check_request(op, &args)))
}

/// The entries (`{key,value}[]` as JSON) a scan returns: those under `prefix`, in UTF-8 byte order, cut to `limit`.
pub fn kv_order_scan(entries_json: &str, prefix: &str, limit: Option<u32>) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        key: String,
        value: orbital_core::Value,
    }
    let entries: Vec<Entry> = parse(entries_json, "entries_json")?;
    let ordered = orbital_core::kv_wire::order_scan(
        entries.into_iter().map(|e| (e.key, e.value)).collect(),
        prefix,
        limit.map(|n| n as usize),
    );
    let out: Vec<orbital_core::kv_wire::KvEntryWire> = ordered
        .into_iter()
        .map(|(key, value)| orbital_core::kv_wire::KvEntryWire { key, value: orbital_core::json_value::value_to_json(&value) })
        .collect();
    to_json(&out)
}

fn language(code: &str) -> Result<&'static orbital_core::i18n::lang::Lang, String> {
    orbital_core::i18n::lang::all()
        .iter()
        .find(|l| l.code == code)
        .ok_or_else(|| format!("language {code:?} is not installed"))
}

/// The tokens of a `.lolo` source (`LoloToken[]` as JSON); never fails, so an editor buffer mid-keystroke still lexes.
pub fn lex_lolo(source: &str) -> Result<String, String> {
    to_json(&orbital_core::i18n::localize_lolo::lex(source))
}

/// An English `.lolo` source rendered in `lang`, formatting preserved byte for byte.
pub fn localize_lolo(source: &str, lang: &str) -> Result<String, String> {
    Ok(orbital_core::i18n::localize_lolo::localize_lolo_source(source, language(lang)?))
}

/// The English -> native word map of `lang` (an object as JSON): each entry the parser reads back as the same word.
pub fn localize_map(lang: &str) -> Result<String, String> {
    to_json(&orbital_core::i18n::localize_lolo::localize_map(language(lang)?))
}

/// An English `.orb` document (JSON) rendered in `lang`.
pub fn localize_orb(value_json: &str, lang: &str) -> Result<String, String> {
    let mut value: serde_json::Value = parse(value_json, "value_json")?;
    orbital_core::i18n::localize::localize_orb_value(&mut value, language(lang)?);
    Ok(value.to_string())
}

// ---- traceEffects ----------------------------------------------------------------------------------------

/// Run `effects_json` (`SExpr[]`) in order against the row in `context_json` (`EvalContextWire`): a `TraceEffectsWire`
/// as JSON, with a trace per effect, the events raised, the writes made and the row after them.
pub fn trace_effects(context_json: &str, effects_json: &str) -> Result<String, String> {
    orbital_core::embed::eval_wire::trace_effects_json(context_json, effects_json)
}

#[cfg(test)]
mod embedded_trait_refs_tests {
    use super::embedded_trait_refs;

    #[test]
    fn the_export_answers_a_list_per_trait_and_refuses_text_that_is_no_trait_list() {
        let traits = r#"[
            {"name":"A","stateMachine":{"states":[{"name":"on","isInitial":true}],"transitions":[{"from":"on","to":"on","event":"INIT","effects":[["render-ui","main",{"type":"box","children":["@trait.B"]}]]}]}},
            {"name":"B","stateMachine":{"states":[{"name":"on","isInitial":true}],"transitions":[]}}
        ]"#;
        assert_eq!(embedded_trait_refs(traits).unwrap(), r#"[["B"],[]]"#);
        assert!(embedded_trait_refs("{not json").is_err());
    }
}

#[cfg(test)]
mod last_error_tests {
    use super::{keep_error, kept_error};
    use std::sync::Mutex;

    #[test]
    fn a_poisoned_slot_still_reads_and_keeps_the_error() {
        let slot = Mutex::new("boot refused".to_string());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = slot.lock().unwrap();
            panic!("poison");
        }));
        assert_eq!(kept_error(&slot), "boot refused");
        keep_error(&slot, "next".to_string());
        assert_eq!(kept_error(&slot), "next");
    }

    #[test]
    fn a_healthy_slot_reads_what_was_kept() {
        let slot = Mutex::new(String::new());
        assert_eq!(kept_error(&slot), "");
        keep_error(&slot, "refused".to_string());
        assert_eq!(kept_error(&slot), "refused");
    }
}

