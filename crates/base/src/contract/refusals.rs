//! The run's refusals at declared boundaries and their static twins (I8): each kind the kernel counts names the
//! `orb validate` codes that refuse the same misfit before the program runs, so a refusal a validated program still
//! makes is a gap in its twin.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalKind {
    /// A dispatched event's payload breaks the event its trait declares (G-CROSS-335).
    EntryPayload,
    /// An emit breaks its emitter's declaration of it (EXEC-EVAL-10).
    EmitPayload,
    /// A `null` written into a field that declares no null (EXEC-STEP-3).
    NullField,
}

impl RefusalKind {
    pub const ALL: [Self; 3] = [Self::EntryPayload, Self::EmitPayload, Self::NullField];

    /// The kernel table that counts this kind.
    pub const fn table(self) -> &'static str {
        match self {
            Self::EntryPayload => "refusedEntryPayloads",
            Self::EmitPayload => "refusedEmitPayloads",
            Self::NullField => "refusedNullFields",
        }
    }

    /// The validate codes that refuse this misfit statically.
    pub const fn static_twins(self) -> &'static [&'static str] {
        match self {
            Self::EntryPayload => &["ORB_RUI_EVENT_BINDING_PAYLOAD_MISMATCH", "ORB_LISTEN_PAYLOAD_TYPE_MISMATCH"],
            Self::EmitPayload => &[
                "ORB_EMIT_PAYLOAD_MISSING_REQUIRED",
                "ORB_EMIT_PAYLOAD_EXTRA_FIELD",
                "ORB_EMIT_PAYLOAD_FIELD_TYPE_MISMATCH",
            ],
            Self::NullField => &["ORB_X_SET_VALUE_TYPE_MISMATCH"],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RefusalKind;

    #[test]
    fn refusal_twins_every_counted_kind_names_a_static_twin_and_its_own_table() {
        let mut tables: Vec<&str> = RefusalKind::ALL.iter().map(|kind| kind.table()).collect();
        tables.sort_unstable();
        tables.dedup();
        assert_eq!(tables.len(), RefusalKind::ALL.len(), "one table per kind");
        for kind in RefusalKind::ALL {
            assert!(!kind.static_twins().is_empty(), "{kind:?} has no static twin");
            assert!(kind.static_twins().iter().all(|code| code.starts_with("ORB_")), "{kind:?}");
        }
    }

    #[test]
    fn refusal_twins_control_the_index_of_a_kind_is_its_place_in_all() {
        for (index, kind) in RefusalKind::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, index);
        }
    }
}
