//! What a backend can run at once and keep loaded, as the operator set it.

use std::collections::HashMap;

/// Queue settings of one model on a backend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelRule {
    /// Share of the backend's capacity the model takes, in the operator's own
    /// unit. `Some(0)`: takes none, for example a model on the CPU. `None`:
    /// unknown, so it takes everything.
    pub cost: Option<u32>,
    /// Requests of this model at once. `None`: no limit of its own.
    pub max_concurrent: Option<u32>,
}

/// Long enough for a client that sends its next request when it has the last
/// answer; short beside the time it takes to load a model.
pub const DEFAULT_LINGER_MS: u32 = 500;

/// Queue settings of a backend. The default sets nothing: no queue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules {
    /// Requests at once, not counting models that cost nothing. `None`: no
    /// queue for them, whatever `capacity` says.
    pub max_concurrent: Option<u32>,
    /// What the models it keeps loaded may cost together. `None`: it holds one
    /// model at a time.
    pub capacity: Option<u32>,
    /// How long a request for a model that is not loaded waits before it
    /// forces a switch, in seconds. `None`: `QueueConfig::switch_deadline`.
    pub switch_secs: Option<u32>,
    /// How long the backend stays idle for another request to its loaded
    /// models before it loads one that pushes them out. `None`:
    /// `DEFAULT_LINGER_MS`.
    pub linger_ms: Option<u32>,
    /// By the backend's model name.
    pub models: HashMap<String, ModelRule>,
}

impl Rules {
    /// Only a limit on requests, one model at a time.
    pub fn limit_only(max_concurrent: u32) -> Rules {
        Rules { max_concurrent: Some(max_concurrent), ..Rules::default() }
    }

    fn model(&self, model: &str) -> ModelRule {
        self.models.get(model).copied().unwrap_or_default()
    }

    /// Whether any request passes through the queue.
    pub fn in_use(&self) -> bool {
        self.max_concurrent.is_some() || self.models.values().any(|m| m.max_concurrent.is_some())
    }

    /// Whether requests for `model` pass through the queue.
    pub fn applies_to(&self, model: &str) -> bool {
        self.max_concurrent.is_some() || self.model(model).max_concurrent.is_some()
    }

    /// Whether the operator marked `model` as taking none of the backend's
    /// capacity.
    pub fn is_auxiliary(&self, model: &str) -> bool {
        self.model(model).cost == Some(0)
    }

    pub(super) fn limit(&self) -> usize {
        self.max_concurrent.map_or(usize::MAX, |n| n.max(1) as usize)
    }

    pub(super) fn model_limit(&self, model: &str) -> usize {
        self.model(model).max_concurrent.map_or(usize::MAX, |n| n.max(1) as usize)
    }

    pub(super) fn linger_ms(&self) -> u64 {
        self.linger_ms.unwrap_or(DEFAULT_LINGER_MS).into()
    }

    pub(super) fn capacity(&self) -> u64 {
        u64::from(self.capacity.unwrap_or(1).max(1))
    }

    /// The model's cost on the scale of `capacity`. One that costs more than
    /// everything still gets to run, alone.
    pub(super) fn cost(&self, model: &str) -> u64 {
        match self.model(model).cost {
            Some(0) => 0,
            // Nothing holds these requests back.
            _ if self.max_concurrent.is_none() => 0,
            cost => cost.map_or(u64::MAX, u64::from).min(self.capacity()),
        }
    }
}
