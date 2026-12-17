//! Tunable interaction parameters (centralized).

/// How the note gets away from a cursor that is not aiming at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EvasionMode {
    /// Continuous push away from the pointer, scaled by distance.
    #[default]
    Repel,
    /// Jump to the screen corner farthest from the pointer, or to another monitor.
    Anchors,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InteractionParams {
    pub evasion_mode: EvasionMode,
    pub capture_diameter: f64,
    pub influence_radius: f64,
    pub pre_capture_delay_ms: u64,
    pub look_ahead_px: f64,
    pub still_speed_threshold: f64,
    pub repulsion_strength: f64,
    pub repulsion_max_step: f64,
    pub animation_lerp: f64,
}

impl Default for InteractionParams {
    fn default() -> Self {
        Self {
            evasion_mode: EvasionMode::Repel,
            capture_diameter: 100.0,
            // Large influence so a flee crosses most of the display.
            influence_radius: 900.0,
            pre_capture_delay_ms: 400,
            look_ahead_px: 150.0,
            still_speed_threshold: 12.0,
            repulsion_strength: 2.6,
            // Peak per-tick jump at closest approach (distance falloff scales it down).
            repulsion_max_step: 187.0,
            animation_lerp: 1.0,
        }
    }
}
