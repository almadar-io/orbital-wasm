//! `orbital_core::embed` for JavaScript hosts. Marshalling only: every decision is the embedded kernel's.
//!
//! `api::KernelApi` is the host-facing surface over JSON strings; `Kernel` is its wasm-bindgen
//! class. A failed operation throws a JS `Error` carrying the message the C ABI puts in
//! `last_error`.

pub mod api;
#[cfg(target_arch = "wasm32")]
mod console_log;
#[cfg(target_arch = "wasm32")]
pub mod canvas3d;
#[cfg(target_arch = "wasm32")]
pub mod scene_canvas;
pub mod credentials;
pub mod gpu;
pub mod islands;
pub mod stored;

use api::{KernelApi, ServerApi};

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(message: &str);
}

#[cfg(target_arch = "wasm32")]
#[global_allocator]
static ALLOC: orbital_core::alloc_meter::CountingAlloc<std::alloc::System> =
    orbital_core::alloc_meter::CountingAlloc::thread_only(std::alloc::System);

#[wasm_bindgen(start)]
fn report_panics() {
    std::panic::set_hook(Box::new(|info| console_error(&info.to_string())));
    #[cfg(target_arch = "wasm32")]
    console_log::install();
    #[cfg(target_arch = "wasm32")]
    {
        orbital_core::alloc_meter::declare_installed();
    }
}

/// The browser kernel's cost meter (EXEC-COST-1): `performance.now()`, the clock a Chrome trace aligns to, and this
/// thread's counting-allocator reading.
#[cfg(target_arch = "wasm32")]
struct BrowserMeter(js_sys::Function, wasm_bindgen::JsValue);

#[cfg(target_arch = "wasm32")]
// SAFETY: a wasm kernel runs on one thread; the meter never leaves it.
unsafe impl Send for BrowserMeter {}
#[cfg(target_arch = "wasm32")]
// SAFETY: as above.
unsafe impl Sync for BrowserMeter {}

#[cfg(target_arch = "wasm32")]
impl orbital_core::cost::CostMeter for BrowserMeter {
    fn now_ns(&self) -> u64 {
        let ms = self.0.call0(&self.1).ok().and_then(|v| v.as_f64()).expect("performance.now answers a number");
        (ms * 1_000_000.0) as u64
    }
    fn allocations(&self) -> (u64, u64) {
        let counts = orbital_core::alloc_meter::thread_counts();
        (counts.allocs as u64, counts.bytes as u64)
    }
}

/// The meter, when the page has `performance.now`; without it the kernel reports no cost.
#[cfg(target_arch = "wasm32")]
fn browser_meter() -> Option<std::sync::Arc<dyn orbital_core::cost::CostMeter>> {
    let performance = js_sys::Reflect::get(&js_sys::global(), &"performance".into()).ok()?;
    let now: js_sys::Function = js_sys::Reflect::get(&performance, &"now".into()).ok()?.dyn_into().ok()?;
    Some(std::sync::Arc::new(BrowserMeter(now, performance)))
}

fn js(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

/// A server refusal as a JS `Error` in the kernel's one wording, carrying its `code` and `status`.
fn refusal_js(refusal: orbital_core::embed::ServerRefusal) -> JsValue {
    let error = js_sys::Error::new(&refusal.to_string());
    let _ = js_sys::Reflect::set(&error, &JsValue::from_str("code"), &JsValue::from_str(refusal.code));
    let _ = js_sys::Reflect::set(&error, &JsValue::from_str("status"), &JsValue::from_f64(f64::from(refusal.status)));
    error.into()
}

/// [`api::OpenedProgram`] as a JS host holds it; `free()` lets go of the program.
#[wasm_bindgen]
pub struct OpenedProgram(api::OpenedProgram);

#[wasm_bindgen]
impl OpenedProgram {
    pub fn boot(&self, client_id: &str, halves: &str) -> Result<Kernel, JsError> {
        Kernel::booted(self.0.boot(client_id, halves))
    }
}

#[wasm_bindgen]
pub struct Kernel {
    api: std::rc::Rc<KernelApi>,
    /// The GPU answerer the host installed and where each held ask's completion goes (`installGpu`).
    gpu: std::cell::RefCell<Option<(std::rc::Rc<orbital_canvas::GpuHost>, js_sys::Function)>>,
}

impl Kernel {
    fn booted(api: Result<KernelApi, api::ApiError>) -> Result<Kernel, JsError> {
        api.inspect(|api| {
            #[cfg(target_arch = "wasm32")]
            api.set_cost_meter(browser_meter());
            #[cfg(not(target_arch = "wasm32"))]
            let _ = api;
        })
        .map(|api| Kernel {
            api: std::rc::Rc::new(api),
            gpu: std::cell::RefCell::new(None),
        })
        .map_err(js)
    }

    /// Start every held `gpu/` ask the kernel lets start now ([`start_client_gpu`]).
    fn pump(&self) {
        let Some((gpu, on_completion)) = self.gpu.borrow().clone() else {
            return;
        };
        start_client_gpu(&self.api, &gpu, &on_completion);
    }

    fn pumped<T>(&self, out: T) -> T {
        self.pump();
        out
    }
}

/// Start the client kernel's `gpu/` asks, those it hands out, in the order it hands them out; it alone says which may
/// overlap and which answers may go out (EXEC-GPU-1). Each outcome's route event is handed to `on_completion` as `{ orbital?, traitName, entityId?, event, heldPayload }` for the host to dispatch with
/// `dispatchHeld`.
fn start_client_gpu(api: &std::rc::Rc<KernelApi>, gpu: &std::rc::Rc<orbital_canvas::GpuHost>, on_completion: &js_sys::Function) {
    while let Some(ask) = api.embedded().take_gpu_ask() {
        let (api, gpu, on_completion) = (api.clone(), gpu.clone(), on_completion.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let outcome = gpu.answer_async(ask.op, &ask.args).await;
            for done in api.embedded().gpu_completions(&ask, outcome) {
                let delivered = orbital_core::js_readable::to_js_readable_json(&done)
                    .map_err(|e| JsValue::from_str(&e))
                    .and_then(|json| on_completion.call1(&JsValue::NULL, &JsValue::from_str(&json)));
                if let Err(error) = delivered {
                    api.embedded().drop_held_payload(done.held_payload);
                    console_error(&format!("{}: the completion could not be delivered: {error:?}", done.event));
                }
            }
            start_client_gpu(&api, &gpu, &on_completion);
        });
    }
}

#[wasm_bindgen]
impl Kernel {
    #[wasm_bindgen(constructor)]
    pub fn new(resolved_schema_json: &[u8], client_id: &str, halves: &str) -> Result<Kernel, JsError> {
        let resolved_schema_json = std::str::from_utf8(resolved_schema_json).map_err(|e| js(format!("resolved_schema_json: {e}")))?;
        Self::booted(KernelApi::with_halves(resolved_schema_json, client_id, halves))
    }

    /// The program this kernel opened, which boots another kernel of this module without parsing it again.
    #[wasm_bindgen(js_name = openedProgram)]
    pub fn opened_program(&self) -> OpenedProgram {
        OpenedProgram(self.api.opened_program())
    }

    /// Post one `ClientIn` (JSON) into the client port; answers the input's number, which every `ClientOut` it causes carries.
    pub fn post(&self, message_json: &str) -> Result<f64, JsError> {
        self.api.post(message_json).map(|input| input as f64).map_err(js)
    }

    /// Answer the post `ask` with a framed answer's head (`bytes`, UTF-8) whose blob markers name the ids `handedJson`
    /// lists (EXEC-DIST-16b); answers the input's number.
    #[wasm_bindgen(js_name = answerFramed)]
    pub fn answer_framed(&self, ask: f64, status: u16, bytes: &[u8], handed_json: Option<String>) -> Result<f64, JsError> {
        let head = std::str::from_utf8(bytes).map_err(|e| js(format!("framed head: {e}")))?;
        self.api.answer_framed(ask as u64, status, head, handed_json.as_deref()).map(|input| input as f64).map_err(js)
    }

    /// Run what was posted, at the monotonic `nowMs`, until every job waits on an answer.
    pub fn run(&self, now_ms: f64) {
        self.api.run(now_ms.max(0.0) as u64);
        self.pumped(());
    }

    /// Everything the port asks of the host now: a JSON array of `ClientOut`.
    pub fn take(&self) -> Result<String, JsError> {
        self.api.take().map_err(js)
    }

