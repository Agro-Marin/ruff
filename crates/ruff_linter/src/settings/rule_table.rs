use std::fmt::{Debug, Display, Formatter};

use crate::display_settings;
use ruff_macros::CacheKey;

use crate::registry::{Rule, RuleSet, RuleSetIterator};

#[derive(Debug, Clone, CacheKey, Default)]
pub struct RuleTable {
    enabled: RuleSet,
    should_fix: RuleSet,
}

impl RuleTable {
    pub const fn empty() -> Self {
        Self {
            enabled: RuleSet::empty(),
            should_fix: RuleSet::empty(),
        }
    }

    #[inline]
    pub const fn enabled(&self, rule: Rule) -> bool {
        self.enabled.contains(rule)
    }

    #[inline]
    pub const fn any_enabled(&self, rules: &[Rule]) -> bool {
        self.enabled.any(rules)
    }

    #[inline]
    pub(crate) const fn any_enabled_in(&self, rules: &RuleSet) -> bool {
        self.enabled.intersects(rules)
    }

    #[inline]
    pub(crate) const fn should_fix(&self, rule: Rule) -> bool {
        self.should_fix.contains(rule)
    }

    pub fn iter_enabled(&self) -> RuleSetIterator {
        self.enabled.iter()
    }

    #[inline]
    pub fn enable(&mut self, rule: Rule, should_fix: bool) {
        self.enabled.insert(rule);

        if should_fix {
            self.should_fix.insert(rule);
        }
    }

    pub(crate) fn without(mut self, rules: &RuleSet) -> Self {
        self.enabled = self.enabled.subtract(rules);
        self.should_fix = self.should_fix.subtract(rules);
        self
    }

    #[inline]
    pub fn disable(&mut self, rule: Rule) {
        self.enabled.remove(rule);
        self.should_fix.remove(rule);
    }
}

impl Display for RuleTable {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        display_settings! {
            formatter = f,
            namespace = "linter.rules",
            fields = [
                self.enabled,
                self.should_fix
            ]
        }
        Ok(())
    }
}

impl FromIterator<Rule> for RuleTable {
    fn from_iter<T: IntoIterator<Item = Rule>>(iter: T) -> Self {
        let rules = RuleSet::from_iter(iter);
        Self {
            enabled: rules.clone(),
            should_fix: rules,
        }
    }
}
