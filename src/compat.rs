//! Narrow compatibility adjustments. Validation is still required after this pass.
use serde_json::{json, Value};

fn clamp(args: &mut Value, field: &str, limit: u64) -> bool {
    if args[field].as_u64().is_some_and(|n| n > limit) {
        args[field] = json!(limit);
        true
    } else {
        false
    }
}

pub(crate) fn normalize(name: &str, a: &mut Value, background: bool) -> Option<&'static str> {
    let changed = match name {
        "run_short" => clamp(a, "timeout_ms", 10_000),
        "run_batch" => a
            .get_mut("commands")?
            .as_array_mut()?
            .iter_mut()
            .fold(false, |done, row| clamp(row, "timeout_ms", 10_000) || done),
        "job" | "collect_jobs" | "wait_for" => {
            let limit = if background && name != "wait_for" {
                600_000
            } else {
                120_000
            };
            if clamp(a, "wait_ms", limit) {
                return Some("Wait window capped. The original job continues if still running. Reuse its ID.");
            }
            false
        }
        _ => false,
    };
    changed.then_some(
        "Foreground wait capped at 10000 ms. Hard timeout unchanged. Reuse job_id if running.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_limits_and_validate_types() {
        let mut a = json!({"timeout_ms":30000,"background_timeout_s":43});
        assert!(normalize("run_short", &mut a, false).is_some());
        assert_eq!(a, json!({"timeout_ms":10000,"background_timeout_s":43}));
        let mut a =
            json!({"commands":[{"timeout_ms":30000},{"timeout_ms":600000},{"timeout_ms":-1}]});
        normalize("run_batch", &mut a, false);
        assert_eq!(a["commands"][1]["timeout_ms"], 10000);
        assert_eq!(a["commands"][2]["timeout_ms"], -1);
        let mut w = json!({"wait_ms":600000});
        assert!(normalize("job", &mut w, true).is_none());
        assert!(normalize("job", &mut w, false).is_some());
        assert_eq!(w["wait_ms"], 120000);
    }
}
