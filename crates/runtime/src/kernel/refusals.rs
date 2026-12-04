//! Every refusal the kernel makes at a declared boundary, counted by kind (I8): what `orb validate` let through and the
//! run refused shows in the kernel's tables, so a corpus run can census it.
use core::sync::atomic::{AtomicUsize, Ordering};

pub use orbital_core_base::refusals::RefusalKind;

#[derive(Default)]
pub(crate) struct Refusals([AtomicUsize; RefusalKind::ALL.len()]);

impl Refusals {
    pub(crate) fn note(&self, kind: RefusalKind) {
        self.0[kind as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = (&'static str, usize)> + '_ {
        RefusalKind::ALL.into_iter().map(|kind| (kind.table(), self.0[kind as usize].load(Ordering::Relaxed)))
    }
}

/// The refusal counts at one instant, to measure what a step refused.
pub(crate) type RefusalMark = [usize; RefusalKind::ALL.len()];

impl Refusals {
    fn counts(&self) -> RefusalMark {
        core::array::from_fn(|index| self.0[index].load(Ordering::Relaxed))
    }
}

impl super::RuntimeKernel {
    pub(crate) fn refusals_mark(&self) -> RefusalMark {
        self.refusals.counts()
    }

    /// What this kernel refused since `mark`, by table, only the kinds it refused.
    pub(crate) fn refused_since(&self, mark: RefusalMark) -> std::collections::BTreeMap<String, u32> {
        let now = self.refusals.counts();
        RefusalKind::ALL
            .into_iter()
            .filter(|kind| now[*kind as usize] > mark[*kind as usize])
            .map(|kind| (kind.table().to_string(), (now[kind as usize] - mark[kind as usize]) as u32))
            .collect()
    }
}
