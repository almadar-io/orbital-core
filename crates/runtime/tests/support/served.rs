//! Kernels whose owners step on scheduler threads.

use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::RuntimeKernel;
use std::sync::Arc;

pub fn served_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    served_on(schema, false)
}

/// [`served_with`] whose owners' mailboxes run on the calling thread (EXEC-CONC-2).
pub fn served_here_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    served_on(schema, true)
}

fn served_on(schema: OrbitalSchema, calling_thread: bool) -> Arc<RuntimeKernel> {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let sink = orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(|_: &orbital_core_runtime::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {}),
    );
    let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
    handles.completions.set_sink(sink.clone());
    std::mem::forget(sink);
    std::mem::forget(handles);
    kernel
}
