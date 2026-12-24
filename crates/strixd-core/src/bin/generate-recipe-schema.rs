//! Prints the JSON Schema for `strixd.recipe.v2` (S-39): the
//! single-owner generated schema. Output is committed at
//! `crates/strixd-core/schemas/recipe.schema.json` and mirrored
//! to `strixd-recipes/schemas/recipe.schema.json`; CI asserts
//! both copies are byte-identical to this generator's output.

fn main() {
    println!(
        "{}",
        serde_json::to_string_pretty(&strixd_core::recipe_json_schema())
            .expect("recipe schema serializes")
    );
}
