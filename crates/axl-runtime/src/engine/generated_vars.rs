//! bash's generated variables, the ones whose value changes on each
//! expansion, which the TUI's prompt expands though no environment holds
//! them: `ctx.std.env.generated_var` for the prompt, and the run-again
//! path's [`crate::engine::task_record::expand_typed`].

use std::time::SystemTime;

/// The names [`generated_var`] gives a value.
pub const GENERATED_VARS: &[&str] = &["RANDOM", "SRANDOM", "EPOCHSECONDS", "EPOCHREALTIME"];

/// A new value of `name` where it is one of [`GENERATED_VARS`], with bash's
/// meaning: `RANDOM` 0 to 32767, `SRANDOM` 0 to 2^32-1 (both from the
/// thread's OS-seeded generator), `EPOCHSECONDS` the seconds since 1970 and
/// `EPOCHREALTIME` the same with microseconds after a `.`, whatever the
/// locale (`1796443200.123456`); None for any other name. As in bash, such
/// a value wins over an environment variable of the same name, and is no
/// secret.
pub fn generated_var(name: &str) -> Option<String> {
    use rand::Rng;
    let now = || {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
    };
    match name {
        "RANDOM" => Some(rand::thread_rng().gen_range(0..32768u32).to_string()),
        "SRANDOM" => Some(rand::thread_rng().r#gen::<u32>().to_string()),
        "EPOCHSECONDS" => Some(now().as_secs().to_string()),
        "EPOCHREALTIME" => {
            let t = now();
            Some(format!("{}.{:06}", t.as_secs(), t.subsec_micros()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each name with bash's meaning, `RANDOM` and `SRANDOM` new each time;
    /// every name in [`GENERATED_VARS`] given one, any other none.
    #[test]
    fn generated_vars_have_bashs_meaning() {
        let digits = |v: &str| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit());
        for (name, most) in [("RANDOM", 32767u64), ("SRANDOM", u32::MAX as u64)] {
            let drawn: Vec<String> = (0..8).map(|_| generated_var(name).unwrap()).collect();
            assert!(
                drawn
                    .iter()
                    .all(|v| digits(v) && v.parse::<u64>().unwrap() <= most),
                "{drawn:?}"
            );
            assert!(drawn.iter().any(|v| *v != drawn[0]), "{name}: {drawn:?}");
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let secs: u64 = generated_var("EPOCHSECONDS").unwrap().parse().unwrap();
        assert!(secs.abs_diff(now) <= 1, "{secs} {now}");
        let real = generated_var("EPOCHREALTIME").unwrap();
        let (whole, micros) = real.split_once('.').unwrap();
        assert!(
            digits(whole) && digits(micros) && micros.len() == 6,
            "{real}"
        );
        assert!(whole.parse::<u64>().unwrap().abs_diff(now) <= 1, "{real}");
        for name in GENERATED_VARS {
            assert!(generated_var(name).is_some(), "{name}");
        }
        for name in ["HOME", "SECONDS", "random", "RANDOMX", ""] {
            assert_eq!(generated_var(name), None, "{name}");
        }
    }
}
