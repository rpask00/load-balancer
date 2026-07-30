pub mod engine1;
pub mod engine2;

use crate::load_balancer::state::LbState;
use crate::load_balancer::strategy::LoadBalancingPolicy;

pub type Rule = dyn Fn(&LbState) -> Option<LoadBalancingPolicy> + Send + Sync;

pub trait DecisionEngine: Send + Sync {
    fn rules(&self) -> &[Box<Rule>];

    fn decide(&self, state: &LbState) -> LoadBalancingPolicy {
        let mut final_strategy = LoadBalancingPolicy::RoundRobin;
        for rule in self.rules() {
            if let Some(s) = rule(state) {
                final_strategy = s;
            }
        }
        final_strategy
    }
}
