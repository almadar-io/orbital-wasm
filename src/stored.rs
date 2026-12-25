//! A server whose kernel answers its own row requests from a store the host gives it ([`ServerApi::with_source`]), so
//! the host answers only the rest (http, `os/`, secrets, credentials, clock, random, services).

use crate::api::{ApiError, ServerApi};
use orbital_core::embed::ServerRefusal;
use orbital_core::runtime::entity_source::EntitySource;
use orbital_core::runtime::kernel::EntryError;
use orbital_core::runtime::row_query::{QueryCapabilities, WriteCapabilities};
use orbital_core::{EntityRef, OrbitalSchema};
use std::sync::{Arc, Mutex};

/// What the host's store honours, declared to the kernel for every inline entity of the program.
pub struct StoreCapabilities {
    pub query: Option<QueryCapabilities>,
    pub write: Option<WriteCapabilities>,
}

pub struct StoredServer {
    api: ServerApi,
}

fn json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    orbital_core::js_readable::to_js_readable_json(value)
}

impl StoredServer {
    pub fn new(
        resolved_schema_json: &str,
        source: Arc<dyn EntitySource>,
        capabilities: StoreCapabilities,
    ) -> Result<Self, ApiError> {
        let api = ServerApi::with_source(resolved_schema_json, source)?;
        let schema: OrbitalSchema = serde_json::from_str(resolved_schema_json)
            .map_err(|e| ApiError::Marshal(format!("parse resolved schema: {e}")))?;
        let (query, write) = (
            json(&capabilities.query).map_err(ApiError::Marshal)?,
            json(&capabilities.write).map_err(ApiError::Marshal)?,
        );
        for orbital in &schema.orbitals {
            for entity in orbital.entity_refs() {
                let EntityRef::Inline(def) = entity else {
                    continue;
                };
                api.set_capabilities(&def.name, &query, &write)
                    .map_err(ApiError::Marshal)?;
            }
        }
        Ok(Self { api })
    }

    /// Everything of the server that is not a flight: state, mounts, messages, grants, the last error.
    pub fn api(&self) -> &ServerApi {
        &self.api
    }

    pub fn start(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.api.start(orbital, request_json)
    }

    pub fn start_client(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.api.start_client(orbital, request_json)
    }

    pub fn resume(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.api.resume(flight, replies_json)
    }

    pub fn next(&self) -> Result<String, ServerRefusal> {
        self.api.next()
    }

    pub fn holds_process(&self, flight: u64) -> bool {
        self.api.holds_process(flight)
    }

    pub fn open_session_stream(&self, client: &str) -> u64 {
        self.api.open_session_stream(client)
    }

    pub fn close_session_stream(&self, id: u64) -> bool {
        self.api.close_session_stream(id)
    }

    pub fn resolve_rows(&self, ref_json: &str, client_id: Option<&str>) -> Result<String, ServerRefusal> {
        self.api.resolve_rows(ref_json, client_id)
    }

    pub fn resume_resolve(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.api.resume_resolve(flight, replies_json)
    }

    /// The kernel's wake for a resolve that awaits no host request ([`ServerApi::when_resolve_ready`]).
    pub fn when_resolve_ready(&self, flight: u64, wake: Box<dyn FnOnce() + Send>) -> bool {
        self.api.when_resolve_ready(flight, wake)
    }

    pub fn abandon(&self, flight: u64) -> bool {
        self.api.abandon(flight)
    }
}

/// A server a native binding holds: the host answers every ask.
pub struct ServerHandle(ServerApi);

impl ServerHandle {
    /// The server's fork ([`ServerApi::fork`]).
    pub fn fork(&self) -> Result<Self, EntryError> {
        self.0.fork().map(Self)
    }

    pub fn fork_program(&self, program_json: &str) -> Result<Self, ApiError> {
        self.0.fork_program(program_json).map(Self)
    }

    /// A server on a host that states the program's halves, `"whole"` or `"split"` (EXEC-TICK-3).
    pub fn plain(resolved_schema_json: &str, halves: &str) -> Result<Self, ApiError> {
        ServerApi::with_halves_lazy(resolved_schema_json, halves, None).map(Self)
    }

    /// [`Self::plain`] with the source the kernel loads lazy orbitals through (EXEC-LOAD-2).
    pub fn plain_lazy(
        resolved_schema_json: &str,
        halves: &str,
        lazy: std::sync::Arc<dyn orbital_core::runtime::LazySource>,
    ) -> Result<Self, ApiError> {
        ServerApi::with_halves_lazy(resolved_schema_json, halves, Some(lazy)).map(Self)
    }

    /// Everything of the server that is not a flight.
    pub fn api(&self) -> &ServerApi {
        &self.0
    }

    pub fn start(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.0.start(orbital, request_json)
    }

    pub fn start_client(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.0.start_client(orbital, request_json)
    }

    pub fn resume(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.0.resume(flight, replies_json)
    }

    pub fn next(&self) -> Result<String, ServerRefusal> {
        self.0.next()
    }

    pub fn holds_process(&self, flight: u64) -> bool {
        self.0.holds_process(flight)
    }

    pub fn open_session_stream(&self, client: &str) -> u64 {
        self.0.open_session_stream(client)
    }

    pub fn close_session_stream(&self, id: u64) -> bool {
        self.0.close_session_stream(id)
    }

    pub fn resolve_rows(&self, ref_json: &str, client_id: Option<&str>) -> Result<String, ServerRefusal> {
        self.0.resolve_rows(ref_json, client_id)
    }

    pub fn read_entity_rows(&self, entity: &str, viewer_json: Option<&str>) -> Result<String, ServerRefusal> {
        self.0.read_entity_rows(entity, viewer_json)
    }

    pub fn resume_resolve(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        self.0.resume_resolve(flight, replies_json)
    }

    pub fn when_resolve_ready(&self, flight: u64, wake: Box<dyn FnOnce() + Send>) -> bool {
        self.0.when_resolve_ready(flight, wake)
    }

    pub fn abandon(&self, flight: u64) -> bool {
        self.0.abandon(flight)
    }
}

/// The server handle `free()` empties; any call after that is an error.
pub struct Slot<T>(Mutex<Option<Arc<T>>>);

impl<T> Slot<T> {
    pub fn new(value: T) -> Self {
        Slot(Mutex::new(Some(Arc::new(value))))
    }

    pub fn take(&self) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }

    pub fn get(&self) -> Result<Arc<T>, String> {
        self.0
            .lock()
            .map_err(|_| "the server handle is poisoned".to_string())?
            .clone()
            .ok_or_else(|| "the server was freed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::Slot;

    #[test]
    fn a_poisoned_handle_is_not_reported_as_freed() {
        let slot = Slot::new(1u8);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = slot.0.lock().unwrap();
            panic!("poison");
        }));
        assert_eq!(slot.get().unwrap_err(), "the server handle is poisoned");
    }

    #[test]
    fn a_freed_handle_is_reported_as_freed() {
        let slot = Slot::new(1u8);
        assert_eq!(*slot.get().unwrap(), 1);
        slot.take();
        assert_eq!(slot.get().unwrap_err(), "the server was freed");
    }
}
