#![no_main]
//! The input is lines: prefix, position to start after, then keys. `@` stands for a digest that
//! starts with the four digits before the slash, so that chunk keys are easy to find.

libfuzzer_sys::fuzz_target!(|text: &str| {
    let expand = |line: &str| match line.split_once('@') {
        Some((head, tail)) => {
            let group = head.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            format!(
                "{head}{group}{}{tail}",
                "5".repeat(64_usize.saturating_sub(group.len()))
            )
        }
        None => line.to_owned(),
    };
    let mut lines = text.lines().map(expand);
    let prefix = lines.next().unwrap_or_default();
    let after = lines.next().unwrap_or_default();
    let keys: Vec<String> = lines.collect();
    store::fuzzing::list(&keys, &prefix, &after);
});
