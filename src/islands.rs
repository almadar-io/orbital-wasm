//! Compiled islands for a browser host (P-039): the host compiles each island's module and runs it when the kernel
//! asks, with the kernel's own `pow` as its import (`islandPow`); every decision about when an island answers is the
//! kernel's (`evaluator::islands`).

use orbital_core::evaluator::steps::StepMeter;
use crate::Kernel;
use orbital_core::evaluator::islands::{answer_bytes, call_value, IslandRunner};
use orbital_core::ir::step::island::{IslandCall, IslandMemory, IslandSpec};
use orbital_core::json_value::from_json_str;
use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;

thread_local! {
    static CALLS: RefCell<Vec<IslandCall>> = const { RefCell::new(Vec::new()) };
    /// The meter of the island run in flight: the JS glue calls `islandCall` back with no per-run handle.
    static RUNNING: RefCell<Option<Arc<StepMeter>>> = const { RefCell::new(None) };
}

struct Running(Option<Arc<StepMeter>>);

impl Running {
    fn enter(meter: Option<&Arc<StepMeter>>) -> Self {
        Self(RUNNING.with(|running| running.replace(meter.cloned())))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.with(|running| *running.borrow_mut() = self.0.take());
    }
}
use wasm_bindgen::prelude::*;

struct HostRunner {
    run: js_sys::Function,
    learn: js_sys::Function,
}

// SAFETY: a wasm kernel runs on one thread; the runner never leaves it.
unsafe impl Send for HostRunner {}

impl IslandRunner for HostRunner {
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)> {
        let _running = Running::enter(meter);
        let answer = self
            .run
            .call3(
                &JsValue::NULL,
                &JsValue::from_str(key),
                &js_sys::Uint8Array::from(input),
                // A JS number is exact only to 2^53 - 1; past it `BigInt` would wrap the i64 global negative.
                &JsValue::from_f64(steps_left.min((1 << 53) - 1) as f64),
            )
            .map_err(|e| tracing::error!("island {key}: the host's run threw: {e:?}"))
            .ok()?;
        if answer.is_undefined() {
            return None;
        }
        let Some((memory, used)) = island_answer(&answer) else {
            tracing::error!("island {key}: the host's answer is not {{ memory: Uint8Array, used: number }}");
            return None;
        };
        Some((memory.to_vec(), used as u64))
    }

    fn learn(&self, specs: &[IslandSpec]) {
        match orbital_core::js_readable::to_js_readable_json(specs) {
            Ok(json) => {
                if let Err(e) = self.learn.call1(&JsValue::NULL, &JsValue::from_str(&json)) {
                    tracing::error!("islands: the host's learn threw: {e:?}");
                }
            }
            Err(e) => tracing::error!("islands: encode added specs: {e}"),
        }
    }
}

fn island_answer(answer: &JsValue) -> Option<(js_sys::Uint8Array, f64)> {
    let memory = js_sys::Reflect::get(answer, &JsValue::from_str("memory")).ok()?.dyn_into::<js_sys::Uint8Array>().ok()?;
    let used = js_sys::Reflect::get(answer, &JsValue::from_str("used")).ok()?.as_f64()?;
    Some((memory, used))
}

#[wasm_bindgen]
impl Kernel {
    /// Adds the islands of `specs_json` (the program's `islands` asset) to this kernel. `run(key, input)` runs
    /// the island of `key` with `input` written from address 0 and `steps_left` (a number) in its `steps_left` global;
    /// `learn(specsJson)` is told the specs added later; answers `{ memory: Uint8Array, used: number }` (memory up to its `heap` export, steps used), or `undefined` when it trapped.
    #[wasm_bindgen(js_name = installIslands)]
    pub fn install_islands(&self, specs_json: &str, run: js_sys::Function, learn: js_sys::Function) -> Result<(), JsError> {
        let specs: Vec<IslandSpec> =
            serde_json::from_str(specs_json).map_err(|e| JsError::new(&format!("islands: {e}")))?;
        self.api
            .embedded()
            .kernel()
            .install_islands(&specs, Box::new(HostRunner { run, learn }))
            .map_err(|e| JsError::new(&e))
    }
}

