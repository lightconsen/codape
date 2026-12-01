#![no_main]

use codape_core::permissions::{PermissionAction, PermissionRuleSpec};
use libfuzzer_sys::fuzz_target;
use std::str;

fuzz_target!(|data: &[u8]| {
    let Ok(raw) = str::from_utf8(data) else {
        return;
    };
    for action in [PermissionAction::Allow, PermissionAction::Ask, PermissionAction::Deny] {
        let Ok(rule) = PermissionRuleSpec::parse(raw, action) else {
            continue;
        };
        // A parsed rule feeds the checker's decisions, so the parse must be a
        // pure function of the input, and the requested action must be the
        // action the rule carries — a rule that silently changed action would
        // turn a deny into an allow or the reverse.
        assert_eq!(
            PermissionRuleSpec::parse(raw, action).unwrap_or_else(|e| {
                panic!("parse is not deterministic: {e}")
            }),
            rule
        );
        assert_eq!(rule.action, action, "parse changed the action");
    }
});
