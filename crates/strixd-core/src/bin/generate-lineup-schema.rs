//! Prints the JSON Schema for `strixd.lineup.v1` (S-59): the
//! single-owner generated schema. Output is committed at
//! `crates/strixd-core/schemas/lineup.schema.json` and mirrored
//! to `strixd-recipes/schemas/lineup.schema.json`; CI asserts
//! both copies are byte-identical to this generator's output.

fn main() {
    println!(
        "{}",
        serde_json::to_string_pretty(&strixd_core::lineup::lineup_json_schema())
            .expect("lineup schema serializes")
    );
}