    /// The last dispatch's kernel run, answer encode (ns) and answer size (bytes), as JSON; null without a cost meter.
    #[wasm_bindgen(js_name = dispatchStages)]
    pub fn dispatch_stages(&self) -> Result<Option<String>, JsError> {
        self.api.dispatch_stages().map(|s| orbital_core::js_readable::to_js_readable_json(&s)).transpose().map_err(js)
    }

    /// Load a lazy page's resolved program into this kernel, so the page runs in its program's one kernel (EXEC-LOAD-2).
    #[wasm_bindgen(js_name = registerLazy)]
    pub fn register_lazy(&self, resolved_schema_json: &[u8]) -> Result<(), JsError> {
        let resolved_schema_json = std::str::from_utf8(resolved_schema_json).map_err(|e| js(format!("resolved_schema_json: {e}")))?;
        self.api.register_lazy(resolved_schema_json).map_err(js)
    }

    /// The page entered under `mountKey` closes; `[]` when another page of this kernel entered since.
    #[wasm_bindgen(js_name = leaveMount)]
    pub fn leave_mount(&self, mount_key: &str) -> Result<String, JsError> {
        self.api.leave_mount(mount_key).map_err(js)
    }

    /// Install the GPU answerer: from now on every `gpu/` ask is held in the kernel and answered here in ask order, and
    /// each outcome's route event is handed to `onCompletion` (see [`start_client_gpu`]) for the host to dispatch with
    /// `dispatchHeld`, so no handle or byte crosses to JavaScript.
    #[wasm_bindgen(js_name = installGpu)]
    pub fn install_gpu(&self, gpu: &gpu::GpuHost, on_completion: js_sys::Function) {
        *self.gpu.borrow_mut() = Some((gpu.inner.clone(), on_completion));
        self.api.embedded().hold_gpu();
        self.pump();
    }

    /// Dispatch a held completion: `event` on `traitName` with the payload held under `heldPayload`, taken once.
    #[wasm_bindgen(js_name = dispatchHeld)]
    pub fn dispatch_held(
        &self,
        trait_name: &str,
        entity_id: Option<String>,
        event: &str,
        held_payload: f64,
    ) -> Result<String, JsError> {
        let ticket = flight_id(held_payload)?;
        self.pumped(self.api.dispatch_held(trait_name, entity_id.as_deref(), event, ticket).map_err(js))
    }

    /// Drop a held completion payload no dispatch will take (the host could not deliver it).
    #[wasm_bindgen(js_name = dropHeldPayload)]
    pub fn drop_held_payload(&self, held_payload: f64) -> Result<bool, JsError> {
        Ok(self.api.embedded().drop_held_payload(flight_id(held_payload)?))
    }

