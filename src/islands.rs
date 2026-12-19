//! Compiled islands for a browser host (P-039): the host compiles each island's module and runs it when the kernel
//! asks, with the kernel's own `pow` as its import (`islandPow`); every decision about when an island answers is the
//! kernel's (`evaluator::islands`).

use orbital_core::evaluator::islands::{install, IslandRunner};
use orbital_core::ir::step::island::IslandSpec;
use wasm_bindgen::prelude::*;

struct HostRunner {
    run: js_sys::Function,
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
}

/// Adds the islands of `specs_json` (the program's `islands` asset) to this kernel instance. `run(key, input)` runs
/// the island of `key` with `input` written from address 0 and `steps_left` (a number) in its `steps_left` global;
/// answers `{ memory: Uint8Array, used: number }` (memory up to its `heap` export, steps used), or `undefined` when it trapped.
#[wasm_bindgen(js_name = installIslands)]
pub fn install_islands(specs_json: &str, run: js_sys::Function) -> Result<(), JsError> {
    let specs: Vec<IslandSpec> =
        serde_json::from_str(specs_json).map_err(|e| JsError::new(&format!("islands: {e}")))?;
    install(&specs, Box::new(HostRunner { run })).map_err(|e| JsError::new(&e))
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
