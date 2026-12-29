//! Compare the checked-in bindings with the linked library.
//!
//! rustc already checks the layouts written in `bindings.rs`, but against the
//! headers bindgen saw. The library describes its own ABI at runtime, so a
//! library and bindings from different versions disagree here.

use std::collections::BTreeMap;
use std::ffi::CStr;

use serde_json::Value;

use super::ffi;

const BINDINGS: &str = include_str!("bindings.rs");

fn library_types() -> (Value, BTreeMap<String, Value>) {
    // SAFETY: the function returns a static NUL-terminated string.
    let json = unsafe { CStr::from_ptr(ffi::ghostty_type_json()) };
    let mut manifest: Value = serde_json::from_slice(json.to_bytes()).unwrap();
    let types = serde_json::from_value(manifest["types"].take()).unwrap();
    (manifest, types)
}

/// The bindings with whitespace removed, so wrapped lines match one pattern.
fn compact_bindings() -> String {
    BINDINGS.split_whitespace().collect()
}

/// Every `["<label>"][<expression> - <value>usize]` layout assertion.
fn layout_assertions(source: &str) -> BTreeMap<String, u64> {
    let mut assertions = BTreeMap::new();
    for part in source.split("[\"").skip(1) {
        let Some((label, rest)) = part.split_once("\"][") else {
            continue;
        };
        let Some(value) = rest
            .split_once("usize];")
            .and_then(|(expression, _)| expression.rsplit_once('-'))
            .and_then(|(_, value)| value.parse().ok())
        else {
            continue;
        };
        assertions.insert(label.to_owned(), value);
    }
    assertions
}

#[test]
fn library_version_matches_the_vendored_source() {
    let (manifest, _) = library_types();
    assert_eq!(manifest["schema"], 1);
    assert_eq!(
        manifest["library_version"].as_str().unwrap(),
        include_str!("../../vendor/libghostty-vt/LIB_VERSION").trim()
    );
}

#[test]
fn struct_and_union_layouts_match_the_library() {
    let (_, types) = library_types();
    let assertions = layout_assertions(&compact_bindings());
    let mut checked = 0;
    for (name, descriptor) in &types {
        let kind = descriptor["kind"].as_str().unwrap();
        if !matches!(kind, "struct" | "union") {
            continue;
        }
        let expect = |label: String, value: &Value| {
            assert_eq!(assertions.get(&label).copied(), value.as_u64(), "{label}");
        };
        expect(format!("Sizeof{name}"), &descriptor["size"]);
        expect(format!("Alignmentof{name}"), &descriptor["align"]);
        for (field, layout) in descriptor["fields"].as_object().unwrap() {
            // bindgen appends an underscore to Rust keywords.
            let field = match field.as_str() {
                "type" | "ref" | "move" => format!("{field}_"),
                _ => field.clone(),
            };
            expect(format!("Offsetoffield:{name}::{field}"), &layout["offset"]);
        }
        checked += 1;
    }
    assert!(checked > 50, "only checked {checked} types");
}

#[test]
fn enum_values_match_the_library() {
    let (_, types) = library_types();
    let source = compact_bindings();
    let mut checked = 0;
    for (name, descriptor) in &types {
        if descriptor["kind"] != "enum" {
            continue;
        }
        let prefix = descriptor["prefix"].as_str().unwrap();
        for (value_name, value) in descriptor["values"].as_object().unwrap() {
            let constant = format!("pubconst{name}_{prefix}{value_name}:{name}={value};");
            assert!(source.contains(&constant), "missing or changed: {constant}");
            checked += 1;
        }
    }
    assert!(checked > 500, "only checked {checked} constants");
}

#[test]
fn style_flag_bits_match_the_library() {
    let (_, types) = library_types();
    let bits = &types["GhosttyStyleFlags"]["bits"];
    for (name, mask) in [
        ("bold", super::STYLE_BOLD),
        ("italic", super::STYLE_ITALIC),
        ("faint", super::STYLE_FAINT),
        ("blink", super::STYLE_BLINK),
        ("inverse", super::STYLE_INVERSE),
        ("invisible", super::STYLE_INVISIBLE),
        ("strikethrough", super::STYLE_STRIKETHROUGH),
        ("overline", super::STYLE_OVERLINE),
    ] {
        assert_eq!(bits[name]["lsb"], mask.trailing_zeros(), "{name}");
        assert_eq!(bits[name]["width"], 1, "{name}");
    }
    assert_eq!(bits["underline"]["lsb"], ffi::GHOSTTY_STYLE_UNDERLINE_SHIFT);
    assert_eq!(bits["underline"]["width"], 3);
}
