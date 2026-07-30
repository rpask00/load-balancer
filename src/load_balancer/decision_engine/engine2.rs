use crate::load_balancer::decision_engine::{DecisionEngine, Rule};
use crate::load_balancer::strategy::LoadBalancingPolicy;

pub struct Engine2 {
    rules: Vec<Box<Rule>>,
}

impl Default for Engine2 {
    fn default() -> Self {
        Self {
            rules: vec![Box::new(|state| {
                if state.active_workers().count() <= 3 {
                    Some(LoadBalancingPolicy::LeastConnections)
                } else {
                    Some(LoadBalancingPolicy::RoundRobin)
                }
            })],
        }
    }
}

impl DecisionEngine for Engine2 {
    fn rules(&self) -> &[Box<Rule>] {
        &self.rules
    }
}