    pub fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<String>,
        event: &str,
        payload_json: Option<String>,
    ) -> Result<String, JsError> {
        self.pumped(self.api
            .dispatch(
                trait_name,
                entity_id.as_deref(),
                event,
                payload_json.as_deref(),
            )
            .map_err(js))
    }

    #[wasm_bindgen(js_name = applyServerResponse)]
    pub fn apply_server_response(
        &self,
        response_json: &str,
        already_delivered_json: Option<String>,
    ) -> Result<String, JsError> {
        self.pumped(self.api
            .apply_server_response(
                response_json,
                already_delivered_json.as_deref(),
            )
            .map_err(js))
    }

    #[wasm_bindgen(js_name = openFlight)]
    pub fn open_flight(&self) -> f64 {
        self.api.open_flight() as f64
    }

    /// The held render values (EXEC-DIST-16) the kernel has let go of since the last call: a JSON array of ids.
    #[wasm_bindgen(js_name = heldReleased)]
    pub fn held_released(&self) -> String {
        self.api.held_released()
    }

    /// The blobs (EXEC-DIST-16b) the kernel has let go of since the last call: a JSON array of ids.
    #[wasm_bindgen(js_name = blobsReleased)]
    pub fn blobs_released(&self) -> String {
        self.api.blobs_released()
    }

    #[wasm_bindgen(js_name = endFlight)]
    pub fn end_flight(&self, flight: f64) -> bool {
        self.api.end_flight(flight as u64)
    }

    #[wasm_bindgen(js_name = framesSince)]
    pub fn frames_since(&self, since: f64) -> Result<String, JsError> {
        self.api.frames_since(since as u64).map_err(js)
    }

    #[wasm_bindgen(js_name = frameAdmits)]
    pub fn frame_admits(&self, painted_json: &str, delta_json: &str) -> Result<String, JsError> {
        self.api.frame_admits(painted_json, delta_json).map_err(js)
    }

    #[wasm_bindgen(js_name = framesResync)]
    pub fn frames_resync(&self) -> Result<Option<String>, JsError> {
        self.api.frames_resync().map_err(js)
    }

    #[wasm_bindgen(js_name = statefulLeg)]
    pub fn stateful_leg(&self, leg_json: &str) -> Result<String, JsError> {
        self.api.stateful_leg(leg_json).map_err(js)
    }

    #[wasm_bindgen(js_name = declareTopology)]
    pub fn declare_topology(&self, register_answer_json: &str) -> Result<(), JsError> {
        self.api.declare_topology(register_answer_json).map_err(js)
    }

    #[wasm_bindgen(js_name = planDispatch)]
    pub fn plan_dispatch(&self, dispatch_wire_json: &str) -> Result<String, JsError> {
        self.api.plan_dispatch(dispatch_wire_json).map_err(js)
    }

    #[wasm_bindgen(js_name = mountLegs)]
    pub fn mount_legs(&self, legs_json: &str, stateful_legs_json: &str) -> Result<String, JsError> {
        self.api.mount_legs(legs_json, stateful_legs_json).map_err(js)
    }

    #[wasm_bindgen(js_name = planReseed)]
    pub fn plan_reseed(&self, session_held_json: &str) -> Result<String, JsError> {
        self.api.plan_reseed(session_held_json).map_err(js)
    }

    #[wasm_bindgen(js_name = resyncLeg)]
    pub fn resync_leg(&self, session: &str, since: f64) -> Result<String, JsError> {
        self.api.resync_leg(session, since as u64).map_err(js)
    }

    #[wasm_bindgen(js_name = dispatchMount)]
    pub fn dispatch_mount(
        &self,
        seeds_json: &str,
        entity_id: Option<String>,
        payload_json: Option<String>,
        route: Option<String>,
        crumb: Option<String>,
    ) -> Result<String, JsError> {
        self.pumped(self.api
            .dispatch_mount(seeds_json, entity_id.as_deref(), payload_json.as_deref(), route.as_deref(), crumb.as_deref())
            .map_err(js))
    }

    /// `undefined` when no tick is due this frame.
    pub fn frame(&self, now_ms: f64) -> Result<Option<String>, JsError> {
        self.pumped(self.api.frame(now_ms as u64).map_err(js))
    }

    #[wasm_bindgen(js_name = tickCount)]
    pub fn tick_count(&self) -> u32 {
        u32::try_from(self.api.tick_count()).unwrap_or(u32::MAX)
    }

    /// Seed the identity the browser kept from an earlier visit (`FrameIdentity` JSON) before any server frame; `false`
    /// when the kernel already holds one. The first server frame replaces it (EXEC-IDENTITY-4).
    #[wasm_bindgen(js_name = seedIdentity)]
    pub fn seed_identity(&self, identity_json: &str) -> Result<bool, JsValue> {
        self.api.seed_identity(identity_json).map_err(|e| JsValue::from_str(&e))
    }

    /// The identity this client holds (`FrameIdentity` JSON), or `undefined` while no server frame or seed set one.
    #[wasm_bindgen(js_name = sessionIdentity)]
    pub fn session_identity(&self) -> Result<Option<String>, JsValue> {
        self.api.session_identity().map_err(|e| JsValue::from_str(&e))
    }

    /// The session's viewer as JSON text `{user, signedIn}`; throws when it cannot be read.
    #[wasm_bindgen(js_name = sessionViewer)]
    pub fn session_viewer(&self) -> Result<String, JsValue> {
        self.api.session_viewer().map_err(|e| JsValue::from_str(&e))
    }

    /// The theme key bound to this client's session (`theme/set`, mirrored from the server's frames), or `undefined`.
    #[wasm_bindgen(js_name = sessionTheme)]
    pub fn session_theme(&self) -> Option<String> {
        self.api.session_theme()
    }

    /// Seed the locale the browser kept from the last visit, before the first paint (G-CROSS-941).
    #[wasm_bindgen(js_name = seedLocale)]
    pub fn seed_locale(&self, code: &str) -> bool {
        self.api.seed_locale(code)
    }

    /// The locale bound to this client's session (`locale/set`, mirrored from the server's frames), or `undefined`.
    #[wasm_bindgen(js_name = sessionLocale)]
    pub fn session_locale(&self) -> Option<String> {
        self.api.session_locale()
    }

    /// The config the kernel binds as `@config` for a registered trait, as JSON text.
    #[wasm_bindgen(js_name = traitConfig)]
    pub fn trait_config(&self, trait_name: &str) -> Result<String, JsError> {
        self.api.trait_config(trait_name).map_err(js)
    }

    /// The linked schema the kernel registered under `name`, as JSON text.
    #[wasm_bindgen(js_name = registeredSchema)]
    pub fn registered_schema(&self, name: &str) -> Result<String, JsError> {
        self.api.registered_schema(name).map_err(js)
    }

    /// The kernel's dispatch mode for a registered trait, as JSON text.
    #[wasm_bindgen(js_name = dispatchMode)]
    pub fn dispatch_mode(&self, trait_name: &str) -> Result<String, JsError> {
        self.api.dispatch_mode(trait_name).map_err(js)
    }

    /// The mode of a host-run dispatch this browser folds, as JSON text: a trait this program does not hold is the host's.
    #[wasm_bindgen(js_name = hostDispatchMode)]
    pub fn host_dispatch_mode(&self, trait_name: &str) -> Result<String, JsError> {
        self.api.host_dispatch_mode(trait_name).map_err(js)
    }

    #[wasm_bindgen(js_name = getState)]
    pub fn get_state(&self, trait_name: &str, entity_id: Option<String>) -> String {
        self.api.get_state(trait_name, entity_id.as_deref())
    }

    pub fn snapshot(&self) -> Result<String, JsError> {
        self.api.snapshot().map_err(js)
    }

    /// `keep_json`: the `render-ui`s whose drawables this page's scene canvas reads in this module (EXEC-DIST-16), a
    /// JSON array of `{ "type", "props" }`; their drawables cross as `{ "$kept": n }`, which `SceneCanvas.setSceneKept` reads from this kernel.
    #[wasm_bindgen(js_name = keepScenes)]
    pub fn keep_scenes(&self, keep_json: &str) -> Result<(), JsError> {
        self.api.keep_scenes(keep_json).map_err(js)
    }

    #[wasm_bindgen(js_name = setThemeMode)]
    pub fn set_theme_mode(&self, mode: &str) -> Result<(), JsError> {
        self.api.set_theme_mode(mode).map_err(js)
    }

    /// Record each dispatch as a trace item while on, for the host's `program/live { kind: "trace" }` streams.
    #[wasm_bindgen(js_name = setTraceOn)]
    pub fn set_trace_on(&self, on: bool) {
        self.api.set_trace_on(on);
    }

    /// Declare that the host observes transitions: local answers carry `transitions[]` only then.
    #[wasm_bindgen(js_name = setObservesTransitions)]
    pub fn set_observes_transitions(&self, on: bool) {
        self.api.set_observes_transitions(on);
    }

    /// Measure each recorded dispatch while on (EXEC-COST-1).
    #[wasm_bindgen(js_name = setTraceCost)]
    pub fn set_trace_cost(&self, on: bool) {
        self.api.set_trace_cost(on);
    }

    /// Record each dispatch's seeds as replay steps while on (EXEC-DIST-14).
    #[wasm_bindgen(js_name = setTraceSteps)]
    pub fn set_trace_steps(&self, on: bool) {
        self.api.set_trace_steps(on);
    }

    /// The items recorded since the last take, each `{ plain, costed?, steps? }` (EXEC-COST-1, EXEC-DIST-14): a JSON array.
    #[wasm_bindgen(js_name = takeTraceViews)]
    pub fn take_trace_views(&self) -> Result<String, JsError> {
        self.api.take_trace_views().map_err(js)
    }

    /// The trace items recorded since the last take, in dispatch order: a JSON array.
    #[wasm_bindgen(js_name = takeTrace)]
    pub fn take_trace(&self) -> Result<String, JsError> {
        self.api.take_trace().map_err(js)
    }

    /// Carry each hop's `@entity` before and after it on the dispatch's transitions (`observed`), for a verifier
    /// judging `@ensures`. Off by default (EXEC-STEP-10).
    #[wasm_bindgen(js_name = setRecordEntityAfter)]
    pub fn set_record_entity_after(&self, record: bool) {
        self.api.set_record_entity_after(record);
    }

    /// Carry each executed hop's effects on the dispatch's transitions, for a verifier or debugger. Off by default (P-049).
    #[wasm_bindgen(js_name = setHopEffects)]
    pub fn set_hop_effects(&self, carry: bool) {
        self.api.set_hop_effects(carry);
    }

    /// Carry each tick's `effectResults` on the frame response, for a verifier. Off by default (P-015).
    #[wasm_bindgen(js_name = setFrameEffectResults)]
    pub fn set_frame_effect_results(&self, carry: bool) {
        self.api.set_frame_effect_results(carry);
    }

    /// A row-set reference resolved against this kernel's rows for its current user (`{ rows, total }`); a reference to a
    /// server-held entity is refused, this client has no server to ask.
    #[wasm_bindgen(js_name = resolveRows)]
    pub fn resolve_rows(&self, ref_json: &str) -> Result<String, JsError> {
        self.api.resolve_rows(ref_json).map_err(js)
    }

    pub fn seed(&self, entity_type: &str, rows_json: &str) -> Result<(), JsError> {
        self.api.seed(entity_type, rows_json).map_err(js)
    }

    pub fn remount(&self, traits_json: &str) -> Result<String, JsError> {
        self.pumped(self.api.remount(traits_json).map_err(js))
    }

    pub fn enter(
        &self,
        route_path: Option<String>,
        mount_key: &str,
        traits_json: &str,
    ) -> Result<String, JsError> {
        self.pumped(self.api
            .enter(route_path.as_deref(), mount_key, traits_json)
            .map_err(js))
    }

    pub fn leave(&self) -> Result<String, JsError> {
        self.api.leave().map_err(js)
    }

    /// The host's statement, made when it creates this kernel, that it opened a `"store"` kernel over the browser's rows.
    #[wasm_bindgen(js_name = stateBrowserStore)]
    pub fn state_browser_store(&self) {
        self.api.state_browser_store();
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none; the program carries its own messages.
    #[wasm_bindgen(js_name = setViewerLocale)]
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), JsError> {
        self.api.set_viewer_locale(locale).map_err(js)
    }

    pub fn mount(&self, traits_json: &str) -> Result<(), JsError> {
        self.api.mount(traits_json).map_err(js)
    }

    #[wasm_bindgen(js_name = bootMounts)]
    pub fn boot_mounts(&self, side: &str) -> Result<String, JsError> {
        self.api.boot_mounts(side).map_err(js)
    }

    #[wasm_bindgen(js_name = routeMounts)]
    pub fn route_mounts(&self, route_path: &str) -> Result<String, JsError> {
        self.api.route_mounts(route_path).map_err(js)
    }

    #[wasm_bindgen(js_name = pageCircuit)]
    pub fn page_circuit(
        &self,
        page: Option<String>,
        route: Option<String>,
    ) -> Result<String, JsError> {
        self.api
            .page_circuit(page.as_deref(), route.as_deref())
            .map_err(js)
    }

    #[wasm_bindgen(js_name = contractQuery)]
    pub fn contract_query(&self, query_json: &str) -> Result<String, JsError> {
        self.api.contract_query(query_json).map_err(js)
    }

    pub fn unmount(&self, traits_json: &str) -> Result<String, JsError> {
        self.api.unmount(traits_json).map_err(js)
    }

    /// The host's report of whether a trait's rendered output is on screen; gates its `[visible]` ticks.
    #[wasm_bindgen(js_name = setTraitOnScreen)]
    pub fn set_trait_on_screen(&self, trait_name: &str, on_screen: bool) {
        self.api.set_trait_on_screen(trait_name, on_screen);
    }

    #[wasm_bindgen(js_name = lastError)]
    pub fn last_error(&self) -> String {
        self.api.last_error()
    }
}

/// The server role: `start` a request, answer the I/O it asks for, `resume` the flight until it is done.
#[wasm_bindgen]
pub struct Server {
    api: std::rc::Rc<ServerApi>,
    /// The GPU answerer the host installed (`installGpu`): the server then holds every `gpu/` ask for it.
    gpu: std::cell::RefCell<Option<std::rc::Rc<orbital_canvas::GpuHost>>>,
}

