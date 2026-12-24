//! The queues of a backend, as the operator set them up.

use std::collections::HashMap;

/// Settings of one queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueRules {
    /// Requests at once. `None`: unlimited, nothing waits.
    pub max_concurrent: Option<u32>,
    /// How long a request may wait for another route's series, in seconds.
    /// `None`: `QueueConfig::switch_deadline`.
    pub switch_secs: Option<u32>,
    /// How long one key may occupy the queue while another waits, in seconds.
    /// `None`: `QueueConfig::key_turn`.
    pub key_turn_secs: Option<u32>,
    /// How long a free slot is held for the route of a priority request that
    /// just ended, in seconds. `None`: `QueueConfig::hold`.
    pub hold_secs: Option<u32>,
}

impl QueueRules {
    pub fn limit(max_concurrent: u32) -> QueueRules {
        QueueRules { max_concurrent: Some(max_concurrent), ..QueueRules::default() }
    }
}

/// A queue that runs beside the backend's main queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideQueue {
    pub id: i64,
    pub name: String,
    pub rules: QueueRules,
}

/// Where the requests of one model wait.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelQueue {
    /// `None`: the main queue.
    pub queue_id: Option<i64>,
    /// The model whose route this one shares, for a second name of the same
    /// model. Its queue counts, not `queue_id`.
    pub same_as: Option<String>,
    /// Its requests go before all others in the queue. Counts for this name
    /// alone, also if it shares a route.
    pub priority: bool,
}

/// All queues of a backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendQueues {
    pub main: QueueRules,
    pub side: Vec<SideQueue>,
    /// By the backend's model name.
    pub models: HashMap<String, ModelQueue>,
}

impl BackendQueues {
    /// Requests with the same route form one series.
    pub fn route<'a>(&'a self, model: &'a str) -> &'a str {
        self.models.get(model).and_then(|m| m.same_as.as_deref()).unwrap_or(model)
    }

    pub fn has_priority(&self, model: &str) -> bool {
        self.models.get(model).is_some_and(|m| m.priority)
    }

    /// The queue for requests to `route`: its id, 0 for the main queue, and its
    /// settings.
    pub fn queue_for(&self, route: &str) -> (i64, QueueRules) {
        self.models
            .get(route)
            .and_then(|m| m.queue_id)
            .and_then(|id| self.side.iter().find(|q| q.id == id))
            .map_or((0, self.main), |q| (q.id, q.rules))
    }

    /// Every queue: its id, its name (`None` for the main queue) and settings.
    pub fn all(&self) -> impl Iterator<Item = (i64, Option<&str>, QueueRules)> {
        std::iter::once((0, None, self.main)).chain(self.side.iter().map(|q| (q.id, Some(q.name.as_str()), q.rules)))
    }

    /// Whether any request can wait.
    pub fn in_use(&self) -> bool {
        self.main.max_concurrent.is_some() || !self.side.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_name_shares_route_and_queue() {
        let side = SideQueue { id: 7, name: "small".into(), rules: QueueRules::limit(2) };
        let q = BackendQueues {
            main: QueueRules::limit(1),
            side: vec![side],
            models: [
                ("m".to_string(), ModelQueue { queue_id: Some(7), ..ModelQueue::default() }),
                ("m:short".to_string(), ModelQueue { queue_id: None, same_as: Some("m".into()), priority: true }),
            ]
            .into(),
        };
        assert_eq!(q.route("m:short"), "m");
        assert_eq!(q.queue_for(q.route("m:short")), (7, QueueRules::limit(2)));
        assert!(q.has_priority("m:short") && !q.has_priority("m"), "each name has its own priority");
        assert_eq!(q.route("other"), "other");
        assert_eq!(q.queue_for("other"), (0, QueueRules::limit(1)));
    }
}
