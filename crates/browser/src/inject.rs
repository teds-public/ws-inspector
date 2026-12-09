use wsi_core::Rule;

/// Name of the `Runtime.addBinding` function the page script reports through.
pub(crate) const BINDING: &str = "__wsiReport";

const TEMPLATE: &str = include_str!("inject.js");

fn rules_json(rules: &[Rule]) -> String {
    // JSON is a valid JavaScript expression, so it can be spliced in as a literal.
    serde_json::to_string(rules).expect("rules have only string keys")
}

pub(crate) fn script(rules: &[Rule]) -> String {
    TEMPLATE
        .replace("__BINDING__", BINDING)
        .replace("__RULES__", &rules_json(rules))
}

pub(crate) fn set_rules_expression(rules: &[Rule]) -> String {
    format!(
        "window.__wsi && window.__wsi.setRules({})",
        rules_json(rules)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled() {
        let s = script(&[Rule::new(4)]);
        assert!(!s.contains("__RULES__") && !s.contains("__BINDING__"));
        assert!(s.contains(r#""id":4"#));
        assert!(s.contains("window.__wsiReport"));
    }
}