impl Server {
    fn of(api: ServerApi, gpu: Option<std::rc::Rc<orbital_canvas::GpuHost>>) -> Server {
        if gpu.is_some() {
            api.embedded().hold_gpu();
        }
        Server { api: std::rc::Rc::new(api), gpu: std::cell::RefCell::new(gpu) }
    }
}

/// Answer the held `gpu/` ask `ticket` with the installed answerer. A deferring ask under a route runs in the
/// background and answers `serviceDeferred`; its completion's payload is held in the server and the request the kernel
/// builds for it (naming `heldPayload`, for the tab that asked) is handed to `on_completion` as `{ orbital, request }`,
/// or `null` when the outcome takes no declared route. Any other ask answers `gpuHeld` with the ticket its
/// outcome is held under.
async fn answer_held(
    api: std::rc::Rc<ServerApi>,
    gpu: std::rc::Rc<orbital_canvas::GpuHost>,
    ticket: u64,
    on_completion: js_sys::Function,
) -> orbital_core::embed::wire::IoAnswerWire {
    use orbital_core::embed::wire::{IoAnswerWire, Settled};
    use orbital_core::runtime::os::{OsError, OsErrorKind};
    let Some(ask) = api.embedded().take_gpu_ask(ticket) else {
        let missing: Result<orbital_core::Value, OsError> =
            Err(OsError::new(OsErrorKind::Invalid, format!("no gpu ask is held as {ticket}")));
        return IoAnswerWire::Os { result: Settled::from(missing) };
    };
    if ask.op.defers_completion() && ask.key.is_some() && ask.site.is_some() {
        wasm_bindgen_futures::spawn_local(async move {
            let outcome = gpu.answer_async(ask.op, &ask.args).await;
            let done = api.embedded().gpu_completion_request(&ask, outcome);
            let delivered = orbital_core::js_readable::to_js_readable_json(&done)
                .map_err(|e| JsValue::from_str(&e))
                .and_then(|json| on_completion.call1(&JsValue::NULL, &JsValue::from_str(&json)));
            if let Err(error) = delivered {
                if let Some(held) = done.as_ref().and_then(|done| done.request.held_payload) {
                    api.embedded().drop_held_payload(held);
                }
                console_error(&format!("{}: the completion could not be delivered: {error:?}", ask.op.name()));
            }
        });
        return IoAnswerWire::ServiceDeferred;
    }
    let outcome = gpu.answer_async(ask.op, &ask.args).await;
    IoAnswerWire::GpuHeld { ticket: api.embedded().hold_gpu_answer(outcome) }
}

struct BrowserWake(js_sys::Function);

// SAFETY: a wasm kernel runs on one thread; the wake never leaves it.
unsafe impl Send for BrowserWake {}
// SAFETY: as above.
unsafe impl Sync for BrowserWake {}

impl BrowserWake {
    fn call(&self) {
        if let Err(e) = self.0.call0(&JsValue::NULL) {
            console_error(&format!("onReady threw: {e:?}"));
        }
    }
}

struct BrowserAnswer(js_sys::Function);

// SAFETY: a wasm kernel runs on one thread; the answer never leaves it.
unsafe impl Send for BrowserAnswer {}

impl BrowserAnswer {
    fn call(self, answer: Result<String, String>) {
        let (answer, failure) = match answer {
            Ok(answer) => (JsValue::from_str(&answer), JsValue::UNDEFINED),
            Err(failure) => (JsValue::UNDEFINED, JsValue::from_str(&failure)),
        };
        if let Err(e) = self.0.call2(&JsValue::NULL, &answer, &failure) {
            console_error(&format!("inboundHold's answer threw: {e:?}"));
        }
    }
}

fn flight_id(flight: f64) -> Result<u64, JsError> {
    if flight.is_finite()
        && flight >= 0.0
        && flight.fract() == 0.0
        && flight <= 9_007_199_254_740_991.0
    {
        Ok(flight as u64)
    } else {
        Err(JsError::new(&format!("{flight} is not a flight id")))
    }
}

#[wasm_bindgen]
impl Server {
    #[wasm_bindgen(constructor)]
    pub fn new(resolved_schema_json: &str, halves: &str) -> Result<Server, JsError> {
        // A browser reads files only asynchronously: it loads the lazy ones with `loadLazyFiles`.
        ServerApi::with_halves_lazy(resolved_schema_json, halves, Some(std::sync::Arc::new(orbital_core::runtime::HostReadLazy)))
            .map(|api| Server::of(api, None))
            .map_err(js)
    }

    /// A server holding this one's registered program and none of its session: what a stateless host serves
    /// each request from, instead of registering the program again.
    pub fn fork(&self) -> Result<Server, JsError> {
        let gpu = self.gpu.borrow().clone();
        self.api.fork().map(|api| Server::of(api, gpu)).map_err(js)
    }

    #[wasm_bindgen(js_name = forkProgram)]
    pub fn fork_program(&self, program_json: &str) -> Result<Server, JsError> {
        self.api
            .fork_program(program_json)
            .map(|api| Server::of(api, self.gpu.borrow().clone()))
            .map_err(js)
    }

    /// Load the lazy `files` the host read into this server together, their programs in the same order (EXEC-LOAD-2);
    /// answers the files not taken, a `RefusedLazyFile[]`.
    #[wasm_bindgen(js_name = loadLazyFiles)]
    pub fn load_lazy_files(&self, files: Vec<String>, resolved_schema_jsons: Vec<String>) -> Result<String, JsError> {
        self.api.load_lazy_files(&files, &resolved_schema_jsons).map_err(js)
    }

    /// Install the GPU answerer: from now on the server holds every `gpu/` ask, and the host answers it by ticket
    /// with `answerGpu`, so no argument or answer crosses to JavaScript.
    #[wasm_bindgen(js_name = installGpu)]
    pub fn install_gpu(&self, gpu: &gpu::GpuHost) {
        *self.gpu.borrow_mut() = Some(gpu.inner.clone());
        self.api.embedded().hold_gpu();
    }

    /// Answer the held `gpu/` ask `ticket` (an `IoRequestWire` of kind `gpu`): resolves to the `IoAnswerWire` JSON to
    /// reply with. A deferred completion is handed to `onCompletion` (see [`answer_held`]).
    #[wasm_bindgen(js_name = answerGpu)]
    pub fn answer_gpu(&self, ticket: f64, on_completion: js_sys::Function) -> Result<js_sys::Promise, JsError> {
        let ticket = flight_id(ticket)?;
        let gpu = self
            .gpu
            .borrow()
            .clone()
            .ok_or_else(|| JsError::new("answerGpu: no gpu answerer is installed"))?;
        let api = self.api.clone();
        Ok(wasm_bindgen_futures::future_to_promise(async move {
            let answer = answer_held(api, gpu, ticket, on_completion).await;
            orbital_core::js_readable::to_js_readable_json(&answer)
                .map(|json| JsValue::from_str(&json))
                .map_err(|e| JsValue::from_str(&e))
        }))
    }

    /// Drop a held completion payload the host will not start (its call was cancelled).
    #[wasm_bindgen(js_name = dropHeldPayload)]
    pub fn drop_held_payload(&self, ticket: f64) -> Result<bool, JsError> {
        Ok(self.api.embedded().drop_held_payload(flight_id(ticket)?))
    }

    #[wasm_bindgen(js_name = osAllows)]
    pub fn os_allows(
        &self,
        requirement_json: &str,
        orbital: Option<String>,
    ) -> Result<bool, JsError> {
        self.api
            .os_allows(requirement_json, orbital.as_deref())
            .map_err(js)
    }

    #[wasm_bindgen(js_name = egressAllows)]
    pub fn egress_allows(&self, url: &str) -> bool {
        self.api.egress_allows(url)
    }

    #[wasm_bindgen(js_name = setOsAnchors)]
    pub fn set_os_anchors(&self, anchors_json: &str) -> Result<String, JsError> {
        self.api.set_os_anchors(anchors_json).map_err(js)
    }

    #[wasm_bindgen(js_name = osResolveArgs)]
    pub fn os_resolve_args(&self, op: &str, args_json: &str) -> Result<String, JsError> {
        self.api.os_resolve_args(op, args_json).map_err(js)
    }

    /// Feed a deferred raw `os/` outcome into the TLS operation the kernel parked under `key`: `null` when `key` parks
    /// none, `{ ask: { op, args } }` for the next raw ask the host must answer, or `{ done: Settled }`.
    #[wasm_bindgen(js_name = tlsComplete)]
    pub fn tls_complete(&self, key: &str, outcome_json: &str) -> Result<String, JsError> {
        self.api.tls_complete(key, outcome_json).map_err(js)
    }

