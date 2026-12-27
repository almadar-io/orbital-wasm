//! A browser scene canvas over orbital-canvas: any canvas-style render node (learning instruments, diagrams, a 2D
//! game `canvas`) mapped and drawn into the page's `<canvas>`, with orbital-canvas's own layout, clock and input.

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct SceneCanvas {
    inner: orbital_canvas::web2d::WebSceneCanvas,
}

#[wasm_bindgen]
impl SceneCanvas {
    pub async fn create(canvas: web_sys::HtmlCanvasElement) -> Result<SceneCanvas, JsError> {
        let inner = orbital_canvas::web2d::WebSceneCanvas::new(canvas)
            .await
            .map_err(|e| JsError::new(&e))?;
        Ok(SceneCanvas { inner })
    }

    /// `node_json`: the render node (`{ "type": "physics-canvas", … }`).
    #[wasm_bindgen(js_name = setScene)]
    pub fn set_scene(&mut self, node_json: &str) -> Result<(), JsError> {
        self.inner
            .set_scene_text(node_json)
            .map_err(|e| JsError::new(&e))
    }

    /// [`Self::set_scene`] of a scene whose drawables `kernel` kept (`{ "$kept": kept }`, EXEC-DIST-16):
    /// `frame_json` is the node without them. False when the kernel no longer holds them: it has painted that scene
    /// again (its next answer names the newer list) or unmounted it, so the canvas keeps what it shows.
    #[wasm_bindgen(js_name = setSceneKept)]
    pub fn set_scene_kept(&mut self, kernel: &crate::Kernel, frame_json: &str, kept: f64) -> Result<bool, JsError> {
        let Some(drawables) = kernel.api.kept(kept as u64) else {
            return Ok(false);
        };
        self.inner
            .set_scene_kept(frame_json, &drawables)
            .map(|()| true)
            .map_err(|e| JsError::new(&e))
    }

    /// `ids_json`: the held values (EXEC-DIST-16) the page let go of, a JSON array of ids.
    #[wasm_bindgen(js_name = releaseHeld)]
    pub fn release_held(&mut self, ids_json: &str) -> Result<(), JsError> {
        let ids: Vec<u64> = serde_json::from_str(ids_json).map_err(|e| JsError::new(&format!("ids_json: {e}")))?;
        self.inner.release_held(&ids);
        Ok(())
    }

    pub fn resize(
        &mut self,
        css_width: f32,
        css_height: f32,
        pixel_ratio: f32,
    ) -> Result<(), JsError> {
        self.inner
            .resize(css_width, css_height, pixel_ratio)
            .map_err(|e| JsError::new(&e))
    }

    #[wasm_bindgen(js_name = setMotion)]
    pub fn set_motion(&mut self, enabled: bool) {
        self.inner.set_motion(enabled);
    }

    /// Material pipelines built so far: each is a shader compile on the GPU.
    #[wasm_bindgen(js_name = materialsMade)]
    pub fn materials_made(&self) -> f64 {
        self.inner.materials_made() as f64
    }

    /// Turns the per-frame cost probe on or off (`?perf=1`).
    #[wasm_bindgen(js_name = setFrameProbe)]
    pub fn set_frame_probe(&mut self, on: bool) {
        self.inner.set_frame_probe(on);
    }

    /// The probe's last frame: `[acquireMs, encodeMs, gpuDoneCount, lastGpuMs, materialsMade]`; empty when off.
    #[wasm_bindgen(js_name = frameTimings)]
    pub fn frame_timings(&self) -> Vec<f64> {
        self.inner.frame_timings()
    }

    /// Advances the scene clock to `now_ms` (`performance.now()`) with the page clock `epoch_ms`
    /// (`performance.timeOrigin + now`); true while the page should keep drawing.
    pub fn frame(&mut self, now_ms: f64, epoch_ms: f64) -> bool {
        self.inner.frame(now_ms, epoch_ms)
    }

    /// When the page must call `frame` again with nothing written: 0 the next animation frame, more after that
    /// many ms, `undefined` not until a write.
    pub fn again(&mut self) -> Option<f64> {
        self.inner.again()
    }

    /// Resolves when a picture that `render` held back may be drawn; `undefined` while none is, or when it was asked
    /// for already.
    #[wasm_bindgen(js_name = cardFree)]
    pub fn card_free(&mut self) -> Option<js_sys::Promise> {
        let free = self.inner.card_free()?;
        Some(wasm_bindgen_futures::future_to_promise(async move {
            free.await;
            Ok(JsValue::UNDEFINED)
        }))
    }

    pub fn render(&mut self) -> Result<(), JsError> {
        self.inner.render().map_err(|e| JsError::new(&e))
    }

    /// A pointer event in CSS pixels: `touch-down`, `touch-move`, `touch-up` or `touch-cancel`.
    pub fn input(&mut self, kind: &str, x: f32, y: f32, button: i32) {
        self.inner.input(kind, x, y, button);
    }

    /// [`Self::input`] from one of several pointers (`PointerEvent.pointerId`): a further finger reaches the
    /// region that holds capture, and a multi-touch gesture's events carry `touches`.
    #[wasm_bindgen(js_name = inputPointer)]
    pub fn input_pointer(&mut self, kind: &str, x: f32, y: f32, button: i32, pointer_id: i32) {
        self.inner.input_pointer(kind, x, y, button, pointer_id);
    }