/// The power an island imports as `kernel.pow`: `math/pow`'s, so an island answers what evaluation answers.
#[wasm_bindgen(js_name = islandPow)]
pub fn island_pow(base: f64, exp: f64) -> f64 {
    orbital_core::evaluator::islands::pow(base, exp)
}

/// How many of this instance's island consultations reached `stage` (`evaluator::islands::stage`).
#[wasm_bindgen(js_name = islandStage)]
pub fn island_stage(stage: u32) -> u32 {
    u32::try_from(orbital_core::evaluator::islands::stage(stage as usize)).unwrap_or(u32::MAX)
}

struct JsMemory<'a>(&'a js_sys::Uint8Array);

impl IslandMemory for JsMemory<'_> {
    fn read(&self, at: u32, len: u32) -> Option<Cow<'_, [u8]>> {
        let end = at.checked_add(len)?;
        (end <= self.0.length()).then(|| Cow::Owned(self.0.subarray(at, end).to_vec()))
    }
}

/// Keeps one island `calls[i]` (JSON) for `islandCall` and answers its handle; the host registers each call once.
#[wasm_bindgen(js_name = islandCallRegister)]
pub fn island_call_register(call_json: &str) -> Result<u32, JsError> {
    let call: IslandCall = from_json_str(call_json).map_err(|e| JsError::new(&format!("island call: {e}")))?;
    CALLS.with(|calls| {
        let mut calls = calls.borrow_mut();
        calls.push(call);
        u32::try_from(calls.len() - 1).map_err(|_| JsError::new("island call: too many calls"))
    })
}

/// The host side of an island's `kernel.call`, as the native runner answers it (`call_value`, `answer_bytes`): the call
/// registered as `handle`, `memory` a view of the island's memory read only where the arguments are (`args_ptr`), and
/// `alloc(size)` the island's own `alloc` export. Answers `{ origin: number, bytes: Uint8Array }` to write at
/// `origin`, or `undefined` for a trap; an operator that failed throws its error.
#[wasm_bindgen(js_name = islandCall)]
pub fn island_call(handle: u32, memory: &js_sys::Uint8Array, args_ptr: u32, alloc: &js_sys::Function) -> Result<JsValue, JsError> {
    let Some(call) = CALLS.with(|calls| calls.borrow().get(handle as usize).cloned()) else {
        return Err(JsError::new(&format!("island call: no call is registered as {handle}")));
    };
    let meter = RUNNING.with(|running| running.borrow().clone());
    let Some(value) = call_value(&JsMemory(memory), &call, args_ptr, meter.as_ref()) else { return Ok(JsValue::UNDEFINED) };
    let value = value.map_err(|e| JsError::new(&format!("island call: {e}")))?;
    let answer = answer_bytes(&value, &call, &mut |size| {
        alloc
            .call1(&JsValue::NULL, &JsValue::from_f64(f64::from(size)))
            .map_err(|e| tracing::error!("island call: alloc threw: {e:?}"))
            .ok()?
            .as_f64()
            .map(|at| at as u32)
    });
    let Some((origin, bytes)) = answer else { return Ok(JsValue::UNDEFINED) };
    let out = js_sys::Object::new();
    js_sys::Reflect::set(&out, &JsValue::from_str("origin"), &JsValue::from_f64(f64::from(origin))).map_err(|_| JsError::new("island call: answer"))?;
    js_sys::Reflect::set(&out, &JsValue::from_str("bytes"), &js_sys::Uint8Array::from(bytes.as_slice())).map_err(|_| JsError::new("island call: answer"))?;
    Ok(out.into())
}