    pub fn start(&self, orbital: &str, request_json: &str) -> Result<String, JsValue> {
        self.api.start(orbital, request_json).map_err(refusal_js)
    }

    /// [`Self::start`] as a caller the request does not describe: `input` admits only a declared external input of its trait, `wire` is a browser's request, `client` is the door's stated `client` option, absent when it states none (G-CROSS-959).
    #[wasm_bindgen(js_name = startAs)]
    pub fn start_as(&self, orbital: &str, request_json: &str, caller_json: &str) -> Result<String, JsValue> {
        self.api.start_as(orbital, request_json, caller_json).map_err(refusal_js)
    }

    pub fn resume(&self, flight: f64, replies_json: &str) -> Result<String, JsValue> {
        self.api
            .resume(flight_id(flight)?, replies_json)
            .map_err(refusal_js)
    }

    /// The answer of the next work that waited for its process, which the kernel already ran (`NextWire` JSON), or `null`.
    pub fn next(&self) -> Result<String, JsValue> {
        self.api.next().map_err(refusal_js)
    }

    /// `told()` each time `next` has something to take. wasm32 has no worker thread, so it runs inside the host call
    /// that made the answer ready: the host defers its `next`.
    #[wasm_bindgen(js_name = onReady)]
    pub fn on_ready(&self, told: js_sys::Function) {
        let wake = BrowserWake(told);
        self.api.on_ready(std::sync::Arc::new(move || wake.call()));
    }

    #[wasm_bindgen(js_name = holdsProcess)]
    pub fn holds_process(&self, flight: f64) -> Result<bool, JsError> {
        Ok(self.api.holds_process(flight_id(flight)?))
    }

    /// A live stream of `client`'s session opened (EXEC-DIST-9); the id closes it.
    #[wasm_bindgen(js_name = openSessionStream)]
    pub fn open_session_stream(&self, client: &str) -> f64 {
        self.api.open_session_stream(client) as f64
    }

    #[wasm_bindgen(js_name = closeSessionStream)]
    pub fn close_session_stream(&self, id: f64) -> Result<bool, JsError> {
        Ok(self.api.close_session_stream(flight_id(id)?))
    }

    #[wasm_bindgen(js_name = liveItemForClient)]
    pub fn live_item_for_client(
        &self,
        item_json: &str,
        client_id: Option<String>,
    ) -> Result<Option<String>, JsError> {
        self.api
            .live_item_for_client(item_json, client_id.as_deref())
            .map_err(js)
    }

    #[wasm_bindgen(js_name = dispatchStream)]
    pub fn dispatch_stream(&self) -> Result<String, JsError> {
        self.api.dispatch_stream().map_err(js)
    }

    #[wasm_bindgen(js_name = liveItems)]
    pub fn live_items(&self, response_json: &str, client_id: Option<String>) -> Result<String, JsError> {
        self.api.live_items(response_json, client_id.as_deref()).map_err(js)
    }

    #[wasm_bindgen(js_name = liveMessageItem)]
    pub fn live_message_item(&self, trait_name: &str, event: &str, payload_json: &str, client_id: Option<String>, ran_as_ref: Option<String>) -> Result<String, JsError> {
        self.api.live_message_item(trait_name, event, payload_json, client_id.as_deref(), ran_as_ref.as_deref()).map_err(js)
    }

    #[wasm_bindgen(js_name = liveItemsCompletion)]
    pub fn live_items_completion(&self, ran_json: &str, response_json: &str, client_id: Option<String>) -> Result<String, JsError> {
        self.api.live_items_completion(ran_json, response_json, client_id.as_deref()).map_err(js)
    }

    #[wasm_bindgen(js_name = openLiveStream)]
    pub fn open_live_stream(&self, client: &str, since: Option<String>) -> Result<f64, JsError> {
        self.api.open_live_stream(client, since.as_deref()).map(|id| id as f64).map_err(js)
    }

    #[wasm_bindgen(js_name = liveStreamNext)]
    pub fn live_stream_next(&self, id: f64) -> Result<String, JsError> {
        self.api.live_stream_next(flight_id(id)?).map_err(js)
    }

    #[wasm_bindgen(js_name = closeLiveStream)]
    pub fn close_live_stream(&self, id: f64) -> Result<bool, JsError> {
        Ok(self.api.close_live_stream(flight_id(id)?))
    }

    #[wasm_bindgen(js_name = livePublish)]
    pub fn live_publish(&self, item_json: &str) -> Result<String, JsError> {
        self.api.live_publish(item_json).map_err(js)
    }

    #[wasm_bindgen(js_name = liveRelease)]
    pub fn live_release(&self, item_json: &str) -> Result<String, JsError> {
        self.api.live_release(item_json).map_err(js)
    }

    #[wasm_bindgen(js_name = liveDirectAnswered)]
    pub fn live_direct_answered(&self, delta_json: &str) -> Result<String, JsError> {
        self.api.live_direct_answered(delta_json).map_err(js)
    }

    #[wasm_bindgen(js_name = resolveRows)]
    pub fn resolve_rows(
        &self,
        ref_json: &str,
        client_id: Option<String>,
    ) -> Result<String, JsValue> {
        self.api
            .resolve_rows(ref_json, client_id.as_deref())
            .map_err(refusal_js)
    }

    /// Follow a free-running schedule that records every mailbox turn; [`Self::recorded_schedule`] reads it.
    #[wasm_bindgen(js_name = recordSchedule)]
    pub fn record_schedule(&self) {
        self.api.record_schedule();
    }

    /// The entries the followed schedule recorded, as `RecordedEntry[]` JSON; `[]` while none is followed.
    #[wasm_bindgen(js_name = recordedSchedule)]
    pub fn recorded_schedule(&self) -> Result<String, JsError> {
        self.api.recorded_schedule().map_err(js)
    }

    #[wasm_bindgen(js_name = readEntityRows)]
    pub fn read_entity_rows(&self, entity: &str, viewer_json: Option<String>) -> Result<String, JsValue> {
        self.api.read_entity_rows(entity, viewer_json.as_deref()).map_err(refusal_js)
    }

    #[wasm_bindgen(js_name = resumeResolve)]
    pub fn resume_resolve(&self, flight: f64, replies_json: &str) -> Result<String, JsValue> {
        self.api
            .resume_resolve(flight_id(flight)?, replies_json)
            .map_err(refusal_js)
    }

    /// `on_ready()` once resolve `flight`, which awaited no host request, has the reply it is parked on (the kernel's wake).
    #[wasm_bindgen(js_name = resolveReady)]
    pub fn resolve_ready(&self, flight: f64, on_ready: js_sys::Function) -> Result<bool, JsValue> {
        let wake = BrowserWake(on_ready);
        Ok(self.api.when_resolve_ready(
            flight_id(flight)?,
            Box::new(move || {
                if let Err(e) = wake.0.call0(&JsValue::NULL) {
                    tracing::error!("resolveReady {flight}: onReady threw: {e:?}");
                }
            }),
        ))
    }

    pub fn abandon(&self, flight: f64) -> Result<bool, JsError> {
        Ok(self.api.abandon(flight_id(flight)?))
    }

    #[wasm_bindgen(js_name = inFlight)]
    pub fn in_flight(&self) -> u32 {
        u32::try_from(self.api.in_flight()).unwrap_or(u32::MAX)
    }

    #[wasm_bindgen(js_name = getState)]
    pub fn get_state(&self, trait_name: &str, entity_id: Option<String>) -> String {
        self.api.get_state(trait_name, entity_id.as_deref())
    }

    #[wasm_bindgen(js_name = routeRequests)]
    pub fn route_requests(&self, route_path: &str) -> Result<String, JsError> {
        self.api.route_requests(route_path).map_err(js)
    }

    #[wasm_bindgen(js_name = bootRequests)]
    pub fn boot_requests(&self, side: &str) -> Result<String, JsError> {
        self.api.boot_requests(side).map_err(js)
    }

    #[wasm_bindgen(js_name = completionRequest)]
    pub fn completion_request(&self, completion_json: &str) -> Result<String, JsError> {
        self.api.completion_request(completion_json).map_err(js)
    }

    #[wasm_bindgen(js_name = endKeyedAsk)]
    pub fn end_keyed_ask(&self, site_json: &str, key: &str) -> Result<(), JsError> {
        self.api.end_keyed_ask(site_json, key).map_err(js)
    }

    #[wasm_bindgen(js_name = browserRuns)]
    pub fn browser_runs(&self, trait_name: &str) -> bool {
        self.api.browser_runs(trait_name)
    }

