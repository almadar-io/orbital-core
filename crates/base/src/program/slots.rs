//! UI slot contract — the single source for "what kind of slot is this".
//!
//! `render-ui` effects target a named slot. The canonical slot set is `UI_SLOTS`
//! in `@almadar/core` (`packages/almadar-core/src/types/effect.ts`); this module
//! mirrors it and classifies each slot into the layout role that every renderer
//! consumes. The roles match `@almadar/ui`'s `UISlotRenderer` treatments
//! (sidebar/main inline; modal/drawer/overlay/center/toast as portals; hud/
//! floating as fixed overlays; `system` invisible).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};

/// How a slot relates to the page layout. One arm per visual treatment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotRole {
    /// Primary inline content region (`main`, `content`, `screen`).
    Main,
    /// Left docked navigation/content panel (`sidebar`).
    Sidebar,
    /// Right side sheet (`drawer`; `dock`, which on the web pushes the page beside it).
    Drawer,
    /// Centered dialog window over the page (`modal`, `center`).
    Modal,
    /// Dimmed full-screen overlay with centered content (`overlay`, `overlay.*`).
    Overlay,
    /// Transient top-right notification (`toast`).
    Toast,
    /// Fixed bar/overlay pinned to the top (`hud`, `hud-top`, `hud.*`).
    HudTop,
    /// Fixed bar/overlay pinned to the bottom (`hud-bottom`).
    HudBottom,
    /// Free-floating movable panel (`floating`).
    Floating,
    /// Invisible system slot — never rendered (`system`: InputListener, CollisionDetector).
    System,
}

/// Slots whose patterns visually overlay the page AND must be explicitly cleared
/// on exit (the closed-circuit validator enforces `(render-ui <slot> null)` on
/// every path leaving a state that mounts one). Kept narrow to the portal dialogs
/// the validator already governs; `toast` self-dismisses so it is not included.
pub const OVERLAY_SLOTS: &[&str] = &["modal", "drawer", "dock", "overlay"];

/// Inline content slots rendered in the central region.
pub const MAIN_SLOTS: &[&str] = &["main", "content", "screen"];

/// Transient overlays sibling traits may share: one opens at a time by user action and toasts stack, so they
/// are not slot contention (owner ruling, P-009).
pub const SHARED_OVERLAY_SLOTS: &[&str] = &["modal", "toast"];

/// Pattern TYPES that self-manage their own overlay chrome (slide-over/dialog
/// framing baked into the pattern itself), so the generic `CompiledPortal`
/// shell wrapping an overlay slot must NOT wrap them again — doing so
/// produces two stacked overlay chromes. Mirrors the TS owner
/// `@almadar/core/patterns/self-overlay.ts`'s `SELF_OVERLAY_PATTERN_TYPES`
/// set; no per-pattern registry flag exists yet for this (checked
/// `orbital-compiler/src/baked/patterns-registry.json` and the sync
/// metadata table) — this is a mirrored constant, not a new heuristic, the
/// same mirroring idiom `OVERLAY_SLOTS` already uses. Should move into
/// registry metadata (ledgered, not this module's job to fix).
pub const SELF_OVERLAY_PATTERN_TYPES: &[&str] = &["modal", "confirm-dialog", "drawer"];

/// Classify a slot name into its layout role. Game sub-slots (`hud.health`,
/// `overlay.dialogue`, …) fold into their family via prefix.
pub fn slot_role(name: &str) -> SlotRole {
    match name {
        n if MAIN_SLOTS.contains(&n) => SlotRole::Main,
        "sidebar" => SlotRole::Sidebar,
        "drawer" | "dock" => SlotRole::Drawer,
        "modal" | "center" => SlotRole::Modal,
        "overlay" => SlotRole::Overlay,
        "toast" => SlotRole::Toast,
        "hud-bottom" => SlotRole::HudBottom,
        "hud" | "hud-top" => SlotRole::HudTop,
        "floating" => SlotRole::Floating,
        "system" => SlotRole::System,
        n if n.starts_with("overlay.") => SlotRole::Overlay,
        n if n.starts_with("hud.") => SlotRole::HudTop,
        _ => SlotRole::Main,
    }
}

/// The web's portal slots (`@almadar/ui` `isPortalSlot`): mounted only by a render, so an
/// awaiting-server skeleton never opens one.
pub fn is_portal_slot(name: &str) -> bool {
    matches!(name, "modal" | "drawer" | "dock" | "overlay" | "center")
}

