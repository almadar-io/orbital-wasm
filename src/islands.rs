//! Compiled islands for a browser host (P-039): the host compiles each island's module and runs it when the kernel
//! asks, with the kernel's own `pow` as its import (`islandPow`); every decision about when an island answers is the
//! kernel's (`evaluator::islands`).

use orbital_core::evaluator::islands::{answer_call, install, IslandRunner};
use orbital_core::ir::step::island::{IslandCall, IslandSpec};
use wasm_bindgen::prelude::*;

struct HostRunner {
    run: js_sys::Function,
    learn: js_sys::Function,
}

impl IslandRunner for HostRunner {
    fn run(&self, key: &str, input: &[u8], steps_left: u64) -> Option<(Vec<u8>, u64)> {
        let answer = self
            .run
            .call3(
                &JsValue::NULL,
                &JsValue::from_str(key),
                &js_sys::Uint8Array::from(input),
                // A JS number is exact only to 2^53 - 1; past it `BigInt` would wrap the i64 global negative.
                &JsValue::from_f64(steps_left.min((1 << 53) - 1) as f64),
            )
            .ok()?;
        if answer.is_undefined() {
            return None;
        }
        let memory = js_sys::Reflect::get(&answer, &JsValue::from_str("memory"))
            .ok()?
            .dyn_into::<js_sys::Uint8Array>()
            .ok()?;
        let used = js_sys::Reflect::get(&answer, &JsValue::from_str("used")).ok()?.as_f64()?;
        Some((memory.to_vec(), used as u64))
    }

    fn learn(&self, specs: &[IslandSpec]) {
        if let Ok(json) = serde_json::to_string(specs) {
            let _ = self.learn.call1(&JsValue::NULL, &JsValue::from_str(&json));
        }
    }
}

/// Adds the islands of `specs_json` (the program's `islands` asset) to this kernel instance. `run(key, input)` runs
/// the island of `key` with `input` written from address 0 and `steps_left` (a number) in its `steps_left` global;
/// `learn(specsJson)` is told the specs added later; answers `{ memory: Uint8Array, used: number }` (memory up to its `heap` export, steps used), or `undefined` when it trapped.
#[wasm_bindgen(js_name = installIslands)]
pub fn install_islands(specs_json: &str, run: js_sys::Function, learn: js_sys::Function) -> Result<(), JsError> {
    let specs: Vec<IslandSpec> =
        serde_json::from_str(specs_json).map_err(|e| JsError::new(&format!("islands: {e}")))?;
    install(&specs, Box::new(HostRunner { run, learn })).map_err(|e| JsError::new(&e))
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

/// The host side of an island's `kernel.call`, as the native runner answers it (`answer_call`): `call_json` is the
/// island's `calls[index]`, `memory` a view of the island's memory read for the arguments at `args_ptr`, and
/// `alloc(size)` the island's own `alloc` export. `answer_call` only reads memory, so one copy goes in and only the
/// result's bytes come back: `{ origin: number, bytes: Uint8Array }` to write at `origin`, or `undefined` for a trap.
#[wasm_bindgen(js_name = islandCall)]
pub fn island_call(call_json: &str, memory: &[u8], args_ptr: u32, alloc: &js_sys::Function) -> Result<JsValue, JsError> {
    let call: IslandCall = serde_json::from_str(call_json).map_err(|e| JsError::new(&format!("island call: {e}")))?;
    let answer = answer_call(memory, &call, args_ptr, &mut |size| {
        alloc.call1(&JsValue::NULL, &JsValue::from_f64(f64::from(size))).ok()?.as_f64().map(|at| at as u32)
    });
    let Some((origin, bytes)) = answer else { return Ok(JsValue::UNDEFINED) };
    let out = js_sys::Object::new();
    js_sys::Reflect::set(&out, &JsValue::from_str("origin"), &JsValue::from_f64(f64::from(origin))).map_err(|_| JsError::new("island call: answer"))?;
    js_sys::Reflect::set(&out, &JsValue::from_str("bytes"), &js_sys::Uint8Array::from(bytes.as_slice())).map_err(|_| JsError::new("island call: answer"))?;
    Ok(out.into())
}