    #[wasm_bindgen(js_name = browserCompletionPayload)]
    pub fn browser_completion_payload(&self, trait_name: &str, payload_json: &str) -> Result<String, JsError> {
        self.api.browser_completion_payload(trait_name, payload_json).map_err(js)
    }

    #[wasm_bindgen(js_name = routeMounts)]
    pub fn route_mounts(&self, route_path: &str) -> Result<String, JsError> {
        self.api.route_mounts(route_path).map_err(js)
    }

    #[wasm_bindgen(js_name = pageCircuit)]
    pub fn page_circuit(
        &self,
        page: Option<String>,
        route: Option<String>,
    ) -> Result<String, JsError> {
        self.api
            .page_circuit(page.as_deref(), route.as_deref())
            .map_err(js)
    }

    /// One question about the registered program (a `ContractQuery` as JSON): its answer as JSON.
    #[wasm_bindgen(js_name = contractQuery)]
    pub fn contract_query(&self, query_json: &str) -> Result<String, JsError> {
        self.api.contract_query(query_json).map_err(js)
    }

    #[wasm_bindgen(js_name = setManagedProgram)]
    pub fn set_managed_program(&self, program_json: &str) -> Result<(), JsError> {
        self.api.set_managed_program(program_json).map_err(js)
    }

    pub fn mount(&self, traits_json: &str) -> Result<(), JsError> {
        self.api.mount(traits_json).map_err(js)
    }

    pub fn remount(&self, traits_json: &str) -> Result<(), JsError> {
        self.api.remount(traits_json).map_err(js)
    }

    #[wasm_bindgen(js_name = setCapabilities)]
    pub fn set_capabilities(
        &self,
        entity_type: &str,
        query_json: &str,
        write_json: &str,
    ) -> Result<(), JsError> {
        self.api
            .set_capabilities(entity_type, query_json, write_json)
            .map_err(js)
    }

    #[wasm_bindgen(js_name = mountClient)]
    pub fn mount_client(
        &self,
        client: &str,
        orbital: &str,
        traits_json: &str,
    ) -> Result<(), JsError> {
        self.api
            .mount_client(client, orbital, traits_json)
            .map_err(js)
    }

    #[wasm_bindgen(js_name = unmountClient)]
    pub fn unmount_client(
        &self,
        client: &str,
        orbital: &str,
        traits_json: &str,
    ) -> Result<(), JsError> {
        self.api
            .unmount_client(client, orbital, traits_json)
            .map_err(js)
    }

    #[wasm_bindgen(js_name = releaseClient)]
    pub fn release_client(&self, client: &str) {
        self.api.release_client(client);
    }

    #[wasm_bindgen(js_name = setUnconnectedSessionExpiry)]
    pub fn set_unconnected_session_expiry(&self, expiry_ms: Option<f64>) {
        self.api
            .set_unconnected_session_expiry(expiry_ms.map(|ms| ms.max(0.0) as u64));
    }

    #[wasm_bindgen(js_name = wake)]
    pub fn wake(&self, now_ms: f64) -> Result<String, JsError> {
        self.api.wake(now_ms.max(0.0) as u64).map_err(js)
    }

    #[wasm_bindgen(js_name = driveDue)]
    pub fn drive_due(&self, now_ms: f64) -> Result<String, JsError> {
        self.api.drive_due(now_ms.max(0.0) as u64).map_err(js)
    }

    /// `answered(answer, failure)` hears the delivery's answer, within this call or after a later wake.
    #[wasm_bindgen(js_name = inboundHold)]
    pub fn inbound_hold(&self, hold_json: &str, now_ms: f64, answered: js_sys::Function) -> Result<(), JsError> {
        let heard = BrowserAnswer(answered);
        self.api.inbound_hold(hold_json, now_ms.max(0.0) as u64, Box::new(move |answer| heard.call(answer))).map_err(js)
    }

    #[wasm_bindgen(js_name = inboundSettle)]
    pub fn inbound_settle(&self, settle_json: &str, now_ms: f64) -> Result<(), JsError> {
        self.api.inbound_settle(settle_json, now_ms.max(0.0) as u64).map_err(js)
    }

    #[wasm_bindgen(js_name = nextWakeInMs)]
    pub fn next_wake_in_ms(&self, now_ms: f64) -> Option<f64> {
        self.api.next_wake_in_ms(now_ms.max(0.0) as u64).map(|ms| ms as f64)
    }

    #[wasm_bindgen(js_name = setStateful)]
    pub fn set_stateful(&self, stateful: bool) {
        self.api.set_stateful(stateful);
    }

    #[wasm_bindgen(js_name = pendingBackgroundTicks)]
    pub fn pending_background_ticks(&self) -> Result<String, JsError> {
        self.api.pending_background_ticks().map_err(js)
    }

    #[wasm_bindgen(js_name = declaresTicks)]
    pub fn declares_ticks(&self) -> bool {
        self.api.declares_ticks()
    }

    #[wasm_bindgen(js_name = tickPause)]
    pub fn tick_pause(&self) {
        self.api.tick_pause();
    }

    #[wasm_bindgen(js_name = tickResume)]
    pub fn tick_resume(&self) {
        self.api.tick_resume();
    }

    #[wasm_bindgen(js_name = tickPaused)]
    pub fn tick_paused(&self) -> bool {
        self.api.tick_paused()
    }

    #[wasm_bindgen(js_name = lastError)]
    pub fn last_error(&self) -> String {
        self.api.last_error()
    }
}

/// The encrypted credential store for a host whose rows answer asynchronously: the host lists its rows and `load`s them,
/// runs an operation, then applies `takeWrites()` to its medium in order. See `credentials::VaultApi`.
#[wasm_bindgen]
pub struct CredentialVault {
    api: credentials::VaultApi,
}

#[wasm_bindgen]
impl CredentialVault {
    #[wasm_bindgen(constructor)]
    pub fn new(
        master_key: Option<String>,
        previous_key: Option<String>,
    ) -> Result<CredentialVault, JsError> {
        credentials::VaultApi::new(master_key.as_deref(), previous_key.as_deref())
            .map(|api| CredentialVault { api })
            .map_err(js)
    }

    #[wasm_bindgen(getter)]
    pub fn enabled(&self) -> bool {
        self.api.enabled()
    }

    pub fn load(&self, rows_json: &str) -> Result<u32, JsError> {
        self.api
            .load(rows_json)
            .map(|count| count as u32)
            .map_err(js)
    }

    pub fn resolve(
        &self,
        name: &str,
        principal: Option<String>,
    ) -> Result<Option<String>, JsError> {
        self.api.resolve(name, principal.as_deref()).map_err(js)
    }

    pub fn label(&self, name: &str, principal: Option<String>) -> Result<Option<String>, JsError> {
        self.api.label(name, principal.as_deref()).map_err(js)
    }

    #[wasm_bindgen(js_name = snapshotEnv)]
    pub fn snapshot_env(&self) -> Result<String, JsError> {
        self.api.snapshot_env().map_err(js)
    }

    pub fn entries(&self, principal: Option<String>) -> Result<String, JsError> {
        self.api.entries(principal.as_deref()).map_err(js)
    }

    pub fn listing(&self) -> Result<String, JsError> {
        self.api.listing().map_err(js)
    }

    pub fn set(
        &self,
        service: &str,
        name: &str,
        value: &str,
        principal: Option<String>,
        label: Option<String>,
    ) -> Result<String, JsError> {
        self.api
            .set(service, name, value, principal.as_deref(), label.as_deref())
            .map_err(js)
    }

    pub fn replace(
        &self,
        name: &str,
        value: &str,
        principal: Option<String>,
    ) -> Result<String, JsError> {
        self.api
            .replace(name, value, principal.as_deref())
            .map_err(js)
    }

    pub fn persist(
        &self,
        name: &str,
        value: &str,
        principal: Option<String>,
        label: Option<String>,
    ) -> Result<String, JsError> {
        self.api
            .persist(name, value, principal.as_deref(), label.as_deref())
            .map_err(js)
    }

    pub fn remove(&self, name: &str, principal: Option<String>) -> Result<bool, JsError> {
        self.api.remove(name, principal.as_deref()).map_err(js)
    }

    pub fn rotate(&self) -> Result<String, JsError> {
        self.api.rotate().map_err(js)
    }

    #[wasm_bindgen(js_name = connectBegin)]
    pub fn connect_begin(&self, grant_json: &str) -> Result<String, JsError> {
        self.api.connect_begin(grant_json).map_err(js)
    }

