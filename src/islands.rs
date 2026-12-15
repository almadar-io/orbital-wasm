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
    fn run(&self, key: &str, input: &[u8]) -> Option<Vec<u8>> {
        let answer = self
            .run
            .call2(
                &JsValue::NULL,
                &JsValue::from_str(key),
                &js_sys::Uint8Array::from(input),
            )
            .ok()?;
        answer
            .dyn_into::<js_sys::Uint8Array>()
            .ok()
            .map(|memory| memory.to_vec())
    }
}

/// Adds the islands of `specs_json` (the program's `islands` asset) to this kernel instance. `run(key, input)` runs
/// the island of `key` with `input` written from address 0 and answers its memory up to its `heap` export, or
/// `undefined` when it trapped.
#[wasm_bindgen(js_name = installIslands)]
pub fn install_islands(specs_json: &str, run: js_sys::Function) -> Result<(), JsError> {
    let specs: Vec<IslandSpec> =
        serde_json::from_str(specs_json).map_err(|e| JsError::new(&format!("islands: {e}")))?;
    install(&specs, Box::new(HostRunner { run })).map_err(|e| JsError::new(&e))
}

/// The power an island imports as `kernel.pow`: `math/pow`'s, so an island answers what evaluation answers.
#[wasm_bindgen(js_name = islandPow)]
pub fn island_pow(base: f64, exp: f64) -> f64 {
    orbital_core::evaluator::operators::math::pow(base, exp)
}

/// How many of this instance's island consultations reached `stage` (`evaluator::islands::stage`).
#[wasm_bindgen(js_name = islandStage)]
pub fn island_stage(stage: u32) -> u32 {
    u32::try_from(orbital_core::evaluator::islands::stage(stage as usize)).unwrap_or(u32::MAX)
}