    /// [`Self::input_pointer`] from a pointer of a stated device (`PointerEvent.pointerType`): `touch` for a finger,
    /// else `mouse`; pointer-region payloads carry it as `pointerKind`.
    #[wasm_bindgen(js_name = inputPointerKind)]
    pub fn input_pointer_kind(&mut self, kind: &str, x: f32, y: f32, button: i32, pointer_id: i32, touch: bool) {
        self.inner.input_pointer_kind(kind, x, y, button, pointer_id, touch);
    }

    /// The modifier keys held now (shift, alt, ctrl, meta); every later pointer event carries them.
    #[wasm_bindgen(js_name = setModifiers)]
    pub fn set_modifiers(&mut self, shift: bool, alt: bool, ctrl: bool, meta: bool) {
        self.inner.set_modifiers(shift, alt, ctrl, meta);
    }

    /// The wheel at a point in CSS pixels with its pixel deltas; true when the canvas declares `wheelEvent`
    /// (the page must not take the wheel). `zoom` is a trackpad pinch or the wheel with Ctrl or Command held.
    pub fn wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32, zoom: bool) -> bool {
        self.inner.wheel(x, y, dx, dy, zoom)
    }

    /// Whether the scene took the zoom; the page scrolls when it did not.
    pub fn zoom(&mut self, factor: f32, x: f32, y: f32) -> bool {
        self.inner.zoom(factor, x, y)
    }

    #[wasm_bindgen(js_name = doubleTap)]
    pub fn double_tap(&mut self, x: f32, y: f32) {
        self.inner.double_tap(x, y);
    }

    /// The scene events input queued, as JSON `[{ "event", "payload" }]`.
    #[wasm_bindgen(js_name = takeEvents)]
    pub fn take_events(&mut self) -> Result<String, JsError> {
        serde_json::to_string(&orbital_canvas::canvas_wire::QueuedEvents(self.inner.take_events())).map_err(|e| JsError::new(&e.to_string()))
    }

    /// A number that moves exactly when [`Self::semantic_tree`] would answer differently: a shell parses the tree
    /// again only when it moves.
    #[wasm_bindgen(js_name = semanticRevision)]
    pub fn semantic_revision(&self) -> u32 {
        self.inner.semantic_revision()
    }

    /// Every asset whose fetch failed, as JSON `[{ "url", "reason" }]` sorted by url.
    #[wasm_bindgen(js_name = failedAssets)]
    pub fn failed_assets(&self) -> Result<String, JsError> {
        serde_json::to_string(&orbital_canvas::canvas_wire::FailedAssets(orbital_canvas::asset::failed_assets())).map_err(|e| JsError::new(&e.to_string()))
    }

    /// The semantic tree as JSON, rects in CSS pixels.
    #[wasm_bindgen(js_name = semanticTree)]
    pub fn semantic_tree(&self) -> String {
        self.inner.semantic_tree()
    }

    /// Where the current frame shows a figure and a camera, by drawable id, springs and glides included, as JSON
    /// `{ "figure": number[] | null, "camera": number[] | null }`.
    pub fn drawn(&self, figure: &str, camera: &str) -> Result<String, JsError> {
        self.inner.drawn(figure, camera).map_err(|e| JsError::new(&e))
    }

    /// The texts below WCAG 2.2 AA contrast against the pixels painted behind them, as JSON
    /// `[{ index, text, size, weight, ratio, required, rect }]` (`ratio` null where nothing is painted behind).
    /// The audit is taken now and runs without holding this canvas, so frames keep drawing while it reads back.
    #[wasm_bindgen(js_name = contrastAudit)]
    pub fn contrast_audit(&self) -> js_sys::Promise {
        audit(self.inner.contrast_audit_job(false))
    }

    /// [`Self::contrast_audit`] with every text and its measured ratio.
    #[wasm_bindgen(js_name = contrastAuditAll)]
    pub fn contrast_audit_all(&self) -> js_sys::Promise {
        audit(self.inner.contrast_audit_job(true))
    }

    #[wasm_bindgen(js_name = textInput)]
    pub fn text_input(&mut self, target: &str, text: &str, composing: bool) {
        self.inner.text_input(target, text, composing);
    }

    #[wasm_bindgen(js_name = keyInput)]
    pub fn key_input(
        &mut self,
        target: &str,
        key: &str,
        shift: bool,
        alt: bool,
        ctrl: bool,
        meta: bool,
    ) {
        self.inner.key_input(target, key, shift, alt, ctrl, meta);
    }

    /// `focus`, `activate`, `increment` or `decrement`; any other string is an error.
    #[wasm_bindgen(js_name = accessAction)]
    pub fn access_action(&mut self, target: &str, action: &str) -> Result<(), JsError> {
        self.inner
            .access_action(target, action)
            .map_err(|e| JsError::new(&e))
    }

    pub fn webgpu(&self) -> bool {
        self.inner.webgpu()
    }
}

/// A taken contrast audit as a promise of its JSON (`[]` with nothing drawn); it owns all it reads.
fn audit(job: Option<orbital_canvas::web2d::ContrastJob>) -> js_sys::Promise {
    wasm_bindgen_futures::future_to_promise(async move {
        match job {
            None => Ok(JsValue::from_str("[]")),
            Some(job) => job
                .run()
                .await
                .map(|json| JsValue::from_str(&json))
                .map_err(|e| JsError::new(&e).into()),
        }
    })
}