    #[wasm_bindgen(js_name = refreshBegin)]
    pub fn refresh_begin(&self, name: &str, principal: Option<String>) -> Result<String, JsError> {
        self.api
            .refresh_begin(name, principal.as_deref())
            .map_err(js)
    }

    #[wasm_bindgen(js_name = connectFinish)]
    pub fn connect_finish(&self, ticket: f64, status: u16, body: &str) -> Result<String, JsError> {
        self.api
            .connect_finish(ticket as u64, status, body)
            .map_err(js)
    }

    #[wasm_bindgen(js_name = connectAbandon)]
    pub fn connect_abandon(&self, ticket: f64) -> Result<bool, JsError> {
        self.api.connect_abandon(ticket as u64).map_err(js)
    }

    #[wasm_bindgen(js_name = takeWrites)]
    pub fn take_writes(&self) -> Result<String, JsError> {
        self.api.take_writes().map_err(js)
    }
}

/// Install the language data a host assembles from its installed `@almadar/core` and `@almadar/std`
/// (`readLanguageBundle`): the operator table that routes `program/*` and the other host effects.
#[wasm_bindgen(js_name = installLanguage)]
pub fn install_language(bundle_json: &str) -> Result<(), JsError> {
    api::install_language(bundle_json).map_err(js)
}

#[wasm_bindgen(js_name = osGlobMatches)]
pub fn os_glob_matches(glob: &str, path: &str) -> bool {
    api::os_glob_matches(glob, path)
}

#[wasm_bindgen(js_name = fxHash01)]
pub fn fx_hash01(seed: &str, salt: u32) -> f64 {
    api::fx_hash01(seed, salt)
}

#[wasm_bindgen(js_name = skinWorldMatrices)]
pub fn skin_world_matrices(bones_json: &str, pose_json: &str) -> Result<String, JsError> {
    api::skin_world_matrices(bones_json, pose_json).map_err(js)
}

#[wasm_bindgen(js_name = skinVertices)]
pub fn skin_vertices(
    mesh_json: &str,
    bind_json: &str,
    current_json: &str,
) -> Result<String, JsError> {
    api::skin_vertices(mesh_json, bind_json, current_json).map_err(js)
}

#[wasm_bindgen(js_name = skinComposeAffine)]
pub fn skin_compose_affine(a_json: &str, b_json: &str) -> Result<String, JsError> {
    api::skin_compose_affine(a_json, b_json).map_err(js)
}

#[wasm_bindgen(js_name = skinInvertAffine)]
pub fn skin_invert_affine(matrix_json: &str, bone: u32) -> Result<String, JsError> {
    api::skin_invert_affine(matrix_json, bone).map_err(js)
}

#[wasm_bindgen(js_name = skinApplyAffine)]
pub fn skin_apply_affine(matrix_json: &str, x: f64, y: f64) -> Result<String, JsError> {
    api::skin_apply_affine(matrix_json, x, y).map_err(js)
}

#[wasm_bindgen(js_name = skinTriangleAffine)]
pub fn skin_triangle_affine(src_json: &str, dst_json: &str) -> Result<String, JsError> {
    api::skin_triangle_affine(src_json, dst_json).map_err(js)
}

#[wasm_bindgen(js_name = skinVertexBounds)]
pub fn skin_vertex_bounds(points_json: &str) -> Result<String, JsError> {
    api::skin_vertex_bounds(points_json).map_err(js)
}

/// The typed event request a `program/dispatch` call names, as an object; a record that is no event request throws the reason.
#[wasm_bindgen(js_name = parseEventRequest)]
pub fn parse_event_request(payload_json: &str, options_json: &str) -> Result<JsValue, JsError> {
    let request = api::parse_event_request(payload_json, options_json).map_err(js)?;
    js_sys::JSON::parse(&request)
        .map_err(|_| JsError::new("parseEventRequest: the kernel wrote no JSON"))
}

/// The kernel's verdict on language packs (`[{ package, definition }]` as JSON): throws the refusal that names each pack, section and word.
#[wasm_bindgen(js_name = validatePacks)]
pub fn validate_packs(packs_json: &str) -> Result<(), JsError> {
    api::validate_packs(packs_json).map_err(js)
}

/// The program's emitter-to-listener wire table (`EventWire[]` as JSON), by the source rule the kernel delivers by.
#[wasm_bindgen(js_name = eventWires)]
pub fn event_wires(schema_json: &str) -> Result<String, JsError> {
    api::event_wires(schema_json).map_err(js)
}

/// Whether the Chrome match pattern `pattern` matches `url`.
#[wasm_bindgen(js_name = tabUrlMatches)]
pub fn tab_url_matches(pattern: &str, url: &str) -> bool {
    api::tab_url_matches(pattern, url)
}

/// What a host's refused answer means to a client (`RefusalWire` JSON), from its HTTP `status` and `body`.
#[wasm_bindgen(js_name = refusalOfAnswer)]
pub fn refusal_of_answer(status: u16, body: &str) -> Result<String, JsError> {
    api::refusal_of_answer(status, body).map_err(js)
}

/// One `ContractQuery` (as JSON) answered for a host with no registered program, as JSON.
#[wasm_bindgen(js_name = contractQueryWithoutProgram)]
pub fn contract_query_without_program(query_json: &str) -> Result<String, JsError> {
    api::contract_query_without_program(query_json).map_err(js)
}

/// The traits each of a `TraitDefinition[]` (as JSON) embeds, by the kernel: `string[][]` as JSON, in the order given.
#[wasm_bindgen(js_name = embeddedTraitRefs)]
pub fn embedded_trait_refs(traits_json: &str) -> Result<String, JsError> {
    api::embedded_trait_refs(traits_json).map_err(js)
}

/// The names of the `os/` operations whose keyed call may defer its completion, as a JSON array.
#[wasm_bindgen(js_name = osDeferringOps)]
pub fn os_deferring_ops() -> Result<String, JsError> {
    api::os_deferring_ops().map_err(js)
}

/// The names of the `os/` operations whose keyed call is a stream, as a JSON array.
#[wasm_bindgen(js_name = osStreamOps)]
pub fn os_stream_ops() -> Result<String, JsError> {
    api::os_stream_ops().map_err(js)
}

#[wasm_bindgen(js_name = credentialReads)]
pub fn credential_reads(op: &str, args_json: &str, principal: Option<String>) -> Result<String, JsError> {
    api::credential_reads(op, args_json, principal.as_deref()).map_err(js)
}

#[wasm_bindgen(js_name = resolveCredentialSegments)]
pub fn resolve_credential_segments(op: &str, args_json: &str, principal: Option<String>, held_json: &str) -> Result<String, JsError> {
    api::resolve_credential_segments(op, args_json, principal.as_deref(), held_json).map_err(js)
}

#[wasm_bindgen(js_name = isPublicAddress)]
pub fn is_public_address(ip: &str) -> Result<bool, JsError> {
    ip.parse()
        .map(orbital_core::runtime::http_wire::is_public_address)
        .map_err(|e| js(format!("parse ip: {e}")))
}

/// Evaluate `expressionsJson` (`SExpr[]`) against `contextJson` (`EvalContextWire`) in one crossing:
/// `EvalOutcomeWire[]` as JSON, in order.
#[wasm_bindgen(js_name = evaluateMany)]
pub fn evaluate_many(context_json: &str, expressions_json: &str) -> Result<String, JsError> {
    api::evaluate_many(context_json, expressions_json).map_err(js)
}

/// Resolve every prop value of a render against `contextJson` in one crossing: each binding, embedded ones
/// included, and each operator call (`EvalOutcomeWire[]` as JSON, in order).
#[wasm_bindgen(js_name = resolveValues)]
pub fn resolve_values(context_json: &str, values_json: &str) -> Result<String, JsError> {
    api::resolve_values(context_json, values_json).map_err(js)
}

/// Every guard of a render against a context in one crossing (`GuardOutcomeWire[]` as JSON).
#[wasm_bindgen(js_name = evaluateGuards)]
pub fn evaluate_guards(context_json: &str, guards_json: &str) -> Result<String, JsError> {
    api::evaluate_guards(context_json, guards_json).map_err(js)
}

/// What a form paints: `rulesJson` (`FormRulesWire`) against `valuesJson` (`FormValuesWire`), as `FormOutcomesWire`
/// JSON. A failing rule throws.
#[wasm_bindgen(js_name = formOutcomes)]
pub fn form_outcomes(rules_json: &str, values_json: &str) -> Result<String, JsError> {
    api::form_outcomes(rules_json, values_json).map_err(js)
}

