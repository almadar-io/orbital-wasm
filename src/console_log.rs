//! The kernel's `tracing` events in the browser console (EXEC-QUEUE-4: a cascade cut is logged as an error).

use std::io::Write;
use std::sync::Once;
use tracing::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(message: &str);
    #[wasm_bindgen(js_namespace = console, js_name = warn)]
    fn console_warn(message: &str);
}

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(Level::WARN)
            .with_ansi(false)
            .without_time()
            .with_writer(Console)
            .try_init();
    });
}

struct Console;

pub(crate) struct EventLine {
    error: bool,
    buf: Vec<u8>,
}

impl Write for EventLine {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for EventLine {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let line = String::from_utf8_lossy(&self.buf);
        let line = line.trim_end_matches('\n');
        if self.error {
            console_error(line);
        } else {
            console_warn(line);
        }
    }
}

impl<'a> MakeWriter<'a> for Console {
    type Writer = EventLine;
    fn make_writer(&'a self) -> EventLine {
        EventLine { error: false, buf: Vec::new() }
    }
    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> EventLine {
        EventLine { error: *meta.level() == Level::ERROR, buf: Vec::new() }
    }
}