/// Whether a slot renders as a portal/overlay floating above the page
/// (modal/drawer/overlay/center/toast/floating) rather than docked inline.
pub fn is_floating_slot(name: &str) -> bool {
    matches!(
        slot_role(name),
        SlotRole::Modal
            | SlotRole::Overlay
            | SlotRole::Drawer
            | SlotRole::Toast
            | SlotRole::Floating
            | SlotRole::HudTop
            | SlotRole::HudBottom
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn portal_slots_are_the_webs_five() {
        for slot in ["modal", "drawer", "dock", "overlay", "center"] {
            assert!(super::is_portal_slot(slot), "{slot}");
        }
        for slot in ["main", "sidebar", "toast", "hud", "floating", "overlay.menu"] {
            assert!(!super::is_portal_slot(slot), "control: {slot}");
        }
    }

    use super::*;

    #[test]
    fn classifies_every_canonical_slot() {
        assert_eq!(slot_role("main"), SlotRole::Main);
        assert_eq!(slot_role("content"), SlotRole::Main);
        assert_eq!(slot_role("screen"), SlotRole::Main);
        assert_eq!(slot_role("sidebar"), SlotRole::Sidebar);
        assert_eq!(slot_role("modal"), SlotRole::Modal);
        assert_eq!(slot_role("center"), SlotRole::Modal);
        assert_eq!(slot_role("drawer"), SlotRole::Drawer);
        assert_eq!(slot_role("overlay"), SlotRole::Overlay);
        assert_eq!(slot_role("overlay.dialogue"), SlotRole::Overlay);
        assert_eq!(slot_role("toast"), SlotRole::Toast);
        assert_eq!(slot_role("hud"), SlotRole::HudTop);
        assert_eq!(slot_role("hud-top"), SlotRole::HudTop);
        assert_eq!(slot_role("hud.health"), SlotRole::HudTop);
        assert_eq!(slot_role("hud-bottom"), SlotRole::HudBottom);
        assert_eq!(slot_role("floating"), SlotRole::Floating);
        assert_eq!(slot_role("system"), SlotRole::System);
    }

    #[test]
    fn dock_is_an_overlay_slot_the_closed_circuit_governs() {
        assert!(OVERLAY_SLOTS.contains(&"dock"));
        assert!(is_floating_slot("dock"));
    }

    /// Every one of the 23 `UI_SLOTS` names in
    /// `packages/almadar-core/src/types/effect.ts` gets an asserted role — not
    /// just the family-representative cases above. Catches a future core
    /// addition (e.g. a new `hud.*`/`overlay.*` sub-slot, or a wholly new
    /// top-level slot) that the prefix arms in `slot_role` wouldn't classify
    /// as intended.
    #[test]
    fn classifies_every_canonical_ui_slot_name() {
        const CASES: &[(&str, SlotRole)] = &[
            ("main", SlotRole::Main),
            ("sidebar", SlotRole::Sidebar),
            ("dock", SlotRole::Drawer),
            ("modal", SlotRole::Modal),
            ("drawer", SlotRole::Drawer),
            ("overlay", SlotRole::Overlay),
            ("center", SlotRole::Modal),
            ("toast", SlotRole::Toast),
            ("floating", SlotRole::Floating),
            ("system", SlotRole::System),
            ("content", SlotRole::Main),
            ("screen", SlotRole::Main),
            ("hud", SlotRole::HudTop),
            ("hud-top", SlotRole::HudTop),
            ("hud-bottom", SlotRole::HudBottom),
            ("hud.health", SlotRole::HudTop),
            ("hud.score", SlotRole::HudTop),
            ("hud.inventory", SlotRole::HudTop),
            ("hud.stamina", SlotRole::HudTop),
            ("overlay.inventory", SlotRole::Overlay),
            ("overlay.dialogue", SlotRole::Overlay),
            ("overlay.menu", SlotRole::Overlay),
            ("overlay.pause", SlotRole::Overlay),
        ];
        assert_eq!(CASES.len(), 23, "expected exactly the 23 UI_SLOTS names");
        for &(name, expected) in CASES {
            assert_eq!(
                slot_role(name),
                expected,
                "slot_role({name:?}) mismatch — check UI_SLOTS parity"
            );
        }
    }

    #[test]
    fn floating_predicate() {
        assert!(is_floating_slot("modal"));
        assert!(is_floating_slot("toast"));
        assert!(is_floating_slot("hud-top"));
        assert!(!is_floating_slot("main"));
        assert!(!is_floating_slot("sidebar"));
        assert!(!is_floating_slot("system"));
    }
}