/// A `renderItem` lambda's body for one row, by the kernel.
#[wasm_bindgen(js_name = rowTemplate)]
pub fn row_template(lambda_json: &str, row_json: &str, index: u32) -> Result<String, JsError> {
    api::row_template(lambda_json, row_json, index).map_err(js)
}

/// Whether each row action is drawn for a row, by the kernel (`boolean[]` as JSON).
#[wasm_bindgen(js_name = rowActionsShown)]
pub fn row_actions_shown(actions_json: &str, row_json: &str, bindings_json: &str) -> Result<String, JsError> {
    api::row_actions_shown(actions_json, row_json, bindings_json).map_err(js)
}

/// A row action's event payload, by the kernel (`RowActionOutcomeWire` as JSON).
#[wasm_bindgen(js_name = rowActionPayload)]
pub fn row_action_payload(action_json: &str, row_json: &str, bindings_json: &str) -> Result<String, JsError> {
    api::row_action_payload(action_json, row_json, bindings_json).map_err(js)
}

/// A row action's resolved destination, by the kernel (`RowActionOutcomeWire` as JSON).
#[wasm_bindgen(js_name = rowActionRoute)]
pub fn row_action_route(destination_json: &str, row_json: &str, bindings_json: &str) -> Result<String, JsError> {
    api::row_action_route(destination_json, row_json, bindings_json).map_err(js)
}

/// One expression with its trace (`EvalTracedWire` as JSON).
#[wasm_bindgen(js_name = evaluateTraced)]
pub fn evaluate_traced(context_json: &str, expression_json: &str) -> Result<String, JsError> {
    api::evaluate_traced(context_json, expression_json).map_err(js)
}

/// Effects run in order against a row (`TraceEffectsWire` as JSON): a trace per effect, the events raised, the writes made.
#[wasm_bindgen(js_name = traceEffects)]
pub fn trace_effects(context_json: &str, effects_json: &str) -> Result<String, JsError> {
    api::trace_effects(context_json, effects_json).map_err(js)
}

/// A listen route's `with` mapping applied to the source payload (the mapped payload as JSON).
#[wasm_bindgen(js_name = bestPathMatch)]
pub fn best_path_match(route: &str, patterns_json: &str) -> Result<Option<String>, JsError> {
    api::best_path_match(route, patterns_json).map_err(js)
}

#[wasm_bindgen(js_name = routeParams)]
pub fn route_params(pattern: &str, route: &str) -> Result<String, JsError> {
    api::route_params(pattern, route).map_err(js)
}

/// The route event a client host's outcome fires: `{ trait, entityId?, event, payload }` as JSON, `undefined` when none.
#[wasm_bindgen(js_name = hostAskRoute)]
pub fn host_ask_route(completion_json: &str, outcome_json: &str) -> Result<Option<String>, JsError> {
    api::host_ask_route(completion_json, outcome_json).map_err(js)
}

/// `browser/read-file` over the ask's args: `{ ok } | { error, kind }` as JSON.
#[wasm_bindgen(js_name = readPickedFile)]
pub fn read_picked_file(args_json: &str) -> Result<String, JsError> {
    api::read_picked_file(args_json).map_err(js)
}

#[wasm_bindgen(js_name = localeOfPath)]
pub fn locale_of_path(path: &str, locales_json: &str, viewer: Option<String>) -> Result<Option<String>, JsError> {
    api::locale_of_path(path, locales_json, viewer).map_err(js)
}

/// A `kv/` ask checked by the kernel: `{"ok":{store,mode,action}}` or `{"error":{kind,message}}` as JSON text.
#[wasm_bindgen(js_name = kvCheckRequest)]
pub fn kv_check_request(op: &str, args_json: &str) -> Result<String, JsError> {
    api::kv_check_request(op, args_json).map_err(js)
}

/// The entries a kv scan returns: under `prefix`, in UTF-8 byte order, cut to `limit`.
#[wasm_bindgen(js_name = kvOrderScan)]
pub fn kv_order_scan(entries_json: &str, prefix: &str, limit: Option<u32>) -> Result<String, JsError> {
    api::kv_order_scan(entries_json, prefix, limit).map_err(js)
}

/// The tokens of a `.lolo` source as JSON text.
#[wasm_bindgen(js_name = lexLolo)]
pub fn lex_lolo(source: &str) -> Result<String, JsError> {
    api::lex_lolo(source).map_err(js)
}

/// An English `.lolo` source rendered in `lang`.
#[wasm_bindgen(js_name = localizeLolo)]
pub fn localize_lolo(source: &str, lang: &str) -> Result<String, JsError> {
    api::localize_lolo(source, lang).map_err(js)
}

/// The English -> native word map of `lang` as JSON text.
#[wasm_bindgen(js_name = localizeMap)]
pub fn localize_map(lang: &str) -> Result<String, JsError> {
    api::localize_map(lang).map_err(js)
}

/// An English `.orb` document (JSON text) rendered in `lang`.
#[wasm_bindgen(js_name = localizeOrb)]
pub fn localize_orb(value_json: &str, lang: &str) -> Result<String, JsError> {
    api::localize_orb(value_json, lang).map_err(js)
}

#[wasm_bindgen(js_name = mapListenPayload)]
pub fn map_listen_payload(mapping_json: &str, payload_json: &str) -> Result<String, JsError> {
    api::map_listen_payload(mapping_json, payload_json).map_err(js)
}

pub use orbital_core::embed::memory::MemoryStoreApi;
pub use orbital_core::runtime::{LazyProgram, LazySource};
pub use orbital_core::OrbitalSchema;

#[derive(Default)]
#[wasm_bindgen]
pub struct MemoryStore {
    api: MemoryStoreApi,
}

#[wasm_bindgen]
impl MemoryStore {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            api: MemoryStoreApi::new(),
        }
    }
    #[wasm_bindgen(js_name = getById)]
    pub fn get_by_id(&self, entity_type: &str, id: &str) -> Result<String, JsError> {
        self.api.get_by_id(entity_type, id).map_err(js)
    }
    #[wasm_bindgen(js_name = list)]
    pub fn list(&self, entity_type: &str, limit: Option<usize>) -> Result<String, JsError> {
        self.api.list_limited(entity_type, limit).map_err(js)
    }
    #[wasm_bindgen(js_name = create)]
    pub fn create(&self, entity_type: &str, data_json: &str) -> Result<String, JsError> {
        self.api.create(entity_type, data_json).map_err(js)
    }
    #[wasm_bindgen(js_name = update)]
    pub fn update(&self, entity_type: &str, id: &str, data_json: &str) -> Result<String, JsError> {
        self.api.update(entity_type, id, data_json).map_err(js)
    }
    #[wasm_bindgen(js_name = delete)]
    pub fn delete(&self, entity_type: &str, id: &str) -> Result<(), JsError> {
        self.api.delete(entity_type, id).map_err(js)
    }
    #[wasm_bindgen(js_name = queryPage)]
    pub fn query_page(&self, entity_type: &str, query_json: &str) -> Result<String, JsError> {
        self.api.query_page(entity_type, query_json).map_err(js)
    }
    #[wasm_bindgen(js_name = queryIds)]
    pub fn query_ids(&self, entity_type: &str, query_json: &str) -> Result<String, JsError> {
        self.api.query_ids(entity_type, query_json).map_err(js)
    }
    #[wasm_bindgen(js_name = writeWhere)]
    pub fn write_where(&self, op_json: &str) -> Result<String, JsError> {
        self.api.write_where(op_json).map_err(js)
    }
    #[wasm_bindgen(js_name = writeBatch)]
    pub fn write_batch(&self, batch_json: &str) -> Result<String, JsError> {
        self.api.write_batch(batch_json).map_err(js)
    }
    #[wasm_bindgen(js_name = queryCapabilities)]
    pub fn query_capabilities(&self) -> Result<String, JsError> {
        self.api.query_capabilities().map_err(js)
    }
    #[wasm_bindgen(js_name = writeCapabilities)]
    pub fn write_capabilities(&self) -> Result<String, JsError> {
        self.api.write_capabilities().map_err(js)
    }
    #[wasm_bindgen(js_name = snapshot)]
    pub fn snapshot(&self) -> Result<String, JsError> {
        self.api.snapshot().map_err(js)
    }
    #[wasm_bindgen(js_name = bindCollection)]
    pub fn bind_collection(&self, entity_type: &str, collection: &str) {
        self.api.bind_collection(entity_type, collection);
    }
    #[wasm_bindgen]
    pub fn clear(&self) -> Result<(), JsError> {
        self.api.clear().map_err(js)
    }
}
