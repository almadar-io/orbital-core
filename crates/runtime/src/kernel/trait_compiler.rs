//! Island compilation off the dispatch path: every job of the wrapped compiler runs on the kernel's bounded I/O pool.

use crate::os_host::workers::Workers;
use orbital_core_base::ir::step::island::IslandSpec;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_eval::evaluator::islands::{TraitCompiler, TypingFacts};
use std::sync::Arc;

/// A synchronous compiler whose compiles and background jobs run on pool workers; its compiled islands are answered
/// where asked.
pub struct PooledTraitCompiler {
    inner: Arc<dyn TraitCompiler>,
}

impl PooledTraitCompiler {
    pub fn new(inner: Arc<dyn TraitCompiler>) -> Self {
        Self { inner }
    }

    fn submit(&self, job: impl FnOnce() + Send + 'static) {
        // One owner for all compile work, so it holds no more than one owner's share of the pool.
        let owner = Arc::as_ptr(&self.inner).cast::<()>() as usize;
        if let Err(error) = Workers::shared().submit_for(owner, job) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "a compile job could not be started");
        }
    }
}

impl TraitCompiler for PooledTraitCompiler {
    fn first_run(&self, schema: &Arc<OrbitalSchema>, facts: &Arc<TypingFacts>, orbital: usize, trait_index: usize) {
        let (inner, schema, facts) = (Arc::clone(&self.inner), Arc::clone(schema), Arc::clone(facts));
        self.submit(move || inner.first_run(&schema, &facts, orbital, trait_index));
    }

    fn compiled_of(&self, schema: &OrbitalSchema, facts: &TypingFacts, orbital: usize, trait_index: usize) -> Vec<IslandSpec> {
        self.inner.compiled_of(schema, facts, orbital, trait_index)
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        let inner = Arc::clone(&self.inner);
        self.submit(move || inner.background(job));
    }
}
