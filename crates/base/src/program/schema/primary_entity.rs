//! The primary-entity rule (G-ORB-650): an orbital's first entity is its primary, so when its traits bind an entity
//! declared later and none binds the primary, declaration order is silently choosing the wrong primary.
//! One rule for the lowerer (where a composed trait's binding is not yet known) and the compiler (which judges the resolved program).

/// The first of `later` that some trait binds, when no trait binds `primary`; `None` when the primary is bound
/// or no later entity is.
pub fn unbound_primary<'a>(primary: &str, later: &[&'a str], bindings: &[Option<&str>]) -> Option<&'a str> {
    let binds = |name: &str| bindings.iter().any(|b| *b == Some(name));
    if binds(primary) {
        return None;
    }
    later.iter().copied().find(|name| binds(name))
}

#[cfg(test)]
mod tests {
    use super::unbound_primary;

    #[test]
    fn a_trait_bound_to_a_later_entity_leaves_the_primary_unbound() {
        assert_eq!(unbound_primary("A", &["B"], &[Some("B")]), Some("B"));
    }

    #[test]
    fn control_a_trait_bound_to_the_primary_passes() {
        assert_eq!(unbound_primary("A", &["B"], &[Some("B"), Some("A")]), None);
    }

    #[test]
    fn control_no_trait_bound_to_a_later_entity_passes() {
        assert_eq!(unbound_primary("A", &["B"], &[None]), None);
    }
}
