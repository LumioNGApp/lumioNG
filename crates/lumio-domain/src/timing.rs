//! Short duration text. Port of `timing.ts`.
use crate::js::js_num_str;
use crate::json_util::{js_round, to_fixed};

/// Short human duration: "88 ms", "1.2 s", "1 min 5 s".
pub fn format_duration(ms: f64) -> String {
    if ms < 1000.0 {
        return format!("{} ms", js_num_str(js_round(ms)));
    }
    if ms < 60_000.0 {
        return format!("{} s", to_fixed((ms / 100.0).floor() / 10.0, 1));
    }
    let s = js_round(ms / 1000.0) as i64;
    format!("{} min {} s", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(format_duration(0.0), "0 ms");
        assert_eq!(format_duration(87.6), "88 ms");
        assert_eq!(format_duration(1234.0), "1.2 s");
        assert_eq!(format_duration(59_940.0), "59.9 s");
        assert_eq!(format_duration(65_000.0), "1 min 5 s");
    }
}
